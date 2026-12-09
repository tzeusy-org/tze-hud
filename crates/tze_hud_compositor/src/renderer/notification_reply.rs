use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Mutex as StdMutex},
};

use tze_hud_scene::{
    FontFamily, Rect, RenderingPolicy, SceneId, TextAlign, TextOverflow,
    graph::{SceneGraph, overlay::NotificationReplyView},
};

use super::{
    Compositor,
    notification_layout::NotificationLayoutCache,
    notification_style::{NotificationStyle, TextRole, dp, number},
    tile_render::composer_draft_base_color,
    token_colors::{ComposerOverlayTokens, resolve_composer_overlay_tokens, srgb_to_linear},
};
use crate::pipeline::RoundedRectDrawCmd;
use crate::text::{StyledRunItem, TextItem};

pub(crate) const NOTIFICATION_REPLY_MAX_VISIBLE_ROWS: usize = 4;

#[derive(Clone, Debug)]
pub struct NotificationReplyLayoutSnapshot {
    pub publication_id: SceneId,
    pub field: Rect,
    pub content_inset_px: f32,
    pub line_height: f32,
    pub visible_rows: usize,
    pub raw_layout: tze_hud_input::ComposerVisualLayout,
}

pub type NotificationReplyVisualLayoutHandle =
    Arc<StdMutex<Option<NotificationReplyLayoutSnapshot>>>;

pub(super) struct ReplyStyle {
    pub(super) chrome: ComposerOverlayTokens,
    pub(super) text: TextRole,
    pub(super) font_family: FontFamily,
    pub(super) scroll_thumb_width: f32,
    pub(super) scroll_thumb_inset: f32,
    pub(super) scroll_thumb_opacity: f32,
}

pub(super) fn reply_style(
    zone_name: &str,
    tokens: &HashMap<String, String>,
    policy: &RenderingPolicy,
) -> ReplyStyle {
    let inset = dp(tokens, "stroke.border.width");
    ReplyStyle {
        chrome: resolve_composer_overlay_tokens(tokens),
        text: NotificationStyle::for_zone(zone_name, tokens, policy).body,
        font_family: policy.font_family.unwrap_or(FontFamily::SystemSansSerif),
        scroll_thumb_width: dp(tokens, "focus.ring.width").max(inset),
        scroll_thumb_inset: inset,
        scroll_thumb_opacity: number(tokens, "opacity.drag.hover").clamp(0.0, 1.0),
    }
}

pub(super) fn displayed_reply(
    draft: &NotificationReplyView,
    preedit: Option<&(String, Option<(usize, usize)>)>,
) -> (String, usize, usize, Option<Range<usize>>) {
    let Some((pre, cur)) = preedit.filter(|(t, _)| !t.is_empty()) else {
        return (
            draft.text.clone(),
            draft.cursor_byte,
            draft.selection_anchor,
            None,
        );
    };
    let mut at = draft.cursor_byte.min(draft.text.len());
    while !draft.text.is_char_boundary(at) {
        at -= 1;
    }
    let mut text = draft.text.clone();
    text.insert_str(at, pre);
    let len = pre.len();
    let mut caret = cur.map_or(len, |(begin, _)| begin.min(len));
    while !pre.is_char_boundary(caret) {
        caret -= 1;
    }
    (text, at + caret, at + caret, Some(at..at + len))
}

pub(super) struct ReplyLayoutGeometry {
    pub(super) clip: Rect,
    pub(super) total_rows: usize,
    pub(super) visible_rows: usize,
    pub(super) first_visible_row: usize,
    text: String,
    selection: Option<(usize, usize)>,
    pub(super) caret: Option<Rect>,
    preedit_underlines: Vec<Rect>,
    pub(super) scroll_thumb: Option<Rect>,
}

pub(super) fn resolve_reply_geometry(
    cache: &mut NotificationLayoutCache,
    scene: &SceneGraph,
    zone_name: &str,
    tokens: &HashMap<String, String>,
    policy: &RenderingPolicy,
    field: Rect,
    draft: &NotificationReplyView,
) -> (ReplyStyle, ReplyLayoutGeometry) {
    let style = reply_style(zone_name, tokens, policy);
    let inset = style.chrome.content_inset_px;
    let line_height = style.text.line_height.max(1.0);
    let clip = Rect::new(
        field.x + inset,
        field.y + inset,
        (field.width - inset * 2.0).max(1.0),
        (field.height - inset * 2.0).max(1.0),
    );
    let visible_rows = ((clip.height / line_height) + 0.01).floor().max(1.0) as usize;
    let (text, cursor_byte, selection_anchor, preedit_range) =
        displayed_reply(draft, scene.overlay.notification_reply_preedit.as_ref());
    let last_scroll = cache.last_reply_scroll_row;
    let (total_rows, first_row, max_first, caret_row, caret_x, preedit_underlines) = {
        let layout = cache.reply_layout(tokens, &text, clip.width, &style, None);
        let total_rows = layout.lines.len().max(1);
        let caret_row = layout.line_of(cursor_byte).unwrap_or(0);
        let caret_x = layout.x_at_cursor(cursor_byte);
        let max_first = total_rows.saturating_sub(visible_rows);
        let keep = |r: usize| {
            if caret_row < r {
                caret_row
            } else if caret_row >= r + visible_rows {
                caret_row + 1 - visible_rows
            } else {
                r
            }
        };
        let mut first_row = match scene.overlay.notification_reply_scroll_row {
            Some(row) => row.min(max_first),
            None => keep(last_scroll.min(max_first)),
        };
        if preedit_range.is_some() {
            first_row = keep(first_row);
        }
        let underlines = preedit_range.as_ref().map_or_else(Vec::new, |range| {
            let thick = style.chrome.caret_width_px.max(1.0);
            let u_top = ((line_height + style.text.size) * 0.5)
                .min(line_height - thick)
                .max(0.0);
            layout
                .lines
                .iter()
                .enumerate()
                .skip(first_row)
                .take(visible_rows)
                .filter_map(|(idx, row)| {
                    let (s, e) = (range.start.max(row.start_byte), range.end.min(row.end_byte));
                    let (x0, x1) = (s < e).then(|| (row.x_at_byte(s), row.x_at_byte(e)))?;
                    let left = (x0.is_finite() && x1.is_finite() && x1 > x0)
                        .then(|| (clip.x + x0).clamp(clip.x, clip.x + clip.width))?;
                    let right = (clip.x + x1).clamp(left, clip.x + clip.width);
                    (right > left).then(|| {
                        Rect::new(
                            left,
                            clip.y + (idx - first_row) as f32 * line_height + u_top,
                            right - left,
                            thick,
                        )
                    })
                })
                .collect()
        });
        (
            total_rows, first_row, max_first, caret_row, caret_x, underlines,
        )
    };
    cache.last_reply_scroll_row = first_row;
    let caret_w = style.chrome.caret_width_px.min(clip.width);
    let caret = (caret_row >= first_row && caret_row < first_row + visible_rows).then(|| {
        Rect::new(
            (clip.x + caret_x).clamp(clip.x, clip.x + (clip.width - caret_w).max(0.0)),
            clip.y + (caret_row - first_row) as f32 * line_height,
            caret_w,
            line_height.min(clip.height),
        )
    });
    let scroll_thumb = (total_rows > visible_rows && max_first > 0).then(|| {
        let w = style.scroll_thumb_width;
        let h = (clip.height * (visible_rows as f32 / total_rows as f32))
            .max(line_height * 0.5)
            .min(clip.height);
        Rect::new(
            (field.x + field.width - style.scroll_thumb_inset - w).max(field.x),
            clip.y + (clip.height - h) * (first_row as f32 / max_first as f32),
            w,
            h,
        )
    });
    let (start, end) = (
        cursor_byte.min(selection_anchor),
        cursor_byte.max(selection_anchor),
    );
    let geom = ReplyLayoutGeometry {
        clip,
        total_rows,
        visible_rows,
        first_visible_row: first_row,
        text,
        selection: (start < end).then_some((start, end)),
        caret,
        preedit_underlines,
        scroll_thumb,
    };
    (style, geom)
}

pub(super) fn layout_snapshot(
    cache: &mut NotificationLayoutCache,
    tokens: &HashMap<String, String>,
    draft: &NotificationReplyView,
    field: Rect,
    style: &ReplyStyle,
    geom: &ReplyLayoutGeometry,
) -> NotificationReplyLayoutSnapshot {
    let line_height = style.text.line_height.max(1.0);
    let mut raw_layout = cache
        .reply_layout(tokens, &draft.text, geom.clip.width, style, None)
        .clone();
    raw_layout.input_box = Some(tze_hud_input::ComposerInputBoxGeometry {
        box_top: 0.0,
        box_height: field.height,
        row0_top: style.chrome.content_inset_px - geom.first_visible_row as f32 * line_height,
        line_height,
        first_visible_row: geom.first_visible_row,
        visible_rows: geom.visible_rows,
    });
    NotificationReplyLayoutSnapshot {
        publication_id: draft.publication_id,
        field,
        content_inset_px: style.chrome.content_inset_px,
        line_height,
        visible_rows: geom.visible_rows,
        raw_layout,
    }
}

impl ReplyLayoutGeometry {
    pub(super) fn text_item(
        &self,
        draft: &NotificationReplyView,
        style: &ReplyStyle,
        opacity: f32,
    ) -> TextItem {
        let line_height = style.text.line_height.max(1.0);
        let styled_runs: Box<[StyledRunItem]> = match self.selection {
            Some((start_byte, end_byte)) => Box::new([StyledRunItem {
                start_byte,
                end_byte,
                weight: None,
                italic: false,
                monospace: false,
                color: None,
                background_color: Some(style.chrome.selection_bg),
                size_scale: None,
                fill_line_width: true,
            }]),
            None => Box::new([]),
        };
        TextItem {
            text: Arc::from(self.text.as_str()),
            pixel_x: self.clip.x,
            pixel_y: self.clip.y - self.first_visible_row as f32 * line_height,
            bounds_width: self.clip.width,
            bounds_height: (self.total_rows as f32 * line_height).max(self.clip.height),
            clip_pixel_x: self.clip.x,
            clip_pixel_y: self.clip.y,
            clip_bounds_width: self.clip.width,
            clip_bounds_height: self.clip.height,
            font_size_px: style.text.size,
            font_family: style.font_family,
            font_weight: style.text.weight,
            color: composer_draft_base_color(&style.chrome, draft.at_capacity, false),
            alignment: TextAlign::Start,
            overflow: TextOverflow::Clip,
            outline_color: None,
            outline_width: None,
            opacity,
            color_runs: Box::new([]),
            styled_runs,
            line_height_multiplier: style.text.multiplier(),
            viewport: crate::overflow::TruncationViewport::HeadAnchored,
        }
    }
}

impl Compositor {
    pub(super) fn reply_field_commands(
        &self,
        field: Rect,
        geometry: &ReplyLayoutGeometry,
        style: &ReplyStyle,
        opacity: f32,
    ) -> Vec<RoundedRectDrawCmd> {
        let linear = |v: u8| srgb_to_linear(f32::from(v) / 255.0);
        let rgba = |[r, g, b, a]: [u8; 4], alpha: f32| {
            [
                linear(r),
                linear(g),
                linear(b),
                f32::from(a) / 255.0 * alpha * opacity,
            ]
        };
        let cmd = |rect: Rect, color, radius| RoundedRectDrawCmd {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            color: self.gpu_color_raw(color),
            radius,
            border: None,
            clip: None,
        };
        let c = &style.chrome;
        let mut cmds = Vec::with_capacity(3 + geometry.preedit_underlines.len());
        cmds.push(cmd(field, [c.bg_r, c.bg_g, c.bg_b, c.bg_a * opacity], 0.0));
        for &u in &geometry.preedit_underlines {
            cmds.push(cmd(u, rgba(c.preedit_underline_color, 1.0), 0.0));
        }
        if let Some(caret) = geometry.caret {
            cmds.push(cmd(caret, rgba(c.caret_color, 1.0), 0.0));
        }
        if let Some(thumb) = geometry.scroll_thumb {
            cmds.push(cmd(
                thumb,
                rgba(c.caret_color, style.scroll_thumb_opacity),
                thumb.width * 0.5,
            ));
        }
        cmds
    }
}
