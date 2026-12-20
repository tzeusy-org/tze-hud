//! Ephemeral click-through spatial callouts (`callout:overlay`).
//!
//! Emits rounded-rect boxes and themed label pills into `rr_background` /
//! `text_background` and vector rings, spots, and arrows into `callout_vectors`
//! (rendered in Pass 1 via the GPU SDF vector pass, strictly below
//! portals, notifications, dock, and chrome, with zero hit regions).

use std::f32::consts::TAU;
use std::sync::Arc;

use tze_hud_config::tokens::px_scale;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::{
    CALLOUT_ARRIVE_US, CalloutAnchor, CalloutRadius, CalloutRecord, CalloutShape, CalloutTone,
    DegradationLevel, FontFamily, Rect, Rgba, TextAlign, TextOverflow,
};

use super::Compositor;
use super::token_colors::{canonical_color, linear_to_srgb, resolve_token_color};
use crate::overflow::TruncationViewport;
use crate::pipeline::{RoundedRectBorder, RoundedRectDrawCmd};
use crate::text::TextItem;
use crate::vector_primitives::{SdfArcDrawCmd, SdfSegmentDrawCmd, VectorPrimitiveBatches};

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn rgba_to_srgb_u8(c: Rgba) -> [u8; 4] {
    let to_u8 = |v: f32| (linear_to_srgb(v.clamp(0.0, 1.0)) * 255.0).round() as u8;
    [
        to_u8(c.r),
        to_u8(c.g),
        to_u8(c.b),
        (c.a.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

fn tone_token_key(tone: CalloutTone) -> &'static str {
    match tone {
        CalloutTone::Accent => "color.primary",
        CalloutTone::Info => "color.info",
        CalloutTone::Caution => "color.warning",
        CalloutTone::Danger => "color.error",
    }
}

fn tone_fallback(tone: CalloutTone) -> Rgba {
    match tone {
        CalloutTone::Accent => Rgba::new(0.25, 0.55, 0.98, 1.0),
        CalloutTone::Info => Rgba::new(0.22, 0.68, 0.92, 1.0),
        CalloutTone::Caution => Rgba::new(0.95, 0.68, 0.14, 1.0),
        CalloutTone::Danger => Rgba::new(0.92, 0.25, 0.25, 1.0),
    }
}

fn ring_radius_dp(radius: CalloutRadius) -> f32 {
    match radius {
        CalloutRadius::S => 14.0,
        CalloutRadius::M => 22.0,
        CalloutRadius::L => 34.0,
    }
}

fn spot_radius_dp(radius: CalloutRadius) -> f32 {
    match radius {
        CalloutRadius::S => 6.0,
        CalloutRadius::M => 9.0,
        CalloutRadius::L => 14.0,
    }
}

impl Compositor {
    fn resolve_callout_target_rect(
        &self,
        anchor: &CalloutAnchor,
        sw: f32,
        sh: f32,
    ) -> Option<Rect> {
        let primary = self
            .display_layout
            .displays()
            .iter()
            .find(|d| d.primary)
            .map(|d| d.rect)
            .unwrap_or_else(|| Rect::new(0.0, 0.0, sw, sh));
        match anchor {
            CalloutAnchor::Window { rect, .. } => Some(*rect),
            CalloutAnchor::DisplayPrimary => Some(primary),
            // Disconnected or unknown display keys omit drawing rather than silently painting primary.
            CalloutAnchor::DisplayKey(key) => self.display_layout.display_rect(key),
        }
    }

    fn display_bounds_containing(&self, x: f32, y: f32, sw: f32, sh: f32) -> Rect {
        self.display_layout
            .displays()
            .iter()
            .find(|d| {
                x >= d.rect.x
                    && x <= d.rect.x + d.rect.width
                    && y >= d.rect.y
                    && y <= d.rect.y + d.rect.height
            })
            .map(|d| d.rect)
            .unwrap_or_else(|| Rect::new(0.0, 0.0, sw, sh))
    }

    /// True when any visible callout is within its finite 350 ms one-shot arrive window.
    pub(super) fn callout_arrive_in_flight(&self, scene: &SceneGraph) -> bool {
        if tze_hud_config::tokens::os_reduce_motion(&self.token_map)
            || self.degradation_policy.level >= DegradationLevel::Simplified
            || scene.widget_time_paused()
        {
            return false;
        }
        let now_us = scene.now_wall_us();
        scene
            .shown_callouts()
            .any(|c| now_us.saturating_sub(c.arrive_started_us) < CALLOUT_ARRIVE_US)
    }

    /// Collect all visible callouts into the Background SDF/vector/text streams.
    /// Returns whether any callout is still inside its one-shot arrive window.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_callout_draw_cmds(
        &mut self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
        rr_background: &mut Vec<RoundedRectDrawCmd>,
        callout_label_rr: &mut Vec<RoundedRectDrawCmd>,
        text_background: &mut Vec<TextItem>,
        callout_vectors: &mut VectorPrimitiveBatches,
    ) -> bool {
        let now_us = scene.now_wall_us();
        let simplified = self.degradation_policy.level >= DegradationLevel::Simplified;
        let instant_arrive = tze_hud_config::tokens::os_reduce_motion(&self.token_map)
            || simplified
            || scene.widget_time_paused();
        let scale = px_scale(&self.token_map).max(0.5);
        let mut any_animating = false;

        let records: Vec<CalloutRecord> = scene.shown_callouts().cloned().collect();
        for record in &records {
            let Some(target_rect) = self.resolve_callout_target_rect(&record.anchor, sw, sh) else {
                continue;
            };
            if target_rect.width <= 1.0 || target_rect.height <= 1.0 {
                continue;
            }

            let elapsed = now_us.saturating_sub(record.arrive_started_us);
            let ease = if instant_arrive || elapsed >= CALLOUT_ARRIVE_US {
                1.0
            } else {
                any_animating = true;
                ease_out_cubic(elapsed as f32 / CALLOUT_ARRIVE_US as f32)
            };
            let alpha_mul = 0.35 + 0.65 * ease;

            let tone_key = tone_token_key(record.payload.tone);
            let mut tone_color = resolve_token_color(&self.token_map, tone_key)
                .or_else(|| canonical_color(tone_key))
                .unwrap_or_else(|| tone_fallback(record.payload.tone));
            tone_color.a *= alpha_mul;

            let shape_bbox = match record.payload.shape {
                CalloutShape::Box {
                    rect: [nx, ny, nw, nh],
                } => {
                    let expand = (1.0 - ease) * 6.0 * scale;
                    let x = target_rect.x + nx * target_rect.width - expand;
                    let y = target_rect.y + ny * target_rect.height - expand;
                    let w = (nw * target_rect.width + expand * 2.0).max(2.0);
                    let h = (nh * target_rect.height + expand * 2.0).max(2.0);
                    let fill_rgba = if simplified {
                        Rgba::new(0.0, 0.0, 0.0, 0.0)
                    } else {
                        Rgba::new(tone_color.r, tone_color.g, tone_color.b, 0.12 * alpha_mul)
                    };
                    rr_background.push(RoundedRectDrawCmd {
                        x,
                        y,
                        width: w,
                        height: h,
                        radius: (6.0 * scale).min(w * 0.5).min(h * 0.5),
                        color: self.gpu_color(fill_rgba),
                        border: Some(RoundedRectBorder {
                            width: (2.5 * scale).max(1.5),
                            color: self.gpu_color(tone_color),
                        }),
                        clip: None,
                    });
                    Rect::new(x, y, w, h)
                }
                CalloutShape::Ring {
                    point: [nx, ny],
                    radius,
                } => {
                    let cx = target_rect.x + nx * target_rect.width;
                    let cy = target_rect.y + ny * target_rect.height;
                    let r = ring_radius_dp(radius) * scale * (1.0 + 0.20 * (1.0 - ease));
                    let thickness = (3.0 * scale).max(1.5);
                    callout_vectors.arcs.push(SdfArcDrawCmd {
                        center: [cx, cy],
                        radius: r,
                        thickness,
                        start_angle_rad: 0.0,
                        sweep_angle_rad: TAU,
                        round_caps: true,
                        color: tone_color.to_array(),
                        clip: None,
                    });
                    Rect::new(cx - r, cy - r, r * 2.0, r * 2.0)
                }
                CalloutShape::Spot {
                    point: [nx, ny],
                    radius,
                } => {
                    let cx = target_rect.x + nx * target_rect.width;
                    let cy = target_rect.y + ny * target_rect.height;
                    let r = spot_radius_dp(radius) * scale * (1.0 + 0.15 * (1.0 - ease));
                    let halo_r = r * 1.9;
                    if !simplified {
                        let halo =
                            Rgba::new(tone_color.r, tone_color.g, tone_color.b, 0.35 * alpha_mul);
                        callout_vectors.arcs.push(SdfArcDrawCmd {
                            center: [cx, cy],
                            radius: halo_r,
                            thickness: (2.0 * scale).max(1.0),
                            start_angle_rad: 0.0,
                            sweep_angle_rad: TAU,
                            round_caps: true,
                            color: halo.to_array(),
                            clip: None,
                        });
                    }
                    callout_vectors.arcs.push(SdfArcDrawCmd {
                        center: [cx, cy],
                        radius: r,
                        thickness: r * 2.0,
                        start_angle_rad: 0.0,
                        sweep_angle_rad: TAU,
                        round_caps: false,
                        color: tone_color.to_array(),
                        clip: None,
                    });
                    Rect::new(cx - halo_r, cy - halo_r, halo_r * 2.0, halo_r * 2.0)
                }
                CalloutShape::Arrow {
                    from,
                    to: [tx_n, ty_n],
                } => {
                    let tx = target_rect.x + tx_n * target_rect.width;
                    let ty = target_rect.y + ty_n * target_rect.height;
                    let (fx, fy) = if let Some([fx_n, fy_n]) = from {
                        (
                            target_rect.x + fx_n * target_rect.width,
                            target_rect.y + fy_n * target_rect.height,
                        )
                    } else {
                        let leader = 48.0 * scale;
                        let dx = if tx_n > 0.5 { -leader } else { leader };
                        let dy = if ty_n > 0.5 { -leader } else { leader };
                        (tx + dx, ty + dy)
                    };
                    let width = (3.0 * scale).max(1.5);
                    let color = tone_color.to_array();
                    // Shorten slightly during arrive ease so the arrow settles into tip.
                    let shift = (1.0 - ease) * 8.0 * scale;
                    let vx = tx - fx;
                    let vy = ty - fy;
                    let len = (vx * vx + vy * vy).sqrt().max(1e-3);
                    let (ux, uy) = (vx / len, vy / len);
                    let p0 = [fx - ux * shift, fy - uy * shift];
                    let tip = [tx - ux * shift, ty - uy * shift];
                    callout_vectors.segments.push(SdfSegmentDrawCmd {
                        p0,
                        p1: tip,
                        width,
                        color,
                        clip: None,
                    });
                    let barb = 12.0 * scale;
                    for angle in [0.48_f32, -0.48_f32] {
                        let (s, c) = angle.sin_cos();
                        let bx = tip[0] - (ux * c - uy * s) * barb;
                        let by = tip[1] - (ux * s + uy * c) * barb;
                        callout_vectors.segments.push(SdfSegmentDrawCmd {
                            p0: tip,
                            p1: [bx, by],
                            width,
                            color,
                            clip: None,
                        });
                    }
                    let min_x = p0[0].min(tip[0]);
                    let min_y = p0[1].min(tip[1]);
                    let max_x = p0[0].max(tip[0]);
                    let max_y = p0[1].max(tip[1]);
                    Rect::new(
                        min_x,
                        min_y,
                        (max_x - min_x).max(1.0),
                        (max_y - min_y).max(1.0),
                    )
                }
            };

            if let Some(label) = &record.payload.label {
                self.append_callout_label(
                    label,
                    shape_bbox,
                    sw,
                    sh,
                    scale,
                    tone_color,
                    alpha_mul,
                    callout_label_rr,
                    text_background,
                );
            }
        }

        any_animating
    }

    #[allow(clippy::too_many_arguments)]
    fn append_callout_label(
        &self,
        label: &str,
        shape_bbox: Rect,
        sw: f32,
        sh: f32,
        scale: f32,
        tone_color: Rgba,
        alpha_mul: f32,
        rr_background: &mut Vec<RoundedRectDrawCmd>,
        text_background: &mut Vec<TextItem>,
    ) {
        let font_size = (13.0 * scale).clamp(11.0, 36.0);
        let pad_x = 10.0 * scale;
        let pad_y = 5.0 * scale;
        let gap = 8.0 * scale;
        let est_text_w = (label.chars().count() as f32 * font_size * 0.62).max(24.0 * scale);
        let pill_w = (est_text_w + pad_x * 2.0).min(420.0 * scale);
        let pill_h = (font_size * 1.35 + pad_y * 2.0).ceil();

        let cx = shape_bbox.x + shape_bbox.width * 0.5;
        let cy = shape_bbox.y + shape_bbox.height * 0.5;
        let display = self.display_bounds_containing(cx, cy, sw, sh);
        let margin = 8.0 * scale;
        let min_x = display.x + margin;
        let max_x = (display.x + display.width - margin - pill_w).max(min_x);
        let min_y = display.y + margin;
        let max_y = (display.y + display.height - margin - pill_h).max(min_y);

        // Auto-flip priority: bottom -> top -> right -> left, clamped on BOTH axes to display.
        let (raw_x, raw_y) = if shape_bbox.y + shape_bbox.height + gap + pill_h
            <= display.y + display.height - margin
        {
            (cx - pill_w * 0.5, shape_bbox.y + shape_bbox.height + gap)
        } else if shape_bbox.y - gap - pill_h >= min_y {
            (cx - pill_w * 0.5, shape_bbox.y - gap - pill_h)
        } else if shape_bbox.x + shape_bbox.width + gap + pill_w
            <= display.x + display.width - margin
        {
            (shape_bbox.x + shape_bbox.width + gap, cy - pill_h * 0.5)
        } else {
            (shape_bbox.x - gap - pill_w, cy - pill_h * 0.5)
        };
        let px = raw_x.clamp(min_x, max_x);
        let py = raw_y.clamp(min_y, max_y);

        let mut bg = resolve_token_color(&self.token_map, "color.surface.container")
            .or_else(|| canonical_color("color.surface.container"))
            .unwrap_or_else(|| Rgba::new(0.08, 0.09, 0.12, 1.0));
        bg.a = 0.94 * alpha_mul;
        rr_background.push(RoundedRectDrawCmd {
            x: px,
            y: py,
            width: pill_w,
            height: pill_h,
            radius: 6.0 * scale,
            color: self.gpu_color(bg),
            border: Some(RoundedRectBorder {
                width: (1.25 * scale).max(1.0),
                color: self.gpu_color(tone_color),
            }),
            clip: None,
        });

        let fg = resolve_token_color(&self.token_map, "color.on_surface")
            .or_else(|| canonical_color("color.on_surface"))
            .unwrap_or_else(|| Rgba::new(0.95, 0.96, 0.98, 1.0));
        let text_w = (pill_w - pad_x * 2.0).max(1.0);
        let text_h = (pill_h - pad_y * 2.0).max(1.0);
        text_background.push(TextItem {
            text: Arc::from(label),
            pixel_x: px + pad_x,
            pixel_y: py + pad_y,
            bounds_width: text_w,
            bounds_height: text_h,
            clip_pixel_x: px + pad_x,
            clip_pixel_y: py + pad_y,
            clip_bounds_width: text_w,
            clip_bounds_height: text_h,
            font_size_px: font_size,
            font_family: FontFamily::SystemSansSerif,
            font_weight: 600,
            color: rgba_to_srgb_u8(fg),
            alignment: TextAlign::Center,
            overflow: TextOverflow::Ellipsis,
            outline_color: None,
            outline_width: None,
            opacity: alpha_mul,
            color_runs: Box::new([]),
            styled_runs: Box::new([]),
            viewport: TruncationViewport::HeadAnchored,
            line_height_multiplier: 1.3,
            prose_measure: None,
        });
    }
}
