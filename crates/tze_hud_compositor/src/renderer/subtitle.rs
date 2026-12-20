//! Content-hugging subtitle geometry, shared by text, backdrop and drag bounds.
//! Measure the committed publication's viewport once with the rasterizer's fonts.
//! Reveal frames reuse those bounds, so the pill does not breathe as words appear.
use super::notification_style::{color, number};
use crate::text::{TextItem, apply_opacity_to_color, rgba_to_srgb_u8};
use std::sync::Arc;
use tze_hud_config::tokens::{DesignTokenMap, px_scale};
use tze_hud_scene::types::*;

/// Minimum line capacity before ellipsizing so scaled multi-line captions
/// expand upward instead of clipping against the fixed 0.10*sh zone box.
const MIN_SUBTITLE_LINES: f32 = 3.0;
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SubtitleStyle {
    pub fill: Rgba,
    pub outline: Rgba,
    pub radius: f32,
    pub hairline: f32,
    padding_h: f32,
    padding_v: f32,
    max_width: f32,
    line_height: f32,
    policy: RenderingPolicy,
}
impl SubtitleStyle {
    fn resolve(tokens: &DesignTokenMap, policy: &RenderingPolicy) -> Self {
        let scale = px_scale(tokens);
        let mut fill = color(tokens, "color.surface");
        fill.a *= number(tokens, "opacity.scrim").clamp(0.0, 1.0)
            * number(tokens, "opacity.subtitle").clamp(0.0, 1.0);
        Self {
            fill,
            outline: color(tokens, "color.outline.variant"),
            radius: number(tokens, "shape.l") * scale,
            hairline: number(tokens, "stroke.border.width") * scale,
            padding_h: policy
                .margin_horizontal
                .or(policy.margin_px)
                .unwrap_or_else(|| number(tokens, "space.subtitle.horizontal") * scale),
            padding_v: policy
                .margin_vertical
                .or(policy.margin_px)
                .unwrap_or_else(|| number(tokens, "space.subtitle.vertical") * scale),
            max_width: number(tokens, "size.subtitle.max_width") * scale,
            line_height: number(tokens, "type.caption.display.line_height") * scale,
            policy: policy.clone(),
        }
    }
    /// Paint-only changes do not invalidate shaped extents.
    fn same_metrics(&self, other: &Self) -> bool {
        self.padding_h == other.padding_h
            && self.padding_v == other.padding_v
            && self.max_width == other.max_width
            && self.line_height == other.line_height
            && self.policy.font_size_px == other.policy.font_size_px
            && self.policy.font_family == other.policy.font_family
            && self.policy.font_weight == other.policy.font_weight
            && self.policy.stream_tail_anchored == other.policy.stream_tail_anchored
    }
    fn text_item(
        &self,
        text: &str,
        bounds: Rect,
        opacity: f32,
        tokens: &DesignTokenMap,
    ) -> TextItem {
        let scale = px_scale(tokens);
        let size = self
            .policy
            .font_size_px
            .unwrap_or_else(|| number(tokens, "type.caption.display.size") * scale)
            .max(f32::EPSILON);
        let outline_width = self
            .policy
            .outline_width
            .unwrap_or_else(|| number(tokens, "stroke.subtitle.text") * scale);
        let outline = self
            .policy
            .outline_color
            .unwrap_or_else(|| color(tokens, "color.subtitle.outline"));
        TextItem {
            text: Arc::from(text),
            pixel_x: bounds.x,
            pixel_y: bounds.y,
            bounds_width: bounds.width,
            bounds_height: bounds.height,
            clip_pixel_x: bounds.x,
            clip_pixel_y: bounds.y,
            clip_bounds_width: bounds.width,
            clip_bounds_height: bounds.height,
            font_size_px: size,
            font_family: self
                .policy
                .font_family
                .unwrap_or(FontFamily::SystemSansSerif),
            font_weight: self
                .policy
                .font_weight
                .unwrap_or_else(|| number(tokens, "type.caption.display.weight") as u16)
                .clamp(100, 900),
            color: apply_opacity_to_color(
                rgba_to_srgb_u8(
                    self.policy
                        .text_color
                        .unwrap_or_else(|| color(tokens, "color.on_surface")),
                ),
                opacity,
            ),
            alignment: self.policy.text_align.unwrap_or(TextAlign::Center),
            overflow: self.policy.overflow.unwrap_or(TextOverflow::Ellipsis),
            outline_color: (outline_width > 0.0)
                .then(|| apply_opacity_to_color(rgba_to_srgb_u8(outline), opacity)),
            outline_width: (outline_width > 0.0).then_some(outline_width),
            opacity,
            color_runs: Box::default(),
            styled_runs: Box::default(),
            line_height_multiplier: self.line_height.max(f32::EPSILON) / size,
            viewport: if self.policy.stream_tail_anchored == Some(true) {
                crate::overflow::TruncationViewport::TailAnchored
            } else {
                crate::overflow::TruncationViewport::HeadAnchored
            },
            prose_measure: None,
        }
    }
}
#[derive(Clone, Debug)]
pub(super) struct SubtitleLayout {
    pub rect: Rect,
    pub content: Rect,
    pub style: SubtitleStyle,
}
impl SubtitleLayout {
    pub(super) fn text_item(&self, text: &str, opacity: f32, tokens: &DesignTokenMap) -> TextItem {
        self.style.text_item(text, self.content, opacity, tokens)
    }
}
#[derive(PartialEq)]
struct Inputs {
    text: String,
    zone: Rect,
    display_top: f32,
    style: SubtitleStyle,
}
pub(super) struct SubtitleLayoutCache {
    entry: Option<(Inputs, SubtitleLayout, bool)>,
    max_input_bytes: usize,
    pub(super) shapes: u64,
}
impl Default for SubtitleLayoutCache {
    fn default() -> Self {
        Self {
            entry: None,
            max_input_bytes: crate::overflow::DEFAULT_MAX_TRUNCATION_INPUT_BYTES,
            shapes: 0,
        }
    }
}
impl SubtitleLayoutCache {
    pub(super) fn set_max_input_bytes(&mut self, bytes: usize) {
        if self.max_input_bytes != bytes {
            self.max_input_bytes = bytes;
            self.invalidate();
        }
    }
    pub(super) fn invalidate(&mut self) {
        self.entry = None;
    }
    fn resolve(
        &mut self,
        text: &str,
        (zone, display_top): (Rect, f32),
        tokens: &DesignTokenMap,
        policy: &RenderingPolicy,
        fonts: &mut glyphon::FontSystem,
        actual: bool,
    ) -> SubtitleLayout {
        let style = SubtitleStyle::resolve(tokens, policy);
        if let Some((previous, layout, from_actual)) = &self.entry
            && previous.text == text
            && previous.zone == zone
            && previous.display_top == display_top
            && previous.style.same_metrics(&style)
            && (!actual || *from_actual)
        {
            let mut layout = layout.clone();
            layout.style = style;
            return layout;
        }
        let outer_width = if style.max_width > 0.0 {
            zone.width.min(style.max_width)
        } else {
            zone.width
        };
        let zone_bottom = zone.y + zone.height;
        let max_pill_h = (zone_bottom - display_top).max(zone.height).max(0.0);
        let pad_h = style.padding_h.min(outer_width.max(0.0) * 0.5);
        let pad_v = style.padding_v.min(max_pill_h * 0.5);
        let cap = (outer_width - pad_h * 2.0).max(f32::EPSILON);
        let line = style.line_height.max(f32::EPSILON);
        let max_text_h = (max_pill_h - pad_v * 2.0).max(0.0);
        let zone_lines = ((zone.height - pad_v * 2.0) / line).floor();
        let max_lines = zone_lines.max(MIN_SUBTITLE_LINES);
        let available = (max_lines * line)
            .min((max_text_h / line).floor().max(1.0) * line)
            .min(max_text_h);
        let item = style.text_item(
            text,
            Rect::new(0.0, 0.0, cap, available.max(line)),
            1.0,
            tokens,
        );
        let measured = crate::overflow::viewport_adjacent_input(
            text,
            available.max(line),
            line,
            item.viewport,
            self.max_input_bytes,
            crate::overflow::TRUNCATION_OVERSCAN_LINES,
        );
        let natural = crate::text::single_line_width(
            fonts,
            measured,
            item.font_size_px,
            item.font_family,
            item.font_weight,
        );
        let width = natural.ceil().min(cap).max(f32::EPSILON);
        let mut buffer =
            glyphon::Buffer::new(fonts, glyphon::Metrics::new(item.font_size_px, line));
        buffer.set_size(fonts, Some(width), None);
        buffer.set_wrap(fonts, crate::text::WRAPPED_TEXT_WRAP);
        let family = match item.font_family {
            FontFamily::SystemSansSerif => glyphon::Family::SansSerif,
            FontFamily::SystemMonospace => glyphon::Family::Monospace,
            FontFamily::SystemSerif => glyphon::Family::Serif,
        };
        buffer.set_text(
            fonts,
            measured,
            glyphon::Attrs::new()
                .family(family)
                .weight(glyphon::Weight(item.font_weight)),
            glyphon::Shaping::Advanced,
        );
        buffer.shape_until_scroll(fonts, false);
        self.shapes += 2;
        let height = (buffer.layout_runs().count().max(1) as f32 * line).min(available);
        let pill_h = height + pad_v * 2.0;
        let pill_y = (zone_bottom - pill_h).max(display_top);
        let rect = Rect::new(
            zone.x + (zone.width - width - pad_h * 2.0) * 0.5,
            pill_y,
            width + pad_h * 2.0,
            pill_h,
        );
        let layout = SubtitleLayout {
            rect,
            content: Rect::new(rect.x + pad_h, rect.y + pad_v, width, height),
            style,
        };
        self.entry = Some((
            Inputs {
                text: text.to_owned(),
                zone,
                display_top,
                style: layout.style.clone(),
            },
            layout.clone(),
            actual,
        ));
        layout
    }
}
impl super::Compositor {
    fn subtitle_display_top(&self) -> f32 {
        self.display_layout
            .zone_display_rect("subtitle")
            .map_or(0.0, |r| r.y)
    }
    pub(super) fn subtitle_layout(
        &self,
        name: &str,
        text: &str,
        policy: &RenderingPolicy,
        zone: Rect,
    ) -> Option<SubtitleLayout> {
        if name != "subtitle" || text.is_empty() || zone.width <= 0.0 || zone.height <= 0.0 {
            return None;
        }
        let display_top = self.subtitle_display_top();
        let tokens = self.zone_tokens(name);
        let style = SubtitleStyle::resolve(tokens, policy);
        if let Some((previous, layout, _)) = &self.subtitle_layouts.borrow().entry
            && previous.text == text
            && previous.zone == zone
            && previous.display_top == display_top
            && previous.style.same_metrics(&style)
        {
            let mut layout = layout.clone();
            layout.style = style;
            return Some(layout);
        }
        let mut fonts = self.notification_layouts.borrow_mut();
        Some(self.subtitle_layouts.borrow_mut().resolve(
            text,
            (zone, display_top),
            tokens,
            policy,
            fonts.fallback_fonts(tokens),
            false,
        ))
    }
    pub(super) fn prime_subtitle_layout(
        &mut self,
        scene: &tze_hud_scene::graph::SceneGraph,
        sw: f32,
        sh: f32,
    ) {
        let Some(zone) = scene.zone_registry.zones.get("subtitle") else {
            self.subtitle_layouts.borrow_mut().invalidate();
            return;
        };
        let record = scene
            .shown_zone_publishes()
            .find(|(name, _)| name.as_str() == "subtitle")
            .and_then(|(_, records)| records.last());
        let Some(ZoneContent::StreamText(text)) = record.map(|r| &r.content) else {
            self.subtitle_layouts.borrow_mut().invalidate();
            return;
        };
        if text.is_empty() {
            self.subtitle_layouts.borrow_mut().invalidate();
            return;
        }
        let (x, y, w, h) =
            self.zone_geometry("subtitle", &scene.effective_zone_geometry(zone), sw, sh);
        let display_top = self.subtitle_display_top();
        let tokens = tze_hud_config::tokens::for_zone(&self.token_map, "subtitle");
        if let Some(rasterizer) = self.text_rasterizer.as_mut() {
            self.subtitle_layouts.borrow_mut().resolve(
                text,
                (Rect::new(x, y, w, h), display_top),
                &tokens,
                &zone.rendering_policy,
                rasterizer.font_system_mut(),
                true,
            );
        }
    }
}

impl super::Compositor {
    pub(super) fn subtitle_backdrop_cmd(
        &self,
        pill: &SubtitleLayout,
        opacity: f32,
    ) -> crate::pipeline::RoundedRectDrawCmd {
        let mut fill = pill.style.fill;
        fill.a *= opacity;
        let mut outline = pill.style.outline;
        outline.a *= opacity;
        crate::pipeline::RoundedRectDrawCmd {
            x: pill.rect.x,
            y: pill.rect.y,
            width: pill.rect.width,
            height: pill.rect.height,
            radius: pill
                .style
                .radius
                .min(pill.rect.width * 0.5)
                .min(pill.rect.height * 0.5),
            color: self.gpu_color(fill),
            border: (pill.style.hairline > 0.0).then(|| crate::pipeline::RoundedRectBorder {
                width: pill.style.hairline,
                color: self.gpu_color(outline),
            }),
            clip: None,
        }
    }
}
