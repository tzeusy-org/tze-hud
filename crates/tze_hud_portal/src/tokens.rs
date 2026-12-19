//! Portal visuals resolved from the runtime design-token map.
use tze_hud_config::{
    TimestampGranularity, resolve_portal_tokens,
    tokens::{CANONICAL_TOKENS, DesignTokenMap, parse_color_hex, parse_numeric, px_scale},
};
use tze_hud_scene::Rgba;

#[derive(Clone, Debug, PartialEq)]
pub struct PortalVisualTokens {
    pub frame_background: Rgba,
    pub frame_opacity: f32,
    pub frame_radius_px: f32,
    pub px_scale: f32,
    pub line_height_multiplier: f32,
    pub hint_font_size_px: f32,
    pub muted_text_color: Rgba,
    pub primary_color: Rgba,
    pub primary_container_color: Rgba,
    pub on_primary_container_color: Rgba,
    pub surface_container_low: Rgba,
    pub surface_container_high: Rgba,
    pub outline_variant_color: Rgba,
    pub header_text_color: Rgba,
    pub header_font_size_px: f32,
    pub divider_color: Rgba,
    pub divider_grip_color: Rgba,
    pub content_inset_px: f32,
    pub transcript_background: Rgba,
    pub transcript_text_color: Rgba,
    pub transcript_font_size_px: f32,

    pub transcript_dim_text_color: Rgba,
    pub transcript_dim_background: Rgba,
    pub stale_marker_color: Rgba,
    pub disconnect_badge_color: Rgba,
    pub disconnect_badge_width_px: f32,
    pub unread_indicator_color: Rgba,
    pub unread_divider_color: Rgba,
    pub awaiting_reply_color: Rgba,
    pub empty_state_color: Rgba,
    pub connecting_marker_color: Rgba,
    pub activity_cue_color: Rgba,
    pub streaming_cursor_color: Rgba,

    pub delivery_delivered_color: Rgba,

    pub timestamp_color: Rgba,
    pub timestamp_granularity: TimestampGranularity,

    pub lifecycle_active_color: Rgba,
    pub lifecycle_attached_color: Rgba,
    pub lifecycle_attention_color: Rgba,
    pub lifecycle_inactive_color: Rgba,
    pub lifecycle_accent_width_px: f32,

    pub header_height_px: f32,
    pub section_gap_px: f32,

    pub collapsed_background: Rgba,
    pub collapsed_text_color: Rgba,
    pub collapsed_font_size_px: f32,

    pub composer_background: Rgba,
    pub composer_text_color: Rgba,
    pub composer_font_size_px: f32,
}

impl Default for PortalVisualTokens {
    fn default() -> Self {
        portal_visual_tokens_from_part_tokens(&tze_hud_config::PortalPartTokens::default())
    }
}
fn linear_color(color: &tze_hud_config::tokens::Rgba) -> Rgba {
    let ch = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    Rgba {
        r: ch(color.r),
        g: ch(color.g),
        b: ch(color.b),
        a: color.a,
    }
}

pub fn portal_visual_tokens_from_map(map: &DesignTokenMap) -> PortalVisualTokens {
    let mut t = portal_visual_tokens_from_part_tokens(&resolve_portal_tokens(map));
    let scale = px_scale(map);
    let canon = |k| {
        CANONICAL_TOKENS
            .iter()
            .find(|d| d.key == k)
            .map(|d| d.default_value)
    };
    let num = |k, fb| {
        map.get(k)
            .and_then(|v| parse_numeric(v))
            .filter(|v| v.is_finite() && *v >= 0.0)
            .or_else(|| canon(k).and_then(parse_numeric))
            .unwrap_or(fb)
    };
    let col = |k, fb| {
        map.get(k)
            .and_then(|v| parse_color_hex(v))
            .or_else(|| canon(k).and_then(parse_color_hex))
            .map(|c| linear_color(&c))
            .unwrap_or(fb)
    };
    t.px_scale = scale;
    t.frame_radius_px = num("shape.l", 16.0) * scale;
    t.line_height_multiplier = map
        .get("portal.transcript.line_height_multiplier")
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.4);
    t.hint_font_size_px = num("type.label.m.size", 12.0) * scale;
    t.muted_text_color = col("color.on_surface.variant", t.timestamp_color);
    t.primary_color = col("color.primary", t.awaiting_reply_color);
    t.primary_container_color = col("color.primary.container", t.frame_background);
    t.on_primary_container_color = col("color.on_primary.container", t.header_text_color);
    t.surface_container_low = col("color.surface.container.low", t.transcript_dim_background);
    t.surface_container_high = col("color.surface.container.high", t.frame_background);
    t.outline_variant_color = col("color.outline.variant", t.divider_color);
    t
}

pub fn portal_visual_tokens_from_part_tokens(
    part: &tze_hud_config::PortalPartTokens,
) -> PortalVisualTokens {
    PortalVisualTokens {
        frame_background: linear_color(&part.frame_background),
        frame_opacity: part.frame_opacity,
        frame_radius_px: 16.0,
        px_scale: 1.0,
        line_height_multiplier: 1.4,
        hint_font_size_px: 12.0,
        muted_text_color: linear_color(&part.timestamp_color),
        primary_color: linear_color(&part.awaiting_reply_color),
        primary_container_color: linear_color(&part.frame_background),
        on_primary_container_color: linear_color(&part.header_text_color),
        surface_container_low: linear_color(&part.transcript_dim_background),
        surface_container_high: linear_color(&part.frame_background),
        outline_variant_color: linear_color(&part.divider_color),
        header_text_color: linear_color(&part.header_text_color),
        header_font_size_px: part.header_font_size_px,
        divider_color: linear_color(&part.divider_color),
        divider_grip_color: linear_color(&part.resize_grip_color),
        content_inset_px: part.content_inset_px,
        transcript_background: linear_color(&part.transcript_background),
        transcript_text_color: linear_color(&part.transcript_text_color),
        transcript_font_size_px: part.transcript_font_size_px,
        transcript_dim_text_color: linear_color(&part.transcript_dim_text_color),
        transcript_dim_background: linear_color(&part.transcript_dim_background),
        stale_marker_color: linear_color(&part.stale_marker_color),
        disconnect_badge_color: linear_color(&part.disconnect_badge_color),
        disconnect_badge_width_px: part.disconnect_badge_width_px,
        unread_indicator_color: linear_color(&part.unread_indicator_color),
        unread_divider_color: linear_color(&part.unread_divider_color),
        awaiting_reply_color: linear_color(&part.awaiting_reply_color),
        empty_state_color: linear_color(&part.empty_state_color),
        connecting_marker_color: linear_color(&part.connecting_marker_color),
        activity_cue_color: linear_color(&part.activity_cue_color),
        streaming_cursor_color: linear_color(&part.streaming_cursor_color),
        delivery_delivered_color: linear_color(&part.delivery_delivered_color),
        timestamp_color: linear_color(&part.timestamp_color),
        timestamp_granularity: part.timestamp_granularity,
        lifecycle_active_color: linear_color(&part.lifecycle_active_color),
        lifecycle_attached_color: linear_color(&part.lifecycle_attached_color),
        lifecycle_attention_color: linear_color(&part.lifecycle_attention_color),
        lifecycle_inactive_color: linear_color(&part.lifecycle_inactive_color),
        lifecycle_accent_width_px: part.lifecycle_accent_width_px,
        header_height_px: part.header_height_px,
        section_gap_px: part.section_gap_px,
        collapsed_background: linear_color(&part.collapsed_background),
        collapsed_text_color: linear_color(&part.collapsed_text_color),
        collapsed_font_size_px: part.collapsed_font_size_px,
        composer_background: linear_color(&part.composer_background),
        composer_text_color: linear_color(&part.composer_text_color),
        composer_font_size_px: part.composer_font_size_px,
    }
}
