//! Single-pass cached layout and draw emission for constrained declarative
//! block cards (`NotificationPayload.blocks` on `zone:notification-area` and
//! `ZoneContent::BlockCard` on `zone:pip`).
//!
//! Shared by frame rendering and admission-time [`super::text_fit::TextFitMeasurer`]
//! so drawn pixels and `clipped` receipts cannot drift.

use std::collections::HashMap;
use std::f32::consts::TAU;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use glyphon::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Weight, Wrap};
use tze_hud_config::tokens::px_scale;
use tze_hud_scene::blocks::{
    BlockCardPayload, BlockTone, CardBlock, DEFAULT_BLOCK_TEXT_LINES, ImageAnnotation,
};
use tze_hud_scene::types::{
    FontFamily, LayerAttachment, Rect, RenderingPolicy, ResourceId, Rgba, TextAlign, TextOverflow,
    ZonePublishRecord,
};

use super::draw_cmds::{ImageSource, TexturedDrawCmd};
use super::token_colors::{
    canonical_color, canonical_number, resolve_token_color, static_image_placeholder_color,
};
use crate::pipeline::{RoundedRectBorder, RoundedRectClip, RoundedRectDrawCmd};
use crate::text::TextItem;
use crate::vector_primitives::{SdfArcDrawCmd, SdfSegmentDrawCmd, VectorPrimitiveBatches};
use crate::widget_gpu::{emit_segmented_bar_rects, emit_sparkline_sdf};

#[derive(Clone, Copy, Debug)]
pub(super) struct BlockTypeRole {
    pub(super) size: f32,
    pub(super) line_height: f32,
    pub(super) weight: u16,
    pub(super) family: FontFamily,
}

impl BlockTypeRole {
    pub(super) fn multiplier(self) -> f32 {
        (self.line_height / self.size.max(1.0)).max(1.0)
    }

    pub(super) fn attrs(self) -> Attrs<'static> {
        let fam = match self.family {
            FontFamily::SystemMonospace => Family::Monospace,
            _ => Family::SansSerif,
        };
        Attrs::new()
            .family(fam)
            .weight(Weight(self.weight.clamp(100, 900)))
    }
}

/// Token-resolved visual metrics for block cards (resolved directly from
/// `zone_tokens` so `zone:pip` restyles live without touching `policy_builder`).
#[derive(Clone, Copy, Debug)]
pub(super) struct BlockCardStyle {
    pub(super) scale: f32,
    pub(super) surface_fill: Rgba,
    pub(super) surface_high: Rgba,
    pub(super) surface_low: Rgba,
    pub(super) outline: Rgba,
    pub(super) on_surface: Rgba,
    pub(super) on_surface_variant: Rgba,
    pub(super) radius: f32,
    pub(super) padding_h: f32,
    pub(super) padding_v: f32,
    pub(super) block_gap: f32,
    pub(super) row_gap: f32,
    pub(super) title: BlockTypeRole,
    pub(super) body: BlockTypeRole,
    pub(super) label: BlockTypeRole,
    pub(super) readout: BlockTypeRole,
}

fn tok_color(tokens: &HashMap<String, String>, key: &str, fallback: Rgba) -> Rgba {
    resolve_token_color(tokens, key)
        .or_else(|| canonical_color(key))
        .unwrap_or(fallback)
}

fn tok_num(tokens: &HashMap<String, String>, key: &str, fallback: f32) -> f32 {
    tokens
        .get(key)
        .and_then(|v| v.trim_end_matches("px").parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| {
            let c = canonical_number(key);
            if c > 0.0 { c } else { fallback }
        })
}

pub(super) fn resolve_tone_color(tokens: &HashMap<String, String>, tone: BlockTone) -> Rgba {
    let key = tone.token_key();
    let fallback = match tone {
        BlockTone::Neutral => Rgba::WHITE,
        BlockTone::Muted => Rgba::new(0.65, 0.68, 0.74, 1.0),
        BlockTone::Primary => Rgba::new(0.25, 0.55, 0.98, 1.0),
        BlockTone::Ok => Rgba::new(0.22, 0.76, 0.45, 1.0),
        BlockTone::Warn => Rgba::new(0.95, 0.70, 0.16, 1.0),
        BlockTone::Error => Rgba::new(0.92, 0.28, 0.28, 1.0),
    };
    tok_color(tokens, key, fallback)
}

impl BlockCardStyle {
    pub(super) fn resolve(tokens: &HashMap<String, String>) -> Self {
        let scale = px_scale(tokens).max(0.5);
        let role = |sz: &str, lh: &str, wt: u16, fam: FontFamily, def_sz: f32, def_lh: f32| {
            let size = (tok_num(tokens, sz, def_sz) * scale).max(8.0);
            let line_height = (tok_num(tokens, lh, def_lh) * scale).max(size);
            BlockTypeRole {
                size,
                line_height,
                weight: wt,
                family: fam,
            }
        };
        let readout_w = tok_num(tokens, "type.readout.weight", 500.0)
            .round()
            .clamp(100.0, 900.0) as u16;
        let mut surface_fill = tok_color(
            tokens,
            "color.surface.container",
            Rgba::new(0.06, 0.07, 0.10, 0.92),
        );
        if surface_fill.a <= 0.01 {
            surface_fill.a = 0.92;
        }
        Self {
            scale,
            surface_fill,
            surface_high: tok_color(
                tokens,
                "color.surface.container.high",
                Rgba::new(0.10, 0.12, 0.16, 0.96),
            ),
            surface_low: tok_color(
                tokens,
                "color.surface.container.low",
                Rgba::new(0.04, 0.05, 0.07, 0.88),
            ),
            outline: tok_color(
                tokens,
                "color.outline.variant",
                Rgba::new(0.30, 0.34, 0.42, 0.60),
            ),
            on_surface: tok_color(tokens, "color.on_surface", Rgba::WHITE),
            on_surface_variant: tok_color(
                tokens,
                "color.on_surface.variant",
                Rgba::new(0.68, 0.72, 0.78, 1.0),
            ),
            radius: tok_num(tokens, "shape.m", 10.0) * scale,
            padding_h: 12.0 * scale,
            padding_v: 10.0 * scale,
            block_gap: 8.0 * scale,
            row_gap: 4.0 * scale,
            title: role(
                "type.title.m.size",
                "type.title.m.line_height",
                600,
                FontFamily::SystemSansSerif,
                14.0,
                18.0,
            ),
            body: role(
                "type.body.m.size",
                "type.body.m.line_height",
                400,
                FontFamily::SystemSansSerif,
                13.0,
                18.0,
            ),
            label: role(
                "type.label.m.size",
                "type.label.m.line_height",
                500,
                FontFamily::SystemSansSerif,
                11.5,
                15.0,
            ),
            readout: role(
                "type.readout.size",
                "type.readout.line_height",
                readout_w,
                FontFamily::SystemMonospace,
                12.0,
                16.0,
            ),
        }
    }
}

/// Cache key capturing every input that affects block card layout geometry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BlockLayoutKey {
    payload_hash: u64,
    content_w_bits: u32,
    max_content_h_bits: u32,
    scale_bits: u32,
    image_size: Option<(u32, u32)>,
    default_image_max_h_bits: Option<u32>,
    first_block_right_inset_bits: u32,
    title_sz_bits: u32,
    title_lh_bits: u32,
    body_sz_bits: u32,
    body_lh_bits: u32,
    label_sz_bits: u32,
    label_lh_bits: u32,
    readout_sz_bits: u32,
    readout_lh_bits: u32,
    readout_weight: u16,
}

impl BlockLayoutKey {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        title: Option<&str>,
        blocks: &[CardBlock],
        content_w: f32,
        max_content_h: f32,
        style: &BlockCardStyle,
        image_size: Option<(u32, u32)>,
        default_image_max_h_dp: Option<f32>,
        first_block_right_inset: f32,
    ) -> Self {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        title.hash(&mut h);
        hash_blocks(blocks, &mut h);
        Self {
            payload_hash: h.finish(),
            content_w_bits: content_w.to_bits(),
            max_content_h_bits: max_content_h.to_bits(),
            scale_bits: style.scale.to_bits(),
            image_size,
            default_image_max_h_bits: default_image_max_h_dp.map(f32::to_bits),
            first_block_right_inset_bits: first_block_right_inset.to_bits(),
            title_sz_bits: style.title.size.to_bits(),
            title_lh_bits: style.title.line_height.to_bits(),
            body_sz_bits: style.body.size.to_bits(),
            body_lh_bits: style.body.line_height.to_bits(),
            label_sz_bits: style.label.size.to_bits(),
            label_lh_bits: style.label.line_height.to_bits(),
            readout_sz_bits: style.readout.size.to_bits(),
            readout_lh_bits: style.readout.line_height.to_bits(),
            readout_weight: style.readout.weight,
        }
    }
}

fn hash_blocks(blocks: &[CardBlock], h: &mut impl Hasher) {
    blocks.len().hash(h);
    for b in blocks {
        std::mem::discriminant(b).hash(h);
        match b {
            CardBlock::Text {
                text,
                tone,
                max_lines,
            } => {
                text.hash(h);
                tone.hash(h);
                max_lines.hash(h);
            }
            CardBlock::Kv { rows } => {
                rows.len().hash(h);
                for r in rows {
                    r.k.hash(h);
                    r.v.hash(h);
                    r.tone.hash(h);
                }
            }
            CardBlock::Sparkline {
                values,
                label,
                unit,
                tone,
                y_min,
                y_max,
            } => {
                values.len().hash(h);
                for v in values {
                    v.to_bits().hash(h);
                }
                label.hash(h);
                unit.hash(h);
                tone.hash(h);
                y_min.map(f32::to_bits).hash(h);
                y_max.map(f32::to_bits).hash(h);
            }
            CardBlock::Bar { segments, label } => {
                label.hash(h);
                segments.len().hash(h);
                for s in segments {
                    s.value.to_bits().hash(h);
                    s.tone.hash(h);
                    s.label.hash(h);
                }
            }
            CardBlock::Image(img) => {
                img.resource_id.hash(h);
                img.aspect_ratio.map(f32::to_bits).hash(h);
                img.max_height_dp.map(f32::to_bits).hash(h);
                img.caption.hash(h);
                img.annotations.len().hash(h);
                for a in &img.annotations {
                    std::mem::discriminant(a).hash(h);
                    a.label().hash(h);
                    a.tone().hash(h);
                    match a {
                        ImageAnnotation::Box { rect, .. } => {
                            for f in rect {
                                f.to_bits().hash(h);
                            }
                        }
                        ImageAnnotation::Ring { point, r, .. } => {
                            for f in point {
                                f.to_bits().hash(h);
                            }
                            r.to_bits().hash(h);
                        }
                        ImageAnnotation::Spot { point, .. } => {
                            for f in point {
                                f.to_bits().hash(h);
                            }
                        }
                        ImageAnnotation::Arrow { from, to, .. } => {
                            for f in from.iter().chain(to.iter()) {
                                f.to_bits().hash(h);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Laid-out annotation label pill relative to the block-card content origin.
#[derive(Clone, Debug)]
pub(super) struct LaidOutAnnotationPill {
    pub(super) text: String,
    pub(super) pill_rect: Rect,
    pub(super) text_rect: Rect,
    pub(super) tone: BlockTone,
}

/// One laid-out block relative to the block-stack origin `(0, 0)`.
#[derive(Clone, Debug)]
pub(super) enum LaidOutBlock {
    Text {
        rect: Rect,
        text: String,
        tone: BlockTone,
    },
    Kv {
        rows: Vec<LaidOutKvRow>,
    },
    Sparkline {
        label_rect: Option<Rect>,
        label: Option<String>,
        readout_rect: Option<Rect>,
        readout: Option<String>,
        plot_rect: Rect,
        values: Vec<f32>,
        tone: BlockTone,
        y_min: Option<f32>,
        y_max: Option<f32>,
    },
    Bar {
        header_rect: Option<Rect>,
        label: Option<String>,
        bar_rect: Rect,
        segments: Vec<(f32, BlockTone)>,
        legend_rect: Option<Rect>,
        legend_text: Option<String>,
    },
    Image {
        resource_id: ResourceId,
        image_rect: Rect,
        caption_rect: Option<Rect>,
        caption: Option<String>,
        annotations: Vec<ImageAnnotation>,
        pills: Vec<LaidOutAnnotationPill>,
    },
}

#[derive(Clone, Debug)]
pub(super) struct LaidOutKvRow {
    pub(super) k_rect: Rect,
    pub(super) v_rect: Rect,
    pub(super) k: String,
    pub(super) v: String,
    pub(super) tone: BlockTone,
}

/// Result of a single cached layout pass for a block card (or notification
/// blocks). Coordinates are relative to the block-content origin `(0, 0)`.
#[derive(Clone, Debug, Default)]
pub(super) struct CachedBlockLayout {
    pub(super) title_rect: Option<Rect>,
    pub(super) title_text: Option<String>,
    pub(super) items: Vec<LaidOutBlock>,
    pub(super) total_height: f32,
    pub(super) rendered_block_count: usize,
    pub(super) clipped: Vec<(String, usize)>,
}

fn measure_single_line_width(text: &str, role: BlockTypeRole, fonts: &mut FontSystem) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let mut buffer = Buffer::new(fonts, Metrics::new(role.size, role.line_height));
    buffer.set_wrap(fonts, Wrap::None);
    buffer.set_size(fonts, None, Some(role.line_height * 2.0));
    buffer.set_text(fonts, text, role.attrs(), Shaping::Advanced);
    buffer.shape_until_scroll(fonts, false);
    buffer
        .layout_runs()
        .map(|run| run.line_w)
        .fold(0.0f32, f32::max)
}

fn measure_wrapped_line_count(
    text: &str,
    width: f32,
    role: BlockTypeRole,
    max_lines: usize,
    fonts: &mut FontSystem,
) -> usize {
    let mut buffer = Buffer::new(fonts, Metrics::new(role.size, role.line_height));
    buffer.set_wrap(fonts, Wrap::WordOrGlyph);
    buffer.set_size(fonts, Some(width.max(1.0)), None);
    buffer.set_text(fonts, text, role.attrs(), Shaping::Advanced);
    buffer.shape_until_scroll(fonts, false);
    let count = buffer.layout_runs().count().max(1);
    count.min(max_lines.max(1))
}

fn format_sparkline_readout(values: &[f32], unit: Option<&str>) -> Option<String> {
    let last = *values.last()?;
    if !last.is_finite() {
        return None;
    }
    let num = if last.fract().abs() < 1e-3 && last.abs() < 1e6 {
        format!("{last:.0}")
    } else if last.abs() < 100.0 {
        format!("{last:.1}")
    } else {
        format!("{last:.0}")
    };
    Some(match unit {
        Some(u) if !u.is_empty() => format!("{num}{u}"),
        _ => num,
    })
}

/// Pure single-pass deterministic layout for a block card or notification
/// blocks. Shared identically between rendering and admission-time `TextFit`.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_block_layout(
    title: Option<&str>,
    blocks: &[CardBlock],
    content_w: f32,
    max_content_h: f32,
    style: &BlockCardStyle,
    image_size: Option<(u32, u32)>,
    default_image_max_h_dp: Option<f32>,
    first_block_right_inset: f32,
    fonts: &mut FontSystem,
) -> CachedBlockLayout {
    let mut out = CachedBlockLayout::default();
    let content_w = content_w.max(1.0);
    let max_content_h = max_content_h.max(0.0);
    let mut y = 0.0f32;

    if let Some(t) = title.filter(|s| !s.is_empty()) {
        let th = style.title.line_height;
        if y + th <= max_content_h + 0.5 {
            let trunc = crate::overflow::truncate_for_ellipsis(
                t,
                style.title.attrs(),
                content_w,
                th,
                style.title.size,
                style.title.line_height,
                fonts,
            );
            if trunc.was_truncated {
                out.clipped.push(("title".to_owned(), trunc.drawn_chars(t)));
            }
            out.title_rect = Some(Rect::new(0.0, y, content_w, th));
            out.title_text = Some(trunc.text);
            y += th + style.block_gap;
        } else {
            out.clipped.push(("title".to_owned(), 0));
            if !blocks.is_empty() {
                out.clipped.push(("blocks".to_owned(), 0));
            }
            return out;
        }
    }

    let mut rendered = 0usize;
    for (idx, block) in blocks.iter().enumerate() {
        let gap_before = if rendered > 0 { style.block_gap } else { 0.0 };
        let start_y = y + gap_before;
        let remaining = max_content_h - start_y;
        if remaining <= 0.5 {
            break;
        }
        let right_inset = if idx == 0 {
            first_block_right_inset
        } else {
            0.0
        };
        let top_w = (content_w - right_inset).max(1.0);

        match block {
            CardBlock::Text {
                text,
                tone,
                max_lines,
            } => {
                let max_l = max_lines.unwrap_or(DEFAULT_BLOCK_TEXT_LINES).clamp(1, 6) as usize;
                let fit_lines = (remaining / style.body.line_height).floor().max(0.0) as usize;
                if fit_lines == 0 {
                    break;
                }
                let allowed_lines = max_l.min(fit_lines);
                let natural_lines =
                    measure_wrapped_line_count(text, top_w, style.body, allowed_lines, fonts);
                let h = natural_lines as f32 * style.body.line_height;
                let max_h = allowed_lines as f32 * style.body.line_height;
                let trunc = crate::overflow::truncate_for_ellipsis(
                    text,
                    style.body.attrs(),
                    top_w,
                    max_h,
                    style.body.size,
                    style.body.line_height,
                    fonts,
                );
                if trunc.was_truncated {
                    out.clipped
                        .push((format!("blocks[{idx}].text"), trunc.drawn_chars(text)));
                }
                out.items.push(LaidOutBlock::Text {
                    rect: Rect::new(0.0, start_y, top_w, h.min(max_h)),
                    text: trunc.text,
                    tone: *tone,
                });
                y = start_y + h.min(max_h);
                rendered += 1;
            }
            CardBlock::Kv { rows } => {
                let row_h = style.body.line_height.max(style.readout.line_height);
                let total_h =
                    rows.len() as f32 * row_h + rows.len().saturating_sub(1) as f32 * style.row_gap;
                if total_h > remaining + 0.5 {
                    break;
                }
                let mut laid_rows = Vec::with_capacity(rows.len());
                let mut min_v_clip: Option<usize> = None;
                let mut ry = start_y;
                let rw = if idx == 0 && first_block_right_inset > 0.0 {
                    top_w
                } else {
                    content_w
                };
                for row in rows {
                    let gap = 8.0 * style.scale;
                    let k_w = (rw * 0.38)
                        .clamp(44.0 * style.scale, 130.0 * style.scale)
                        .min((rw - gap - 24.0 * style.scale).max(16.0 * style.scale));
                    let v_w = (rw - k_w - gap).max(1.0);
                    let k_trunc = crate::overflow::truncate_for_ellipsis(
                        &row.k,
                        style.label.attrs(),
                        k_w,
                        row_h,
                        style.label.size,
                        style.label.line_height,
                        fonts,
                    );
                    let v_trunc = crate::overflow::truncate_for_ellipsis(
                        &row.v,
                        style.readout.attrs(),
                        v_w,
                        row_h,
                        style.readout.size,
                        style.readout.line_height,
                        fonts,
                    );
                    if v_trunc.was_truncated {
                        let c = v_trunc.drawn_chars(&row.v);
                        min_v_clip = Some(min_v_clip.map_or(c, |prev| prev.min(c)));
                    }
                    laid_rows.push(LaidOutKvRow {
                        k_rect: Rect::new(0.0, ry, k_w, row_h),
                        v_rect: Rect::new(k_w + gap, ry, v_w, row_h),
                        k: k_trunc.text,
                        v: v_trunc.text,
                        tone: row.tone,
                    });
                    ry += row_h + style.row_gap;
                }
                if let Some(c) = min_v_clip {
                    out.clipped.push((format!("blocks[{idx}].v"), c));
                }
                out.items.push(LaidOutBlock::Kv { rows: laid_rows });
                y = start_y + total_h;
                rendered += 1;
            }
            CardBlock::Sparkline {
                values,
                label,
                unit,
                tone,
                y_min,
                y_max,
            } => {
                let readout = format_sparkline_readout(values, unit.as_deref());
                let raw_label = label.as_deref().filter(|l| !l.is_empty());
                let has_header = raw_label.is_some() || readout.is_some();
                let row_h = style.label.line_height.max(style.readout.line_height);
                let header_h = if has_header {
                    row_h + 2.0 * style.scale
                } else {
                    0.0
                };
                let plot_h = 32.0 * style.scale;
                let total_h = header_h + plot_h;
                if total_h > remaining + 0.5 {
                    break;
                }
                let gap = 6.0 * style.scale;
                let (label_rect, label_text, readout_rect) = match (raw_label, readout.as_deref()) {
                    (Some(lbl), Some(rd)) => {
                        let rd_w = measure_single_line_width(rd, style.readout, fonts)
                            .min((top_w * 0.5).max(1.0));
                        let lbl_w = (top_w - rd_w - gap).max(1.0);
                        let trunc = crate::overflow::truncate_for_ellipsis(
                            lbl,
                            style.label.attrs(),
                            lbl_w,
                            row_h,
                            style.label.size,
                            style.label.line_height,
                            fonts,
                        );
                        (
                            Some(Rect::new(0.0, start_y, lbl_w, row_h)),
                            Some(trunc.text),
                            Some(Rect::new(top_w - rd_w, start_y, rd_w.max(1.0), row_h)),
                        )
                    }
                    (Some(lbl), None) => {
                        let trunc = crate::overflow::truncate_for_ellipsis(
                            lbl,
                            style.label.attrs(),
                            top_w,
                            row_h,
                            style.label.size,
                            style.label.line_height,
                            fonts,
                        );
                        (
                            Some(Rect::new(0.0, start_y, top_w, row_h)),
                            Some(trunc.text),
                            None,
                        )
                    }
                    (None, Some(_)) => (None, None, Some(Rect::new(0.0, start_y, top_w, row_h))),
                    (None, None) => (None, None, None),
                };
                let plot_w = if !has_header { top_w } else { content_w };
                let plot_rect = Rect::new(0.0, start_y + header_h, plot_w, plot_h);
                out.items.push(LaidOutBlock::Sparkline {
                    label_rect,
                    label: label_text,
                    readout_rect,
                    readout,
                    plot_rect,
                    values: values.clone(),
                    tone: *tone,
                    y_min: *y_min,
                    y_max: *y_max,
                });
                y = start_y + total_h;
                rendered += 1;
            }
            CardBlock::Bar { segments, label } => {
                let has_header = label.as_deref().is_some_and(|l| !l.is_empty());
                let header_h = if has_header {
                    style.label.line_height + 2.0 * style.scale
                } else {
                    0.0
                };
                let bar_h = 10.0 * style.scale;
                let legend_parts: Vec<&str> = segments
                    .iter()
                    .filter_map(|s| s.label.as_deref().filter(|l| !l.is_empty()))
                    .collect();
                let legend_text = if legend_parts.is_empty() {
                    None
                } else {
                    Some(legend_parts.join("  ·  "))
                };
                let legend_h = if legend_text.is_some() {
                    2.0 * style.scale + style.label.line_height
                } else {
                    0.0
                };
                let total_h = header_h + bar_h + legend_h;
                if total_h > remaining + 0.5 {
                    break;
                }
                let header_rect =
                    has_header.then(|| Rect::new(0.0, start_y, top_w, style.label.line_height));
                let bar_w = if !has_header { top_w } else { content_w };
                let bar_rect = Rect::new(0.0, start_y + header_h, bar_w, bar_h);
                let legend_y = start_y + header_h + bar_h + 2.0 * style.scale;
                let legend_w =
                    if idx == 0 && first_block_right_inset > 0.0 && legend_y < 28.0 * style.scale {
                        top_w
                    } else {
                        content_w
                    };
                let legend_rect = legend_text
                    .as_ref()
                    .map(|_| Rect::new(0.0, legend_y, legend_w, style.label.line_height));
                out.items.push(LaidOutBlock::Bar {
                    header_rect,
                    label: label.clone(),
                    bar_rect,
                    segments: segments.iter().map(|s| (s.value, s.tone)).collect(),
                    legend_rect,
                    legend_text,
                });
                y = start_y + total_h;
                rendered += 1;
            }
            CardBlock::Image(img) => {
                let caption_raw = img.caption.as_deref().filter(|c| !c.is_empty());
                let caption_h = if caption_raw.is_some() {
                    4.0 * style.scale + style.label.line_height
                } else {
                    0.0
                };
                let avail_img_h = (remaining - caption_h).max(0.0);
                let min_img_h = 24.0 * style.scale;
                if avail_img_h < min_img_h {
                    break;
                }
                let aspect = img
                    .aspect_ratio
                    .unwrap_or_else(|| {
                        image_size
                            .filter(|&(w, h)| w > 0 && h > 0)
                            .map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32)
                    })
                    .clamp(0.25, 4.0);
                let cap_h = img
                    .max_height_dp
                    .or(default_image_max_h_dp)
                    .map(|dp| dp * style.scale);
                let max_h = cap_h
                    .map_or(avail_img_h, |c| avail_img_h.min(c))
                    .max(min_img_h);
                let avail_w = if idx == 0 && first_block_right_inset > 0.0 {
                    // When an image is blocks[0] on a blocks-only notification,
                    // keep it below the top-right dismiss chip band if narrow, or
                    // inset its right margin so × never overlaps.
                    top_w
                } else {
                    content_w
                };
                let raw_h = avail_w / aspect;
                let (img_w, img_h) = if raw_h <= max_h {
                    (avail_w, raw_h.max(min_img_h.min(max_h)))
                } else {
                    ((max_h * aspect).min(avail_w), max_h)
                };
                let img_x = ((avail_w - img_w) * 0.5).max(0.0);
                let image_rect = Rect::new(img_x, start_y, img_w, img_h);

                let (caption_rect, caption_text) = if let Some(cap) = caption_raw {
                    let trunc = crate::overflow::truncate_for_ellipsis(
                        cap,
                        style.label.attrs(),
                        content_w,
                        style.label.line_height,
                        style.label.size,
                        style.label.line_height,
                        fonts,
                    );
                    if trunc.was_truncated {
                        out.clipped
                            .push((format!("blocks[{idx}].caption"), trunc.drawn_chars(cap)));
                    }
                    (
                        Some(Rect::new(
                            0.0,
                            start_y + img_h + 4.0 * style.scale,
                            content_w,
                            style.label.line_height,
                        )),
                        Some(trunc.text),
                    )
                } else {
                    (None, None)
                };

                let pills = compute_annotation_pills(&img.annotations, image_rect, style, fonts);
                out.items.push(LaidOutBlock::Image {
                    resource_id: img.resource_id,
                    image_rect,
                    caption_rect,
                    caption: caption_text,
                    annotations: img.annotations.clone(),
                    pills,
                });
                y = start_y + img_h + caption_h;
                rendered += 1;
            }
        }
    }

    out.rendered_block_count = rendered;
    if rendered < blocks.len() {
        out.clipped.push(("blocks".to_owned(), rendered));
    }
    out.total_height = y.min(max_content_h);
    out
}

fn compute_annotation_pills(
    annotations: &[ImageAnnotation],
    img: Rect,
    style: &BlockCardStyle,
    fonts: &mut FontSystem,
) -> Vec<LaidOutAnnotationPill> {
    let mut pills = Vec::new();
    let pad_h = 5.0 * style.scale;
    let pad_v = 2.0 * style.scale;
    let inset = 2.0 * style.scale;
    let pill_h = (style.label.line_height + 2.0 * pad_v).min((img.height - 2.0 * inset).max(1.0));
    let max_pill_w = (img.width - 2.0 * inset).max(1.0);
    if max_pill_w < 12.0 * style.scale || pill_h < style.label.size {
        return pills;
    }

    for ann in annotations {
        let Some(lbl) = ann.label().filter(|s| !s.is_empty()) else {
            continue;
        };
        let natural_w = measure_single_line_width(lbl, style.label, fonts);
        let pill_w = (natural_w + 2.0 * pad_h).clamp(16.0 * style.scale, max_pill_w);
        let (anchor_x, anchor_y) = match ann {
            ImageAnnotation::Box {
                rect: [nx, ny, ..], ..
            } => (
                img.x + nx * img.width,
                img.y + ny * img.height - pill_h - 2.0 * style.scale,
            ),
            ImageAnnotation::Ring {
                point: [nx, ny], r, ..
            } => {
                let r_px = (r * img.width.min(img.height)).max(3.0 * style.scale);
                (
                    img.x + nx * img.width - pill_w * 0.5,
                    img.y + ny * img.height - r_px - pill_h - 2.0 * style.scale,
                )
            }
            ImageAnnotation::Spot {
                point: [nx, ny], ..
            } => (
                img.x + nx * img.width + 7.0 * style.scale,
                img.y + ny * img.height - pill_h * 0.5,
            ),
            ImageAnnotation::Arrow { from: [x1, y1], .. } => (
                img.x + x1 * img.width - pill_w * 0.5,
                img.y + y1 * img.height - pill_h - 3.0 * style.scale,
            ),
        };
        let min_x = img.x + inset;
        let max_x = (img.x + img.width - inset - pill_w).max(min_x);
        let min_y = img.y + inset;
        let max_y = (img.y + img.height - inset - pill_h).max(min_y);
        let px = anchor_x.clamp(min_x, max_x);
        let py = anchor_y.clamp(min_y, max_y);
        let pill_rect = Rect::new(px, py, pill_w, pill_h);
        let text_w = (pill_w - 2.0 * pad_h).max(1.0);
        let trunc = crate::overflow::truncate_for_ellipsis(
            lbl,
            style.label.attrs(),
            text_w,
            style.label.line_height,
            style.label.size,
            style.label.line_height,
            fonts,
        );
        let text_rect = Rect::new(px + pad_h, py + pad_v, text_w, style.label.line_height);
        pills.push(LaidOutAnnotationPill {
            text: trunc.text,
            pill_rect,
            text_rect,
            tone: ann.tone(),
        });
    }
    pills
}

/// Emit resident image draw commands for any `Image` block in `layout`.
/// Block-card images are strictly `ResidentRasterSource`-backed so they
/// composite in their own zone pass before annotations/pills and never cross
/// into the post-Pass-4 generic cache.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_block_images(
    layout: &CachedBlockLayout,
    origin_x: f32,
    origin_y: f32,
    opacity: f32,
    record: &ZonePublishRecord,
    layer: LayerAttachment,
    has_resident_tex: bool,
    textured_cmds: &mut Vec<TexturedDrawCmd>,
) {
    let Some(proof) = &record.resident_raster else {
        return;
    };
    if !has_resident_tex {
        return;
    }
    for item in &layout.items {
        if let LaidOutBlock::Image {
            resource_id,
            image_rect,
            ..
        } = item
            && proof.resource_id() == *resource_id
        {
            let abs = Rect::new(
                origin_x + image_rect.x,
                origin_y + image_rect.y,
                image_rect.width,
                image_rect.height,
            );
            textured_cmds.push(TexturedDrawCmd {
                source: ImageSource::Resident {
                    proof: proof.clone(),
                    layer,
                },
                resource_id: *resource_id,
                x: abs.x,
                y: abs.y,
                w: abs.width,
                h: abs.height,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                tint: [1.0, 1.0, 1.0, opacity],
            });
        }
    }
}

/// Emit card backdrop (for `zone:pip` `BlockCard`), bar tracks/segments,
/// missing-image placeholder, GPU SDF sparklines & `0..1` image annotations,
/// annotation label pill backdrops, and all block text items.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_block_draws(
    layout: &CachedBlockLayout,
    card_rect: Option<Rect>,
    origin_x: f32,
    origin_y: f32,
    opacity: f32,
    simplified: bool,
    has_image_texture: bool,
    zone_tokens: &HashMap<String, String>,
    style: &BlockCardStyle,
    gpu_color: impl Fn(Rgba) -> [f32; 4],
    rr_base: &mut Vec<RoundedRectDrawCmd>,
    vectors: &mut VectorPrimitiveBatches,
    rr_overlay: &mut Vec<RoundedRectDrawCmd>,
    text_out: &mut Vec<TextItem>,
) {
    // Standalone `BlockCard` container on `zone:pip` (styled directly from `zone_tokens`).
    if let Some(card) = card_rect {
        let mut fill = style.surface_fill;
        if simplified {
            fill.a = 1.0;
        }
        fill.a *= opacity;
        let mut border = style.outline;
        border.a *= opacity;
        let radius = if simplified {
            0.0
        } else {
            style.radius.min(card.width * 0.5).min(card.height * 0.5)
        };
        rr_base.push(RoundedRectDrawCmd {
            x: card.x,
            y: card.y,
            width: card.width,
            height: card.height,
            radius,
            color: gpu_color(fill),
            border: Some(RoundedRectBorder {
                width: (1.0 * style.scale).max(1.0),
                color: gpu_color(border),
            }),
            clip: None,
        });
    }

    if let (Some(tr), Some(ttext)) = (&layout.title_rect, &layout.title_text) {
        let abs = Rect::new(origin_x + tr.x, origin_y + tr.y, tr.width, tr.height);
        text_out.push(make_block_text(
            ttext,
            abs,
            style.title,
            TextAlign::Start,
            style.on_surface,
            opacity,
        ));
    }

    for item in &layout.items {
        match item {
            LaidOutBlock::Text { rect, text, tone } => {
                let abs = Rect::new(
                    origin_x + rect.x,
                    origin_y + rect.y,
                    rect.width,
                    rect.height,
                );
                let col = resolve_tone_color(zone_tokens, *tone);
                text_out.push(make_block_text(
                    text,
                    abs,
                    style.body,
                    TextAlign::Start,
                    col,
                    opacity,
                ));
            }
            LaidOutBlock::Kv { rows } => {
                for row in rows {
                    let k_abs = Rect::new(
                        origin_x + row.k_rect.x,
                        origin_y + row.k_rect.y,
                        row.k_rect.width,
                        row.k_rect.height,
                    );
                    let v_abs = Rect::new(
                        origin_x + row.v_rect.x,
                        origin_y + row.v_rect.y,
                        row.v_rect.width,
                        row.v_rect.height,
                    );
                    text_out.push(make_block_text(
                        &row.k,
                        k_abs,
                        style.label,
                        TextAlign::Start,
                        style.on_surface_variant,
                        opacity,
                    ));
                    let v_col = resolve_tone_color(zone_tokens, row.tone);
                    text_out.push(make_block_text(
                        &row.v,
                        v_abs,
                        style.readout,
                        TextAlign::End,
                        v_col,
                        opacity,
                    ));
                }
            }
            LaidOutBlock::Sparkline {
                label_rect,
                label,
                readout_rect,
                readout,
                plot_rect,
                values,
                tone,
                y_min,
                y_max,
            } => {
                let mut col = resolve_tone_color(zone_tokens, *tone);
                col.a *= opacity;
                if let (Some(lr), Some(lbl)) = (label_rect, label.as_deref()) {
                    let abs_lr = Rect::new(origin_x + lr.x, origin_y + lr.y, lr.width, lr.height);
                    text_out.push(make_block_text(
                        lbl,
                        abs_lr,
                        style.label,
                        TextAlign::Start,
                        style.on_surface_variant,
                        opacity,
                    ));
                }
                if let (Some(rr), Some(rd)) = (readout_rect, readout.as_deref()) {
                    let abs_rr = Rect::new(origin_x + rr.x, origin_y + rr.y, rr.width, rr.height);
                    text_out.push(make_block_text(
                        rd,
                        abs_rr,
                        style.readout,
                        TextAlign::End,
                        resolve_tone_color(zone_tokens, *tone),
                        opacity,
                    ));
                }
                let abs_plot = Rect::new(
                    origin_x + plot_rect.x,
                    origin_y + plot_rect.y,
                    plot_rect.width,
                    plot_rect.height,
                );
                let mut track = style.surface_low;
                if simplified {
                    track.a = 1.0;
                }
                track.a *= opacity;
                let clip = Some(RoundedRectClip {
                    x: abs_plot.x,
                    y: abs_plot.y,
                    width: abs_plot.width,
                    height: abs_plot.height,
                });
                rr_base.push(RoundedRectDrawCmd {
                    x: abs_plot.x,
                    y: abs_plot.y,
                    width: abs_plot.width,
                    height: abs_plot.height,
                    radius: if simplified {
                        0.0
                    } else {
                        (4.0 * style.scale).min(abs_plot.height * 0.5)
                    },
                    color: gpu_color(track),
                    border: None,
                    clip,
                });
                let fill_top = Rgba::new(col.r, col.g, col.b, (col.a * 0.25).clamp(0.0, 1.0));
                let fill_bot = Rgba::new(col.r, col.g, col.b, 0.0);
                emit_sparkline_sdf(
                    values,
                    abs_plot,
                    style.scale,
                    1.75,
                    col,
                    *y_min,
                    *y_max,
                    !simplified,
                    fill_top,
                    fill_bot,
                    true,
                    clip,
                    vectors,
                );
            }
            LaidOutBlock::Bar {
                header_rect,
                label,
                bar_rect,
                segments,
                legend_rect,
                legend_text,
            } => {
                if let (Some(hr), Some(lbl)) = (header_rect, label.as_deref()) {
                    let abs_hr = Rect::new(origin_x + hr.x, origin_y + hr.y, hr.width, hr.height);
                    text_out.push(make_block_text(
                        lbl,
                        abs_hr,
                        style.label,
                        TextAlign::Start,
                        style.on_surface_variant,
                        opacity,
                    ));
                }
                let abs_bar = Rect::new(
                    origin_x + bar_rect.x,
                    origin_y + bar_rect.y,
                    bar_rect.width,
                    bar_rect.height,
                );
                let mut track = style.surface_low;
                if simplified {
                    track.a = 1.0;
                }
                track.a *= opacity;
                let seg_inputs: Vec<(f32, Rgba)> = segments
                    .iter()
                    .map(|&(v, tone)| {
                        let mut c = resolve_tone_color(zone_tokens, tone);
                        c.a *= opacity;
                        (v, c)
                    })
                    .collect();
                let radius = if simplified {
                    0.0
                } else {
                    (abs_bar.height * 0.5).min(abs_bar.width * 0.5)
                };
                let clip = Some(RoundedRectClip {
                    x: abs_bar.x,
                    y: abs_bar.y,
                    width: abs_bar.width,
                    height: abs_bar.height,
                });
                emit_segmented_bar_rects(
                    &seg_inputs,
                    abs_bar,
                    radius,
                    2.0 * style.scale,
                    track,
                    clip,
                    &gpu_color,
                    rr_base,
                );
                if let (Some(lr), Some(lt)) = (legend_rect, legend_text.as_deref()) {
                    let abs_lr = Rect::new(origin_x + lr.x, origin_y + lr.y, lr.width, lr.height);
                    text_out.push(make_block_text(
                        lt,
                        abs_lr,
                        style.label,
                        TextAlign::Start,
                        style.on_surface_variant,
                        opacity,
                    ));
                }
            }
            LaidOutBlock::Image {
                image_rect,
                caption_rect,
                caption,
                annotations,
                pills,
                ..
            } => {
                let abs_img = Rect::new(
                    origin_x + image_rect.x,
                    origin_y + image_rect.y,
                    image_rect.width,
                    image_rect.height,
                );
                let img_clip = Some(RoundedRectClip {
                    x: abs_img.x,
                    y: abs_img.y,
                    width: abs_img.width,
                    height: abs_img.height,
                });
                if !has_image_texture {
                    let mut ph = static_image_placeholder_color(zone_tokens);
                    if simplified {
                        ph.a = 1.0;
                    }
                    ph.a *= opacity;
                    let mut border = style.outline;
                    border.a *= opacity;
                    rr_base.push(RoundedRectDrawCmd {
                        x: abs_img.x,
                        y: abs_img.y,
                        width: abs_img.width,
                        height: abs_img.height,
                        radius: if simplified { 0.0 } else { 4.0 * style.scale },
                        color: gpu_color(ph),
                        border: Some(RoundedRectBorder {
                            width: (1.0 * style.scale).max(1.0),
                            color: gpu_color(border),
                        }),
                        clip: None,
                    });
                }
                emit_image_annotations(
                    annotations,
                    abs_img,
                    img_clip,
                    opacity,
                    simplified,
                    zone_tokens,
                    style.scale,
                    vectors,
                );
                for pill in pills {
                    let abs_pill = Rect::new(
                        origin_x + pill.pill_rect.x,
                        origin_y + pill.pill_rect.y,
                        pill.pill_rect.width,
                        pill.pill_rect.height,
                    );
                    let mut bg = style.surface_high;
                    bg.a = if simplified { 1.0 } else { bg.a.max(0.92) } * opacity;
                    let mut border_col = resolve_tone_color(zone_tokens, pill.tone);
                    border_col.a *= opacity;
                    rr_overlay.push(RoundedRectDrawCmd {
                        x: abs_pill.x,
                        y: abs_pill.y,
                        width: abs_pill.width,
                        height: abs_pill.height,
                        radius: if simplified {
                            0.0
                        } else {
                            (4.0 * style.scale)
                                .min(abs_pill.height * 0.5)
                                .min(abs_pill.width * 0.5)
                        },
                        color: gpu_color(bg),
                        border: Some(RoundedRectBorder {
                            width: (1.0 * style.scale).max(1.0),
                            color: gpu_color(border_col),
                        }),
                        clip: img_clip,
                    });
                    let abs_text = Rect::new(
                        origin_x + pill.text_rect.x,
                        origin_y + pill.text_rect.y,
                        pill.text_rect.width,
                        pill.text_rect.height,
                    );
                    text_out.push(make_block_text(
                        &pill.text,
                        abs_text,
                        style.label,
                        TextAlign::Start,
                        style.on_surface,
                        opacity,
                    ));
                }
                if let (Some(cr), Some(cap)) = (caption_rect, caption.as_deref()) {
                    let abs_cr = Rect::new(origin_x + cr.x, origin_y + cr.y, cr.width, cr.height);
                    text_out.push(make_block_text(
                        cap,
                        abs_cr,
                        style.label,
                        TextAlign::Start,
                        style.on_surface_variant,
                        opacity,
                    ));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_image_annotations(
    annotations: &[ImageAnnotation],
    img: Rect,
    clip: Option<RoundedRectClip>,
    opacity: f32,
    simplified: bool,
    zone_tokens: &HashMap<String, String>,
    scale: f32,
    vectors: &mut VectorPrimitiveBatches,
) {
    let stroke = (2.0 * scale).max(1.5);
    for ann in annotations {
        let mut col = resolve_tone_color(zone_tokens, ann.tone());
        col.a *= opacity;
        let straight = col.to_array();
        match ann {
            ImageAnnotation::Box {
                rect: [nx, ny, nw, nh],
                ..
            } => {
                let x0 = img.x + nx * img.width;
                let y0 = img.y + ny * img.height;
                let x1 = x0 + nw * img.width;
                let y1 = y0 + nh * img.height;
                for (a, b) in [
                    ([x0, y0], [x1, y0]),
                    ([x1, y0], [x1, y1]),
                    ([x1, y1], [x0, y1]),
                    ([x0, y1], [x0, y0]),
                ] {
                    vectors.segments.push(SdfSegmentDrawCmd {
                        p0: a,
                        p1: b,
                        width: stroke,
                        color: straight,
                        clip,
                    });
                }
            }
            ImageAnnotation::Ring {
                point: [nx, ny], r, ..
            } => {
                let cx = img.x + nx * img.width;
                let cy = img.y + ny * img.height;
                let rad = (r * img.width.min(img.height)).max(3.0 * scale);
                vectors.arcs.push(SdfArcDrawCmd {
                    center: [cx, cy],
                    radius: rad,
                    thickness: stroke,
                    start_angle_rad: 0.0,
                    sweep_angle_rad: TAU,
                    round_caps: true,
                    color: straight,
                    clip,
                });
            }
            ImageAnnotation::Spot {
                point: [nx, ny], ..
            } => {
                let cx = img.x + nx * img.width;
                let cy = img.y + ny * img.height;
                let r = (4.5 * scale).max(2.5);
                if !simplified {
                    let halo = Rgba::new(col.r, col.g, col.b, (col.a * 0.35).clamp(0.0, 1.0));
                    vectors.arcs.push(SdfArcDrawCmd {
                        center: [cx, cy],
                        radius: r * 1.8,
                        thickness: (1.5 * scale).max(1.0),
                        start_angle_rad: 0.0,
                        sweep_angle_rad: TAU,
                        round_caps: true,
                        color: halo.to_array(),
                        clip,
                    });
                }
                vectors.arcs.push(SdfArcDrawCmd {
                    center: [cx, cy],
                    radius: r,
                    thickness: r * 2.0,
                    start_angle_rad: 0.0,
                    sweep_angle_rad: TAU,
                    round_caps: false,
                    color: straight,
                    clip,
                });
            }
            ImageAnnotation::Arrow {
                from: [x1, y1],
                to: [x2, y2],
                ..
            } => {
                let p0 = [img.x + x1 * img.width, img.y + y1 * img.height];
                let p1 = [img.x + x2 * img.width, img.y + y2 * img.height];
                let dx = p1[0] - p0[0];
                let dy = p1[1] - p0[1];
                let len = dx.hypot(dy);
                if len < 1.0 {
                    continue;
                }
                vectors.segments.push(SdfSegmentDrawCmd {
                    p0,
                    p1,
                    width: stroke,
                    color: straight,
                    clip,
                });
                let head_len = (9.0 * scale).min(len * 0.45).max(3.0);
                let angle = dy.atan2(dx);
                let spread = 0.50f32; // ~28.6 deg
                for sign in [-1.0f32, 1.0] {
                    let a = angle + std::f32::consts::PI + sign * spread;
                    let tip = [p1[0] + a.cos() * head_len, p1[1] + a.sin() * head_len];
                    vectors.segments.push(SdfSegmentDrawCmd {
                        p0: p1,
                        p1: tip,
                        width: stroke,
                        color: straight,
                        clip,
                    });
                }
            }
        }
    }
}

fn make_block_text(
    text: &str,
    rect: Rect,
    role: BlockTypeRole,
    align: TextAlign,
    color: Rgba,
    opacity: f32,
) -> TextItem {
    let policy = RenderingPolicy {
        font_family: Some(role.family),
        font_size_px: Some(role.size),
        font_weight: Some(role.weight),
        text_color: Some(color),
        text_align: Some(align),
        overflow: Some(TextOverflow::Ellipsis),
        margin_px: Some(0.0),
        ..RenderingPolicy::default()
    };
    let mut item = TextItem::from_zone_policy(
        text,
        rect.x,
        rect.y,
        rect.width.max(1.0),
        rect.height.max(1.0),
        &policy,
        1.0,
        opacity,
    );
    item.text = Arc::from(text);
    item.line_height_multiplier = role.multiplier();
    item.clip_pixel_x = rect.x;
    item.clip_pixel_y = rect.y;
    item.clip_bounds_width = rect.width.max(1.0);
    item.clip_bounds_height = rect.height.max(1.0);
    item
}

/// Compute the block content origin `(x_offset, y_offset)` and maximum block
/// height inside a `notification-area` card.
#[allow(clippy::too_many_arguments)]
pub(super) fn notification_blocks_origin_and_budget(
    style: &super::notification_style::NotificationStyle,
    payload: &tze_hud_scene::types::NotificationPayload,
    caption: Option<&str>,
    card_w: f32,
    agent_icon: bool,
    actions_reserve: f32,
    usable_zone_h: f32,
    display_h: f32,
) -> (f32, f32, f32, f32, f32) {
    let icon_shown = agent_icon || style.mark(payload.urgency, agent_icon).is_some();
    let x_off = style.text_left(icon_shown);
    let content_w = (card_w - x_off - style.padding_h).max(1.0);
    let caption_h = style.caption_height(caption);
    let has_title = !payload.title.is_empty();
    let has_body = !payload.text.is_empty();
    let header_text_h = match (has_title, has_body) {
        (true, true) => style.title.line_height + style.body.line_height,
        (true, false) => style.title.line_height,
        (false, true) => style.lone.line_height,
        (false, false) => 0.0,
    };
    let progress_h = style.progress_reserve(payload);
    let gap_after_header = if header_text_h > 0.0 || caption_h > 0.0 || progress_h > 0.0 {
        style.padding_v * 0.5
    } else {
        0.0
    };
    let y_off = style.padding_v + caption_h + header_text_h + progress_h + gap_after_header;
    let max_card_h = usable_zone_h.min((0.55 * display_h).max(1.0)).max(1.0);
    let max_blocks_h = (max_card_h - y_off - actions_reserve - style.padding_v).max(0.0);
    // Reserve top-right `×` dismiss clearance on `blocks[0]` when neither
    // caption, title, nor body occupies the top row.
    let first_right_inset = if !has_title && !has_body && caption_h <= 0.0 {
        style.dismiss_size + style.dismiss_gap
    } else {
        0.0
    };
    (x_off, y_off, content_w, max_blocks_h, first_right_inset)
}

/// Resolve natural image dimensions for a block-card `ZonePublishRecord`
/// strictly from its `ResidentRasterSource`.
pub(super) fn record_image_size(record: &ZonePublishRecord) -> Option<(u32, u32)> {
    record
        .resident_raster
        .as_ref()
        .map(|proof| proof.dimensions())
}

/// Standalone `zone:pip` `BlockCardPayload` content box geometry.
pub(super) fn pip_block_card_inner_box(card: Rect, style: &BlockCardStyle) -> (f32, f32, f32, f32) {
    let x = card.x + style.padding_h;
    let y = card.y + style.padding_v;
    let w = (card.width - 2.0 * style.padding_h).max(1.0);
    let h = (card.height - 2.0 * style.padding_v).max(1.0);
    (x, y, w, h)
}

/// Convenience helper for `TextFitMeasurer::block_card`.
pub(super) fn measure_pip_block_card(
    zone_tokens: &HashMap<String, String>,
    payload: &BlockCardPayload,
    card_w: f32,
    card_h: f32,
    image_size: Option<(u32, u32)>,
    fonts: &mut FontSystem,
) -> Vec<(String, usize)> {
    let style = BlockCardStyle::resolve(zone_tokens);
    let inner_w = (card_w - 2.0 * style.padding_h).max(1.0);
    let inner_h = (card_h - 2.0 * style.padding_v).max(1.0);
    compute_block_layout(
        payload.title.as_deref(),
        &payload.blocks,
        inner_w,
        inner_h,
        &style,
        image_size,
        None,
        0.0,
        fonts,
    )
    .clipped
}

impl super::Compositor {
    /// Emit all block-card backdrops, bar segments, sparklines, `0..1` image
    /// annotations, annotation label pills, and block text strictly into each
    /// zone's own layer (`Content` for `zone:pip`, `Chrome` for
    /// `zone:notification-area`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_block_card_draws(
        &self,
        scene: &tze_hud_scene::graph::SceneGraph,
        sw: f32,
        sh: f32,
        rr_content: &mut Vec<RoundedRectDrawCmd>,
        content_vectors: &mut VectorPrimitiveBatches,
        rr_content_overlay: &mut Vec<RoundedRectDrawCmd>,
        text_content: &mut Vec<TextItem>,
        rr_post: &mut Vec<RoundedRectDrawCmd>,
        chrome_vectors: &mut VectorPrimitiveBatches,
        rr_chrome_overlay: &mut Vec<RoundedRectDrawCmd>,
        text_chrome: &mut Vec<TextItem>,
    ) {
        if !scene.zones_shown() {
            return;
        }
        let now = self.animation_now();
        let simplified =
            self.degradation_policy.level >= tze_hud_scene::DegradationLevel::Simplified;
        for stack in self.zone_stacks(scene) {
            let _tokens = self.tokens_for_stack(&stack);
            let (zone_name, publishes) = (stack.name, &*stack.publishes);
            if publishes.is_empty() {
                continue;
            }
            let Some(zone_def) = scene.zone_registry.zones.get(zone_name) else {
                continue;
            };
            let zone_tokens = self.zone_tokens(zone_name);
            let policy = self.stack_policy(&zone_def.rendering_policy, &stack);
            let policy = policy.as_ref();
            let (x, y, w, h) =
                self.stack_geometry(&stack, &scene.effective_zone_geometry(zone_def), sw, sh);
            let anim_opacity = if simplified {
                1.0
            } else {
                self.zone_animation_states
                    .get(zone_name)
                    .map(|s| s.current_opacity_at(now))
                    .unwrap_or(1.0)
            };
            let ceiling = super::token_colors::zone_opacity_ceiling(zone_name, zone_tokens);
            let block_style = BlockCardStyle::resolve(zone_tokens);

            let (rr_base, vectors, rr_overlay, text_out) = match zone_def.layer_attachment {
                LayerAttachment::Chrome => (
                    &mut *rr_post,
                    &mut *chrome_vectors,
                    &mut *rr_chrome_overlay,
                    &mut *text_chrome,
                ),
                LayerAttachment::Content | LayerAttachment::Background => (
                    &mut *rr_content,
                    &mut *content_vectors,
                    &mut *rr_content_overlay,
                    &mut *text_content,
                ),
            };

            match zone_def.contention_policy {
                tze_hud_scene::types::ContentionPolicy::Stack { .. } => {
                    if !publishes.iter().any(|r| {
                        matches!(
                            &r.content,
                            tze_hud_scene::types::ZoneContent::Notification(n) if !n.blocks.is_empty()
                        )
                    }) {
                        continue;
                    }
                    let layout =
                        self.zone_slot_layout_for_stack(scene, &stack, policy, (y, w, h), sh);
                    let n_style = super::notification_style::NotificationStyle::for_zone(
                        zone_name,
                        zone_tokens,
                        policy,
                    );
                    let usable_h =
                        (super::stack_display_bottom_in(&self.display_layout, &stack, sh) - y)
                            .max(1.0);
                    for (pub_idx, card) in layout.iter_visible(Rect::new(x, y, w, h)) {
                        let record = &publishes[pub_idx];
                        let tze_hud_scene::types::ZoneContent::Notification(payload) =
                            &record.content
                        else {
                            continue;
                        };
                        if payload.blocks.is_empty() {
                            continue;
                        }
                        let pub_opacity = self.pub_opacity_at(zone_name, record, now);
                        let opacity = (anim_opacity * pub_opacity).clamp(0.0, ceiling);
                        let agent_icon = super::icon::parse_notification_icon(&payload.icon)
                            .is_some_and(|id| self.image_texture_cache.contains_key(&id));
                        let actions = self.notification_layouts.borrow_mut().resolve(
                            zone_tokens,
                            zone_name,
                            record,
                            policy,
                            card.width,
                        );
                        let (x_off, y_off, content_w, max_blocks_h, first_right_inset) =
                            notification_blocks_origin_and_budget(
                                &n_style,
                                payload,
                                record.caption.as_deref(),
                                card.width,
                                agent_icon,
                                actions.reserve(),
                                usable_h,
                                sh,
                            );
                        let img_size = record_image_size(record);
                        let cached = self.notification_layouts.borrow_mut().resolve_blocks(
                            zone_tokens,
                            zone_name,
                            record.publication_id,
                            None,
                            &payload.blocks,
                            content_w,
                            max_blocks_h,
                            img_size,
                            Some(tze_hud_scene::blocks::DEFAULT_NOTIFICATION_IMAGE_MAX_HEIGHT_DP),
                            first_right_inset,
                        );
                        let has_image_tex = record
                            .content
                            .image_resource_id()
                            .zip(record.resident_raster.as_ref())
                            .is_some_and(|(id, proof)| {
                                proof.resource_id() == id
                                    && self.resident_image_texture_cache.contains_key(&id)
                            });
                        emit_block_draws(
                            &cached,
                            None,
                            card.x + x_off,
                            card.y + y_off,
                            opacity,
                            simplified,
                            has_image_tex,
                            zone_tokens,
                            &block_style,
                            |c| self.gpu_color(c),
                            rr_base,
                            vectors,
                            rr_overlay,
                            text_out,
                        );
                    }
                }
                tze_hud_scene::types::ContentionPolicy::Replace
                | tze_hud_scene::types::ContentionPolicy::LatestWins
                | tze_hud_scene::types::ContentionPolicy::MergeByKey { .. } => {
                    let latest = &publishes[publishes.len() - 1];
                    let tze_hud_scene::types::ZoneContent::BlockCard(payload) = &latest.content
                    else {
                        continue;
                    };
                    let opacity = anim_opacity.clamp(0.0, ceiling);
                    let card_rect = Rect::new(x, y, w, h);
                    let (ix, iy, iw, ih) = pip_block_card_inner_box(card_rect, &block_style);
                    let img_size = record_image_size(latest);
                    let cached = self.notification_layouts.borrow_mut().resolve_blocks(
                        zone_tokens,
                        zone_name,
                        latest.publication_id,
                        payload.title.as_deref(),
                        &payload.blocks,
                        iw,
                        ih,
                        img_size,
                        None,
                        0.0,
                    );
                    let has_image_tex = payload
                        .image_resource_id()
                        .zip(latest.resident_raster.as_ref())
                        .is_some_and(|(id, proof)| {
                            proof.resource_id() == id
                                && self.resident_image_texture_cache.contains_key(&id)
                        });
                    emit_block_draws(
                        &cached,
                        Some(card_rect),
                        ix,
                        iy,
                        opacity,
                        simplified,
                        has_image_tex,
                        zone_tokens,
                        &block_style,
                        |c| self.gpu_color(c),
                        rr_base,
                        vectors,
                        rr_overlay,
                        text_out,
                    );
                }
            }
        }
    }
}
