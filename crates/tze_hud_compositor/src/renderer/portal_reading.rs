//! Portal OUTPUT reading decoration (hud-ljhku.2): selection highlight and
//! link underline behind the transcript glyphs, plus the code copy button and
//! the link-target hint on the scroll-affordance layer above them.
//!
//! The runtime owns the state ([`PortalReadingDecor`]); geometry comes from
//! the shaped document the compositor already published. Every color is a
//! design token; a decoration change repaints but never reshapes.

use std::sync::Arc;

use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::{FontFamily, PortalPartKind, Rect, Rgba, TextAlign, TextOverflow, Tile};
use tze_hud_scene::{LinkFeedbackState, PortalDocumentLayout, PortalReadingDecor, SceneId};

use super::Compositor;
use super::token_colors::{
    resolve_composer_overlay_tokens, resolve_jump_to_latest_tokens, resolve_token_color,
    srgb_to_linear,
};
use crate::pipeline::{RectVertex, RoundedRectBorder, RoundedRectDrawCmd};
use crate::text::TextItem;

/// Token-resolved reading colors, all linear.
pub(crate) struct PortalReadingTokens {
    /// `portal.transcript.selection_color`, else the composer selection color.
    pub selection: Rgba,
    /// `portal.transcript.link_color`, else `color.link.text`, else the transcript text.
    pub link: Rgba,
    /// `portal.focus_ring.color` for a keyboard-focused copy button.
    pub focus: Option<Rgba>,
}

pub(crate) fn resolve_portal_reading_tokens(
    map: &std::collections::HashMap<String, String>,
) -> PortalReadingTokens {
    let linear = |c: tze_hud_config::tokens::Rgba| Rgba {
        r: srgb_to_linear(c.r),
        g: srgb_to_linear(c.g),
        b: srgb_to_linear(c.b),
        a: c.a,
    };
    let selection = resolve_token_color(
        map,
        tze_hud_config::portal_tokens::PORTAL_TOKEN_TRANSCRIPT_SELECTION_COLOR,
    )
    .unwrap_or_else(|| {
        let [r, g, b, a] = resolve_composer_overlay_tokens(map).selection_bg;
        Rgba {
            r: srgb_to_linear(f32::from(r) / 255.0),
            g: srgb_to_linear(f32::from(g) / 255.0),
            b: srgb_to_linear(f32::from(b) / 255.0),
            a: f32::from(a) / 255.0,
        }
    });
    let link = resolve_token_color(map, "portal.transcript.link_color")
        .or_else(|| resolve_token_color(map, "color.link.text"))
        .unwrap_or_else(|| {
            linear(tze_hud_config::resolve_portal_tokens(map).transcript_text_color)
        });
    PortalReadingTokens {
        selection,
        link,
        focus: resolve_token_color(map, "portal.focus_ring.color"),
    }
}

/// The OUTPUT layout `node_id` was shaped into, when it carries decoration.
fn decorated(
    scene: &SceneGraph,
    tile: SceneId,
    node_id: Option<SceneId>,
) -> Option<(&PortalReadingDecor, &PortalDocumentLayout)> {
    let decor = scene.overlay.portal_reading.get(&tile)?;
    let layout = scene
        .overlay
        .portal_document_layouts
        .get(&(tile, PortalPartKind::Transcript))
        .filter(|l| node_id.is_none_or(|id| l.node_id == id))?;
    Some((decor, layout))
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let (r, btm) = (
        (a.x + a.width).min(b.x + b.width),
        (a.y + a.height).min(b.y + b.height),
    );
    (r > x && btm > y).then(|| Rect::new(x, y, r - x, btm - y))
}

/// Underline thickness for a document line height (a ratio, not a pixel value).
pub(crate) fn underline_thickness(line_height: f32) -> f32 {
    (line_height / 16.0).round().max(1.0)
}

impl Compositor {
    /// Screen rectangles and colors of `tile`'s selection highlight and link
    /// underline, clipped to the OUTPUT viewport, at the text's scroll offset.
    fn portal_reading_rects(
        &self,
        tile: &Tile,
        node_id: Option<SceneId>,
        scene: &SceneGraph,
        scroll_y: f32,
    ) -> Vec<(Rect, Rgba)> {
        let Some((decor, layout)) = decorated(scene, tile.id, node_id) else {
            return Vec::new();
        };
        let tokens = resolve_portal_reading_tokens(&self.token_map);
        let view = Rect::new(
            tile.bounds.x + layout.viewport.x,
            tile.bounds.y + layout.viewport.y,
            layout.viewport.width,
            layout.viewport.height,
        );
        let place = |r: Rect| Rect::new(view.x + r.x, view.y + r.y - scroll_y, r.width, r.height);
        let mut out = Vec::new();
        if let Some((start, end)) = decor.selection {
            out.extend(
                layout
                    .range_rects(start, end)
                    .into_iter()
                    .filter_map(|r| intersect(place(r), view))
                    .map(|r| (r, tokens.selection)),
            );
        }
        if let Some((start, end)) = decor.link {
            let t = underline_thickness(layout.line_height);
            out.extend(
                layout
                    .range_rects(start, end)
                    .into_iter()
                    .map(place)
                    .filter_map(|r| intersect(Rect::new(r.x, r.y + r.height - t, r.width, t), view))
                    .map(|r| (r, tokens.link)),
            );
        }
        out
    }

    /// Degraded (flat) path: selection and underline quads for OUTPUT node
    /// `node_id`, after its flat backdrop and behind its glyphs.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_portal_reading_quads(
        &self,
        tile: &Tile,
        node_id: SceneId,
        scene: &SceneGraph,
        scroll_y: f32,
        opacity: f32,
        sw: f32,
        sh: f32,
        vertices: &mut Vec<RectVertex>,
    ) {
        if self.degradation_policy.level < tze_hud_scene::DegradationLevel::Simplified {
            return; // drawn by `collect_portal_reading_rects` above the rounded panes
        }
        for (rect, color) in self.portal_reading_rects(tile, Some(node_id), scene, scroll_y) {
            let color = self.gpu_color(Rgba {
                a: color.a * opacity,
                ..color
            });
            Self::append_clipped_rect_vertices(tile, rect, sw, sh, color, vertices);
        }
    }

    /// Selection, link underline, and focused-link ring as content rounded rects.
    pub(super) fn collect_portal_reading_rects(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        scroll_y: f32,
        opacity: f32,
        cmds: &mut Vec<RoundedRectDrawCmd>,
    ) {
        for (rect, color) in self.portal_reading_rects(tile, None, scene, scroll_y) {
            cmds.push(RoundedRectDrawCmd {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                radius: 0.0,
                color: self.gpu_color(Rgba {
                    a: color.a * opacity,
                    ..color
                }),
                border: None,
                clip: None,
            });
        }
        if let Some((decor, layout)) = decorated(scene, tile.id, None)
            && decor.link_focused
            && let Some((start, end)) = decor.link
            && let Some(mut focus) = resolve_portal_reading_tokens(&self.token_map).focus
        {
            focus.a *= opacity;
            let view = Rect::new(
                tile.bounds.x + layout.viewport.x,
                tile.bounds.y + layout.viewport.y,
                layout.viewport.width,
                layout.viewport.height,
            );
            let ring_w = super::token_colors::resolve_focus_ring_tokens(&self.token_map).width_px;
            for r in layout.range_rects(start, end) {
                let placed = Rect::new(view.x + r.x, view.y + r.y - scroll_y, r.width, r.height);
                if let Some(hit) = intersect(placed, view) {
                    let pad = ring_w.max(1.0);
                    let rx = (hit.x - pad).max(view.x);
                    let ry = (hit.y - pad * 0.5).max(view.y);
                    let rw = (hit.x + hit.width + pad).min(view.x + view.width) - rx;
                    let rh = (hit.y + hit.height + pad * 0.5).min(view.y + view.height) - ry;
                    if rw > 0.0 && rh > 0.0 {
                        cmds.push(self.border_only_cmd(
                            Rect::new(rx, ry, rw, rh),
                            pad,
                            ring_w,
                            focus,
                        ));
                    }
                }
            }
        }
    }

    /// Copy button, fenced-code language badge, and link hint pills above OUTPUT text.
    pub(super) fn collect_portal_reading_affordances(
        &mut self,
        tile: &Tile,
        scene: &SceneGraph,
        rects: &mut Vec<RoundedRectDrawCmd>,
        items: &mut Vec<TextItem>,
    ) {
        let pill = resolve_jump_to_latest_tokens(&self.token_map);
        let reading = resolve_portal_reading_tokens(&self.token_map);
        let scale = tze_hud_config::tokens::px_scale(&self.token_map);
        let shape_s = super::token_colors::scaled_token_f32(&self.token_map, "shape.s", 6.0);
        let hairline =
            super::token_colors::scaled_token_f32(&self.token_map, "stroke.border.width", 1.0)
                .max(1.0);
        let outline = resolve_token_color(&self.token_map, "color.outline");
        let opacity = self.tile_effective_opacity(tile, scene);
        let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let text_color = [pill.text_r, pill.text_g, pill.text_b, pill.text_a].map(to_u8);
        let role_u8 = |key, fb| {
            resolve_token_color(&self.token_map, key).map_or(fb, crate::text::rgba_to_srgb_u8)
        };
        let success_color = role_u8("color.success", text_color);
        let error_color = role_u8("color.error", text_color);
        let muted_color = role_u8("color.on_surface.variant", text_color);
        let font_size_px = pill.text_size_px.max(1.0);
        let line_height_multiplier =
            crate::markdown::MarkdownTokens::default().line_height_multiplier;
        let pad_x = (font_size_px * 0.6).max(6.0 * scale);
        let fill = self.gpu_color_raw([
            pill.color_r,
            pill.color_g,
            pill.color_b,
            pill.color_a * opacity,
        ]);
        let focus_gpu = reading.focus.map(|mut c| {
            c.a *= opacity;
            self.gpu_color(c)
        });
        let outline_gpu = outline.map(|mut c| {
            c.a *= opacity;
            self.gpu_color(c)
        });
        let scroll_y = self.display_tile_scroll_offset(scene, tile.id).1;
        let has_rasterizer = self.text_rasterizer.is_some();
        let mut measure = |label: &str| -> Option<f32> {
            self.text_rasterizer.as_mut().map(|tr| {
                tr.measure_single_line(label, font_size_px, FontFamily::SystemSansSerif, 400)
            })
        };
        let make_text = |bounds: Rect,
                         label: &str,
                         size: f32,
                         font_family: FontFamily,
                         color: [u8; 4],
                         alignment: TextAlign,
                         overflow: TextOverflow| TextItem {
            text: Arc::from(label),
            pixel_x: bounds.x,
            pixel_y: bounds.y + ((bounds.height - size * line_height_multiplier) / 2.0).max(0.0),
            bounds_width: bounds.width.max(1.0),
            bounds_height: bounds.height.max(1.0),
            clip_pixel_x: bounds.x,
            clip_pixel_y: bounds.y,
            clip_bounds_width: bounds.width.max(1.0),
            clip_bounds_height: bounds.height.max(1.0),
            font_size_px: size,
            font_family,
            font_weight: 400,
            color,
            alignment,
            overflow,
            outline_color: None,
            outline_width: None,
            opacity,
            color_runs: Box::new([]),
            styled_runs: Box::new([]),
            line_height_multiplier,
            viewport: crate::overflow::TruncationViewport::HeadAnchored,
            prose_measure: None,
        };
        let mut push_pill = |bounds: Rect, label: &str, color: [u8; 4], focused: bool| {
            let border = if focused {
                focus_gpu.map(|color| RoundedRectBorder {
                    width: underline_thickness(bounds.height) * 2.0,
                    color,
                })
            } else {
                outline_gpu.map(|color| RoundedRectBorder {
                    width: hairline,
                    color,
                })
            };
            rects.push(RoundedRectDrawCmd {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
                radius: shape_s.min(bounds.height * 0.5),
                color: fill,
                border,
                clip: None,
            });
            if has_rasterizer {
                items.push(make_text(
                    bounds,
                    label,
                    font_size_px,
                    FontFamily::SystemSansSerif,
                    color,
                    TextAlign::Center,
                    TextOverflow::Ellipsis,
                ));
            }
        };
        if let Some((tip_tile, tip_text, tab_rect)) = &scene.overlay.drawer_tooltip
            && *tip_tile == tile.id
        {
            let h = (font_size_px * line_height_multiplier + 6.0 * scale).max(20.0 * scale);
            let w = measure(tip_text)
                .map_or(tab_rect.width, |tw| tw + pad_x * 2.0)
                .min(tile.bounds.width.max(1.0));
            let x = tab_rect
                .x
                .min(tile.bounds.x + tile.bounds.width - w)
                .max(tile.bounds.x);
            let y = tab_rect.y + tab_rect.height + 2.0 * scale;
            push_pill(Rect::new(x, y, w, h), tip_text, text_color, false);
        }
        let Some((decor, layout)) = decorated(scene, tile.id, None) else {
            return;
        };
        let decor = decor.clone();
        let layout_view = layout.viewport;
        let lang_badges: Vec<(String, Rect)> = layout
            .reading
            .code_blocks
            .iter()
            .enumerate()
            .filter_map(|(i, &(start, end))| {
                let lang = layout.reading.code_langs.get(i)?.as_ref()?;
                let first = layout.rows.iter().rposition(|(b, _)| *b <= start)?;
                let last = layout
                    .rows
                    .iter()
                    .rposition(|(b, _)| *b <= end.saturating_sub(1).max(start))
                    .unwrap_or(first);
                let top = layout.rows[first].1 - scroll_y;
                let bottom = layout.row_bottom(last) - scroll_y;
                let h = (layout_view.height - top).min(layout.line_height.max(1.0));
                if bottom <= 0.0 || top >= layout_view.height || top < 0.0 || h <= 0.0 {
                    return None;
                }
                let copy_w = decor
                    .copy_button
                    .as_ref()
                    .filter(|b| b.block == i)
                    .map_or(0.0, |b| b.bounds.width + 6.0);
                Some((
                    lang.to_string(),
                    Rect::new(
                        layout_view.x,
                        layout_view.y + top,
                        (layout_view.width - copy_w).max(0.0),
                        h,
                    ),
                ))
            })
            .collect();
        let at = |r: Rect| Rect::new(tile.bounds.x + r.x, tile.bounds.y + r.y, r.width, r.height);
        if let Some(button) = &decor.copy_button {
            let (label, color) = if button.failed {
                ("Copy failed", error_color)
            } else if button.copied {
                ("Copied", success_color)
            } else {
                ("Copy", text_color)
            };
            let mut b = at(button.bounds);
            if let Some(tw) = measure(label) {
                let need = (tw + pad_x * 2.0).min(layout_view.width.max(1.0));
                if need > b.width {
                    b.x = (b.x + b.width - need).max(tile.bounds.x + layout_view.x);
                    b.width = need;
                }
            }
            push_pill(b, label, color, button.focused);
        }
        if let Some((host, anchor)) = &decor.hint {
            let (label, color) = match decor.hint_feedback {
                Some(LinkFeedbackState::Failed) => (LinkFeedbackState::Failed.label(), error_color),
                Some(state) => (state.label(), text_color),
                None => (host.as_str(), text_color),
            };
            let mut b = at(*anchor);
            if let Some(tw) = measure(label) {
                let w = (tw + pad_x * 2.0).min(layout_view.width.max(1.0));
                let max_x = tile.bounds.x + layout_view.x + layout_view.width - w;
                b.width = w;
                if b.x > max_x {
                    b.x = max_x.max(tile.bounds.x);
                }
            }
            push_pill(b, label, color, false);
        }
        if has_rasterizer {
            for (lang, slot) in lang_badges {
                let Some(tw) = measure(&lang) else { continue };
                let w = (tw + pad_x).min(slot.width);
                if w < font_size_px {
                    continue;
                }
                let b = at(Rect::new(slot.x + slot.width - w, slot.y, w, slot.height));
                items.push(make_text(
                    b,
                    &lang,
                    (font_size_px * 0.85).max(1.0),
                    FontFamily::SystemMonospace,
                    muted_color,
                    TextAlign::End,
                    TextOverflow::Clip,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_selection_defaults_to_the_composer_selection_color() {
        let mut map = std::collections::HashMap::new();
        let default = resolve_portal_reading_tokens(&map).selection;
        map.insert("portal.composer.selection_color".into(), "#FF000080".into());
        let composer = resolve_portal_reading_tokens(&map).selection;
        assert!(composer.r > 0.9 && composer.g < 0.01 && (composer.a - 0.5).abs() < 0.01);
        assert!(default.b > default.r, "calm blue default");
        map.insert("portal.transcript.selection_color".into(), "#00FF00".into());
        let own = resolve_portal_reading_tokens(&map).selection;
        assert!(own.g > 0.9 && own.r < 0.01, "the transcript key wins");
    }

    #[test]
    fn link_underline_uses_the_link_token_then_text_color() {
        let mut map = std::collections::HashMap::new();
        map.insert("portal.transcript.link_color".into(), "#0000FF".into());
        let link = resolve_portal_reading_tokens(&map).link;
        assert!(link.b > 0.9 && link.r < 0.01);
        map.clear();
        assert!(resolve_portal_reading_tokens(&map).link.a > 0.0);
        assert_eq!(underline_thickness(20.0), 1.0);
        assert_eq!(underline_thickness(40.0), 3.0);
    }
}
