//! One reusable set of sampled textures for the active pip preview. Scene
//! builds retain only a binding. Pixel changes do not invalidate glyphs.
use super::{Compositor, TexturedDrawCmd, draw_cmds::ImageSource};
use tze_hud_scene::live::{LiveFrame, LiveSurface};

pub(super) struct Binding {
    pub live: LiveSurface,
    pub id: String,
    pub display: String,
    pub radius: f32,
}

/// Attached to the command encoder that actually drew the preview. A
/// capture, off-display encode or failed queue submit cannot claim its time.
pub(super) struct Draw {
    binding: std::sync::Arc<Binding>,
    sequence: u64,
}
impl Draw {
    pub(super) fn record_submit(self) {
        let sequence = self.sequence;
        if let Some(latency_us) = self.binding.live.record_submit(&self.binding.id, sequence) {
            tracing::info!(target: "tze_hud_live_preview", sequence, latency_us, "submitted");
        }
    }
}

pub(super) struct Slot {
    pub(super) last_submit: Option<(wgpu::Device, wgpu::SubmissionIndex)>,
    charge: std::sync::Arc<dyn Send + Sync>,
    key: (String, u32, u32, bool),
    uploaded: Option<u64>,
    pipeline: wgpu::RenderPipeline,
    planes: [wgpu::Texture; 2],
    params: wgpu::Buffer,
    group: wgpu::BindGroup,
}

impl Drop for Slot {
    fn drop(&mut self) {
        // No future poll is guaranteed once the HUD goes idle. Retire only
        // this slot's last submission without blocking the scene or UI thread.
        if let Some((device, index)) = self.last_submit.take() {
            let hold = self.charge.clone();
            let fallback = (device.clone(), index.clone());
            if std::thread::Builder::new()
                .name("pip-retire".into())
                .spawn(move || {
                    device.poll(wgpu::Maintain::WaitForSubmissionIndex(index));
                    drop(hold);
                })
                .is_err()
            {
                fallback
                    .0
                    .poll(wgpu::Maintain::WaitForSubmissionIndex(fallback.1));
            }
        }
    }
}

impl Slot {
    fn new(
        c: &Compositor,
        id: &str,
        frame: &LiveFrame,
        charge: std::sync::Arc<dyn Send + Sync>,
    ) -> Self {
        use wgpu::*;
        let shader = c.device.create_shader_module(ShaderModuleDescriptor {
            label: Some("live pip"),
            source: ShaderSource::Wgsl(include_str!("live.wgsl").into()),
        });
        let pipeline = c.device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("live pip"),
            layout: None,
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(ColorTargetState {
                    format: c.live_format,
                    blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });
        let texture = |width, height, format| {
            c.device.create_texture(&TextureDescriptor {
                label: Some("live plane"),
                size: Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let (w, h) = (frame.width, frame.height);
        let planes = if frame.nv12 {
            [
                texture(w, h, TextureFormat::R8Unorm),
                texture(w / 2, h / 2, TextureFormat::Rg8Unorm),
            ]
        } else {
            [
                texture(w, h, TextureFormat::Rgba8Unorm),
                texture(1, 1, TextureFormat::Rg8Unorm),
            ]
        };
        let params = c.device.create_buffer(&BufferDescriptor {
            label: Some("live bounds"),
            size: 48,
            mapped_at_creation: false,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        });
        let group = c.device.create_bind_group(&BindGroupDescriptor {
            label: Some("live pip"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&c.image_sampler),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(
                        &planes[0].create_view(&Default::default()),
                    ),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::TextureView(
                        &planes[1].create_view(&Default::default()),
                    ),
                },
            ],
        });
        Self {
            charge,
            last_submit: None,
            key: (id.to_owned(), w, h, frame.nv12),
            uploaded: None,
            pipeline,
            planes,
            params,
            group,
        }
    }

    fn upload(&mut self, queue: &wgpu::Queue, frame: &LiveFrame) {
        if self.uploaded == Some(frame.sequence) {
            return;
        }
        let write = |plane: &wgpu::Texture, bytes: &[u8], stride| {
            queue.write_texture(
                plane.as_image_copy(),
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
                plane.size(),
            );
        };
        if frame.nv12 {
            let (y, uv) = frame.pixels.split_at((frame.width * frame.height) as usize);
            write(&self.planes[0], y, frame.width);
            write(&self.planes[1], uv, frame.width);
        } else {
            write(&self.planes[0], &frame.pixels, frame.width * 4);
        }
        self.uploaded = Some(frame.sequence);
    }
}

impl Compositor {
    pub(super) fn encode_live(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        cmds: &[TexturedDrawCmd],
        sw: f32,
        sh: f32,
    ) -> Option<Draw> {
        for cmd in cmds {
            let ImageSource::Live(binding) = &cmd.source else {
                continue;
            };
            if cmd.w <= 0.0
                || cmd.h <= 0.0
                || cmd.x >= sw
                || cmd.y >= sh
                || cmd.x + cmd.w <= 0.0
                || cmd.y + cmd.h <= 0.0
            {
                continue;
            }
            let Some((frame, charge)) = binding.live.charged_frame(&binding.id) else {
                self.live_slot = None;
                continue;
            };
            let (w, h) = (frame.width, frame.height);
            if self.live_slot.as_ref().is_none_or(|slot| {
                let (id, width, height, nv12) = &slot.key;
                id != &binding.id || (*width, *height, *nv12) != (w, h, frame.nv12)
            }) {
                self.live_slot = Some(Slot::new(self, &binding.id, &frame, charge));
            }
            let slot = self.live_slot.as_mut().expect("slot installed above");
            slot.upload(&self.queue, &frame);
            let scale = (cmd.w / w as f32).min(cmd.h / h as f32);
            let (iw, ih) = (w as f32 * scale, h as f32 * scale);
            let params = [
                cmd.x + (cmd.w - iw) / 2.0,
                cmd.y + (cmd.h - ih) / 2.0,
                iw,
                ih,
                sw,
                sh,
                binding.radius.clamp(0.0, cmd.w.min(cmd.h) * 0.5),
                cmd.tint[3],
                frame.nv12 as u8 as f32,
                self.overlay_mode as u8 as f32,
                cmd.w * 0.5,
                cmd.h * 0.5,
            ];
            self.queue
                .write_buffer(&slot.params, 0, bytemuck::cast_slice(&params));
            let mut pass = Self::begin_load_pass(encoder, view, "live pip");
            pass.set_pipeline(&slot.pipeline);
            pass.set_bind_group(0, &slot.group, &[]);
            pass.draw(0..6, 0..1);
            return Some(Draw {
                binding: binding.clone(),
                sequence: frame.sequence,
            });
        }
        None
    }
}
