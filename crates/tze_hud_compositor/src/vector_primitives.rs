//! GPU SDF vector primitives — arcs/rings/circles, capsule polylines, and area fills.

use std::hash::{Hash, Hasher};

use bytemuck::{Pod, Zeroable};

use crate::pipeline::RoundedRectClip;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SdfArcDrawCmd {
    pub center: [f32; 2],
    pub radius: f32,
    pub thickness: f32,
    pub start_angle_rad: f32,
    pub sweep_angle_rad: f32,
    pub round_caps: bool,
    pub color: [f32; 4],
    pub clip: Option<RoundedRectClip>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SdfSegmentDrawCmd {
    pub p0: [f32; 2],
    pub p1: [f32; 2],
    pub width: f32,
    pub color: [f32; 4],
    pub clip: Option<RoundedRectClip>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AreaFillDrawCmd {
    pub points: Vec<[f32; 2]>,
    pub baseline_y: f32,
    pub top_color: [f32; 4],
    pub bottom_color: [f32; 4],
    pub clip: Option<RoundedRectClip>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VectorPrimitiveBatches {
    pub areas: Vec<AreaFillDrawCmd>,
    pub arcs: Vec<SdfArcDrawCmd>,
    pub segments: Vec<SdfSegmentDrawCmd>,
}

impl VectorPrimitiveBatches {
    pub fn is_empty(&self) -> bool {
        self.areas.is_empty() && self.arcs.is_empty() && self.segments.is_empty()
    }

    pub(crate) fn translated(&self, dx: f32, dy: f32) -> Self {
        let sc = |c: Option<RoundedRectClip>| {
            c.map(|c| RoundedRectClip {
                x: c.x + dx,
                y: c.y + dy,
                ..c
            })
        };
        let areas = self.areas.iter().map(|a| AreaFillDrawCmd {
            points: a.points.iter().map(|p| [p[0] + dx, p[1] + dy]).collect(),
            baseline_y: a.baseline_y + dy,
            clip: sc(a.clip),
            ..*a
        });
        let arcs = self.arcs.iter().map(|a| SdfArcDrawCmd {
            center: [a.center[0] + dx, a.center[1] + dy],
            clip: sc(a.clip),
            ..*a
        });
        let segments = self.segments.iter().map(|s| SdfSegmentDrawCmd {
            p0: [s.p0[0] + dx, s.p0[1] + dy],
            p1: [s.p1[0] + dx, s.p1[1] + dy],
            clip: sc(s.clip),
            ..*s
        });
        Self {
            areas: areas.collect(),
            arcs: arcs.collect(),
            segments: segments.collect(),
        }
    }

    pub(crate) fn hash_visible(&self, w: f32, h: f32, hasher: &mut impl Hasher) {
        let visible = |bounds, clip| {
            clip_rect(bounds, clip).is_some_and(|[l, t, r, b]| l < w && t < h && r > 0.0 && b > 0.0)
        };
        let mut command = |kind: u8, clip: Option<RoundedRectClip>, fields: &[&[f32]]| {
            kind.hash(hasher);
            clip.map(|c| [c.x, c.y, c.width, c.height].map(f32::to_bits))
                .hash(hasher);
            for field in fields {
                bytemuck::cast_slice::<_, u8>(field).hash(hasher);
            }
        };
        for a in &self.areas {
            if a.points.len() >= 2 {
                let b = a.points.iter().fold(
                    [f32::MAX, a.baseline_y, f32::MIN, a.baseline_y],
                    |[x0, y0, x1, y1], &[px, py]| [x0.min(px), y0.min(py), x1.max(px), y1.max(py)],
                );
                if visible(b, a.clip) {
                    command(
                        0xE7,
                        a.clip,
                        &[
                            a.points.as_flattened(),
                            &[a.baseline_y],
                            &a.top_color,
                            &a.bottom_color,
                        ],
                    );
                }
            }
        }
        for a in &self.arcs {
            let ([cx, cy], r) = (a.center, a.radius + 0.5);
            if visible([cx - r, cy - r, cx + r, cy + r], a.clip) {
                command(
                    0xE8,
                    a.clip,
                    &[
                        &a.center,
                        &[
                            a.radius,
                            a.thickness,
                            a.start_angle_rad,
                            a.sweep_angle_rad,
                            a.round_caps as u8 as f32,
                        ],
                        &a.color,
                    ],
                );
            }
        }
        for s in &self.segments {
            let ([x0, y0], [x1, y1], r) = (s.p0, s.p1, s.width * 0.5 + 0.5);
            if visible(
                [
                    x0.min(x1) - r,
                    y0.min(y1) - r,
                    x0.max(x1) + r,
                    y0.max(y1) + r,
                ],
                s.clip,
            ) {
                command(0xE9, s.clip, &[&s.p0, &s.p1, &[s.width], &s.color]);
            }
        }
    }

    pub(crate) fn build_vertices(
        &self,
        screen: (f32, f32),
        include_areas: bool,
        mut gpu_color: impl FnMut([f32; 4]) -> [f32; 4],
    ) -> Vec<VectorVertex> {
        let mut out = Vec::new();
        if include_areas {
            for a in &self.areas {
                append_area(
                    a,
                    gpu_color(a.top_color),
                    gpu_color(a.bottom_color),
                    screen,
                    &mut out,
                );
            }
        }
        for a in &self.arcs {
            append_arc(a, gpu_color(a.color), screen, &mut out);
        }
        for s in &self.segments {
            append_segment(s, gpu_color(s.color), screen, &mut out);
        }
        out
    }
}

/// Convert a polyline of 2D pixel points into contiguous capsule segments.
pub fn polyline_to_segments(
    points: &[[f32; 2]],
    width: f32,
    color: [f32; 4],
    clip: Option<RoundedRectClip>,
) -> Vec<SdfSegmentDrawCmd> {
    if width <= 0.0 || points.is_empty() {
        return Vec::new();
    }
    if points.len() == 1 {
        return vec![SdfSegmentDrawCmd {
            p0: points[0],
            p1: points[0],
            width,
            color,
            clip,
        }];
    }
    points
        .windows(2)
        .map(|p| SdfSegmentDrawCmd {
            p0: p[0],
            p1: p[1],
            width,
            color,
            clip,
        })
        .collect()
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub(crate) struct VectorVertex {
    position: [f32; 2],
    frag_pos: [f32; 2],
    a: [f32; 4],
    b: [f32; 4],
    color: [f32; 4],
    kind: f32,
}

impl VectorVertex {
    fn desc() -> wgpu::VertexBufferLayout<'static> {
        use std::mem::size_of;
        const ATTRS: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x4,
            3 => Float32x4, 4 => Float32x4, 5 => Float32
        ];
        wgpu::VertexBufferLayout {
            array_stride: size_of::<Self>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &ATTRS,
        }
    }
}

fn mk_vert(
    (px, py): (f32, f32),
    (sw, sh): (f32, f32),
    a: [f32; 4],
    b: [f32; 4],
    color: [f32; 4],
    kind: f32,
) -> VectorVertex {
    VectorVertex {
        position: [(px / sw) * 2.0 - 1.0, 1.0 - (py / sh) * 2.0],
        frag_pos: [px, py],
        a,
        b,
        color,
        kind,
    }
}

fn push_quad(
    out: &mut Vec<VectorVertex>,
    r: [f32; 4],
    screen: (f32, f32),
    a: [f32; 4],
    b: [f32; 4],
    color: [f32; 4],
    kind: f32,
) {
    let [x0, y0, x1, y1] = r;
    for pt in [(x0, y0), (x1, y0), (x0, y1), (x1, y0), (x1, y1), (x0, y1)] {
        out.push(mk_vert(pt, screen, a, b, color, kind));
    }
}

fn clip_rect(r: [f32; 4], clip: Option<RoundedRectClip>) -> Option<[f32; 4]> {
    let r = clip.map_or(r, |c| {
        [
            r[0].max(c.x),
            r[1].max(c.y),
            r[2].min(c.x + c.width),
            r[3].min(c.y + c.height),
        ]
    });
    (r[2] > r[0] && r[3] > r[1]).then_some(r)
}

fn append_area(
    cmd: &AreaFillDrawCmd,
    top: [f32; 4],
    bot: [f32; 4],
    screen: (f32, f32),
    out: &mut Vec<VectorVertex>,
) {
    let (a, kind) = cmd.clip.map_or(([0.0; 4], 0.0), |c| {
        ([c.x, c.y, c.x + c.width, c.y + c.height], 1.0)
    });
    for p in cmd.points.windows(2) {
        let (p0, p1, by) = (p[0], p[1], cmd.baseline_y);
        for (pt, col) in [
            ((p0[0], p0[1]), top),
            ((p1[0], p1[1]), top),
            ((p0[0], by), bot),
            ((p1[0], p1[1]), top),
            ((p1[0], by), bot),
            ((p0[0], by), bot),
        ] {
            out.push(mk_vert(pt, screen, a, [0.0; 4], col, kind));
        }
    }
}

fn append_arc(
    cmd: &SdfArcDrawCmd,
    color: [f32; 4],
    screen: (f32, f32),
    out: &mut Vec<VectorVertex>,
) {
    if cmd.radius <= 0.0 || cmd.thickness <= 0.0 || cmd.sweep_angle_rad <= 0.0 {
        return;
    }
    let ([cx, cy], pad) = (cmd.center, cmd.radius + 1.5);
    let Some(r) = clip_rect([cx - pad, cy - pad, cx + pad, cy + pad], cmd.clip) else {
        return;
    };
    let half_t = cmd.thickness.min(cmd.radius) * 0.5;
    let full = cmd.sweep_angle_rad >= std::f32::consts::TAU - 1e-4;
    let hs = (cmd.sweep_angle_rad * 0.5).clamp(0.0, std::f32::consts::PI);
    let mid = cmd.start_angle_rad + hs;
    let flags = (cmd.round_caps as u8
        + ((full as u8) << 1)
        + (((cmd.thickness >= cmd.radius) as u8) << 2)) as f32;
    let a = [cx, cy, mid.cos(), mid.sin()];
    push_quad(
        out,
        r,
        screen,
        a,
        [cmd.radius - half_t, half_t, hs, flags],
        color,
        3.0,
    );
}

fn append_segment(
    cmd: &SdfSegmentDrawCmd,
    color: [f32; 4],
    screen: (f32, f32),
    out: &mut Vec<VectorVertex>,
) {
    if cmd.width <= 0.0 {
        return;
    }
    let (half_w, pad) = (cmd.width * 0.5, cmd.width * 0.5 + 1.5);
    let ([x0, y0], [x1, y1]) = (cmd.p0, cmd.p1);
    let raw = [
        x0.min(x1) - pad,
        y0.min(y1) - pad,
        x0.max(x1) + pad,
        y0.max(y1) + pad,
    ];
    if let Some(r) = clip_rect(raw, cmd.clip) {
        push_quad(
            out,
            r,
            screen,
            [x0, y0, x1, y1],
            [half_w, 0.0, 0.0, 0.0],
            color,
            2.0,
        );
    }
}

macro_rules! vector_shader_common {
    () => {
        r#"
struct VertexInput { @location(0) position: vec2<f32>, @location(1) frag_pos: vec2<f32>, @location(2) a: vec4<f32>, @location(3) b: vec4<f32>, @location(4) color: vec4<f32>, @location(5) kind: f32 };
struct VertexOutput { @builtin(position) clip_position: vec4<f32>, @location(0) frag_pos: vec2<f32>, @location(1) a: vec4<f32>, @location(2) b: vec4<f32>, @location(3) color: vec4<f32>, @location(4) kind: f32 };
@vertex fn vs_main(in: VertexInput) -> VertexOutput { return VertexOutput(vec4<f32>(in.position, 0.0, 1.0), in.frag_pos, in.a, in.b, in.color, in.kind); }
fn vector_coverage(in: VertexOutput) -> f32 {
    let k = u32(in.kind + 0.5);
    if (k == 0u) { return 1.0; }
    if (k == 1u) { return select(1.0, 0.0, in.frag_pos.x < in.a.x || in.frag_pos.x > in.a.z || in.frag_pos.y < in.a.y || in.frag_pos.y > in.a.w); }
    if (k == 2u) {
        let pa = in.frag_pos - in.a.xy; let ba = in.a.zw - in.a.xy; let d2 = dot(ba, ba);
        let h = select(0.0, clamp(dot(pa, ba) / d2, 0.0, 1.0), d2 > 1e-6);
        return smoothstep(0.5, -0.5, length(pa - ba * h) - in.b.x);
    }
    let p = in.frag_pos - in.a.xy; let r_mid = in.b.x; let half_t = in.b.y; let hs = in.b.z;
    let flags = u32(in.b.w + 0.5); let round_caps = (flags & 1u) != 0u; let full = (flags & 2u) != 0u; let disc = (flags & 4u) != 0u;
    let rl = length(p);
    var d = select(abs(rl - r_mid) - half_t, rl - (r_mid + half_t), disc);
    if (!full) {
        let pr = vec2<f32>(p.x * in.a.z + p.y * in.a.w, abs(-p.x * in.a.w + p.y * in.a.z));
        if (atan2(pr.y, pr.x) > hs) {
            let dir = vec2<f32>(cos(hs), sin(hs));
            if (round_caps && !disc) { d = length(pr - dir * r_mid) - half_t; } else {
                let prj = dot(pr, dir); let perp = max(dir.x * pr.y - dir.y * pr.x, 0.0);
                let gap = select(max(abs(prj - r_mid) - half_t, 0.0), max(max(-prj, prj - (r_mid + half_t)), 0.0), disc);
                d = length(vec2<f32>(gap, perp));
            }
        }
    }
    return smoothstep(0.5, -0.5, d);
}
"#
    };
}

const VECTOR_SHADER: &str = concat!(
    vector_shader_common!(),
    "@fragment fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> { return vec4<f32>(in.color.rgb, in.color.a * vector_coverage(in)); }"
);
const VECTOR_OVERLAY_SHADER: &str = concat!(
    vector_shader_common!(),
    r#"
fn lin_to_srgb(c: vec3<f32>) -> vec3<f32> { return select(1.055 * pow(max(c, vec3<f32>(0.0)), vec3<f32>(1.0 / 2.4)) - 0.055, c * 12.92, c <= vec3<f32>(0.0031308)); }
fn srgb_to_lin(c: vec3<f32>) -> vec3<f32> { return select(pow((c + 0.055) / 1.055, vec3<f32>(2.4)), c / 12.92, c <= vec3<f32>(0.04045)); }
@fragment fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let a = in.color.a * vector_coverage(in);
    return vec4<f32>(srgb_to_lin(lin_to_srgb(in.color.rgb) * a), a);
}
"#
);

pub(crate) struct VectorPrimitivePipelines {
    pub(crate) straight: wgpu::RenderPipeline,
    pub(crate) overlay: wgpu::RenderPipeline,
}

impl VectorPrimitivePipelines {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let mk = |label, wgsl, blend| {
            crate::pipeline::create_vertex_pipeline(
                device,
                format,
                label,
                wgsl,
                VectorVertex::desc(),
                Some(blend),
            )
        };
        Self {
            straight: mk(
                "vector_prim",
                VECTOR_SHADER,
                wgpu::BlendState::ALPHA_BLENDING,
            ),
            overlay: mk(
                "vector_prim_overlay",
                VECTOR_OVERLAY_SHADER,
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            ),
        }
    }
}
