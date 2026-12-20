//! GPU encode-pass methods and rounded-rect helpers for the compositor.

use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::*;
use wgpu::util::DeviceExt;

use crate::pipeline::{
    RoundedRectBorder, RoundedRectClip, RoundedRectDrawCmd, RoundedRectVertex,
    rounded_rect_cmd_vertices, textured_rect_vertices,
};

use super::LayerPartitionedRoundedRectCmds;
use super::draw_cmds::TexturedDrawCmd;
use super::hit_regions::{notification_action_interaction_id, notification_dismiss_interaction_id};
use super::notification_style::{NotificationStyle, dismiss_bounds};
use super::token_colors::{
    linear_to_srgb, srgb_to_linear, static_image_placeholder_color, zone_opacity_ceiling,
};

#[inline]
fn simplify_flat_alpha(mut color: [f32; 4], level: tze_hud_scene::DegradationLevel) -> [f32; 4] {
    if level >= tze_hud_scene::DegradationLevel::Simplified && color[3] > 0.0 {
        color[3] = 1.0;
    }
    color
}

// ─── Encode-pass impl block ───────────────────────────────────────────────────

impl super::Compositor {
    /// Convert an Rgba to GPU-ready `[f32; 4]` (sRGB-premultiplied in overlay mode).
    #[inline]
    pub(super) fn gpu_color(&self, rgba: Rgba) -> [f32; 4] {
        self.gpu_color_raw(rgba.to_array())
    }

    /// Same as [`gpu_color`] but for raw `[f32; 4]` arrays (assumed linear).
    #[inline]
    pub(super) fn gpu_color_raw(&self, color: [f32; 4]) -> [f32; 4] {
        let color = simplify_flat_alpha(color, self.degradation_policy.level);
        if self.overlay_mode {
            let a = color[3];
            [
                srgb_to_linear(linear_to_srgb(color[0]) * a),
                srgb_to_linear(linear_to_srgb(color[1]) * a),
                srgb_to_linear(linear_to_srgb(color[2]) * a),
                a,
            ]
        } else {
            color
        }
    }

    /// Return the clear color for render passes. Transparent in overlay mode,
    /// dark background in fullscreen mode.
    pub(super) fn clear_color(&self) -> wgpu::Color {
        if self.overlay_mode {
            wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }
        } else {
            wgpu::Color {
                r: 0.05,
                g: 0.05,
                b: 0.1,
                a: 1.0,
            }
        }
    }

    /// Composite the owned quads prepared before the scene lock was released.
    pub(super) fn encode_widget_pass_prepared(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        quads: [&[crate::widget::WidgetDrawQuad]; 2],
        surf_w: f32,
        surf_h: f32,
    ) {
        let wr = match &self.widget_renderer {
            Some(r) => r,
            None => return,
        };
        if quads.iter().all(|group| group.is_empty()) {
            return;
        }

        // Begin a LoadOp::Load render pass — widgets composite on top of scene content.
        let mut widget_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("widget_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });

        wr.composite_prepared(&mut widget_pass, quads, surf_w, surf_h, &self.device);
    }

    fn encode_load_vertex_pass<V: bytemuck::Pod>(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        pipeline: &wgpu::RenderPipeline,
        label: &str,
        vertices: &[V],
    ) {
        if vertices.is_empty() {
            return;
        }
        let buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: bytemuck::cast_slice(vertices),
                usage: wgpu::BufferUsages::VERTEX,
            });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, buf.slice(..));
        pass.draw(0..vertices.len() as u32, 0..1);
    }

    /// Encode a top-most chrome pass for drag-handle quads.
    pub(super) fn encode_drag_handle_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        vertices: &[crate::pipeline::RectVertex],
    ) {
        let pipeline = if self.use_opaque_rect_pipeline() {
            &self.clear_pipeline
        } else {
            &self.pipeline
        };
        self.encode_load_vertex_pass(encoder, frame_view, pipeline, "drag_handle_pass", vertices);
    }

    /// Encode a render pass for textured image quads.
    ///
    /// Uses `LoadOp::Load` to composite textured images on top of the color
    /// geometry already written to the frame. Each unique `ResourceId` in
    /// `cmds` switches the bind group to the corresponding cached texture.
    pub(super) fn encode_image_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        cmds: &[TexturedDrawCmd],
        sw: f32,
        sh: f32,
        resident_layer: Option<LayerAttachment>,
    ) -> bool {
        let selected = |cmd: &&TexturedDrawCmd| match &cmd.source {
            super::draw_cmds::ImageSource::Generic => resident_layer.is_none(),
            super::draw_cmds::ImageSource::Resident { layer, .. } => resident_layer == Some(*layer),
        };
        if !cmds.iter().any(|cmd| selected(&cmd)) {
            return true;
        }
        let mut signature_current = true;

        use wgpu::util::DeviceExt;

        let mut image_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("image_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });

        image_pass.set_pipeline(&self.texture_rect_pipeline);

        for cmd in cmds.iter().filter(selected) {
            let cache = match &cmd.source {
                super::draw_cmds::ImageSource::Generic if resident_layer.is_none() => {
                    &self.image_texture_cache
                }
                super::draw_cmds::ImageSource::Resident { proof, layer }
                    if resident_layer == Some(*layer) && proof.resource_id() == cmd.resource_id =>
                {
                    &self.resident_image_texture_cache
                }
                _ => continue,
            };
            let entry = match cache.get(&cmd.resource_id) {
                Some(e) => e,
                None => {
                    if matches!(&cmd.source, super::draw_cmds::ImageSource::Resident { .. }) {
                        signature_current = false;
                    }
                    continue;
                }
            };

            let verts =
                textured_rect_vertices(cmd.x, cmd.y, cmd.w, cmd.h, sw, sh, cmd.uv_rect, cmd.tint);
            let vertex_buf = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("image_quad_buf"),
                    contents: bytemuck::cast_slice(&verts),
                    usage: wgpu::BufferUsages::VERTEX,
                });

            let mut draw = || {
                image_pass.set_bind_group(0, &entry.bind_group, &[]);
                image_pass.set_vertex_buffer(0, vertex_buf.slice(..));
                image_pass.draw(0..6, 0..1);
            };
            if let super::draw_cmds::ImageSource::Resident { proof, .. } = &cmd.source {
                // Linearize this draw's synchronous command encoding against
                // pairing revocation. Already encoded/submitted GPU work may
                // finish; the transition wake builds the next frame without it.
                // No lock survives this call, an await, or a GPU wait.
                if proof.with_authorized(draw).is_none() {
                    signature_current = false;
                }
            } else {
                draw();
            }
        }
        signature_current
    }

    /// Emit fill and outward-offset contrast-guarded focus ring for a card control.
    #[allow(clippy::too_many_arguments)]
    fn push_card_control_cmds(
        &self,
        out: &mut Vec<crate::pipeline::RoundedRectDrawCmd>,
        bounds: Rect,
        state: ChromeLocalState,
        fill: Option<Rgba>,
        style: &NotificationStyle,
        tone: super::notification_style::NotificationTone,
        opacity: f32,
    ) {
        let radius = style
            .control_radius
            .min(bounds.width * 0.5)
            .min(bounds.height * 0.5)
            .max(0.0);
        if let Some(mut fill) = fill {
            fill.a *= opacity;
            out.push(RoundedRectDrawCmd {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
                radius,
                color: self.gpu_color(fill),
                border: None,
                clip: None,
            });
        }
        if state.focused && style.focus_width > 0.0 {
            let expand = style.focus_offset + style.focus_width;
            let ring_rect = Rect::new(
                bounds.x - expand,
                bounds.y - expand,
                bounds.width + 2.0 * expand,
                bounds.height + 2.0 * expand,
            );
            let ring_r = (style.control_radius + expand)
                .min(ring_rect.width * 0.5)
                .min(ring_rect.height * 0.5)
                .max(0.0);
            let ring_bg = if style.focus_offset > 0.0 {
                tone.fill
            } else {
                fill.unwrap_or(tone.fill)
            };
            let mut ring = style.focus_color_on(ring_bg, tone);
            ring.a *= opacity;
            out.push(self.border_only_cmd(ring_rect, ring_r, style.focus_width, ring));
        }
    }

    /// Collect all zone SDF rounded-rect draw commands partitioned by layer.
    pub(super) fn collect_all_rounded_rect_cmds(
        &self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
    ) -> LayerPartitionedRoundedRectCmds {
        let now = std::time::Instant::now();
        let mut result = LayerPartitionedRoundedRectCmds {
            background: Vec::new(),
            content: Vec::new(),
            chrome: Vec::new(),
        };
        let degraded = self.degradation_policy.level >= tze_hud_scene::DegradationLevel::Simplified;

        if !scene.zones_shown() {
            return result;
        }
        for stack in self.zone_stacks(scene) {
            let _tokens = self.tokens_for_stack(&stack);
            let (zone_name, publishes) = (stack.name, &*stack.publishes);
            if publishes.is_empty() {
                continue;
            }
            let zone_def = match scene.zone_registry.zones.get(zone_name) {
                Some(z) => z,
                None => continue,
            };
            let zone_tokens = self.zone_tokens(zone_name);
            let policy = self.stack_policy(&zone_def.rendering_policy, &stack);
            let policy = policy.as_ref();
            // Backdrop drawn by the SDF pass (else by the flat pass, square).
            let sdf_radius = match policy.backdrop_radius {
                Some(r) if r > 0.0 && !degraded => Some(r),
                _ => None,
            };
            // A flat-backdrop zone only needs this pass for card borders,
            // marks and notification controls.
            let needs_controls = publishes.iter().any(|p| {
                matches!(
                    &p.content,
                    ZoneContent::Notification(_) | ZoneContent::StatusBar(_)
                )
            });
            if sdf_radius.is_none() && !needs_controls && zone_name != "subtitle" {
                continue;
            }

            let (x, y, w, h) =
                self.stack_geometry(&stack, &scene.effective_zone_geometry(zone_def), sw, sh);
            let out = match zone_def.layer_attachment {
                LayerAttachment::Background => &mut result.background,
                LayerAttachment::Content => &mut result.content,
                LayerAttachment::Chrome => &mut result.chrome,
            };
            // Same rule as render_zone_content: degraded frames snap animations.
            let anim_opacity = if degraded {
                1.0
            } else {
                self.zone_animation_states
                    .get(zone_name)
                    .map(|s| s.current_opacity_at(now))
                    .unwrap_or(1.0)
            };

            match zone_def.contention_policy {
                ContentionPolicy::Stack { .. } => {
                    // Slot geometry is computed once by zone_slot_layout and shared
                    // with collect_text_items / render_zone_content.
                    let layout =
                        self.zone_slot_layout_for_stack(scene, &stack, policy, (y, w, h), sh);
                    let style = NotificationStyle::for_zone(zone_name, zone_tokens, policy);
                    for (pub_idx, slot) in layout.iter_visible(Rect::new(x, y, w, h)) {
                        let record = &publishes[pub_idx];
                        let opacity = (anim_opacity * self.pub_opacity_at(zone_name, record, now))
                            .clamp(0.0, 1.0);
                        let pushed = self.push_zone_backdrop_cmd(
                            out,
                            zone_name,
                            policy,
                            &record.content,
                            slot,
                            sdf_radius,
                            opacity,
                        );
                        let ZoneContent::Notification(payload) = &record.content else {
                            continue;
                        };
                        if let Some(bar) =
                            style.progress_bar(slot, payload, record.caption.as_deref())
                        {
                            for (bounds, mut color) in bar {
                                if bounds.width <= 0.0 {
                                    continue;
                                }
                                color.a *= opacity;
                                out.push(RoundedRectDrawCmd {
                                    x: bounds.x,
                                    y: bounds.y,
                                    width: bounds.width,
                                    height: bounds.height,
                                    radius: (bounds.height * 0.5).min(bounds.width * 0.5),
                                    color: self.gpu_color(color),
                                    border: None,
                                    clip: None,
                                });
                            }
                        }
                        let chrome_state = |id: String| {
                            scene
                                .overlay
                                .chrome_states
                                .get(&id)
                                .copied()
                                .unwrap_or_default()
                        };
                        let action_layout = self.notification_action_layout(
                            scene,
                            zone_name,
                            record,
                            policy,
                            slot.width,
                            layout.reply_height(record.publication_id),
                        );
                        // Alert banner left severity accent bar & ringed mark
                        // (drawn only when color.severity.* is non-transparent).
                        if let Some(mut edge) = style.tone(payload.urgency).mark {
                            let inset = style.accent_edge;
                            let bar_h = (slot.height - 2.0 * inset).max(0.0);
                            if inset > 0.0 && bar_h > 0.0 {
                                edge.a *= opacity;
                                out.push(RoundedRectDrawCmd {
                                    x: slot.x + inset,
                                    y: slot.y + inset,
                                    width: inset,
                                    height: bar_h,
                                    radius: (inset * 0.5).min(bar_h * 0.5),
                                    color: self.gpu_color(edge),
                                    border: None,
                                    clip: None,
                                });
                            }
                        }
                        let agent_icon = super::icon::parse_notification_icon(&payload.icon)
                            .is_some_and(|id| self.image_texture_cache.contains_key(&id));
                        if let Some(mut mark) = style.mark(payload.urgency, agent_icon) {
                            mark.a *= opacity;
                            let icon = style.icon_bounds(
                                slot.x,
                                slot.y,
                                !payload.title.is_empty(),
                                record.caption.as_deref(),
                            );
                            out.push(self.border_only_cmd(
                                icon,
                                icon.width * 0.5,
                                style.mark_stroke,
                                mark,
                            ));
                        }
                        let tone = style.tone(payload.urgency);
                        // Dismiss: a borderless × that takes a state layer.
                        if pushed {
                            let b = dismiss_bounds(
                                zone_name,
                                zone_tokens,
                                policy,
                                slot,
                                record.caption.as_deref(),
                            );
                            let state = chrome_state(notification_dismiss_interaction_id(
                                zone_name, record,
                            ));
                            self.push_card_control_cmds(
                                out,
                                b,
                                state,
                                style.control_fill(state, None),
                                &style,
                                tone,
                                opacity,
                            );
                        }
                        let font_family = policy.font_family.unwrap_or(FontFamily::SystemSansSerif);
                        let goto = {
                            let mut cache = self.notification_layouts.borrow_mut();
                            let fonts = cache.fallback_fonts(zone_tokens);
                            super::notification_style::go_to_control(
                                scene,
                                record,
                                &style,
                                slot,
                                font_family,
                                fonts,
                            )
                        };
                        if let Some((bounds, _)) = goto {
                            let state = chrome_state(
                                super::hit_regions::notification_go_to_interaction_id(
                                    zone_name, record,
                                ),
                            );
                            self.push_card_control_cmds(
                                out,
                                bounds,
                                state,
                                style.control_fill(state, None),
                                &style,
                                tone,
                                opacity,
                            );
                        }
                        // Action buttons: at exactly the bounds
                        // `populate_notification_hit_regions` registers; labels
                        // are drawn by `collect_text_items`. A destructive one
                        // adds a `color.error` hairline, and while held a
                        // hold fill sweeping in from the left.
                        let action_bounds =
                            action_layout.bounds(slot.x, slot.y, slot.width, slot.height);
                        if let Some((field, draft)) = action_layout
                            .reply_bounds(slot, &action_bounds)
                            .zip(scene.overlay.notification_reply.as_ref())
                        {
                            let mut cache = self.notification_layouts.borrow_mut();
                            let (r_style, geometry) =
                                super::notification_reply::resolve_reply_geometry(
                                    &mut cache,
                                    scene,
                                    (zone_name, payload.urgency),
                                    zone_tokens,
                                    policy,
                                    field,
                                    draft,
                                );
                            out.extend(
                                self.reply_field_commands(field, &geometry, &r_style, opacity),
                            );
                        }
                        for (index, (action, b)) in payload
                            .actions
                            .iter()
                            .zip(action_bounds.iter().copied())
                            .enumerate()
                        {
                            let id = notification_action_interaction_id(zone_name, record, index);
                            let state = chrome_state(id.clone());
                            if action.is_destructive() {
                                let mut outline = style.destructive_outline();
                                outline.a *= opacity;
                                let radius = style
                                    .control_radius
                                    .min(b.width * 0.5)
                                    .min(b.height * 0.5)
                                    .max(0.0);
                                out.push(self.border_only_cmd(b, radius, style.hairline, outline));
                            }
                            self.push_card_control_cmds(
                                out,
                                b,
                                state,
                                style.control_fill(state, style.action_fill(payload, index)),
                                &style,
                                tone,
                                opacity,
                            );
                            if let Some(fill) = self.notification_hold_fill(scene, &id) {
                                let mut hold = style.hold_fill(payload.urgency);
                                hold.a *= opacity;
                                let radius = style
                                    .control_radius
                                    .min(b.width * 0.5)
                                    .min(b.height * 0.5)
                                    .max(0.0);
                                out.push(RoundedRectDrawCmd {
                                    x: b.x,
                                    y: b.y,
                                    width: b.width,
                                    height: b.height,
                                    radius,
                                    color: self.gpu_color(hold),
                                    border: None,
                                    clip: Some(RoundedRectClip {
                                        x: b.x,
                                        y: b.y,
                                        width: b.width * fill,
                                        height: b.height,
                                    }),
                                });
                            }
                        }
                    }
                }
                ContentionPolicy::MergeByKey { .. }
                | ContentionPolicy::LatestWins
                | ContentionPolicy::Replace => {
                    let latest = &publishes[publishes.len() - 1];
                    let subtitle_pill = if zone_name == "subtitle"
                        && let ZoneContent::StreamText(text) = &latest.content
                    {
                        let Some(pill) =
                            self.subtitle_layout(zone_name, text, policy, Rect::new(x, y, w, h))
                        else {
                            continue;
                        };
                        Some(pill)
                    } else {
                        None
                    };
                    // The status pill hugs its entries (the same rect the flat
                    // pass, text and drag handle use); no entries, no card.
                    let zone_rect = Rect::new(x, y, w, h);
                    let card = self.status_bar_card(
                        zone_name,
                        publishes,
                        zone_def.contention_policy,
                        policy,
                        zone_rect,
                    );
                    let rect = match &card {
                        Some(card) => card.rect,
                        None if matches!(&latest.content, ZoneContent::StatusBar(_)) => continue,
                        None => zone_rect,
                    };
                    let sdf_radius = card.as_ref().map_or(sdf_radius, |c| {
                        (!degraded && c.style.radius > 0.0).then_some(c.style.radius)
                    });
                    self.push_zone_backdrop_cmd(
                        out,
                        zone_name,
                        policy,
                        &latest.content,
                        rect,
                        sdf_radius,
                        anim_opacity.clamp(0.0, 1.0),
                    );
                    // Also follow an explicitly rounded whole-zone backdrop.
                    if !degraded
                        && let Some(pill) = subtitle_pill
                        && pill.style.fill.a > 0.0
                    {
                        out.push(self.subtitle_backdrop_cmd(&pill, anim_opacity));
                    }
                }
            }
        }

        result
    }

    /// Push the SDF command for one zone backdrop (a Stack slot or the whole
    /// zone): the rounded backdrop when `sdf_radius` is set, else just the
    /// notification-card border over the flat backdrop. Returns whether the
    /// publication has a backdrop at all (the dismiss outline follows it).
    #[allow(clippy::too_many_arguments)]
    fn push_zone_backdrop_cmd(
        &self,
        out: &mut Vec<RoundedRectDrawCmd>,
        zone_name: &str,
        policy: &RenderingPolicy,
        content: &ZoneContent,
        slot: Rect,
        sdf_radius: Option<f32>,
        opacity: f32,
    ) -> bool {
        // Notification cards, alert banners and the status-bar card carry a
        // hairline border: the urgency tone's for notifications,
        // `color.outline.variant` for the status pill.
        let is_card = matches!(
            content,
            ZoneContent::Notification(_) | ZoneContent::StatusBar(_)
        );
        let backdrop_rgba: Option<Rgba> = match content {
            ZoneContent::SolidColor(rgba) => Some(*rgba),
            ZoneContent::StaticImage(_) => {
                Some(static_image_placeholder_color(self.zone_tokens(zone_name)))
            }
            ZoneContent::Notification(n) => policy.backdrop.map(|_| {
                NotificationStyle::for_zone(zone_name, self.zone_tokens(zone_name), policy)
                    .tone(n.urgency)
                    .fill
            }),
            ZoneContent::StatusBar(_) => Some(
                super::status_bar::StatusStyle::resolve(self.zone_tokens(zone_name), policy).fill,
            ),
            _ => policy.backdrop,
        };
        let Some(mut rgba) = backdrop_rgba else {
            return false;
        };
        // Clamp the radius per slot: a slot may be shorter than the zone.
        let radius = sdf_radius
            .map(|r| r.min((slot.width * 0.5).min(slot.height * 0.5)).max(0.0))
            .unwrap_or(0.0);
        // Notification cards: the urgency tone's hairline (`stroke.border.width`
        // dp); status pills use the semantic outline and hairline too.
        // A transparent outline role (Classic's banner) draws no hairline.
        let border = match content {
            ZoneContent::Notification(n) => {
                let style =
                    NotificationStyle::for_zone(zone_name, self.zone_tokens(zone_name), policy);
                Some((style.tone(n.urgency).outline, style.hairline))
            }
            ZoneContent::StatusBar(_) => {
                let style =
                    super::status_bar::StatusStyle::resolve(self.zone_tokens(zone_name), policy);
                Some((style.outline, style.hairline))
            }
            _ => None,
        }
        .map(|(mut color, width)| {
            color.a *= opacity;
            RoundedRectBorder {
                width,
                color: self.gpu_color(color),
            }
        })
        .filter(|b| b.color[3] > 0.0);
        if sdf_radius.is_some() {
            // Notification cards and status pills keep their token opacity; others take the policy's.
            if !is_card {
                if let Some(o) = policy.backdrop_opacity {
                    rgba.a = o.clamp(0.0, 1.0);
                }
            }
            // Never above the zone's ceiling (ambient-background).
            rgba.a = rgba.a.min(zone_opacity_ceiling(zone_name, &self.token_map));
            rgba.a *= opacity;
            out.push(RoundedRectDrawCmd {
                x: slot.x,
                y: slot.y,
                width: slot.width,
                height: slot.height,
                radius,
                color: self.gpu_color(rgba),
                border,
                clip: None,
            });
        } else if let Some(border) = border {
            out.push(RoundedRectDrawCmd {
                x: slot.x,
                y: slot.y,
                width: slot.width,
                height: slot.height,
                radius: 0.0,
                color: [0.0; 4],
                border: Some(border),
                clip: None,
            });
        }
        true
    }

    /// A transparent shape with only an inside border of `width` px.
    pub(super) fn border_only_cmd(
        &self,
        bounds: Rect,
        radius: f32,
        width: f32,
        color: Rgba,
    ) -> RoundedRectDrawCmd {
        RoundedRectDrawCmd {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
            radius,
            color: [0.0; 4],
            border: Some(RoundedRectBorder {
                width,
                color: self.gpu_color(color),
            }),
            clip: None,
        }
    }

    fn collect_tile_rounded_rect_cmds_for_tile(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        cmds: &mut Vec<crate::pipeline::RoundedRectDrawCmd>,
    ) {
        if let Some(root_id) = tile.root_node {
            // Compute scroll offset once per tile rather than on every
            // recursive node visit — it is constant across all nodes in
            // the same tile.
            let (scroll_x, scroll_y) = self.display_tile_scroll_offset(scene, tile.id);
            // Compute the whole-tile fade once per tile (drag + portal
            // transition) so a rounded backdrop fades with the rest of the tile
            // instead of staying opaque while the flat backdrop/text fade.
            let tile_opacity = self.tile_effective_opacity(tile, scene);
            self.collect_tile_rounded_rect_cmds_from_node(
                root_id,
                tile,
                scene,
                scroll_x,
                scroll_y,
                tile_opacity,
                cmds,
            );
            // Clip the lifecycle accent bar to the rounded frame radius so
            // it renders cleanly inside the frame with no stray corner slivers.
            if let Some(radius) = self.tile_root_corner_radius(tile, scene)
                && let Some(accent) = scene.tile_lifecycle_accent(tile.id)
                && let Some((bar_w, color)) =
                    Self::lifecycle_accent_bar_geom(tile.bounds, accent, tile_opacity)
            {
                let max_r = (tile.bounds.width * 0.5)
                    .min(tile.bounds.height * 0.5)
                    .max(0.0);
                cmds.push(RoundedRectDrawCmd {
                    x: tile.bounds.x,
                    y: tile.bounds.y,
                    width: tile.bounds.width,
                    height: tile.bounds.height,
                    radius: radius.min(max_r),
                    color: self.gpu_color_raw(color),
                    border: None,
                    clip: Some(RoundedRectClip {
                        x: tile.bounds.x,
                        y: tile.bounds.y,
                        width: bar_w,
                        height: tile.bounds.height,
                    }),
                });
            }
            // OUTPUT selection / link underline (hud-ljhku.2).
            self.collect_portal_reading_rects(tile, scene, scroll_y, tile_opacity, cmds);
        }
    }

    pub(super) fn collect_per_tile_rounded_rect_cmds(
        &self,
        scene: &SceneGraph,
    ) -> Vec<Vec<crate::pipeline::RoundedRectDrawCmd>> {
        let tiles = Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene);
        if self.degradation_policy.level >= tze_hud_scene::DegradationLevel::Simplified {
            return vec![Vec::new(); tiles.len()];
        }
        tiles
            .into_iter()
            .map(|tile| {
                let mut cmds = Vec::new();
                self.collect_tile_rounded_rect_cmds_for_tile(tile, scene, &mut cmds);
                cmds
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn collect_tile_rounded_rect_cmds(
        &self,
        scene: &SceneGraph,
    ) -> Vec<crate::pipeline::RoundedRectDrawCmd> {
        if self.degradation_policy.level >= tze_hud_scene::DegradationLevel::Simplified {
            return Vec::new();
        }
        let mut cmds = Vec::new();
        for tile in &Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene) {
            self.collect_tile_rounded_rect_cmds_for_tile(tile, scene, &mut cmds);
        }
        cmds
    }

    // `tile_opacity` is the whole-tile fade computed once per tile by the caller
    // and threaded unchanged through the recursion (like `scroll_x`/`scroll_y`),
    // so every rounded backdrop in the subtree fades with the tile.
    #[allow(clippy::too_many_arguments)]
    fn collect_tile_rounded_rect_cmds_from_node(
        &self,
        node_id: SceneId,
        tile: &Tile,
        scene: &SceneGraph,
        scroll_x: f32,
        scroll_y: f32,
        tile_opacity: f32,
        cmds: &mut Vec<crate::pipeline::RoundedRectDrawCmd>,
    ) {
        let node = match scene.nodes.get(&node_id) {
            Some(n) => n,
            None => return,
        };

        let root_radius = self.tile_root_corner_radius(tile, scene);
        let max_tile_r = (tile.bounds.width * 0.5)
            .min(tile.bounds.height * 0.5)
            .max(0.0);
        let push_clipped =
            |cmds: &mut Vec<RoundedRectDrawCmd>, rect: Rect, radius: f32, color: [f32; 4]| {
                if let Some(clipped) = Self::clip_rect_to_tile(tile, rect) {
                    if radius > 0.0 {
                        let max_r = (rect.width * 0.5).min(rect.height * 0.5).max(0.0);
                        cmds.push(RoundedRectDrawCmd {
                            x: rect.x,
                            y: rect.y,
                            width: rect.width,
                            height: rect.height,
                            radius: radius.min(max_r),
                            color,
                            border: None,
                            clip: Some(RoundedRectClip {
                                x: clipped.x,
                                y: clipped.y,
                                width: clipped.width,
                                height: clipped.height,
                            }),
                        });
                    } else if let Some(rr) = root_radius {
                        // Square interior seam clipped to the outer frame's rounded corners.
                        cmds.push(RoundedRectDrawCmd {
                            x: tile.bounds.x,
                            y: tile.bounds.y,
                            width: tile.bounds.width,
                            height: tile.bounds.height,
                            radius: rr.min(max_tile_r),
                            color,
                            border: None,
                            clip: Some(RoundedRectClip {
                                x: clipped.x,
                                y: clipped.y,
                                width: clipped.width,
                                height: clipped.height,
                            }),
                        });
                    }
                }
            };

        let effective_y = self
            .tile_flow_offsets
            .get(&node_id)
            .copied()
            .unwrap_or_else(|| node.data.bounds().y);
        let (node_scroll_x, node_scroll_y) =
            scene.node_document_scroll_offset(tile.id, node_id, (scroll_x, scroll_y));

        match &node.data {
            NodeData::SolidColor(sc) => {
                let own_radius = sc.radius.filter(|r| *r > 0.0).unwrap_or(0.0);
                if own_radius > 0.0 || root_radius.is_some() {
                    let rect = Rect::new(
                        tile.bounds.x + sc.bounds.x - node_scroll_x,
                        tile.bounds.y + effective_y - node_scroll_y,
                        sc.bounds.width,
                        sc.bounds.height,
                    );
                    let color = super::tile_render::composer_backdrop_color(
                        scene,
                        tile.id,
                        sc.bounds,
                        sc.color,
                        &self.token_map,
                    )
                    .unwrap_or(sc.color);
                    let gpu = self.gpu_color(Rgba {
                        a: color.a * tile_opacity,
                        ..color
                    });
                    push_clipped(cmds, rect, own_radius, gpu);
                }
            }
            NodeData::TextMarkdown(tm) if root_radius.is_some() => {
                let ox = tile.bounds.x + tm.bounds.x - node_scroll_x;
                let oy = tile.bounds.y + effective_y - node_scroll_y;
                if let Some(bg) = tm.background {
                    let bg = super::tile_render::composer_backdrop_color(
                        scene,
                        tile.id,
                        tm.bounds,
                        bg,
                        &self.token_map,
                    )
                    .unwrap_or(bg);
                    let gpu = self.gpu_color(Rgba {
                        a: bg.a * tile_opacity,
                        ..bg
                    });
                    push_clipped(
                        cmds,
                        Rect::new(ox, oy, tm.bounds.width, tm.bounds.height),
                        0.0,
                        gpu,
                    );
                }
                for (r, gpu) in self.markdown_decoration_quads(
                    tile,
                    node_id,
                    tm,
                    effective_y,
                    (node_scroll_x, node_scroll_y),
                    tile_opacity,
                    scene,
                ) {
                    push_clipped(cmds, r, 0.0, gpu);
                }
            }
            NodeData::HitRegion(hr) if root_radius.is_some() => {
                if scene.overlay.tile_composer_nodes.get(&tile.id) != Some(&node_id)
                    && let Some(mut color) =
                        super::tile_render::hit_region_tint(hr, node_id, scene, &self.token_map)
                {
                    color[3] *= tile_opacity;
                    let rect = Rect::new(
                        tile.bounds.x + hr.bounds.x - node_scroll_x,
                        tile.bounds.y + effective_y - node_scroll_y,
                        hr.bounds.width,
                        hr.bounds.height,
                    );
                    push_clipped(cmds, rect, 0.0, self.gpu_color_raw(color));
                }
            }
            _ => {}
        }

        for child_id in &node.children {
            self.collect_tile_rounded_rect_cmds_from_node(
                *child_id,
                tile,
                scene,
                scroll_x,
                scroll_y,
                tile_opacity,
                cmds,
            );
        }
    }

    /// Encode a GPU pass that renders the given rounded-rectangle commands
    /// using the SDF pipeline.
    ///
    /// Uses `LoadOp::Load` so existing scene pixels are preserved beneath
    /// the rounded corners.  Skips the pass entirely when `cmds` is empty.
    pub(super) fn encode_rounded_rect_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        cmds: &[crate::pipeline::RoundedRectDrawCmd],
        sw: f32,
        sh: f32,
    ) {
        if cmds.is_empty() {
            return;
        }
        let vertices: Vec<RoundedRectVertex> = cmds
            .iter()
            .filter_map(|cmd| rounded_rect_cmd_vertices(cmd, sw, sh))
            .flatten()
            .collect();
        let pipeline = if self.overlay_mode {
            &self.rounded_rect_overlay_pipeline
        } else {
            &self.rounded_rect_pipeline
        };
        self.encode_load_vertex_pass(
            encoder,
            frame_view,
            pipeline,
            "rounded_rect_pass",
            &vertices,
        );
    }

    /// Encode GPU SDF vector primitives (area fills, arcs/rings/circles, capsule
    /// segments) in a single draw call using `LoadOp::Load`. Skips area fills
    /// under `DegradationLevel::Simplified` (Invariant 6).
    pub(super) fn encode_vector_primitives_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        batches: &crate::vector_primitives::VectorPrimitiveBatches,
        sw: f32,
        sh: f32,
    ) {
        if batches.is_empty() {
            return;
        }
        let level = self.degradation_policy.level;
        let include_areas = level < tze_hud_scene::DegradationLevel::Simplified;
        let verts =
            batches.build_vertices((sw, sh), include_areas, |c| simplify_flat_alpha(c, level));
        let pipeline = if self.overlay_mode {
            &self.vector_pipelines.overlay
        } else {
            &self.vector_pipelines.straight
        };
        self.encode_load_vertex_pass(
            encoder,
            frame_view,
            pipeline,
            "vector_primitives_pass",
            &verts,
        );
    }
}

#[cfg(test)]
mod degradation_flat_alpha_tests {
    use super::simplify_flat_alpha;
    use tze_hud_scene::DegradationLevel;

    #[test]
    fn significant_policy_forces_visible_flat_geometry_opaque_but_preserves_clear() {
        assert_eq!(
            simplify_flat_alpha([0.2, 0.3, 0.4, 0.25], DegradationLevel::Nominal),
            [0.2, 0.3, 0.4, 0.25]
        );
        assert_eq!(
            simplify_flat_alpha([0.2, 0.3, 0.4, 0.25], DegradationLevel::Simplified,),
            [0.2, 0.3, 0.4, 1.0]
        );
        assert_eq!(
            simplify_flat_alpha([0.0, 0.0, 0.0, 0.0], DegradationLevel::Simplified),
            [0.0, 0.0, 0.0, 0.0]
        );
    }
}
