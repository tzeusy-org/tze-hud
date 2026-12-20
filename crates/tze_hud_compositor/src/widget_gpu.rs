//! GPU-native widget layer compiler (`[[gpu_layers]]`) and shared label truncation.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use glyphon::{Attrs, Family, FontSystem, Weight};
use tze_hud_scene::types::{
    FontFamily, RenderingPolicy, Rgba, TextAlign, TextOverflow, WidgetDefinition,
    WidgetNormalizedRect, WidgetParameterValue,
};
use tze_hud_scene::{
    Rect, WidgetBarOrientation, WidgetColorSource, WidgetGpuLayer, WidgetGpuLayerKind,
    WidgetTextAlign, WidgetTextRole, eval_color_stops, format_widget_number, reduce_f32_series,
};

use crate::pipeline::{RoundedRectClip, RoundedRectDrawCmd};
use crate::renderer::token_colors::{
    canonical_color, canonical_number, resolve_token_color, srgb_to_linear,
};

/// Convert an sRGB-encoded `Rgba` (from widget manifests or `WidgetParameterValue::Color`)
/// into the linear `Rgba` expected by compositor GPU passes and `TextRasterizer`.
#[inline]
fn srgb_rgba_to_linear(c: Rgba) -> Rgba {
    Rgba::new(
        srgb_to_linear(c.r.clamp(0.0, 1.0)),
        srgb_to_linear(c.g.clamp(0.0, 1.0)),
        srgb_to_linear(c.b.clamp(0.0, 1.0)),
        c.a.clamp(0.0, 1.0),
    )
}

fn token_color(tokens: &HashMap<String, String>, key: &str) -> Rgba {
    resolve_token_color(tokens, key)
        .or_else(|| canonical_color(key))
        .unwrap_or(Rgba::WHITE)
}

fn token_number(tokens: &HashMap<String, String>, key: &str) -> f32 {
    tokens
        .get(key)
        .and_then(|v| v.trim_end_matches("px").parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| canonical_number(key))
}
use crate::text::TextItem;
use crate::vector_primitives::{
    AreaFillDrawCmd, SdfArcDrawCmd, VectorPrimitiveBatches, polyline_to_segments,
};

/// GPU-native primitives emitted for one display's widget stage (standalone or dock).
#[derive(Clone, Debug, Default)]
pub(crate) struct WidgetGpuDraws {
    pub rects: Vec<RoundedRectDrawCmd>,
    pub vectors: VectorPrimitiveBatches,
    pub text: Vec<TextItem>,
}

impl WidgetGpuDraws {
    pub(crate) fn is_empty(&self) -> bool {
        self.rects.is_empty() && self.vectors.is_empty() && self.text.is_empty()
    }

    pub(crate) fn hash_visible(&self, w: f32, h: f32, hasher: &mut impl Hasher) {
        if self.is_empty() {
            return;
        }
        let visible =
            |x: f32, y: f32, cw: f32, ch: f32| x < w && y < h && x + cw > 0.0 && y + ch > 0.0;
        0xD7u8.hash(hasher);
        for cmd in &self.rects {
            if !visible(cmd.x, cmd.y, cmd.width, cmd.height) {
                continue;
            }
            for f in [cmd.x, cmd.y, cmd.width, cmd.height, cmd.radius] {
                f.to_bits().hash(hasher);
            }
            for f in cmd.color {
                f.to_bits().hash(hasher);
            }
        }
        self.vectors.hash_visible(w, h, hasher);
        0xE7u8.hash(hasher);
        for item in &self.text {
            if visible(
                item.clip_pixel_x,
                item.clip_pixel_y,
                item.clip_bounds_width,
                item.clip_bounds_height,
            ) {
                item.text.hash(hasher);
                for f in [
                    item.pixel_x,
                    item.pixel_y,
                    item.bounds_width,
                    item.bounds_height,
                    item.clip_pixel_x,
                    item.clip_pixel_y,
                    item.clip_bounds_width,
                    item.clip_bounds_height,
                    item.font_size_px,
                    item.line_height_multiplier,
                ] {
                    f.to_bits().hash(hasher);
                }
                item.font_weight.hash(hasher);
                item.color.hash(hasher);
                std::mem::discriminant(&item.font_family).hash(hasher);
                std::mem::discriminant(&item.alignment).hash(hasher);
            }
        }
    }
}

fn layer_rect(widget_bounds: Rect, norm: WidgetNormalizedRect) -> Rect {
    Rect::new(
        widget_bounds.x + widget_bounds.width * norm.x_pct,
        widget_bounds.y + widget_bounds.height * norm.y_pct,
        (widget_bounds.width * norm.width_pct).max(0.0),
        (widget_bounds.height * norm.height_pct).max(0.0),
    )
}

fn clip_of(r: Rect) -> RoundedRectClip {
    RoundedRectClip {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

fn resolve_color(
    src: Option<&WidgetColorSource>,
    params: &HashMap<String, WidgetParameterValue>,
    fallback_linear: Rgba,
) -> Rgba {
    match src {
        None => fallback_linear,
        Some(WidgetColorSource::Fixed(c)) => srgb_rgba_to_linear(*c),
        Some(WidgetColorSource::Param(name)) => match params.get(name) {
            Some(WidgetParameterValue::Color(c)) => srgb_rgba_to_linear(*c),
            _ => fallback_linear,
        },
        Some(WidgetColorSource::Stops {
            param,
            series_reduce,
            below,
            stops,
        }) => {
            let val = match (params.get(param), series_reduce) {
                (Some(WidgetParameterValue::F32(v)), None) => Some(*v),
                (Some(WidgetParameterValue::F32Series(s)), Some(r)) => reduce_f32_series(s, *r),
                _ => None,
            };
            srgb_rgba_to_linear(val.map_or(*below, |v| eval_color_stops(v, *below, stops)))
        }
    }
}

fn role_font_metrics(
    role: WidgetTextRole,
    tokens: &HashMap<String, String>,
    scale: f32,
) -> (f32, f32, FontFamily, u16) {
    let (size_key, lh_key, family, weight) = match role {
        WidgetTextRole::Label => (
            "type.label.m.size",
            "type.label.m.line_height",
            FontFamily::SystemSansSerif,
            500,
        ),
        WidgetTextRole::Body => (
            "type.body.m.size",
            "type.body.m.line_height",
            FontFamily::SystemSansSerif,
            400,
        ),
        WidgetTextRole::Readout => (
            "type.readout.size",
            "type.readout.line_height",
            FontFamily::SystemMonospace,
            token_number(tokens, "type.readout.weight")
                .round()
                .clamp(100.0, 900.0) as u16,
        ),
    };
    let size = (token_number(tokens, size_key) * scale).max(8.0);
    let lh = (token_number(tokens, lh_key) * scale).max(size);
    (size, lh, family, weight)
}

fn make_text_item(
    text: String,
    r: Rect,
    role: WidgetTextRole,
    align: WidgetTextAlign,
    color: Rgba,
    tokens: &HashMap<String, String>,
    scale: f32,
) -> TextItem {
    let (size, lh, family, weight) = role_font_metrics(role, tokens, scale);
    let y = r.y + ((r.height - lh) * 0.5).max(0.0);
    let text_align = match align {
        WidgetTextAlign::Left => TextAlign::Start,
        WidgetTextAlign::Center => TextAlign::Center,
        WidgetTextAlign::Right => TextAlign::End,
    };
    let policy = RenderingPolicy {
        font_family: Some(family),
        font_size_px: Some(size),
        font_weight: Some(weight),
        text_color: Some(color),
        text_align: Some(text_align),
        overflow: Some(TextOverflow::Ellipsis),
        margin_px: Some(0.0),
        ..RenderingPolicy::default()
    };
    let mut item = TextItem::from_zone_policy(&text, r.x, y, r.width, lh, &policy, 1.0, 1.0);
    item.line_height_multiplier = lh / item.font_size_px;
    item.clip_pixel_x = r.x;
    item.clip_bounds_width = r.width;
    item.clip_pixel_y = r.y.max(y);
    item.clip_bounds_height = (r.y + r.height - item.clip_pixel_y).clamp(0.0, lh);
    item
}

fn resolve_text_string(
    param: &str,
    format: Option<&tze_hud_scene::WidgetFormatSpec>,
    suffix_param: Option<&str>,
    params: &HashMap<String, WidgetParameterValue>,
) -> String {
    let mut text = match (params.get(param), format) {
        (Some(WidgetParameterValue::String(s)), _) => s.clone(),
        (Some(WidgetParameterValue::F32(v)), Some(spec)) => format_widget_number(*v, spec),
        (Some(WidgetParameterValue::F32Series(s)), Some(spec)) => spec
            .series_reduce
            .and_then(|r| reduce_f32_series(s, r))
            .map_or_else(
                || spec.empty_text.clone(),
                |v| format_widget_number(v, spec),
            ),
        (_, Some(spec)) => spec.empty_text.clone(),
        _ => String::new(),
    };
    if let Some(sp) = suffix_param
        && !text.is_empty()
        && let Some(WidgetParameterValue::String(suf)) = params.get(sp)
        && !suf.is_empty()
        && text != format.map_or("", |f| f.empty_text.as_str())
    {
        text.push_str(suf);
    }
    text
}

struct LabelEntry {
    param: String,
    text: String,
    rect: Rect,
    role: WidgetTextRole,
    align: WidgetTextAlign,
    color: Rgba,
}

/// Emit GPU SDF sparkline geometry (optional vertical area gradient, polyline,
/// and end dot) into `out`. Range spans are computed in `f64` so extreme finite
/// `f32` samples never overflow or emit NaN vertices.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_sparkline_sdf(
    series: &[f32],
    r: Rect,
    scale: f32,
    stroke_width_dp: f32,
    color: Rgba,
    y_min: Option<f32>,
    y_max: Option<f32>,
    area_fill: bool,
    fill_top: Rgba,
    fill_bottom: Rgba,
    end_dot: bool,
    clip: Option<RoundedRectClip>,
    out: &mut VectorPrimitiveBatches,
) {
    if series.is_empty() || r.width <= 0.0 || r.height <= 0.0 {
        return;
    }
    let stroke = (stroke_width_dp * scale).max(1.0);
    let pad = (stroke * 1.25).min(r.height * 0.25);
    let inner_y0 = r.y + pad;
    let inner_h = (r.height - pad * 2.0).max(1.0);
    let inner_x0 = r.x + pad;
    let inner_w = (r.width - pad * 2.0).max(1.0);
    let (lo, raw_hi) = match (y_min, y_max) {
        (Some(a), Some(b)) => (f64::from(a), f64::from(b)),
        (a, b) => {
            let s_min = series
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .reduce(f32::min)
                .unwrap_or(0.0);
            let s_max = series
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .reduce(f32::max)
                .unwrap_or(1.0);
            (f64::from(a.unwrap_or(s_min)), f64::from(b.unwrap_or(s_max)))
        }
    };
    let hi = raw_hi.max(lo);
    let span = hi - lo;
    let map_y = |v: f32| -> f32 {
        if !v.is_finite() || !span.is_finite() || span <= f64::from(f32::EPSILON) {
            inner_y0 + inner_h * 0.5
        } else {
            let t = ((f64::from(v) - lo) / span).clamp(0.0, 1.0) as f32;
            inner_y0 + (1.0 - t) * inner_h
        }
    };
    if series.len() == 1 {
        let cy = map_y(series[0]);
        if end_dot {
            out.arcs.push(SdfArcDrawCmd {
                center: [inner_x0 + inner_w * 0.5, cy],
                radius: stroke * 1.4,
                thickness: stroke * 1.4,
                start_angle_rad: 0.0,
                sweep_angle_rad: std::f32::consts::TAU,
                round_caps: true,
                color: color.to_array(),
                clip,
            });
        } else {
            let cx = inner_x0 + inner_w * 0.5;
            out.segments.extend(polyline_to_segments(
                &[[cx - 0.5 * scale, cy], [cx + 0.5 * scale, cy]],
                stroke,
                color.to_array(),
                clip,
            ));
        }
        return;
    }
    let denom = (series.len() - 1) as f32;
    let pts: Vec<[f32; 2]> = series
        .iter()
        .enumerate()
        .map(|(i, &v)| [inner_x0 + (i as f32 / denom) * inner_w, map_y(v)])
        .collect();
    if area_fill {
        out.areas.push(AreaFillDrawCmd {
            points: pts.clone(),
            baseline_y: r.y + r.height,
            top_color: fill_top.to_array(),
            bottom_color: fill_bottom.to_array(),
            clip,
        });
    }
    out.segments
        .extend(polyline_to_segments(&pts, stroke, color.to_array(), clip));
    if end_dot && let Some(&last) = pts.last() {
        out.arcs.push(SdfArcDrawCmd {
            center: last,
            radius: (stroke * 1.35).max(2.0),
            thickness: (stroke * 1.35).max(2.0),
            start_angle_rad: 0.0,
            sweep_angle_rad: std::f32::consts::TAU,
            round_caps: true,
            color: color.to_array(),
            clip,
        });
    }
}

/// Emit GPU SDF segmented breakdown bar track and proportional rounded segment
/// rectangles into `out`. Accumulates totals in `f64` for overflow safety.
/// Returns the laid-out `(original_index, segment_rect)` pairs for optional
/// label placement.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_segmented_bar_rects(
    segments: &[(f32, Rgba)],
    r: Rect,
    radius: f32,
    gap_px: f32,
    track: Rgba,
    clip: Option<RoundedRectClip>,
    gpu_color: impl Fn(Rgba) -> [f32; 4],
    out: &mut Vec<RoundedRectDrawCmd>,
) -> Vec<(usize, Rect)> {
    if r.width <= 0.0 || r.height <= 0.0 {
        return Vec::new();
    }
    out.push(RoundedRectDrawCmd {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
        radius,
        color: gpu_color(track),
        border: None,
        clip,
    });
    let pos: Vec<(usize, f64, Rgba)> = segments
        .iter()
        .enumerate()
        .filter_map(|(i, &(v, c))| (v.is_finite() && v > 0.0).then_some((i, f64::from(v), c)))
        .collect();
    let total: f64 = pos.iter().map(|(_, v, _)| *v).sum();
    if total <= 0.0 || !total.is_finite() || pos.is_empty() {
        return Vec::new();
    }
    let n = pos.len();
    let gap = if n > 1 {
        gap_px.min(r.width / (2.0 * n as f32))
    } else {
        0.0
    };
    let avail = (r.width - gap * (n - 1) as f32).max(1.0);
    let mut placed = Vec::with_capacity(n);
    let mut x = r.x;
    for (idx, (orig, v, col)) in pos.into_iter().enumerate() {
        let w = avail * ((v / total) as f32);
        let seg_r = radius.min(w * 0.5);
        out.push(RoundedRectDrawCmd {
            x,
            y: r.y,
            width: w,
            height: r.height,
            radius: seg_r,
            color: gpu_color(col),
            border: None,
            clip,
        });
        placed.push((orig, Rect::new(x, r.y, w, r.height)));
        x += w + if idx + 1 < n { gap } else { 0.0 };
    }
    placed
}

/// Compile `[[gpu_layers]]` for one widget instance into rects, vectors, and text.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_gpu_layers(
    layers: &[WidgetGpuLayer],
    def: &WidgetDefinition,
    params: &HashMap<String, WidgetParameterValue>,
    widget_bounds: Rect,
    scale: f32,
    tokens: &HashMap<String, String>,
    gpu_color: impl Fn(Rgba) -> [f32; 4],
    out: &mut WidgetGpuDraws,
) {
    let labels = compile_gpu_layers_inner(
        layers,
        def,
        params,
        widget_bounds,
        scale,
        tokens,
        gpu_color,
        out,
    );
    for entry in labels {
        out.text.push(make_text_item(
            entry.text,
            entry.rect,
            entry.role,
            entry.align,
            entry.color,
            tokens,
            scale,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_gpu_layers_inner(
    layers: &[WidgetGpuLayer],
    def: &WidgetDefinition,
    params: &HashMap<String, WidgetParameterValue>,
    widget_bounds: Rect,
    scale: f32,
    tokens: &HashMap<String, String>,
    gpu_color: impl Fn(Rgba) -> [f32; 4],
    out: &mut WidgetGpuDraws,
) -> Vec<LabelEntry> {
    if widget_bounds.width <= 0.0 || widget_bounds.height <= 0.0 {
        return Vec::new();
    }
    let primary = token_color(tokens, "color.primary");
    let on_surface = token_color(tokens, "color.on_surface");
    let surface_low = token_color(tokens, "color.surface.container.low");
    let outline_var = token_color(tokens, "color.outline.variant");
    let mut labels = Vec::new();

    for layer in layers {
        let r = layer_rect(widget_bounds, layer.bounds);
        if r.width <= 0.0 || r.height <= 0.0 {
            continue;
        }
        let clip = Some(clip_of(r));
        match &layer.kind {
            WidgetGpuLayerKind::Sparkline {
                stroke_width,
                area_fill,
                track_color,
                fill_top_color,
                fill_bottom_color,
                y_min,
                y_max,
                end_dot,
            } => {
                if let Some(tc) = track_color {
                    let c = resolve_color(Some(tc), params, surface_low);
                    out.rects.push(RoundedRectDrawCmd {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                        radius: (6.0 * scale).min(r.height * 0.5),
                        color: gpu_color(c),
                        border: None,
                        clip,
                    });
                }
                let Some(WidgetParameterValue::F32Series(series)) = params.get(&layer.param) else {
                    continue;
                };
                if series.is_empty() {
                    continue;
                }
                let col = resolve_color(layer.color.as_ref(), params, primary);
                let top = resolve_color(
                    fill_top_color.as_ref(),
                    params,
                    Rgba::new(col.r, col.g, col.b, (col.a * 0.28).clamp(0.0, 1.0)),
                );
                let bot = resolve_color(
                    fill_bottom_color.as_ref(),
                    params,
                    Rgba::new(col.r, col.g, col.b, 0.0),
                );
                emit_sparkline_sdf(
                    series,
                    r,
                    scale,
                    *stroke_width,
                    col,
                    *y_min,
                    *y_max,
                    *area_fill,
                    top,
                    bot,
                    *end_dot,
                    clip,
                    &mut out.vectors,
                );
            }
            WidgetGpuLayerKind::Arc {
                start_angle_deg,
                sweep_angle_deg,
                thickness_pct,
                round_caps,
                track_color,
            } => {
                let raw = match params.get(&layer.param) {
                    Some(WidgetParameterValue::F32(v)) => *v,
                    _ => continue,
                };
                let (lo, hi) = def
                    .parameter_schema
                    .iter()
                    .find(|d| d.name == layer.param)
                    .and_then(|d| d.constraints.as_ref())
                    .map(|c| (c.f32_min.unwrap_or(0.0), c.f32_max.unwrap_or(1.0)))
                    .filter(|(lo, hi)| hi > lo)
                    .unwrap_or((0.0, 1.0));
                let frac = if hi - lo <= f32::EPSILON {
                    0.0
                } else {
                    ((raw - lo) / (hi - lo)).clamp(0.0, 1.0)
                };
                let side = r.width.min(r.height);
                let radius = side * 0.5;
                let thickness = (side * *thickness_pct).clamp(1.0, radius);
                let center = [r.x + r.width * 0.5, r.y + r.height * 0.5];
                if let Some(tc) = track_color {
                    let c = resolve_color(Some(tc), params, outline_var);
                    out.vectors.arcs.push(SdfArcDrawCmd {
                        center,
                        radius,
                        thickness,
                        start_angle_rad: 0.0,
                        sweep_angle_rad: std::f32::consts::TAU,
                        round_caps: false,
                        color: c.to_array(),
                        clip,
                    });
                }
                let active_deg = *sweep_angle_deg * frac;
                if active_deg.abs() > 1e-4 {
                    let (start_deg, sweep_deg) = if active_deg < 0.0 {
                        (*start_angle_deg + active_deg, -active_deg)
                    } else {
                        (*start_angle_deg, active_deg)
                    };
                    let col = resolve_color(layer.color.as_ref(), params, primary);
                    out.vectors.arcs.push(SdfArcDrawCmd {
                        center,
                        radius,
                        thickness,
                        start_angle_rad: start_deg.to_radians(),
                        sweep_angle_rad: sweep_deg.to_radians(),
                        round_caps: *round_caps,
                        color: col.to_array(),
                        clip,
                    });
                }
            }
            WidgetGpuLayerKind::BarGroup {
                orientation,
                radius_dp,
                gap_dp,
                track_color,
                state_colors,
                show_labels,
            } => {
                let default_col = resolve_color(layer.color.as_ref(), params, primary);
                let track = resolve_color(track_color.as_ref(), params, surface_low);
                let radius = (*radius_dp * scale).min(r.height * 0.5).min(r.width * 0.5);
                let (vals, item_labels, item_cols): (Vec<Option<f32>>, Vec<String>, Vec<Rgba>) =
                    match params.get(&layer.param) {
                        Some(WidgetParameterValue::F32Series(s)) => (
                            s.iter().copied().map(Some).collect(),
                            vec![String::new(); s.len()],
                            vec![default_col; s.len()],
                        ),
                        Some(WidgetParameterValue::Items(items)) => (
                            items.iter().map(|i| i.value).collect(),
                            items.iter().map(|i| i.label.clone()).collect(),
                            items
                                .iter()
                                .map(|i| {
                                    i.state
                                        .as_deref()
                                        .and_then(|st| state_colors.get(st).copied())
                                        .map(srgb_rgba_to_linear)
                                        .unwrap_or(default_col)
                                })
                                .collect(),
                        ),
                        _ => continue,
                    };
                match orientation {
                    WidgetBarOrientation::Segmented => {
                        let seg_inputs: Vec<(f32, Rgba)> = vals
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (v.unwrap_or(0.0), item_cols[i]))
                            .collect();
                        let placed = emit_segmented_bar_rects(
                            &seg_inputs,
                            r,
                            radius,
                            *gap_dp * scale,
                            track,
                            clip,
                            &gpu_color,
                            &mut out.rects,
                        );
                        if *show_labels {
                            for (orig, seg_rect) in placed {
                                if !item_labels[orig].is_empty() {
                                    labels.push(LabelEntry {
                                        param: layer.param.clone(),
                                        text: item_labels[orig].clone(),
                                        rect: seg_rect,
                                        role: WidgetTextRole::Label,
                                        align: WidgetTextAlign::Center,
                                        color: on_surface,
                                    });
                                }
                            }
                        }
                    }
                    WidgetBarOrientation::Horizontal | WidgetBarOrientation::Vertical => {
                        if vals.is_empty() {
                            out.rects.push(RoundedRectDrawCmd {
                                x: r.x,
                                y: r.y,
                                width: r.width,
                                height: r.height,
                                radius,
                                color: gpu_color(track),
                                border: None,
                                clip,
                            });
                            continue;
                        }
                        let (lo, hi) = bar_value_range(def, &layer.param, &vals);
                        let span = (hi - lo).max(f32::EPSILON);
                        let n = vals.len();
                        let is_h = *orientation == WidgetBarOrientation::Horizontal;
                        let axis = if is_h { r.height } else { r.width };
                        let gap = if n > 1 {
                            (*gap_dp * scale).min(((axis - n as f32) / (n - 1) as f32).max(0.0))
                        } else {
                            0.0
                        };
                        let slot = ((axis - gap * (n - 1) as f32) / n as f32).max(1.0);
                        for (i, v) in vals.iter().enumerate() {
                            let frac = v.map_or(0.0, |v| ((v - lo) / span).clamp(0.0, 1.0));
                            let (bx, by, bw, bh, fx, fy, fw, fh) = if is_h {
                                let y = r.y + i as f32 * (slot + gap);
                                (r.x, y, r.width, slot, r.x, y, r.width * frac, slot)
                            } else {
                                let x = r.x + i as f32 * (slot + gap);
                                let fh = r.height * frac;
                                (x, r.y, slot, r.height, x, r.y + r.height - fh, slot, fh)
                            };
                            let rr = radius.min(bw * 0.5).min(bh * 0.5);
                            out.rects.push(RoundedRectDrawCmd {
                                x: bx,
                                y: by,
                                width: bw,
                                height: bh,
                                radius: rr,
                                color: gpu_color(track),
                                border: None,
                                clip,
                            });
                            if fw > 0.0 && fh > 0.0 {
                                out.rects.push(RoundedRectDrawCmd {
                                    x: fx,
                                    y: fy,
                                    width: fw,
                                    height: fh,
                                    radius: rr.min(fw * 0.5).min(fh * 0.5),
                                    color: gpu_color(item_cols[i]),
                                    border: None,
                                    clip,
                                });
                            }
                            if *show_labels && !item_labels[i].is_empty() {
                                let pad = (4.0 * scale).min(bw * 0.25);
                                labels.push(LabelEntry {
                                    param: layer.param.clone(),
                                    text: item_labels[i].clone(),
                                    rect: Rect::new(bx + pad, by, (bw - pad * 2.0).max(0.0), bh),
                                    role: WidgetTextRole::Label,
                                    align: WidgetTextAlign::Left,
                                    color: on_surface,
                                });
                            }
                        }
                    }
                }
            }
            WidgetGpuLayerKind::Grid {
                columns,
                gap_dp,
                cell_radius_dp,
                state_colors,
                default_color,
                show_labels,
                max_visible_cells,
            } => {
                let Some(WidgetParameterValue::Items(items)) = params.get(&layer.param) else {
                    continue;
                };
                if items.is_empty() {
                    continue;
                }
                let cap = max_visible_cells.map_or(items.len(), |m| items.len().min(m as usize));
                let visible = &items[..cap];
                let cols = usize::from((*columns).max(1));
                let rows = visible.len().div_ceil(cols).max(1);
                let gap_x = if cols > 1 {
                    (*gap_dp * scale)
                        .min(((r.width - 2.0 * cols as f32) / (cols - 1) as f32).max(0.0))
                } else {
                    0.0
                };
                let gap_y = if rows > 1 {
                    (*gap_dp * scale)
                        .min(((r.height - 2.0 * rows as f32) / (rows - 1) as f32).max(0.0))
                } else {
                    0.0
                };
                let cw = ((r.width - gap_x * (cols - 1) as f32) / cols as f32).max(2.0);
                let ch = ((r.height - gap_y * (rows - 1) as f32) / rows as f32).max(2.0);
                let cr = (*cell_radius_dp * scale).min(cw * 0.5).min(ch * 0.5);
                let cell_bg = resolve_color(layer.color.as_ref(), params, surface_low);
                let dot_default = resolve_color(default_color.as_ref(), params, outline_var);
                for (i, item) in visible.iter().enumerate() {
                    let cx = r.x + (i % cols) as f32 * (cw + gap_x);
                    let cy = r.y + (i / cols) as f32 * (ch + gap_y);
                    let dot_col = item
                        .state
                        .as_deref()
                        .and_then(|st| state_colors.get(st).copied())
                        .map(srgb_rgba_to_linear)
                        .unwrap_or(dot_default);
                    out.rects.push(RoundedRectDrawCmd {
                        x: cx,
                        y: cy,
                        width: cw,
                        height: ch,
                        radius: cr,
                        color: gpu_color(cell_bg),
                        border: None,
                        clip,
                    });
                    let show_text = *show_labels && !item.label.is_empty();
                    let dot_r = if show_text {
                        (3.5 * scale).min(ch * 0.28).min(cw * 0.15)
                    } else {
                        (ch.min(cw) * 0.30).max(2.0)
                    };
                    let dot_cx = if show_text {
                        cx + (6.0 * scale).min(cw * 0.25) + dot_r
                    } else {
                        cx + cw * 0.5
                    };
                    out.vectors.arcs.push(SdfArcDrawCmd {
                        center: [dot_cx, cy + ch * 0.5],
                        radius: dot_r,
                        thickness: dot_r,
                        start_angle_rad: 0.0,
                        sweep_angle_rad: std::f32::consts::TAU,
                        round_caps: true,
                        color: dot_col.to_array(),
                        clip,
                    });
                    if show_text {
                        let tx = dot_cx + dot_r + (5.0 * scale);
                        let tw = (cx + cw - tx - 4.0 * scale).max(0.0);
                        if tw > 0.0 {
                            labels.push(LabelEntry {
                                param: layer.param.clone(),
                                text: item.label.clone(),
                                rect: Rect::new(tx, cy, tw, ch),
                                role: WidgetTextRole::Label,
                                align: WidgetTextAlign::Left,
                                color: on_surface,
                            });
                        }
                    }
                }
            }
            WidgetGpuLayerKind::Text {
                font_role,
                align,
                format,
                suffix_param,
            } => {
                let text = resolve_text_string(
                    &layer.param,
                    format.as_ref(),
                    suffix_param.as_deref(),
                    params,
                );
                if !text.is_empty() {
                    let col = resolve_color(layer.color.as_ref(), params, on_surface);
                    labels.push(LabelEntry {
                        param: layer.param.clone(),
                        text,
                        rect: r,
                        role: *font_role,
                        align: *align,
                        color: col,
                    });
                }
            }
        }
    }

    labels
}

fn bar_value_range(def: &WidgetDefinition, param: &str, vals: &[Option<f32>]) -> (f32, f32) {
    let decl = def.parameter_schema.iter().find(|d| d.name == param);
    if let Some(c) = decl.and_then(|d| d.constraints.as_ref()) {
        if let (Some(lo), Some(hi)) = (
            c.item_value_min.or(c.f32_min),
            c.item_value_max.or(c.f32_max),
        ) && hi > lo
        {
            return (lo, hi);
        }
    }
    let max_pos = vals.iter().flatten().copied().fold(0.0f32, f32::max);
    (0.0, if max_pos > 0.0 { max_pos } else { 1.0 })
}

/// Measure truncated GPU-layer labels using the exact layout rects produced by `compile_gpu_layers`.
pub(crate) fn measure_gpu_clipped(
    layers: &[WidgetGpuLayer],
    def: &WidgetDefinition,
    params: &HashMap<String, WidgetParameterValue>,
    widget_bounds: Rect,
    scale: f32,
    tokens: &HashMap<String, String>,
    font_system: &mut FontSystem,
) -> Vec<(String, usize)> {
    if layers.is_empty() || widget_bounds.width <= 0.0 || widget_bounds.height <= 0.0 {
        return Vec::new();
    }
    let mut draws = WidgetGpuDraws::default();
    let labels = compile_gpu_layers_inner(
        layers,
        def,
        params,
        widget_bounds,
        scale,
        tokens,
        |c| c.to_array(),
        &mut draws,
    );
    let mut mins: HashMap<String, usize> = HashMap::new();
    for entry in labels {
        let item = make_text_item(
            entry.text,
            entry.rect,
            entry.role,
            entry.align,
            entry.color,
            tokens,
            scale,
        );
        let family = match item.font_family {
            FontFamily::SystemMonospace => Family::Monospace,
            FontFamily::SystemSerif => Family::Serif,
            FontFamily::SystemSansSerif => Family::SansSerif,
        };
        let attrs = Attrs::new().family(family).weight(Weight(item.font_weight));
        let lh = item.font_size_px * item.line_height_multiplier;
        let res = crate::overflow::truncate_for_ellipsis(
            &item.text,
            attrs,
            item.bounds_width,
            lh,
            item.font_size_px,
            lh,
            font_system,
        );
        if res.was_truncated {
            let drawn = res.drawn_chars(&item.text);
            mins.entry(entry.param)
                .and_modify(|m| *m = (*m).min(drawn))
                .or_insert(drawn);
        }
    }
    let mut out: Vec<(String, usize)> = mins.into_iter().collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}
