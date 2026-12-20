//! Tile and node rendering methods for the compositor.
//!
//! ## Methods in this file
//!
//! - `effective_tile_z_order` — effective sort key for a tile, with drag boost.
//! - `effective_tile_opacity` — effective opacity for a tile, with drag boost.
//! - `sort_tiles_with_drag_boost` — re-sort tiles by effective z-order.
//! - `tile_background_color` — background fill color for a tile from design tokens.
//! - `render_composer_overlay` — geometry for the local composer echo overlay.
//! - `tile_contains_composer_node` — search tile subtree for a composer HitRegion.
//! - `node_tree_contains` — depth-first search for a node in a subtree.
//! - `collect_composer_text_item` — build a TextItem for the composer draft text.
//! - `render_node` — render a node and its children within a tile.

use std::sync::Arc;

use glyphon::FontSystem;
use tze_hud_config::tokens::DesignTokenMap;
use tze_hud_input::{DRAG_OPACITY_BOOST, DRAG_Z_ORDER_BOOST};
use tze_hud_scene::DegradationLevel;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::*;

use super::text::TILE_TEXT_OPACITY_EPSILON;
use super::token_colors::{resolve_jump_to_latest_tokens, resolve_scroll_indicator_tokens};
use crate::pipeline::{RectVertex, RoundedRectClip, RoundedRectDrawCmd, rect_vertices};
use crate::text::TextItem;

use super::draw_cmds::{TexturedDrawCmd, compute_fit_mode};
use super::image_cache::{
    ComposerLayout, caret_visible_at, composer_region_fit_lines, composer_scroll_offset,
    composer_vertical_line_offset, composer_visible_line_count,
};
use super::token_colors::{
    ComposerOverlayTokens, ComposerVerticalAnchor, TILE_BG_DEFAULT, TILE_BG_STATIC_IMAGE,
    TILE_BG_TEXT_MARKDOWN, linear_to_srgb, resolve_composer_overlay_tokens,
    resolve_focus_ring_tokens, resolve_hit_region_tint, resolve_section_gap_px,
    resolve_tile_bg_token, resolve_tile_close_tokens, resolve_tile_spacing_tokens, srgb_to_linear,
    tile_close_button_bounds,
};
#[cfg(test)]
use super::token_colors::{resolve_disconnect_badge_tokens, resolve_resize_grip_tokens};
use super::{Compositor, CompositorDegradationPolicy, LocalComposerState};

pub(super) fn hit_region_tint(
    region: &HitRegionNode,
    node_id: SceneId,
    scene: &SceneGraph,
    tokens: &DesignTokenMap,
) -> Option<[f32; 4]> {
    let state = scene.hit_region_states.get(&node_id)?;
    let (local, color, opacity) = if state.pressed {
        (
            region.local_style.pressed_tint,
            "tile.hit_region.pressed.color",
            "tile.hit_region.pressed.opacity",
        )
    } else if state.hovered {
        (
            region.local_style.hover_tint,
            "tile.hit_region.hover.color",
            "tile.hit_region.hover.opacity",
        )
    } else {
        return None;
    };
    let tint = local.unwrap_or_else(|| resolve_hit_region_tint(tokens, color, opacity));
    // A transparent replace quad would erase the pixels beneath it.
    (tint.a != 0.0).then_some(tint.to_array())
}

// (moved to unit_tests below)

pub(super) fn composer_backdrop_color(
    scene: &SceneGraph,
    tile_id: SceneId,
    bounds: Rect,
    backdrop: Rgba,
    tokens: &DesignTokenMap,
) -> Option<Rgba> {
    // A transparent pane has no coverage to tint. In Simplified mode its
    // rounded fill is skipped; adding a zero-alpha REPLACE quad erases the root.
    if backdrop.a == 0.0 {
        return None;
    }
    let node_id = *scene.overlay.tile_composer_nodes.get(&tile_id)?;
    let NodeData::HitRegion(region) = &scene.nodes.get(&node_id)?.data else {
        return None;
    };
    if region.bounds != bounds {
        return None;
    }
    let tint = hit_region_tint(region, node_id, scene, tokens)?;
    // Tint the existing pane before its ordinary fade/alpha conversion. An
    // additional overlay changes coverage and can escape the pane's z-order.
    Some(Rgba {
        r: backdrop.r * (1.0 - tint[3]) + tint[0] * tint[3],
        g: backdrop.g * (1.0 - tint[3]) + tint[1] * tint[3],
        b: backdrop.b * (1.0 - tint[3]) + tint[2] * tint[3],
        a: backdrop.a,
    })
}

/// Apply the DisableTransparency degradation rule without changing visibility.
///
/// Level 3 makes every *visible* tile opaque, but zero remains the semantic
/// signal for a hidden/minimized tile (and for the zero endpoint of a portal
/// transition). Turning zero into one would resurrect content the scene graph
/// deliberately removed from the frame.
#[inline]
pub(super) fn degradation_tile_opacity(opacity: f32, level: DegradationLevel) -> f32 {
    if level >= DegradationLevel::Simplified && opacity > 0.0 {
        1.0
    } else {
        opacity
    }
}

// The composer's content inset (historically the `COMPOSER_TEXT_MARGIN = 6.0`
// literal) is now token-driven: it resolves from the shared
// `portal.spacing.content_inset_px` token into
// [`ComposerOverlayTokens::content_inset_px`] and is threaded through
// the composer geometry (`composer_input_box`, the caret-follow window, the draft
// `pixel_x`/clip) so no spacing literal survives in
// the composer render path. The token defaults to 6.0, reproducing the prior
// spacing exactly (no visual regression). This is caret-follow-geometry-sensitive:
// the caret x-origin is `region.x + content_inset`, so the inset and the caret
// stay in lockstep.

/// Compute divider rectangles for transcript turn separators.
/// Uses shaped `PortalDocumentLayout::rows` when available so wrapped prose
/// above a break never causes upward drift; falls back to newline counting.
#[cfg(test)]
pub(super) fn transcript_separator_rects(
    plain: &str,
    breaks: &[usize],
    origin_x: f32,
    origin_y: f32,
    width: f32,
    line_height: f32,
    thickness: f32,
) -> Vec<Rect> {
    transcript_separator_rects_shaped(
        plain,
        breaks,
        origin_x,
        origin_y,
        width,
        line_height,
        thickness,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn clip_markdown_decorations(
    parsed: &crate::markdown::ParsedMarkdown,
    ox: f32,
    oy: f32,
    width: f32,
    line_height: f32,
    viewport: Rect,
    shaped: Option<&tze_hud_scene::PortalDocumentLayout>,
    code_spec: Option<(f32, f32, [f32; 4])>,
    sep_spec: Option<(f32, [f32; 4])>,
) -> Vec<(Rect, [f32; 4])> {
    let mut out = Vec::new();
    let clip = |r| clip_rect_to_viewport(r, viewport);
    if let Some((mx, py, color)) = code_spec {
        let rs = transcript_code_panel_rects(
            parsed.plain_text.as_ref(),
            &parsed.code_panels,
            ox,
            oy,
            width,
            line_height,
            mx,
            py,
            shaped,
        );
        out.extend(rs.into_iter().filter_map(clip).map(|c| (c, color)));
    }
    if let Some((th, color)) = sep_spec {
        let rs = transcript_separator_rects_shaped(
            parsed.plain_text.as_ref(),
            &parsed.thematic_breaks,
            ox,
            oy,
            width,
            line_height,
            th,
            shaped,
        );
        out.extend(rs.into_iter().filter_map(clip).map(|c| (c, color)));
    }
    out
}

pub(super) fn clip_rect_to_viewport(r: Rect, v: Rect) -> Option<Rect> {
    let x0 = r.x.max(v.x);
    let y0 = r.y.max(v.y);
    let x1 = (r.x + r.width).min(v.x + v.width);
    let y1 = (r.y + r.height).min(v.y + v.height);
    (x1 > x0 && y1 > y0).then_some(Rect::new(x0, y0, x1 - x0, y1 - y0))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn transcript_separator_rects_shaped(
    plain: &str,
    breaks: &[usize],
    origin_x: f32,
    origin_y: f32,
    width: f32,
    line_height: f32,
    thickness: f32,
    layout: Option<&tze_hud_scene::PortalDocumentLayout>,
) -> Vec<Rect> {
    let w = width.max(0.0);
    if w <= 0.0 || thickness <= 0.0 {
        return Vec::new();
    }
    let mut rects = Vec::with_capacity(breaks.len());
    for &offset in breaks {
        let clamped = offset.min(plain.len());
        let center_y =
            if let Some(l) = layout.filter(|l| *l.content == *plain && !l.rows.is_empty()) {
                let row = l.rows.iter().rposition(|(b, _)| *b <= clamped).unwrap_or(0);
                (l.rows[row].1 + l.row_bottom(row)) * 0.5
            } else {
                let lines_before = plain[..clamped].chars().filter(|&c| c == '\n').count();
                (lines_before as f32 + 0.5) * line_height
            };
        rects.push(Rect::new(
            origin_x,
            origin_y + center_y - thickness * 0.5,
            w,
            thickness,
        ));
    }
    rects
}

#[allow(clippy::too_many_arguments)]
pub(super) fn transcript_code_panel_rects(
    plain: &str,
    panels: &[crate::markdown::CodePanelSpan],
    origin_x: f32,
    origin_y: f32,
    width: f32,
    line_height: f32,
    margin_x: f32,
    pad_y: f32,
    layout: Option<&tze_hud_scene::PortalDocumentLayout>,
) -> Vec<Rect> {
    let panel_w = (width - margin_x * 2.0).max(0.0);
    if panel_w <= 0.0 {
        return Vec::new();
    }
    let shaped = layout.filter(|l| *l.content == *plain && !l.rows.is_empty());
    let mut rects = Vec::new();
    for panel in panels {
        if !matches!(panel.kind, crate::markdown::CodePanelKind::Block) {
            continue;
        }
        let s = panel.start_byte.min(plain.len());
        let e = panel.end_byte.min(plain.len());
        if s >= e || !plain.is_char_boundary(s) || !plain.is_char_boundary(e) {
            continue;
        }
        let (y_off, h) = if let Some(l) = shaped {
            let first = l.rows.iter().rposition(|(b, _)| *b <= s).unwrap_or(0);
            let last_byte = plain[s..e]
                .strip_suffix('\n')
                .map_or(e, |t| s + t.len())
                .saturating_sub(1)
                .max(s);
            let last = l
                .rows
                .iter()
                .rposition(|(b, _)| *b <= last_byte)
                .unwrap_or(first);
            let top = l.rows[first].1 - pad_y;
            let bottom = l.row_bottom(last) + pad_y;
            (top, (bottom - top).max(0.0))
        } else {
            let before = plain[..s].chars().filter(|&c| c == '\n').count();
            let lines = plain[s..e].lines().count().max(1);
            (
                before as f32 * line_height - pad_y,
                lines as f32 * line_height + pad_y * 2.0,
            )
        };
        if h > 0.0 {
            rects.push(Rect::new(origin_x + margin_x, origin_y + y_off, panel_w, h));
        }
    }
    rects
}

/// Resolve the sRGB-u8 base color for the composer draft line (placeholder > at-capacity > normal).
pub(super) fn composer_draft_base_color(
    tokens: &ComposerOverlayTokens,
    at_capacity: bool,
    is_placeholder: bool,
) -> [u8; 4] {
    // Convert linear-sRGB floats -> sRGB u8 for TextItem (matches rgba_to_srgb_u8
    // in text.rs: RGB channels go through the sRGB transfer curve; alpha is linear).
    let to_srgb_u8 = |v: f32| (linear_to_srgb(v.clamp(0.0, 1.0)) * 255.0 + 0.5) as u8;
    let to_alpha_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    if is_placeholder {
        tokens.placeholder_color
    } else if at_capacity {
        [
            to_srgb_u8(tokens.at_capacity_r),
            to_srgb_u8(tokens.at_capacity_g),
            to_srgb_u8(tokens.at_capacity_b),
            to_alpha_u8(tokens.at_capacity_a),
        ]
    } else {
        [
            to_srgb_u8(tokens.text_r),
            to_srgb_u8(tokens.text_g),
            to_srgb_u8(tokens.text_b),
            to_alpha_u8(tokens.text_a),
        ]
    }
}

impl Compositor {
    /// Install the complete runtime-selected policy for the next frame.
    pub fn set_degradation_policy(&mut self, policy: CompositorDegradationPolicy) {
        let texture_policy_changed = (self.degradation_policy.level < DegradationLevel::Simplified)
            != (policy.level < DegradationLevel::Simplified)
            || self.degradation_policy.texture_quality_threshold_px
                != policy.texture_quality_threshold_px
            || self.degradation_policy.texture_scale_factor != policy.texture_scale_factor;
        if texture_policy_changed {
            self.image_texture_cache.clear();
            self.evict_unused_resident_image_textures(&std::collections::HashSet::new());
        }
        if self.degradation_policy != policy {
            self.invalidate_prepared_encode_cache();
        }
        self.degradation_level = policy.level;
        self.degradation_policy = policy;
    }

    /// Visible tiles for this frame: the active tab minus the classes the
    /// owner hid (`SceneGraph::tile_shown`). Degradation never hides tiles.
    pub(super) fn policy_visible_tiles<'a>(&self, scene: &'a SceneGraph) -> Vec<&'a Tile> {
        let mut tiles = scene.visible_tiles();
        if scene.owner_hidden().any() || !scene.overlay.parked_portals.is_empty() {
            tiles.retain(|t| scene.tile_shown(t));
        }
        tiles
    }

    pub(super) fn rendered_tile_opacity(&self, tile: &Tile, scene: &SceneGraph) -> f32 {
        degradation_tile_opacity(
            Self::effective_tile_opacity(tile, scene),
            self.degradation_policy.level,
        )
    }

    /// Whether flat geometry must bypass alpha blending for this frame.
    ///
    /// Overlay composition always writes RGBA directly. Level 3 and above use
    /// the same no-blend path to implement the degradation ladder's
    /// DisableTransparency contract.
    pub(super) fn use_opaque_rect_pipeline(&self) -> bool {
        self.overlay_mode || self.degradation_policy.level >= DegradationLevel::Simplified
    }

    // ─── Drag-boost helpers ───────────────────────────────────────────────────

    /// A portal's visible frame owns its border; contained members sharing its
    /// lease move in front together without changing their relative z-order.
    /// The remote shield is not contained, and an ordinary tile boosts only itself.
    fn tile_has_drag_boost(tile: &Tile, scene: &SceneGraph) -> bool {
        if scene.is_drag_active(tile.id) {
            return true;
        }
        scene.overlay.drag_active_elements.iter().any(|id| {
            let Some(frame) = scene.tiles.get(id) else {
                return false;
            };
            let contains = |candidate: &Tile| {
                candidate.lease_id == frame.lease_id
                    && candidate.bounds.x >= frame.bounds.x - 1.0
                    && candidate.bounds.y >= frame.bounds.y - 1.0
                    && candidate.bounds.x + candidate.bounds.width
                        <= frame.bounds.x + frame.bounds.width + 1.0
                    && candidate.bounds.y + candidate.bounds.height
                        <= frame.bounds.y + frame.bounds.height + 1.0
            };
            contains(tile)
                && (scene
                    .overlay
                    .portal_surfaces
                    .get(id)
                    .is_some_and(|surface| {
                        surface
                            .parts
                            .iter()
                            .any(|part| part.kind == tze_hud_scene::PortalPartKind::Header)
                    })
                    || scene
                        .overlay
                        .tile_scroll_configs
                        .keys()
                        .any(|id| scene.tiles.get(id).is_some_and(contains)))
        })
    }

    /// Saturating drag boost preserves the original scene z-order fields.
    pub(super) fn effective_tile_z_order(tile: &Tile, scene: &SceneGraph) -> u32 {
        if Self::tile_has_drag_boost(tile, scene) {
            tile.z_order.saturating_add(DRAG_Z_ORDER_BOOST)
        } else {
            tile.z_order
        }
    }

    /// Return the effective opacity for a tile, applying `DRAG_OPACITY_BOOST`
    /// (clamped to 1.0) when the tile is in the `Activated` drag phase.
    ///
    /// `DRAG_OPACITY_BOOST` is currently 1.0 (no visible change), but is applied
    /// faithfully so future changes to the constant take effect without a code
    /// change in the compositor.
    ///
    /// Per `tze_hud_input::drag::DRAG_OPACITY_BOOST`.
    pub(super) fn effective_tile_opacity(tile: &Tile, scene: &SceneGraph) -> f32 {
        if scene.is_drag_active(tile.id) {
            (tile.opacity * DRAG_OPACITY_BOOST).min(1.0)
        } else {
            tile.opacity
        }
    }

    /// Re-sort a slice of tile references by effective z-order (back to front),
    /// applying `DRAG_Z_ORDER_BOOST` to the dragged tile or portal cohort.
    ///
    /// This does not mutate the scene; it returns a new owned `Vec<&Tile>` with
    /// the drag-boosted ordering.  The original `z_order` fields are unchanged.
    pub(super) fn sort_tiles_with_drag_boost<'a>(
        tiles: Vec<&'a Tile>,
        scene: &SceneGraph,
    ) -> Vec<&'a Tile> {
        let mut sorted = tiles;
        if scene.overlay.drag_active_elements.is_empty() {
            sorted.sort_by_key(|tile| tile.z_order);
        } else {
            // Resolve each member's cohort once, rather than on every comparison.
            sorted.sort_by_cached_key(|tile| Self::effective_tile_z_order(tile, scene));
        }
        sorted
    }

    pub(super) fn clip_rect_to_tile(tile: &Tile, rect: Rect) -> Option<Rect> {
        let left = rect.x.max(tile.bounds.x);
        let top = rect.y.max(tile.bounds.y);
        let right = (rect.x + rect.width).min(tile.bounds.x + tile.bounds.width);
        let bottom = (rect.y + rect.height).min(tile.bounds.y + tile.bounds.height);
        if right <= left || bottom <= top {
            return None;
        }
        Some(Rect::new(left, top, right - left, bottom - top))
    }

    pub(super) fn append_clipped_rect_vertices(
        tile: &Tile,
        rect: Rect,
        sw: f32,
        sh: f32,
        color: [f32; 4],
        vertices: &mut Vec<RectVertex>,
    ) {
        let Some(clipped) = Self::clip_rect_to_tile(tile, rect) else {
            return;
        };
        vertices.extend_from_slice(&rect_vertices(
            clipped.x,
            clipped.y,
            clipped.width,
            clipped.height,
            sw,
            sh,
            color,
        ));
    }

    /// Four edge rectangles forming a `width`-px focus ring stroked *inside* the
    /// edges of `region` (top, bottom, left, right).
    ///
    /// Drawing inward (rather than outward) keeps the ring within the focused
    /// region's own bounds, so it never bleeds past the owning tile and is
    /// clipped consistently with the region it decorates. The width is clamped to
    /// half the smaller dimension so a thin region cannot produce inverted rects.
    /// Returns empty edges (zero-size rects are dropped by
    /// `append_clipped_rect_vertices`) when `region` has no area.
    fn focus_ring_edge_rects(region: Rect, width: f32) -> [Rect; 4] {
        let w = width
            .max(0.0)
            .min(region.width / 2.0)
            .min(region.height / 2.0);
        if w <= 0.0 || region.width <= 0.0 || region.height <= 0.0 {
            return [Rect::new(0.0, 0.0, 0.0, 0.0); 4];
        }
        [
            // Top edge.
            Rect::new(region.x, region.y, region.width, w),
            // Bottom edge.
            Rect::new(region.x, region.y + region.height - w, region.width, w),
            // Left edge.
            Rect::new(region.x, region.y, w, region.height),
            // Right edge.
            Rect::new(region.x + region.width - w, region.y, w, region.height),
        ]
    }

    /// Emit the keyboard focus ring for the current focus owner into `vertices`,
    /// for the chrome-layer pass drawn above all agent content.
    ///
    /// Reads the runtime-plumbed [`focus_ring::FocusRingOwner`] (drained into
    /// `self.focus_ring_owner`). Draws nothing when focus is cleared, on a
    /// non-active tab, or the owning tile is gone. The ring covers BOTH owner
    /// kinds a keyboard user can land on:
    /// - **node** focus → a ring around the node's display-space bounds (with the
    ///   tile's scroll offset applied so it tracks the visibly-rendered node);
    /// - **tile-level** focus (a non-passthrough tile with no focusable nodes) →
    ///   a ring around the whole tile.
    ///
    /// Token-driven color/width; clipped to the owning tile so a scrolled-off
    /// node's ring never bleeds outside the portal. Overlay-safe (same
    /// `gpu_color_raw` flat-rect path as the hover/press tints).
    pub(super) fn append_focus_ring_vertices(
        &self,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        if scene.overlay.notification_focus.is_some() {
            return;
        }
        let Some(owner) = self.focus_ring_owner else {
            return;
        };
        // Only the active tab's focus draws a ring (focus is per-tab).
        if scene.active_tab != Some(owner.tab_id) {
            return;
        }
        let Some(tile) = scene.tiles.get(&owner.tile_id) else {
            return;
        };

        let region = match owner.node_id {
            Some(node_id) => {
                let Some(node) = scene.nodes.get(&node_id) else {
                    return;
                };
                let NodeData::HitRegion(hr) = &node.data else {
                    return;
                };
                let (scroll_x, scroll_y) = scene.node_document_scroll_offset(
                    tile.id,
                    node_id,
                    self.display_tile_scroll_offset(scene, owner.tile_id),
                );
                Rect::new(
                    tile.bounds.x + hr.bounds.x - scroll_x,
                    tile.bounds.y + hr.bounds.y - scroll_y,
                    hr.bounds.width,
                    hr.bounds.height,
                )
            }
            None => tile.bounds,
        };

        let ring = resolve_focus_ring_tokens(&self.token_map);
        let ring_color = self.gpu_color_raw(ring.color);
        for edge in Self::focus_ring_edge_rects(region, ring.width_px) {
            Self::append_clipped_rect_vertices(tile, edge, sw, sh, ring_color, vertices);
        }
    }

    /// Emit the composer caret as a thin, token-styled, ZERO-WIDTH-RELATIVE
    /// vertical quad into `vertices`, for the chrome-layer pass drawn above the
    /// composer draft text — the SAME layer/primitive as the keyboard focus ring
    /// (`append_focus_ring_vertices`, immediately above).
    ///
    /// Emit the focused composer caret quad on the chrome layer.
    pub(super) fn append_composer_caret_vertices(
        &self,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        if scene.overlay.notification_focus.is_some() {
            return;
        }
        let Some(ref cs) = self.local_composer else {
            return;
        };
        let has_selection = cs.selection_anchor != cs.cursor_byte;
        if !has_selection
            && !caret_visible_at(
                self.composer_caret_blink_start.elapsed(),
                self.composer_caret_blink,
            )
        {
            return;
        }

        let Some(tile) = Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene)
            .into_iter()
            .find(|t| Self::composer_region_bounds(t, scene, cs.node_id).is_some())
        else {
            return;
        };
        let Some(region) = Self::composer_region_bounds(tile, scene, cs.node_id) else {
            return;
        };

        let tokens = resolve_composer_overlay_tokens(&self.token_map);
        let font_size_px = self.composer_font(tokens.font_size_px, tile.id, scene);
        let line_height_multiplier =
            crate::markdown::MarkdownTokens::default().line_height_multiplier;
        let layout = self.composer_layout;
        let anchor = self.composer_anchor(tile.id, scene, tokens.anchor);
        let input_box = Self::composer_input_box(
            region,
            font_size_px,
            line_height_multiplier,
            layout.visible_lines,
            anchor,
            tokens.content_inset_px,
        );
        let line_height = (font_size_px * line_height_multiplier).max(1.0);
        let content_inset = tokens.content_inset_px;

        let (caret_x, caret_y, caret_h) = if cs.text.is_empty() {
            let h = if layout.wrap {
                line_height
            } else {
                (input_box.height - content_inset * 2.0).max(1.0)
            };
            (0.0, 0.0, h)
        } else if layout.wrap {
            let Ok(guard) = self.composer_visual_layout.lock() else {
                return;
            };
            let Some(visual) = guard.as_ref() else {
                return;
            };
            if visual.text_len != cs.text.len() {
                return;
            }
            let cursor = cs.cursor_byte.min(cs.text.len());
            let Some(line_idx) = visual.line_of(cursor) else {
                return;
            };
            let x = visual.x_at_cursor(cursor);
            let y = (line_idx as f32) * line_height - layout.vscroll_px;
            (x, y, line_height)
        } else {
            let x = layout.caret_x - layout.h_scroll_px;
            let one_line = (input_box.height - content_inset * 2.0).max(1.0);
            (x, 0.0, one_line)
        };

        if !caret_x.is_finite() || !caret_y.is_finite() {
            return;
        }

        let caret_width = tokens.caret_width_px.max(0.5);
        let rect = Rect::new(
            input_box.x + content_inset + caret_x,
            input_box.y + content_inset + caret_y,
            caret_width,
            caret_h,
        );
        let opacity = self.tile_effective_opacity(tile, scene);
        let [cr, cg, cb, ca] = tokens.caret_color;
        let to_linear_u8 = |v: u8| srgb_to_linear(v as f32 / 255.0);
        let caret_color = self.gpu_color_raw([
            to_linear_u8(cr),
            to_linear_u8(cg),
            to_linear_u8(cb),
            (ca as f32 / 255.0) * opacity,
        ]);
        Self::append_clipped_rect_vertices(tile, rect, sw, sh, caret_color, vertices);
    }

    /// Underline the IME composition spliced in at the caret (hud-ljhku.13).
    ///
    /// The preedit is part of the drawn draft text
    /// ([`LocalComposerState::with_preedit_applied`]), so its glyph geometry is
    /// in the same published [`tze_hud_input::ComposerVisualLayout`] the caret
    /// uses (both profiles publish one). One quad per visual row the preedit
    /// spans, `caret_width_px` thick, at the bottom of the font box inside the
    /// line box, in `portal.composer.preedit_underline_color`. Not blink-gated.
    ///
    /// [`LocalComposerState::with_preedit_applied`]: super::LocalComposerState::with_preedit_applied
    pub(super) fn append_composer_preedit_underline_vertices(
        &self,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        if scene.overlay.notification_focus.is_some() {
            return;
        }
        let Some(cs) = self.local_composer.as_ref() else {
            return;
        };
        let Some(range) = cs.preedit_range.clone() else {
            return;
        };
        let Some(tile) = Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene)
            .into_iter()
            .find(|t| Self::composer_region_bounds(t, scene, cs.node_id).is_some())
        else {
            return;
        };
        let Some(region) = Self::composer_region_bounds(tile, scene, cs.node_id) else {
            return;
        };
        let tokens = resolve_composer_overlay_tokens(&self.token_map);
        let font_size_px = self.composer_font(tokens.font_size_px, tile.id, scene);
        let line_height_multiplier =
            crate::markdown::MarkdownTokens::default().line_height_multiplier;
        let layout = self.composer_layout;
        let anchor = self.composer_anchor(tile.id, scene, tokens.anchor);
        let input_box = Self::composer_input_box(
            region,
            font_size_px,
            line_height_multiplier,
            layout.visible_lines,
            anchor,
            tokens.content_inset_px,
        );
        let line_height = (font_size_px * line_height_multiplier).max(1.0);
        let Ok(guard) = self.composer_visual_layout.lock() else {
            return;
        };
        let Some(visual) = guard.as_ref() else {
            return;
        };
        if visual.text_len != cs.text.len() {
            return;
        }
        let thickness = tokens.caret_width_px.max(1.0);
        // Text sits centred in its line box: the font box ends half the
        // leading above the line's bottom.
        let underline_top = ((line_height + font_size_px) * 0.5).min(line_height - thickness);
        let (scroll_x, scroll_y) = if layout.wrap {
            (0.0, layout.vscroll_px)
        } else {
            (layout.h_scroll_px, 0.0)
        };
        let opacity = self.tile_effective_opacity(tile, scene);
        let [r, g, b, a] = tokens.preedit_underline_color;
        let to_linear_u8 = |v: u8| srgb_to_linear(v as f32 / 255.0);
        let color = self.gpu_color_raw([
            to_linear_u8(r),
            to_linear_u8(g),
            to_linear_u8(b),
            (a as f32 / 255.0) * opacity,
        ]);
        let origin_x = input_box.x + tokens.content_inset_px - scroll_x;
        let origin_y = input_box.y + tokens.content_inset_px - scroll_y;
        for (row_idx, row) in visual.lines.iter().enumerate() {
            let start = range.start.max(row.start_byte);
            let end = range.end.min(row.end_byte);
            if start >= end {
                continue;
            }
            let (x0, x1) = (row.x_at_byte(start), row.x_at_byte(end));
            if !(x0.is_finite() && x1.is_finite()) || x1 <= x0 {
                continue;
            }
            let rect = Rect::new(
                origin_x + x0,
                origin_y + row_idx as f32 * line_height + underline_top,
                x1 - x0,
                thickness,
            );
            Self::append_clipped_rect_vertices(tile, rect, sw, sh, color, vertices);
        }
    }

    /// Six triangular dot rects for a `size_px` corner resize grip (mirrored by `(left, top)`).
    pub(super) fn resize_grip_dot_rects(
        region: Rect,
        size_px: f32,
        (left, top): (bool, bool),
    ) -> [Rect; 6] {
        let empty = [Rect::new(0.0, 0.0, 0.0, 0.0); 6];
        if !size_px.is_finite() || size_px <= 0.0 || region.width <= 0.0 || region.height <= 0.0 {
            return empty;
        }
        // Anchor the grip square at the requested corner of the region.
        let grip_x = if left {
            region.x
        } else {
            region.x + region.width - size_px
        };
        let grip_y = if top {
            region.y
        } else {
            region.y + region.height - size_px
        };
        let cell = size_px / 3.0;
        // Dot square inset within its cell (half the cell, centred).
        let dot = cell * 0.5;
        let dot_off = (cell - dot) * 0.5;

        // Lower-right triangle cells (col + row >= 2) of the 3×3 grid, in a
        // fixed order so the emitted quads are deterministic for tests.
        const CELLS: [(u8, u8); 6] = [(2, 0), (1, 1), (2, 1), (0, 2), (1, 2), (2, 2)];
        let mut rects = empty;
        for (i, (col, row)) in CELLS.iter().enumerate() {
            // Mirror each axis toward a left or top corner.
            let col = if left { 2 - col } else { *col };
            let row = if top { 2 - row } else { *row };
            let cell_x = grip_x + f32::from(col) * cell;
            let cell_y = grip_y + f32::from(row) * cell;
            rects[i] = Rect::new(cell_x + dot_off, cell_y + dot_off, dot, dot);
        }
        rects
    }

    /// Emit the bottom-right portal resize-grip dot mark on visible scrollable tiles.
    pub(super) fn append_tile_resize_grip_vertices(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        grip: &super::token_colors::ResizeGripTokens,
        colors: ([f32; 4], [f32; 4]),
        vertices: &mut Vec<RectVertex>,
        surface: (f32, f32),
    ) {
        // Only portal (scrollable) tiles are resizable.
        if grip.size_px <= 0.0 || scene.tile_scroll_config(tile.id).is_none() {
            return;
        }
        let color = if self.resize_grip_hover == Some(tile.id) {
            colors.1
        } else {
            colors.0
        };
        for dot in Self::resize_grip_dot_rects(tile.bounds, grip.size_px, (false, false)) {
            Self::append_clipped_rect_vertices(tile, dot, surface.0, surface.1, color, vertices);
        }
    }

    #[cfg(test)]
    pub(super) fn append_resize_grip_vertices(
        &self,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        let grip = resolve_resize_grip_tokens(&self.token_map);
        if grip.size_px <= 0.0 {
            return;
        }
        // Resolve both tints once; the per-tile hover slot selects between them.
        let colors = (
            self.gpu_color_raw(grip.mark_color(false)),
            self.gpu_color_raw(grip.mark_color(true)),
        );
        for tile in self.policy_visible_tiles(scene) {
            self.append_tile_resize_grip_vertices(tile, scene, &grip, colors, vertices, (sw, sh));
        }
    }

    pub(super) fn append_tile_disconnect_badge_vertices(
        &self,
        tile: &Tile,
        badge: &super::token_colors::DisconnectBadgeTokens,
        colors: ([f32; 4], [f32; 4]),
        vertices: &mut Vec<RectVertex>,
        surface: (f32, f32),
    ) {
        if tile.visual_hint != tze_hud_scene::lease::TileVisualHint::DisconnectionBadge {
            return;
        }
        // A full-height bar just outside the left edge (the hover close
        // button owns the top-right corner, and agent content keeps its
        // padding), plus a strip along the bottom that says what it means.
        let b = tile.bounds;
        let bar_x = (b.x - badge.gap_px - badge.width_px).max(0.0);
        vertices.extend_from_slice(&rect_vertices(
            bar_x,
            b.y,
            badge.width_px,
            b.height,
            surface.0,
            surface.1,
            colors.0,
        ));
        let strip_h = badge.label_height_px().min(b.height);
        let strip = Rect::new(b.x, b.y + b.height - strip_h, b.width, strip_h);
        Self::append_clipped_rect_vertices(tile, strip, surface.0, surface.1, colors.1, vertices);
    }

    /// Emit the disconnection badge (invariant 4, "badge shown") for every
    /// visible tile whose `visual_hint` is `DisconnectionBadge`: a full-height,
    /// token-styled bar outside its left edge (clamped at x = 0) and a
    /// token-styled label-background strip along its bottom edge.
    /// The "Disconnected" text is collected separately by `collect_text_items`
    /// in `renderer/text.rs`. Geometry-only and redaction-safe; the scene clears
    /// the hint on resume.
    #[cfg(test)]
    pub(super) fn append_disconnect_badge_vertices(
        &self,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        let badge = resolve_disconnect_badge_tokens(&self.token_map);
        let colors = (
            self.gpu_color_raw(badge.color),
            self.gpu_color_raw(badge.label_background),
        );
        for tile in self.policy_visible_tiles(scene) {
            self.append_tile_disconnect_badge_vertices(tile, &badge, colors, vertices, (sw, sh));
        }
    }

    /// The tile whose viewer close button is showing this frame: the
    /// runtime-plumbed [`tile_close_hover`] target, when it is a visible agent
    /// tile (zone-reserved z-band tiles are runtime-owned and not dismissible
    /// this way).
    ///
    /// [`tile_close_hover`]: super::Compositor::tile_close_hover
    /// Shared code-panel backdrop and turn-separator quads for both SDF and flat passes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn markdown_decoration_quads(
        &self,
        tile: &Tile,
        node_id: SceneId,
        tm: &TextMarkdownNode,
        effective_y: f32,
        scroll: (f32, f32),
        tile_opacity: f32,
        scene: &SceneGraph,
    ) -> Vec<(Rect, [f32; 4])> {
        let md = &self.markdown_tokens;
        if md.code_background.is_none() && md.separator_color.is_none() {
            return Vec::new();
        }
        let Some(key) = self.node_key_cache.get(&node_id) else {
            return Vec::new();
        };
        let cache = self.markdown_cache();
        let Some(parsed) = cache.get_by_key(key) else {
            return Vec::new();
        };
        let lh_mul = scene
            .overlay
            .portal_compact_line_height
            .unwrap_or(parsed.line_height_multiplier);
        let line_height = self.scaled_portal_font(tm.font_size_px, tile.id, scene) * lh_mul;
        let shaped = scene
            .overlay
            .portal_document_layouts
            .get(&(tile.id, PortalPartKind::Transcript))
            .filter(|l| l.node_id == node_id);
        let tint = |c: Rgba| {
            self.gpu_color(Rgba {
                a: c.a * tile_opacity,
                ..c
            })
        };
        let code_spec = md.code_background.map(|c| {
            let s = resolve_tile_spacing_tokens(&self.token_map);
            (s.code_panel_margin_x_px, s.code_panel_pad_y_px, tint(c))
        });
        let sep_spec = md
            .separator_color
            .map(|c| (md.separator_thickness_px.max(1.0), tint(c)));
        let vx = tile.bounds.x + tm.bounds.x;
        let vy = tile.bounds.y + effective_y;
        let vp = Rect::new(vx, vy, tm.bounds.width, tm.bounds.height);
        clip_markdown_decorations(
            parsed,
            vx - scroll.0,
            vy - scroll.1,
            tm.bounds.width,
            line_height,
            vp,
            shaped,
            code_spec,
            sep_spec,
        )
    }

    pub(super) fn tile_close_target<'a>(&self, scene: &'a SceneGraph) -> Option<&'a Tile> {
        let id = self.tile_close_hover?;
        self.policy_visible_tiles(scene).into_iter().find(|t| {
            t.id == id
                && t.z_order < ZONE_TILE_Z_MIN
                && !t
                    .root_node
                    .and_then(|r| scene.nodes.get(&r))
                    .is_some_and(|r| {
                        r.children.iter().any(|c| {
                            matches!(
                                scene.nodes.get(c).map(|n| &n.data),
                                Some(NodeData::HitRegion(hr)) if hr.interaction_id == "drawer:close"
                            )
                        })
                    })
        })
    }

    /// Emit the viewer close button's token-styled fill on the hovered tile
    /// (its x mark is a text item, `TILE_CLOSE_GLYPH`). Geometry comes from `tile_close_button_bounds`, the same
    /// function the hit region uses. Draws nothing unless a tile is hovered, so
    /// an idle HUD pays nothing.
    pub(super) fn append_tile_close_button_for_tile(
        &self,
        tile: &Tile,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        let tokens = resolve_tile_close_tokens(&self.token_map);
        let button = tile_close_button_bounds(tile.bounds, &tokens);
        vertices.extend_from_slice(&rect_vertices(
            button.x,
            button.y,
            button.width,
            button.height,
            sw,
            sh,
            self.gpu_color(tokens.background),
        ));
    }

    #[cfg(test)]
    pub(super) fn append_tile_close_button_vertices(
        &self,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        let Some(tile) = self.tile_close_target(scene) else {
            return;
        };
        self.append_tile_close_button_for_tile(tile, vertices, sw, sh);
    }

    fn clipped_textured_rect(
        tile: &Tile,
        rect: Rect,
        uv_rect: [f32; 4],
    ) -> Option<(Rect, [f32; 4])> {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return None;
        }
        let clipped = Self::clip_rect_to_tile(tile, rect)?;
        if clipped.x == rect.x
            && clipped.y == rect.y
            && clipped.width == rect.width
            && clipped.height == rect.height
        {
            return Some((rect, uv_rect));
        }
        let left_frac = ((clipped.x - rect.x) / rect.width).clamp(0.0, 1.0);
        let right_frac = ((clipped.x + clipped.width - rect.x) / rect.width).clamp(0.0, 1.0);
        let top_frac = ((clipped.y - rect.y) / rect.height).clamp(0.0, 1.0);
        let bottom_frac = ((clipped.y + clipped.height - rect.y) / rect.height).clamp(0.0, 1.0);

        let [u0, v0, u1, v1] = uv_rect;
        let du = u1 - u0;
        let dv = v1 - v0;
        Some((
            clipped,
            [
                u0 + du * left_frac,
                v0 + dv * top_frac,
                u0 + du * right_frac,
                v0 + dv * bottom_frac,
            ],
        ))
    }

    /// Effective per-frame render opacity for a tile: scene-level tile opacity
    /// (with drag boost) multiplied by the portal-transition fade opacity
    /// for scrollable (portal) tiles, clamped to `[0, 1]`.
    ///
    /// This is the single source of truth for "how faded is the whole tile this
    /// frame". It MUST be applied uniformly to every element that composes the
    /// tile's opaque body — both the flat tile backdrop ([`tile_background_color`])
    /// and the content-node backgrounds painted in [`render_node`] — so the tile
    /// backdrop fades as a single unit. (The text pass fades on the portal-fade
    /// component alone via `portal_tile_anim_opacity`, which for a portal — where
    /// `tile.opacity` stays 1 — equals this value.) A backdrop site that omits it
    /// paints at full opacity while its neighbours fade, leaving that region
    /// see-through relative to the rest of the tile on any fade or geometry change
    /// that exposes it.
    pub(super) fn tile_effective_opacity(&self, tile: &Tile, scene: &SceneGraph) -> f32 {
        // Base opacity from drag state (scene-level tile.opacity × drag boost).
        let base_opacity = self.rendered_tile_opacity(tile, scene);
        //: multiply portal tile animation opacity for scrollable (portal) tiles.
        let opacity = (base_opacity * self.portal_tile_anim_opacity(tile.id)).clamp(0.0, 1.0);
        degradation_tile_opacity(opacity, self.degradation_policy.level)
    }

    /// Determine the background fill color for a tile based on its root content.
    ///
    /// Colors are resolved from design tokens (`color.tile.background.*`) with
    /// documented fallback constants — no naked color literals here.  The opacity
    /// channel is derived from the tile's effective opacity (drag state) multiplied
    /// by the portal tile animation opacity when the tile
    /// has a registered `TileScrollConfig`.
    ///
    /// Returns `None` when the tile's rounded root node should be solely
    /// responsible for its own backdrop shape.
    /// Corner radius of a tile's rounded `SolidColor` root node when SDF
    /// rounded-rect rendering is active (returns `None` for unrounded roots or
    /// under `DegradationLevel::Simplified` and above).
    pub(super) fn tile_root_corner_radius(&self, tile: &Tile, scene: &SceneGraph) -> Option<f32> {
        if self.degradation_policy.level >= DegradationLevel::Simplified {
            return None;
        }
        let root_id = tile.root_node?;
        match &scene.nodes.get(&root_id)?.data {
            NodeData::SolidColor(sc) => sc.radius.filter(|r| *r > 0.0),
            _ => None,
        }
    }

    pub(super) fn tile_background_color(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
    ) -> Option<[f32; 4]> {
        if self.tile_root_corner_radius(tile, scene).is_some() {
            return None;
        }
        let opacity = self.tile_effective_opacity(tile, scene);
        if let Some(root_id) = tile.root_node
            && let Some(node) = scene.nodes.get(&root_id)
        {
            match &node.data {
                NodeData::SolidColor(sc) => {
                    // Apply combined opacity to the solid color alpha.
                    let mut c = sc.color.to_array();
                    c[3] *= opacity;
                    return Some(c);
                }
                NodeData::TextMarkdown(tm) => {
                    let bg = tm.background.unwrap_or_else(|| {
                        let color = resolve_tile_bg_token(
                            &self.token_map,
                            "color.tile.background.text_markdown",
                            TILE_BG_TEXT_MARKDOWN,
                        );
                        Rgba { a: 1.0, ..color }
                    });
                    let mut c =
                        composer_backdrop_color(scene, tile.id, tm.bounds, bg, &self.token_map)
                            .unwrap_or(bg)
                            .to_array();
                    c[3] *= opacity;
                    return Some(c);
                }
                NodeData::HitRegion(_) => {
                    // HitRegion is an invisible interaction primitive. Its visible
                    // footprint is supplied by sibling content nodes; the runtime
                    // only paints local-feedback tints on hover/press.
                    return None;
                }
                NodeData::StaticImage(_) => {
                    let c = resolve_tile_bg_token(
                        &self.token_map,
                        "color.tile.background.static_image",
                        TILE_BG_STATIC_IMAGE,
                    );
                    return Some([c.r, c.g, c.b, opacity]);
                }
            }
        }
        let c = resolve_tile_bg_token(
            &self.token_map,
            "color.tile.background.default",
            TILE_BG_DEFAULT,
        );
        Some([c.r, c.g, c.b, opacity])
    }

    /// Compute the lifecycle-affordance accent bar geometry+color for a tile, or
    /// `None` when nothing should paint.
    ///
    /// Pure (no GPU / no `self`) so it is unit-testable. The bar hugs the tile's
    /// left edge and spans the full tile height; its width is the token-resolved
    /// `accent.width_px` clamped to `[0, tile width]` so an out-of-range token
    /// value can never push it past the tile edge. The returned color is the
    /// token-resolved accent color (no literal visual value here) with the
    /// caller-supplied combined tile opacity folded into the alpha channel, so the
    /// accent fades with the tile (matching the tile background).
    ///
    /// Returns `None` for a zero/negative width or non-positive opacity (nothing
    /// visible to draw).
    pub(super) fn lifecycle_accent_bar_geom(
        tile_bounds: Rect,
        accent: LifecycleAccent,
        opacity: f32,
    ) -> Option<(f32, [f32; 4])> {
        // Sanitize the dynamic upper bound: f32::clamp panics when min > max, so a
        // negative (or NaN) tile width would otherwise crash the frame loop. `.max(0.0)`
        // pins it to a valid `[0, _]` range before clamping the token-resolved width.
        let bar_w = accent.width_px.clamp(0.0, tile_bounds.width.max(0.0));
        if bar_w <= 0.0 || opacity <= 0.0 {
            return None;
        }
        let mut color = accent.color.to_array();
        color[3] *= opacity;
        Some((bar_w, color))
    }

    /// Emit geometry for the local composer echo overlay and each kept draft.
    ///
    /// Called from the tile loop (after the content pass) for every drawn
    /// composer ([`Self::drawn_composers`]) whose `node_id` belongs to a
    /// `HitRegionNode` with `accepts_composer_input = true` inside the given
    /// tile.  If no matching node is found in the tile the call is a no-op.
    ///
    /// Emits:
    /// 1. A background fill rect for the composer hit-region.
    /// 2. When at_capacity, a 2px left-edge accent rect using the at-capacity
    ///    color so the user has a visual signal that no further input is
    ///    accepted.  The text pass (see `collect_composer_text_item`) renders
    ///    the draft text on top in the same hit-region.
    ///
    /// Geometry is clamped to the tile bounds to avoid overdraw outside the portal.
    pub(super) fn render_composer_overlay(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
        tokens: &ComposerOverlayTokens,
    ) {
        let opacity = self.tile_effective_opacity(tile, scene);
        let accent_width = resolve_focus_ring_tokens(&self.token_map).width_px.max(1.0);
        for (cs, layout) in self.drawn_composers() {
            let Some(region) = Self::composer_region_bounds(tile, scene, cs.node_id) else {
                continue;
            };
            let line_height_multiplier =
                crate::markdown::MarkdownTokens::default().line_height_multiplier;
            let font_size_px = self.composer_font(tokens.font_size_px, tile.id, scene);
            let anchor = self.composer_anchor(tile.id, scene, tokens.anchor);
            let input_box = Self::composer_input_box(
                region,
                font_size_px,
                line_height_multiplier,
                layout.visible_lines,
                anchor,
                tokens.content_inset_px,
            );

            let bg_color =
                self.gpu_color_raw([tokens.bg_r, tokens.bg_g, tokens.bg_b, tokens.bg_a * opacity]);
            vertices.extend_from_slice(&rect_vertices(
                input_box.x,
                input_box.y,
                input_box.width,
                input_box.height,
                sw,
                sh,
                bg_color,
            ));

            if cs.at_capacity {
                let accent = self.gpu_color_raw([
                    tokens.at_capacity_r,
                    tokens.at_capacity_g,
                    tokens.at_capacity_b,
                    tokens.at_capacity_a * opacity,
                ]);
                vertices.extend_from_slice(&rect_vertices(
                    input_box.x,
                    input_box.y,
                    accent_width,
                    input_box.height,
                    sw,
                    sh,
                    accent,
                ));
            }
        }
    }

    fn portal_part_text(
        scene: &SceneGraph,
        tile_id: SceneId,
        part: PortalPartKind,
    ) -> Option<&TextMarkdownNode> {
        let root = scene.tiles.get(&tile_id)?.root_node?;
        scene.nodes.get(&root)?.children.iter().find_map(|&id| {
            let NodeData::TextMarkdown(node) = &scene.nodes.get(&id)?.data else {
                return None;
            };
            (scene.portal_document_kind(tile_id, id) == Some(part)).then_some(node)
        })
    }

    fn composer_hint(scene: &SceneGraph, tile_id: SceneId) -> Option<&TextMarkdownNode> {
        Self::portal_part_text(scene, tile_id, PortalPartKind::Composer)
    }

    fn composer_anchor(
        &self,
        tile_id: SceneId,
        scene: &SceneGraph,
        fallback: ComposerVerticalAnchor,
    ) -> ComposerVerticalAnchor {
        if self.token_map.contains_key("portal.composer.anchor") {
            fallback
        } else if Self::composer_hint(scene, tile_id).is_some() {
            ComposerVerticalAnchor::Top
        } else {
            fallback
        }
    }

    fn composer_font(&self, fallback: f32, tile_id: SceneId, scene: &SceneGraph) -> f32 {
        let base = if let Some(transcript) =
            Self::portal_part_text(scene, tile_id, PortalPartKind::Transcript)
        {
            let default_tx =
                tze_hud_config::resolve_portal_tokens(&self.token_map).transcript_font_size_px;
            fallback * (transcript.font_size_px / default_tx.max(1.0))
        } else {
            Self::composer_hint(scene, tile_id).map_or(fallback, |hint| hint.font_size_px)
        };
        self.scaled_portal_font(base, tile_id, scene)
    }

    /// Return display-space bounds for the focused composer HitRegion inside a
    /// tile, clamped to the tile bounds.
    ///
    /// Local composer echo belongs to the composer region, not the bottom edge
    /// of the containing tile.  This keeps runtime-local feedback aligned with
    /// agent-rendered composer chrome in raw-tile portals.
    fn composer_region_bounds(tile: &Tile, scene: &SceneGraph, target: SceneId) -> Option<Rect> {
        let root_id = tile.root_node?;
        let local = Self::node_tree_composer_bounds(root_id, scene, target)?;

        let left = local.x.clamp(0.0, tile.bounds.width);
        let top = local.y.clamp(0.0, tile.bounds.height);
        let right = (local.x + local.width).clamp(0.0, tile.bounds.width);
        // The native composer includes a fixed hint/feedback row beneath
        // the draft. Keep the pointer target whole, but stop all draft paint,
        // caret tracking and wrap measurements at the same row boundary.
        let mut bottom = (local.y + local.height).min(tile.bounds.height);
        if scene.overlay.tile_composer_nodes.get(&tile.id) == Some(&target)
            && let Some(hint) = Self::composer_hint(scene, tile.id)
        {
            bottom = bottom.min(hint.bounds.y);
        }
        if right <= left || bottom <= top {
            return None;
        }

        Some(Rect::new(
            tile.bounds.x + left,
            tile.bounds.y + top,
            right - left,
            bottom - top,
        ))
    }

    /// Derive the composer input box for `visible_lines` within `region`, anchored top or bottom.
    pub(super) fn composer_input_box(
        region: Rect,
        font_size_px: f32,
        line_height_multiplier: f32,
        visible_lines: f32,
        anchor: ComposerVerticalAnchor,
        content_inset_px: f32,
    ) -> Rect {
        let line_height = (font_size_px * line_height_multiplier).max(1.0);
        let lines = visible_lines.max(1.0);
        let box_height = (line_height * lines + content_inset_px * 2.0)
            .min(region.height)
            .max(1.0);
        let box_y = match anchor {
            // Pin to the bottom edge; the box grows upward as `visible_lines` rises.
            ComposerVerticalAnchor::Bottom => region.y + (region.height - box_height).max(0.0),
            // Pin to the top edge; the box grows downward — caret starts at the
            // pane content origin and never teleports when the first glyph arrives.
            ComposerVerticalAnchor::Top => region.y,
        };
        Rect::new(region.x, box_y, region.width, box_height)
    }

    /// Depth-first search for `target` in the node sub-tree rooted at `node_id`.
    fn node_tree_composer_bounds(
        node_id: SceneId,
        scene: &SceneGraph,
        target: SceneId,
    ) -> Option<Rect> {
        if node_id == target {
            // Verify the node is indeed a composer-capable HitRegion.
            return scene.nodes.get(&node_id).and_then(|n| match &n.data {
                NodeData::HitRegion(hr) if hr.accepts_composer_input => Some(hr.bounds),
                _ => None,
            });
        }
        if let Some(node) = scene.nodes.get(&node_id) {
            for child in &node.children {
                if let Some(bounds) = Self::node_tree_composer_bounds(*child, scene, target) {
                    return Some(bounds);
                }
            }
        }
        None
    }

    /// Recompute the active composer's per-frame scroll/wrap layout before `collect_text_items`.
    pub(crate) fn prime_composer_scroll_offset(&mut self, scene: &SceneGraph) {
        self.composer_layout = ComposerLayout::default();
        // Clear the reverse visual-layout channel by default; only the
        // multi-line branch below republishes a fresh layout. Every early return
        // (no composer / no rasterizer / no region / single-line) leaves it `None`,
        // so the input layer falls back to hard-newline vertical movement.
        if let Ok(mut guard) = self.composer_visual_layout.lock() {
            *guard = None;
        }

        // Gather the immutable inputs first (draft text, caret, region geometry,
        // font size) so the mutable text-rasterizer borrow below does not overlap
        // the `&self` reads.
        let Some(cs) = self.local_composer.as_ref() else {
            return;
        };
        if self.text_rasterizer.is_none() {
            return;
        }

        // Locate the composer region the same way collect_composer_text_item does:
        // the first visible tile whose subtree contains the focused composer node.
        let mut composer_target: Option<(SceneId, Rect)> = None;
        for tile in &Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene) {
            if let Some(r) = Self::composer_region_bounds(tile, scene, cs.node_id) {
                composer_target = Some((tile.id, r));
                break;
            }
        }
        let Some((tile_id, region)) = composer_target else {
            return;
        };

        let tokens = resolve_composer_overlay_tokens(&self.token_map);
        let font_size_px = self.composer_font(tokens.font_size_px, tile_id, scene);
        let max_lines = tokens.max_lines.max(1);
        // Token-driven composer content inset; the caret-follow window
        // and keep-visible margin below key off the same value the draft render
        // uses, so caret geometry stays in lockstep with the box padding.
        let content_inset = tokens.content_inset_px;
        // Visible text window = region interior width (region width minus the left
        // and right text margins).  This is the same `bw` collect uses.
        let window_width = (region.width - content_inset * 2.0).max(1.0);
        let line_height_multiplier =
            crate::markdown::MarkdownTokens::default().line_height_multiplier;
        let line_height = (font_size_px * line_height_multiplier).max(1.0);

        // Own the measurement inputs, then drop the `&self` borrow before the
        // mutable rasterizer borrow.
        let text = cs.text.clone();
        let cursor_byte = cs.cursor_byte;

        let Some(tr) = self.text_rasterizer.as_mut() else {
            return;
        };

        if max_lines <= 1 {
            // ── Single-line profile: horizontal caret-follow. ──
            let (caret_x, content_width) =
                tr.measure_composer_caret(&text, cursor_byte, font_size_px, line_height_multiplier);
            self.composer_layout = ComposerLayout {
                wrap: false,
                h_scroll_px: composer_scroll_offset(
                    caret_x,
                    content_width,
                    window_width,
                    content_inset,
                ),
                content_width,
                // Stashed raw (pre-scroll) so the chrome-layer caret quad
                // (append_composer_caret_vertices) can relocate the caret without
                // its own text-rasterizer pass.
                caret_x,
                visible_lines: 1.0,
                total_lines: 1.0,
                vscroll_px: 0.0,
            };

            // Publish a one-row ComposerVisualLayout for the single-line profile
            // too (finding 1): before this, only the multi-line branch
            // below published one, so the runtime's pointer hit-test
            // (`composer_pointer_byte_offset`) fell back to a crude linear
            // byte-fraction guess for every single-line composer. `input_box:
            // None` here is correct (not a gap) — a single row already occupies
            // the whole box, so `byte_at_point`'s even-split fallback is exact.
            let mut visual_layout =
                tr.measure_composer_single_line_layout(&text, font_size_px, line_height_multiplier);
            // Stamp the same-frame caret-follow scroll onto the published layout
            // so a consumer that needs the caret's actual
            // on-screen x — the IME anchor — can recover rendered screen space
            // from the layout's unscrolled `glyph_x` by subtracting this. Mirrors
            // `ComposerLayout.h_scroll_px` above exactly (same frame, same value).
            visual_layout.h_scroll_px = self.composer_layout.h_scroll_px;
            if let Ok(mut guard) = self.composer_visual_layout.lock() {
                *guard = Some(visual_layout);
            }
            return;
        }

        // ── Multi-line profile: wrap, grow upward, vscroll. ──
        // Measure the RAW draft text once into the visual-line layout so
        // box growth, vertical scroll, caret quad, soft-wrap Up/Down, and IME
        // anchoring all share one single source of truth (including trailing '\n').
        let mut visual_layout = tr.measure_composer_visual_layout(
            &text,
            window_width,
            font_size_px,
            line_height_multiplier,
        );
        let mut caret = cursor_byte.min(text.len());
        while caret > 0 && !text.is_char_boundary(caret) {
            caret -= 1;
        }
        let total_lines = visual_layout.lines.len().max(1);
        let caret_line = visual_layout.line_of(caret).unwrap_or(0);
        // Bound growth AND vertical scroll to what the composer REGION actually
        // fits, not just the `max_lines` token. A short composer pane
        // (e.g. the exemplar's top input strip, ~2 lines) would otherwise grow the
        // box past its bounds while the scroll math — keyed on `max_lines` — left
        // the caret line clipped outside the visible box. `composer_input_box`
        // clamps the box height to the region too, so this keeps visible_lines,
        // the box, and vscroll mutually consistent and the caret always in view.
        let region_fit_lines = composer_region_fit_lines(region.height, line_height, content_inset);
        let effective_max_lines = (max_lines as usize).min(region_fit_lines).max(1);
        let visible_lines = composer_visible_line_count(total_lines, effective_max_lines);
        let first_visible =
            composer_vertical_line_offset(caret_line, total_lines, effective_max_lines);
        let vscroll_px = first_visible as f32 * line_height;
        self.composer_layout = ComposerLayout {
            wrap: true,
            h_scroll_px: 0.0,
            content_width: 0.0,
            // Unused in the multi-line profile: the caret quad's x is located via
            // the published ComposerVisualLayout (below) instead.
            caret_x: 0.0,
            visible_lines: visible_lines as f32,
            total_lines: total_lines as f32,
            vscroll_px,
        };

        // Publish the RENDERED input-box vertical geometry alongside the rows so
        // the input layer's pointer hit-test maps pointer Y through the box the
        // draft actually renders in — NOT the full node height. The
        // box is bottom-anchored and short for a full-portal projection composer,
        // so an even split of the node height sends every click to the last row.
        // Derive it from the SAME `composer_input_box` the render path uses so the
        // two cannot drift; node-local space (relative to `region.y`) matches the
        // `local_y` the runtime feeds `byte_at_point`.
        let anchor = self.composer_anchor(tile_id, scene, tokens.anchor);
        let input_box = Self::composer_input_box(
            region,
            font_size_px,
            line_height_multiplier,
            visible_lines as f32,
            anchor,
            content_inset,
        );
        visual_layout.input_box = Some(tze_hud_input::ComposerInputBoxGeometry {
            box_top: input_box.y - region.y,
            box_height: input_box.height,
            // Visual row 0's top edge in node-local space, matching the render's
            // `pixel_y = input_box.y + content_inset − vscroll_px` (collect path).
            row0_top: (input_box.y - region.y) + content_inset - vscroll_px,
            line_height,
            // Visible row window: the pointer hit-test clamps into this so a click
            // in the box padding while scrolled cannot land on a clipped row
            // outside the window.
            first_visible_row: first_visible,
            visible_rows: visible_lines,
        });

        if let Ok(mut guard) = self.composer_visual_layout.lock() {
            *guard = Some(visual_layout);
        }
    }

    /// Build a [`TextItem`] for the local composer echo draft text.
    ///
    /// Returns `None` when:
    /// - `self.local_composer` is absent (no active composer).
    /// - `self.text_rasterizer` is absent (text path not initialised).
    /// - The tile does not contain the focused composer node.
    ///
    /// The rendered text is the RAW draft (or the placeholder hint) — no caret
    /// glyph is inserted. The caret is drawn separately as a
    /// chrome-layer quad (`append_composer_caret_vertices`, above all composer
    /// content, mirroring the focus ring), so this text is blink-invariant: toggling
    /// the caret on/off never reflows a single glyph in the draft.
    ///
    /// When a selection is active (`cursor_byte != selection_anchor`), a
    /// [`crate::text::StyledRunItem`] with `background_color` set to
    /// `tokens.selection_bg` is emitted covering the selected byte range — now the
    /// RAW `[min(cursor, anchor), max(cursor, anchor))` range, with no caret-glyph
    /// shift to account for. The text pipeline's `compute_inline_backdrop_quads`
    /// then renders a highlight quad behind the selected characters using
    /// glyph-level geometry — no separate geometry pass is required. The run sets
    /// `fill_line_width` so the text pipeline draws the standard multi-line
    /// text-selection shape: partial first/last line, full-width
    /// interior lines.
    pub(super) fn collect_composer_text_item(
        &self,
        (cs, layout): (&LocalComposerState, ComposerLayout),
        tile: &Tile,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
        tokens: &ComposerOverlayTokens,
    ) -> Option<crate::text::TextItem> {
        self.text_rasterizer.as_ref()?;
        let region = Self::composer_region_bounds(tile, scene, cs.node_id)?;
        let font_size_px = self.composer_font(tokens.font_size_px, tile.id, scene);
        // The full HitRegion spans the whole portal (click-anywhere-to-focus,
        // ); confine the rendered draft to the input box at its bottom
        // edge so it does not stretch across the portal. The box grows
        // upward with the wrapped-line count; `visible_lines == 1`
        // reproduces the single input-line strip.
        let anchor = self.composer_anchor(tile.id, scene, tokens.anchor);
        let input_box = Self::composer_input_box(
            region,
            font_size_px,
            crate::markdown::MarkdownTokens::default().line_height_multiplier,
            layout.visible_lines,
            anchor,
            tokens.content_inset_px,
        );

        // Empty-draft placeholder: when the draft buffer is empty and
        // the composer carries a non-empty placeholder hint, render that hint in
        // the dimmed placeholder color instead of the (empty) draft. The
        // placeholder is render-only — it is not in `cs.text`, so it is never
        // submitted, carries no caret or selection, and vanishes the instant the
        // user types (a non-empty `cs.text` falls through to the normal path).
        let placeholder = if cs.text.is_empty() {
            cs.placeholder.as_deref().filter(|p| !p.is_empty())
        } else {
            None
        };

        let display_text: &str = placeholder.unwrap_or(cs.text.as_str());

        let text_margin = tokens.content_inset_px;

        // Horizontal caret-follow (single-line profile only): shift the
        // draft LEFT by the per-frame scroll offset primed in
        // `prime_composer_scroll_offset` so the caret stays visible once the draft
        // is wider than the box.  Only the draft `pixel_x` moves; the clip stays
        // pinned to the box interior, so overflowing text is clipped (never painted
        // outside the box) and the selection run — byte-anchored relative to
        // `pixel_x` — scrolls with the text.  `0.0` in the multi-line profile,
        // which wraps instead of sliding horizontally.
        let scroll_offset = layout.h_scroll_px;

        // Placeholder text uses the dimmed placeholder token color; a live draft AT
        // CAPACITY uses the token-driven at-capacity color so the whole draft line
        // reads in the at-capacity hue the instant the byte cap is hit; a normal live
        // draft uses the composer text color. The selection styled run below still
        // overrides its own sub-range.
        let text_color = composer_draft_base_color(tokens, cs.at_capacity, placeholder.is_some());

        let bw = (region.width - text_margin * 2.0).max(1.0);
        let line_height = (font_size_px
            * crate::markdown::MarkdownTokens::default().line_height_multiplier)
            .max(1.0);

        let _ = sw; // retained for API symmetry with other collect helpers
        let _ = sh;

        // Build a selection-highlight styled run when a non-empty selection
        // exists, over the RAW text byte range (no caret glyph, so no
        // +3-byte shift to account for).
        //
        // `cursor_byte` and `selection_anchor` are agent-provided; clamp with
        // `.min(text.len())` so a stale snapshot with an out-of-range anchor
        // cannot panic.
        let styled_runs: Box<[crate::text::StyledRunItem]> = if placeholder.is_some() {
            // Placeholder is a static dimmed hint: no selection highlight — the
            // whole run is the placeholder color.
            Box::new([])
        } else {
            let anchor = cs.selection_anchor.min(cs.text.len());
            let cursor = cs.cursor_byte.min(cs.text.len());
            let sel_start = anchor.min(cursor);
            let sel_end = anchor.max(cursor);
            if sel_start < sel_end {
                Box::new([crate::text::StyledRunItem {
                    start_byte: sel_start,
                    end_byte: sel_end,
                    weight: None,
                    italic: false,
                    monospace: false,
                    color: None,
                    background_color: Some(tokens.selection_bg),
                    size_scale: None,
                    // Standard multi-line text-selection shape: full-width
                    // interior lines when the selection wraps.
                    fill_line_width: true,
                }])
            } else {
                Box::new([])
            }
        };

        // Per-profile text layout:
        // - Single-line: lay the draft on ONE unwrapped line — layout
        //   width is the wider of the box and the measured content width plus a
        //   small slack margin (sub-pixel shaping-rounding safety; no caret glyph
        //   needs room for any more), so word-wrap never triggers and
        //   the draft slides horizontally + clips instead of wrapping.
        // - Multi-line: layout width is the box interior so glyphon
        //   word-wraps within it; layout height is the FULL wrapped-content height
        //   so every line lays out, and the box then clips + vertically scrolls it.
        let (layout_width, bounds_height) = if layout.wrap {
            let content_height = (layout.total_lines * line_height + text_margin * 2.0).max(1.0);
            (bw, content_height)
        } else {
            // One-line interior height — identical to the pre-multiline strip.
            let one_line = (input_box.height - text_margin * 2.0).max(1.0);
            (bw.max(layout.content_width + font_size_px), one_line)
        };

        Some(crate::text::TextItem {
            text: Arc::from(display_text),
            // Shift the draft left by the horizontal caret-follow offset (0 in the
            // multi-line profile).
            pixel_x: region.x + text_margin - scroll_offset,
            // Shift the draft up by the vertical scroll offset (0 in the single-line
            // profile and until the multi-line draft exceeds the max line count).
            pixel_y: input_box.y + text_margin - layout.vscroll_px,
            bounds_width: layout_width,
            bounds_height,
            // Clip stays pinned to the input box interior so scrolled-off text
            // (horizontally or vertically) is clipped at the box edge, never painted
            // outside it. The box grows upward with the wrapped-line count.
            clip_pixel_x: region.x + text_margin,
            clip_pixel_y: input_box.y,
            clip_bounds_width: bw.max(1.0),
            clip_bounds_height: input_box.height.max(1.0),
            font_size_px,
            font_family: tze_hud_scene::types::FontFamily::SystemSansSerif,
            font_weight: 400,
            color: text_color,
            alignment: tze_hud_scene::types::TextAlign::Start,
            overflow: tze_hud_scene::types::TextOverflow::Clip,
            outline_color: None,
            outline_width: None,
            opacity: self.tile_effective_opacity(tile, scene),
            color_runs: Box::new([]),
            styled_runs,
            line_height_multiplier: crate::markdown::MarkdownTokens::default()
                .line_height_multiplier,
            viewport: crate::overflow::TruncationViewport::HeadAnchored,
            prose_measure: None,
        })
    }

    /// Build a `TextItem` for the ambient unread-count badge the jump-to-latest
    /// pill may carry.
    ///
    /// Scroll affordances draw after OUTPUT glyphs on their own text layer.
    pub(super) fn collect_scroll_affordances(
        &mut self,
        scene: &SceneGraph,
    ) -> (Vec<RoundedRectDrawCmd>, Vec<TextItem>) {
        let tokens = resolve_jump_to_latest_tokens(&self.token_map);
        let indicator = resolve_scroll_indicator_tokens(&self.token_map);
        let pill_radius =
            super::token_colors::scaled_token_f32(&self.token_map, "shape.full", 999.0);
        let outline = super::token_colors::resolve_token_color(&self.token_map, "color.outline");
        let hairline =
            super::token_colors::scaled_token_f32(&self.token_map, "stroke.border.width", 1.0)
                .max(1.0);
        let mut rects = Vec::new();
        let mut items = Vec::new();
        for tile in Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene) {
            self.collect_portal_reading_affordances(tile, scene, &mut rects, &mut items);
            let regions = self.jump_to_latest_visible_regions(tile, scene, &tokens, &indicator);
            if regions.is_empty() {
                continue;
            }
            if let Some(bounds) = self.jump_to_latest_bounds(tile, scene, &tokens, &indicator) {
                let opacity = self.tile_effective_opacity(tile, scene);
                let color = self.gpu_color_raw([
                    tokens.color_r,
                    tokens.color_g,
                    tokens.color_b,
                    tokens.color_a * opacity,
                ]);
                let border = outline.map(|mut c| {
                    c.a *= opacity;
                    crate::pipeline::RoundedRectBorder {
                        width: hairline,
                        color: self.gpu_color(c),
                    }
                });
                let radius = pill_radius.min(bounds.height * 0.5);
                for region in &regions {
                    rects.push(RoundedRectDrawCmd {
                        x: bounds.x,
                        y: bounds.y,
                        width: bounds.width,
                        height: bounds.height,
                        radius,
                        color,
                        border,
                        clip: Some(RoundedRectClip {
                            x: region.x,
                            y: region.y,
                            width: region.width,
                            height: region.height,
                        }),
                    });
                }
            }
            if let Some(mut item) =
                self.collect_jump_to_latest_badge_item(tile, scene, &tokens, &indicator)
            {
                item.opacity *= self.tile_effective_opacity(tile, scene);
                for region in &regions {
                    let mut clipped = item.clone();
                    clipped.clip_pixel_x = region.x;
                    clipped.clip_pixel_y = region.y;
                    clipped.clip_bounds_width = region.width;
                    clipped.clip_bounds_height = region.height;
                    items.push(clipped);
                }
            }
        }
        (rects, items)
    }

    /// A pill is foreground within its own card, but higher cards occlude its
    /// drawing and input together. Keep full text placement and clip only the
    /// exposed pieces, using the renderer's effective order (including drag).
    pub(super) fn jump_to_latest_visible_regions(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        tokens: &tze_hud_input::JumpToLatestTokens,
        indicator: &tze_hud_input::ScrollIndicatorTokens,
    ) -> Vec<Rect> {
        if self.tile_effective_opacity(tile, scene) <= TILE_TEXT_OPACITY_EPSILON {
            return Vec::new();
        }
        let Some(bounds) = self.jump_to_latest_bounds(tile, scene, tokens, indicator) else {
            return Vec::new();
        };
        let ordered = Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene);
        let Some(index) = ordered.iter().position(|t| t.id == tile.id) else {
            return Vec::new();
        };
        let mut regions = vec![bounds];
        for higher in &ordered[index + 1..] {
            if self.tile_effective_opacity(higher, scene) <= TILE_TEXT_OPACITY_EPSILON {
                continue;
            }
            let cover = higher.bounds;
            regions = regions
                .into_iter()
                .flat_map(|r| {
                    let left = r.x.max(cover.x);
                    let top = r.y.max(cover.y);
                    let right = (r.x + r.width).min(cover.x + cover.width);
                    let bottom = (r.y + r.height).min(cover.y + cover.height);
                    if right <= left || bottom <= top {
                        return vec![r];
                    }
                    [
                        Rect::new(r.x, r.y, r.width, top - r.y),
                        Rect::new(r.x, bottom, r.width, r.y + r.height - bottom),
                        Rect::new(r.x, top, left - r.x, bottom - top),
                        Rect::new(right, top, r.x + r.width - right, bottom - top),
                    ]
                    .into_iter()
                    .filter(|piece| piece.width > 0.0 && piece.height > 0.0)
                    .collect()
                })
                .collect();
            if regions.is_empty() {
                break;
            }
        }
        regions
    }

    fn jump_to_latest_bounds(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        tokens: &tze_hud_input::JumpToLatestTokens,
        indicator: &tze_hud_input::ScrollIndicatorTokens,
    ) -> Option<Rect> {
        let (viewport, height) = scene.output_scroll_geometry(tile.id)?;
        let offset = self.display_tile_scroll_offset(scene, tile.id).1;
        tze_hud_input::compute_scroll_indicator(viewport.height, height, offset, indicator)?;
        let pill = tze_hud_input::compute_jump_to_latest_pill(
            viewport.width,
            viewport.height,
            !scene.tile_follow_tail_at_tail(tile.id),
            tokens,
        )?;
        Some(Rect::new(
            tile.bounds.x + viewport.x + pill.x_px,
            tile.bounds.y + viewport.y + pill.y_px,
            pill.width_px,
            pill.height_px,
        ))
    }

    /// Returns `None` unless every gate the pill render in `render_frame` uses
    /// also holds — the tile has a registered scroll config with a known content
    /// height, the content overflows (a scroll indicator would render), the
    /// viewport is scrolled away from the tail, and the pill geometry is
    /// renderable — AND the tile carries a nonzero, non-redacted unread count.
    /// Mirroring the pill's gates exactly keeps the badge and pill appearing and
    /// disappearing together; because the pill is gated on `scrolled_back`, the
    /// badge clears the instant the viewer returns to the tail, with no adapter
    /// round trip (local-first).
    ///
    /// The count is centered in the pill and clipped to it, token-styled from the
    /// same [`tze_hud_input::JumpToLatestTokens`] as the pill fill — no literal
    /// color in the render path.
    pub(super) fn collect_jump_to_latest_badge_item(
        &self,
        tile: &Tile,
        scene: &SceneGraph,
        jump_to_latest_tokens: &tze_hud_input::JumpToLatestTokens,
        scroll_indicator_tokens: &tze_hud_input::ScrollIndicatorTokens,
    ) -> Option<crate::text::TextItem> {
        // No rasterizer → no glyphs (headless snapshot tests still exercise the
        // gating via the pure functions this delegates to).
        self.text_rasterizer.as_ref()?;

        let bounds = self.jump_to_latest_bounds(
            tile,
            scene,
            jump_to_latest_tokens,
            scroll_indicator_tokens,
        )?;

        // With nothing unread a portal's pill still says where it goes; a
        // generic jump control omits the label.
        let count = scene.tile_unread_count(tile.id);
        let label = tze_hud_input::jump_to_latest_badge_label(Some(count)).or_else(|| {
            scene
                .portal_surface(tile.id)
                .map(|_| tze_hud_input::JUMP_TO_LATEST_LABEL.to_owned())
        })?;

        // `text_*` are STRAIGHT sRGB floats → sRGB u8 by a plain scale (no curve;
        // the resolver already normalized any token-parsed linear value back to
        // sRGB). Matches the badge-text convention documented on JumpToLatestTokens.
        let to_srgb_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        let color = [
            to_srgb_u8(jump_to_latest_tokens.text_r),
            to_srgb_u8(jump_to_latest_tokens.text_g),
            to_srgb_u8(jump_to_latest_tokens.text_b),
            to_srgb_u8(jump_to_latest_tokens.text_a),
        ];

        let font_size_px = jump_to_latest_tokens.text_size_px.max(1.0);
        let line_height_multiplier =
            crate::markdown::MarkdownTokens::default().line_height_multiplier;
        let line_height = (font_size_px * line_height_multiplier).max(1.0);

        // Pill origin in absolute pixels; vertically center one text line inside it.
        let pill_x = bounds.x;
        let pill_y = bounds.y;
        let text_y = pill_y + ((bounds.height - line_height) / 2.0).max(0.0);
        let bounds_width = bounds.width.max(1.0);
        let bounds_height = bounds.height.max(1.0);

        Some(crate::text::TextItem {
            text: Arc::from(label.as_str()),
            pixel_x: pill_x,
            pixel_y: text_y,
            bounds_width,
            bounds_height,
            clip_pixel_x: pill_x,
            clip_pixel_y: pill_y,
            clip_bounds_width: bounds_width,
            clip_bounds_height: bounds_height,
            font_size_px,
            font_family: tze_hud_scene::types::FontFamily::SystemSansSerif,
            font_weight: 400,
            color,
            // Horizontally center the count within the pill.
            alignment: tze_hud_scene::types::TextAlign::Center,
            overflow: tze_hud_scene::types::TextOverflow::Clip,
            outline_color: None,
            outline_width: None,
            opacity: self.tile_effective_opacity(tile, scene),
            color_runs: Box::new([]),
            styled_runs: Box::new([]),
            line_height_multiplier,
            viewport: crate::overflow::TruncationViewport::HeadAnchored,
            prose_measure: None,
        })
    }

    /// Resolve per-frame `VerticalFlow` child y-offsets into `tile_flow_offsets` before geometry/text passes.
    pub(crate) fn prime_vertical_flow_layout(&mut self, scene: &SceneGraph) {
        self.tile_flow_offsets.clear();
        if !scene
            .nodes
            .values()
            .any(|node| node.layout == NodeLayout::VerticalFlow)
        {
            return;
        }
        let gap = resolve_section_gap_px(&self.token_map);
        // Use the render rasterizer's FontSystem (or bundled fallback) and cached markdown parses.
        let markdown_tokens = self.markdown_tokens.clone();
        let cache = self.markdown_cache();
        // Self-heal missing async-parse markdown children once per version in the fallback cache.
        let flow_child_ids: std::collections::HashSet<SceneId> = scene
            .nodes
            .values()
            .filter(|node| node.layout == NodeLayout::VerticalFlow)
            .flat_map(|node| node.children.iter().copied())
            .collect();
        let portal_node_ids = super::portal_markdown_node_ids(scene);
        {
            let mut fallback = self.markdown_fallback_cache.borrow_mut();
            heal_flow_markdown_fallback(
                &cache,
                &mut fallback,
                &self.node_key_cache,
                &scene.nodes,
                &flow_child_ids,
                &portal_node_ids,
                &self.markdown_tokens,
                &self.markdown_tokens_generic,
            );
        }
        // Consult authoritative FIRST, then the self-heal side cache. Reusing
        // `node_key_cache` keys each node under the SAME portal/generic token scope
        // `prime_markdown_cache` used, so a recomputed-key scope mismatch can't turn
        // a hit into a miss. The `fallback` `Ref` and the `cache` `Arc` both pin the
        // `&ParsedMarkdown` references for the whole resolve; both are disjoint from
        // the `&mut self.text_rasterizer` borrow taken below.
        let fallback = self.markdown_fallback_cache.borrow();
        let parsed_by_id: std::collections::HashMap<SceneId, &crate::markdown::ParsedMarkdown> =
            self.node_key_cache
                .iter()
                .filter_map(|(id, key)| {
                    cache
                        .get_by_key(key)
                        .or_else(|| fallback.get(key))
                        .map(|parsed| (*id, parsed))
                })
                .collect();
        let mut bundled_fallback = None;
        let font_system: &mut FontSystem = match self.text_rasterizer.as_mut() {
            Some(rasterizer) => rasterizer.font_system_mut(),
            None => bundled_fallback.get_or_insert_with(crate::fonts::bundled_font_system),
        };
        self.tile_flow_offsets = crate::vertical_flow::resolve_tile_flow_offsets(
            font_system,
            &scene.nodes,
            gap,
            &markdown_tokens,
            &parsed_by_id,
        );
    }

    /// Render a node and its children within a tile.
    // Lint suppressed deliberately: `render_node` is a recursive tree walk.
    // `too_many_arguments` — the args are the node id plus the four distinct
    // output/scene buffers and two surface dimensions threaded unchanged through
    // every recursion; a context struct would add indirection on a hot path
    // without reducing the real fan-out. `only_used_in_recursion` — `tile`,
    // `sw`, and `sh` are forwarded to child calls, which is the intended shape.
    #[allow(clippy::only_used_in_recursion, clippy::too_many_arguments)]
    pub(super) fn render_node(
        &self,
        node_id: SceneId,
        tile: &Tile,
        scene: &SceneGraph,
        vertices: &mut Vec<RectVertex>,
        textured_cmds: &mut Vec<TexturedDrawCmd>,
        sw: f32,
        sh: f32,
    ) {
        let node = match scene.nodes.get(&node_id) {
            Some(n) => n,
            None => return,
        };
        // a child of a `NodeLayout::VerticalFlow` node takes its
        // runtime-resolved stacked y (from `prime_vertical_flow_layout`) in place
        // of its own `bounds.y`. Absent from the map — every node in an Absolute
        // scene — yields its own `bounds.y`, so the substitutions below are
        // byte-identical there. Only the Y ORIGIN is affected; width/height/x are
        // untouched.
        let effective_y = self
            .tile_flow_offsets
            .get(&node_id)
            .copied()
            .unwrap_or_else(|| node.data.bounds().y);
        let (scroll_x, scroll_y) = scene.node_document_scroll_offset(
            tile.id,
            node_id,
            self.display_tile_scroll_offset(scene, tile.id),
        );
        // fade: the whole tile (backdrop + content backgrounds + text) must
        // fade as one unit. `tile_background_color` and `collect_text_items`
        // already apply this; the content-node backgrounds below MUST match, or a
        // faded/resized tile shows the content background at full opacity while
        // the flat backdrop around it goes see-through.
        let tile_opacity = self.tile_effective_opacity(tile, scene);

        let sdf_owns_tree = self.degradation_policy.level < DegradationLevel::Simplified
            && self.tile_root_corner_radius(tile, scene).is_some();
        match &node.data {
            NodeData::SolidColor(sc) => {
                if sdf_owns_tree {
                    // Drawn in tree order by `collect_tile_rounded_rect_cmds_from_node`.
                } else {
                    let feedback = composer_backdrop_color(
                        scene,
                        tile.id,
                        sc.bounds,
                        sc.color,
                        &self.token_map,
                    );
                    if !sc.radius.is_some_and(|r| r > 0.0)
                        || (feedback.is_some()
                            && self.degradation_policy.level >= DegradationLevel::Simplified)
                    {
                        let color = feedback.unwrap_or(sc.color);
                        Self::append_clipped_rect_vertices(
                            tile,
                            Rect::new(
                                tile.bounds.x + sc.bounds.x - scroll_x,
                                tile.bounds.y + effective_y - scroll_y,
                                sc.bounds.width,
                                sc.bounds.height,
                            ),
                            sw,
                            sh,
                            self.gpu_color(Rgba {
                                a: color.a * tile_opacity,
                                ..color
                            }),
                            vertices,
                        );
                    }
                }
            }
            NodeData::TextMarkdown(tm) => {
                if self.text_rasterizer.is_some() {
                    if !sdf_owns_tree && let Some(bg) = tm.background {
                        let bg =
                            composer_backdrop_color(scene, tile.id, tm.bounds, bg, &self.token_map)
                                .unwrap_or(bg);
                        Self::append_clipped_rect_vertices(
                            tile,
                            Rect::new(
                                tile.bounds.x + tm.bounds.x - scroll_x,
                                tile.bounds.y + effective_y - scroll_y,
                                tm.bounds.width,
                                tm.bounds.height,
                            ),
                            sw,
                            sh,
                            self.gpu_color(Rgba {
                                a: bg.a * tile_opacity,
                                ..bg
                            }),
                            vertices,
                        );
                    }
                    if !sdf_owns_tree {
                        let quads = self.markdown_decoration_quads(
                            tile,
                            node_id,
                            tm,
                            effective_y,
                            (scroll_x, scroll_y),
                            tile_opacity,
                            scene,
                        );
                        for (rect, color) in quads {
                            Self::append_clipped_rect_vertices(tile, rect, sw, sh, color, vertices);
                        }
                    }
                    // OUTPUT selection and link underline (hud-ljhku.2).
                    self.append_portal_reading_quads(
                        tile,
                        node_id,
                        scene,
                        scroll_y,
                        tile_opacity,
                        sw,
                        sh,
                        vertices,
                    );
                } else {
                    // Fallback when glyphon is unavailable: preserve the old
                    // placeholder treatment so text tiles remain visible.
                    let bg = tm.background.unwrap_or(TILE_BG_TEXT_MARKDOWN);
                    let bg =
                        composer_backdrop_color(scene, tile.id, tm.bounds, bg, &self.token_map)
                            .unwrap_or(bg);
                    Self::append_clipped_rect_vertices(
                        tile,
                        Rect::new(
                            tile.bounds.x + tm.bounds.x - scroll_x,
                            tile.bounds.y + effective_y - scroll_y,
                            tm.bounds.width,
                            tm.bounds.height,
                        ),
                        sw,
                        sh,
                        self.gpu_color(Rgba {
                            a: bg.a * tile_opacity,
                            ..bg
                        }),
                        vertices,
                    );

                    // Fallback placeholder inset is token-driven
                    // (portal.spacing.transcript_fallback_inset_px); default equals
                    // the historical 8.0 literal (no visual regression).
                    let text_margin =
                        resolve_tile_spacing_tokens(&self.token_map).transcript_fallback_inset_px;
                    if tm.bounds.width > text_margin * 2.0 && tm.bounds.height > text_margin * 2.0 {
                        Self::append_clipped_rect_vertices(
                            tile,
                            Rect::new(
                                tile.bounds.x + tm.bounds.x + text_margin - scroll_x,
                                tile.bounds.y + effective_y + text_margin - scroll_y,
                                tm.bounds.width - text_margin * 2.0,
                                (tm.font_size_px * 1.2).min(tm.bounds.height - text_margin * 2.0),
                            ),
                            sw,
                            sh,
                            self.gpu_color(Rgba {
                                a: tm.color.a * tile_opacity,
                                ..tm.color
                            }),
                            vertices,
                        );
                    }
                }
            }
            NodeData::HitRegion(hr) => {
                if !sdf_owns_tree {
                    let tint = (scene.overlay.tile_composer_nodes.get(&tile.id) != Some(&node_id))
                        .then(|| hit_region_tint(hr, node_id, scene, &self.token_map))
                        .flatten();
                    if let Some(color) = tint {
                        Self::append_clipped_rect_vertices(
                            tile,
                            Rect::new(
                                tile.bounds.x + hr.bounds.x - scroll_x,
                                tile.bounds.y + effective_y - scroll_y,
                                hr.bounds.width,
                                hr.bounds.height,
                            ),
                            sw,
                            sh,
                            self.gpu_color_raw(color),
                            vertices,
                        );
                    }
                }
            }
            NodeData::StaticImage(img) => {
                // If a GPU texture is cached for this resource, emit a textured
                // draw command with fit-mode UV calculations.
                if let Some(entry) = self.image_texture_cache.get(&img.resource_id) {
                    let (dx, dy, dw, dh, uv_rect) = compute_fit_mode(
                        img.fit_mode,
                        tile.bounds.x + img.bounds.x - scroll_x,
                        tile.bounds.y + effective_y - scroll_y,
                        img.bounds.width,
                        img.bounds.height,
                        entry.width,
                        entry.height,
                    );
                    if let Some((clipped, clipped_uv)) =
                        Self::clipped_textured_rect(tile, Rect::new(dx, dy, dw, dh), uv_rect)
                    {
                        textured_cmds.push(TexturedDrawCmd {
                            source: super::draw_cmds::ImageSource::Generic,
                            resource_id: img.resource_id,
                            x: clipped.x,
                            y: clipped.y,
                            w: clipped.width,
                            h: clipped.height,
                            uv_rect: clipped_uv,
                            // Fade the image with the whole tile (drag + portal
                            // transition), matching the tile backdrop/text so a
                            // faded/resized tile stays uniform.
                            tint: [1.0, 1.0, 1.0, tile_opacity],
                        });
                    }
                } else {
                    // Fallback: warm-gray placeholder when bytes not registered.
                    let outer_color = [0.55_f32, 0.50, 0.45, tile_opacity];
                    Self::append_clipped_rect_vertices(
                        tile,
                        Rect::new(
                            tile.bounds.x + img.bounds.x - scroll_x,
                            tile.bounds.y + effective_y - scroll_y,
                            img.bounds.width,
                            img.bounds.height,
                        ),
                        sw,
                        sh,
                        self.gpu_color_raw(outer_color),
                        vertices,
                    );

                    // Placeholder accent margin is token-driven
                    // (portal.spacing.image_margin_px); default equals the historical
                    // 4.0 literal (no visual regression).
                    let margin = resolve_tile_spacing_tokens(&self.token_map).image_margin_px;
                    if img.bounds.width > margin * 2.0 && img.bounds.height > margin * 2.0 {
                        let accent_color = [0.75_f32, 0.70, 0.65, tile_opacity];
                        Self::append_clipped_rect_vertices(
                            tile,
                            Rect::new(
                                tile.bounds.x + img.bounds.x + margin - scroll_x,
                                tile.bounds.y + effective_y + margin - scroll_y,
                                img.bounds.width - margin * 2.0,
                                img.bounds.height - margin * 2.0,
                            ),
                            sw,
                            sh,
                            self.gpu_color_raw(accent_color),
                            vertices,
                        );
                    }
                }
            }
        }

        // Render children
        for child_id in &node.children {
            self.render_node(*child_id, tile, scene, vertices, textured_cmds, sw, sh);
        }
    }
}

/// Self-heal the vertical-flow markdown fallback cache: for each flow
/// child markdown node missing from BOTH the authoritative `MarkdownCache` and the
/// `fallback` side cache, parse it ONCE with its scoped tokens and store it in
/// `fallback` — mirroring the render path's own check-then-store
/// (`collect_text_items_from_node`). Content over the async-parse threshold
/// authoritative-misses for several frames after a commit; without this, the flow
/// measurement would re-parse it every frame of that window. Idempotent: once a
/// node's key is in `fallback` (or the authoritative snapshot lands), a later call
/// finds it and does not re-parse, so large content re-parses at most once per
/// content version.
///
/// The raw / pixel-bearing-color-run fork never parses markdown, so those nodes
/// are skipped. The scope (portal vs generic tokens) is chosen exactly as
/// `prime_markdown_cache` chooses it, and the key is taken from `node_key_cache`
/// (already scope-baked) or computed with the same scoped tokens on a miss, so the
/// stored entry is keyed identically to what the render path will look up.
#[allow(clippy::too_many_arguments)]
fn heal_flow_markdown_fallback(
    authoritative: &crate::markdown::MarkdownCache,
    fallback: &mut std::collections::HashMap<[u8; 32], crate::markdown::ParsedMarkdown>,
    node_key_cache: &std::collections::HashMap<SceneId, [u8; 32]>,
    nodes: &std::collections::HashMap<SceneId, Node>,
    flow_child_ids: &std::collections::HashSet<SceneId>,
    portal_node_ids: &std::collections::HashSet<SceneId>,
    portal_tokens: &crate::markdown::MarkdownTokens,
    generic_tokens: &crate::markdown::MarkdownTokens,
) {
    for id in flow_child_ids {
        let Some(node) = nodes.get(id) else {
            continue;
        };
        let NodeData::TextMarkdown(tm) = &node.data else {
            continue;
        };
        // The raw/color-run branch measures un-parsed content, so it needs no
        // cached parse and must not be filled here.
        if crate::text::markdown_node_has_pixel_runs(tm) {
            continue;
        }
        let tokens = if portal_node_ids.contains(id) {
            portal_tokens
        } else {
            generic_tokens
        };
        let key = node_key_cache
            .get(id)
            .copied()
            .unwrap_or_else(|| crate::markdown::MarkdownCache::compute_key(&tm.content, tokens));
        // Already authoritative, or already self-healed → no parse this frame.
        if authoritative.get_by_key(&key).is_some() || fallback.contains_key(&key) {
            continue;
        }
        fallback.insert(
            key,
            crate::markdown::parse_markdown_subset(&tm.content, tokens),
        );
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::markdown::{
        CodePanelKind, CodePanelSpan, MarkdownCache, MarkdownTokens, PARSE_MARKDOWN_SUBSET_CALLS,
    };
    use crate::renderer::token_colors::{
        parse_hex_color, resolve_composer_overlay_tokens, resolve_jump_to_latest_tokens,
        resolve_resize_grip_tokens, resolve_token_color,
    };
    use std::collections::{HashMap, HashSet};
    use tze_hud_scene::types::{
        FontFamily, Node, NodeData, NodeLayout, Rect, Rgba, SceneId, TextAlign, TextMarkdownNode,
        TextOverflow,
    };

    #[test]
    fn hit_region_tints_use_state_tokens_and_respect_local_overrides() {
        let (node_id, mut region, mut scene, mut tokens) = (
            SceneId::new(),
            HitRegionNode::default(),
            SceneGraph::new(320.0, 200.0),
            DesignTokenMap::new(),
        );
        assert_eq!(hit_region_tint(&region, node_id, &scene, &tokens), None);
        scene.hit_region_states.insert(
            node_id,
            HitRegionLocalState {
                hovered: true,
                ..HitRegionLocalState::new(node_id)
            },
        );
        assert_eq!(
            hit_region_tint(&region, node_id, &scene, &tokens),
            Some([1.0, 1.0, 1.0, 0.1])
        );
        for (k, v) in [
            ("tile.hit_region.hover.color", "#00FF00"),
            ("tile.hit_region.hover.opacity", "0.6"),
            ("tile.hit_region.pressed.color", "#FF0000"),
            ("tile.hit_region.pressed.opacity", "0.35"),
        ] {
            tokens.insert(k.into(), v.into());
        }
        assert_eq!(
            hit_region_tint(&region, node_id, &scene, &tokens),
            Some([0.0, 1.0, 0.0, 0.6])
        );
        scene.hit_region_states.get_mut(&node_id).unwrap().pressed = true;
        assert_eq!(
            hit_region_tint(&region, node_id, &scene, &tokens),
            Some([1.0, 0.0, 0.0, 0.35])
        );
        region.local_style.pressed_tint = Some(Rgba::new(0.0, 0.0, 1.0, 0.0));
        assert_eq!(hit_region_tint(&region, node_id, &scene, &tokens), None);
        region.local_style.pressed_tint = None;
        for (k, v, want) in [
            ("tile.hit_region.pressed.opacity", "0", None),
            (
                "tile.hit_region.pressed.opacity",
                "0.35",
                Some([1.0, 0.0, 0.0, 0.35]),
            ),
            ("tile.hit_region.pressed.color", "#FF000000", None),
            ("tile.hit_region.pressed.color", "invalid", None),
        ] {
            tokens.insert(k.into(), v.into());
            if v != "invalid" {
                assert_eq!(hit_region_tint(&region, node_id, &scene, &tokens), want);
            }
        }
        tokens.insert("tile.hit_region.pressed.opacity".into(), "NaN".into());
        assert_eq!(
            hit_region_tint(&region, node_id, &scene, &tokens),
            Some([0.0, 0.0, 0.0, 0.15])
        );
    }

    #[test]
    fn dots_anchor_bottom_right_and_resize_grip_colors_switch_on_hover() {
        let region = Rect::new(50.0, 40.0, 300.0, 200.0);
        let mut columns = [0; 3];
        for dot in Compositor::resize_grip_dot_rects(region, 30.0, (false, false)) {
            assert!(
                dot.width > 0.0 && dot.height > 0.0 && dot.x >= 320.0 && dot.x + dot.width <= 350.0
            );
            assert!(dot.y >= 210.0 && dot.y + dot.height <= 240.0);
            columns[((dot.x - 320.0) / 10.0).floor() as usize] += 1;
        }
        assert_eq!(columns, [1, 2, 3]);
        for size in [0.0, -5.0] {
            assert!(
                Compositor::resize_grip_dot_rects(region, size, (false, false))
                    .iter()
                    .all(|d| d.width == 0.0 && d.height == 0.0)
            );
        }
        let default_grip = resolve_resize_grip_tokens(&HashMap::new());
        assert!(
            default_grip.size_px > 0.0
                && (0..3).all(|c| default_grip.hover_color[c] > default_grip.color[c])
        );
        let grip = resolve_resize_grip_tokens(&HashMap::from([
            ("portal.window.resize_grip.size_px".into(), "20".into()),
            ("portal.window.resize_grip.color".into(), "#101010".into()),
            (
                "portal.window.resize_grip.hover_color".into(),
                "#f0f0f0".into(),
            ),
        ]));
        assert_eq!(grip.size_px, 20.0);
        for (hovered, hex) in [(false, "#101010"), (true, "#f0f0f0")] {
            assert_eq!(
                grip.mark_color(hovered),
                parse_hex_color(hex).unwrap().to_array()
            );
        }
    }

    #[test]
    fn accent_bar_clamps_width_folds_opacity_and_skips_invisible_bars() {
        let color = Rgba::new(0.2, 0.4, 0.6, 1.0);
        let rect = Rect::new(0.0, 0.0, 12.0, 80.0);
        for (width_px, opacity, expected) in [
            (4.0, 0.5, Some((4.0, [0.2, 0.4, 0.6, 0.5]))),
            (9999.0, 1.0, Some((12.0, [0.2, 0.4, 0.6, 1.0]))),
            (0.0, 1.0, None),
            (4.0, 0.0, None),
        ] {
            assert_eq!(
                Compositor::lifecycle_accent_bar_geom(
                    rect,
                    LifecycleAccent { color, width_px },
                    opacity
                ),
                expected
            );
        }
    }

    #[test]
    fn composer_color_distinguishes_normal_capacity_and_placeholder() {
        let t = resolve_composer_overlay_tokens(&HashMap::new());
        let u8c = |r, g, b, a| crate::text::rgba_to_srgb_u8(Rgba::new(r, g, b, a));
        let below = composer_draft_base_color(&t, false, false);
        let at_cap = composer_draft_base_color(&t, true, false);
        assert_eq!(below, u8c(t.text_r, t.text_g, t.text_b, t.text_a));
        assert_eq!(
            at_cap,
            u8c(
                t.at_capacity_r,
                t.at_capacity_g,
                t.at_capacity_b,
                t.at_capacity_a
            )
        );
        assert_ne!(below, at_cap);
        assert_eq!(
            composer_draft_base_color(&t, true, true),
            t.placeholder_color
        );
        let bg = parse_hex_color("#0F1418").unwrap();
        assert!((t.bg_r - bg.r).abs() < 1e-5 && (t.bg_g - bg.g).abs() < 1e-5);
    }

    #[test]
    fn shaped_code_panels_and_separators_follow_wrapped_rows_and_pills_pass_wcag_aa() {
        let plain = "wrapped intro\n\ncode1\ncode2\n";
        let NodeData::TextMarkdown(source) = markdown_node(SceneId::new(), plain).data else {
            unreachable!()
        };
        let layout = tze_hud_scene::PortalDocumentLayout {
            node_id: SceneId::new(),
            signature: [0; 32],
            source,
            tile_size: (200., 200.),
            font_scale: 1.,
            viewport: Rect::new(0., 0., 200., 200.),
            height: 120.,
            line_height: 20.,
            content: plain.into(),
            rows: vec![(0, 0.), (8, 20.), (14, 40.), (15, 60.), (21, 80.)].into(),
            reading: Default::default(),
        };
        let s =
            transcript_separator_rects_shaped(plain, &[14], 0., 0., 200., 20., 2., Some(&layout));
        assert_eq!(s, vec![Rect::new(0., 49., 200., 2.)]);
        let span = CodePanelSpan {
            start_byte: 15,
            end_byte: 26,
            kind: CodePanelKind::Block,
        };
        let p =
            transcript_code_panel_rects(plain, &[span], 0., 0., 200., 20., 4., 2., Some(&layout));
        assert_eq!(p, vec![Rect::new(4., 58., 192., 64.)]);
        // Scrolled code panels & --- separators clip to transcript viewport and drop off-screen.
        let md_tok = MarkdownTokens {
            code_background: Some(Rgba::new(0.1, 0.1, 0.1, 1.)),
            separator_color: Some(Rgba::new(0.3, 0.3, 0.3, 1.)),
            ..Default::default()
        };
        let md = "```\na\nb\n```\n---\n```\nc\nd\n```\n---\n";
        let parsed = crate::markdown::parse_markdown_subset(md, &md_tok);
        let vp = Rect::new(30., 70., 260., 60.);
        let (cs, ss) = (
            Some((4., 2., [0.1, 0.1, 0.1, 1.])),
            Some((2., [0.3, 0.3, 0.3, 1.])),
        );
        for sy in [0.0_f32, 35., 90., 500.] {
            let qs = clip_markdown_decorations(
                &parsed,
                vp.x,
                vp.y - sy,
                vp.width,
                20.,
                vp,
                None,
                cs,
                ss,
            );
            assert_eq!(qs.is_empty(), sy == 500.);
            for (r, _) in qs {
                assert!(r.x >= vp.x && r.y >= vp.y);
                assert!(
                    r.x + r.width <= vp.x + vp.width + 1e-4
                        && r.y + r.height <= vp.y + vp.height + 1e-4
                );
            }
        }
        let lum = |r: f32, g: f32, b: f32| 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let cr = |a: f32, b: f32| (a.max(b) + 0.05) / (a.min(b) + 0.05);
        for name in tze_hud_config::themes::builtin_theme_names() {
            let map = tze_hud_config::themes::builtin_theme(name).unwrap();
            let pill = resolve_jump_to_latest_tokens(&map);
            let bg_l = lum(pill.color_r, pill.color_g, pill.color_b);
            for role in ["color.on_surface", "color.success", "color.error"] {
                let fg = resolve_token_color(&map, role).unwrap();
                assert!(cr(lum(fg.r, fg.g, fg.b), bg_l) >= 4.5, "{name} {role}");
            }
        }
    }

    fn markdown_node(id: SceneId, content: &str) -> Node {
        Node {
            id,
            children: vec![],
            layout: NodeLayout::Absolute,
            data: NodeData::TextMarkdown(TextMarkdownNode {
                content: content.to_string(),
                bounds: Rect::new(0.0, 0.0, 300.0, 40.0),
                font_size_px: 16.0,
                font_family: FontFamily::SystemSansSerif,
                color: Rgba::new(1.0, 1.0, 1.0, 1.0),
                background: None,
                alignment: TextAlign::Start,
                overflow: TextOverflow::Ellipsis,
                color_runs: Box::default(),
            }),
        }
    }

    #[test]
    fn heal_parses_large_content_at_most_once_across_repeated_calls() {
        let child = SceneId::new();
        let content = format!("# Heading\n{}", "lorem ipsum dolor sit amet ".repeat(200));
        assert!(content.len() > 4096);
        let tokens = MarkdownTokens::default();
        let key = MarkdownCache::compute_key(&content, &tokens);
        let keys = HashMap::from([(child, key)]);
        let nodes = HashMap::from([(child, markdown_node(child, &content))]);
        let portal_flow = HashSet::from([child]);
        let mut authoritative = MarkdownCache::new();
        for expected in [1, 0] {
            PARSE_MARKDOWN_SUBSET_CALLS.with(|count| count.set(0));
            let mut fallback = HashMap::new();
            for _ in 0..6 {
                heal_flow_markdown_fallback(
                    &authoritative,
                    &mut fallback,
                    &keys,
                    &nodes,
                    &portal_flow,
                    &portal_flow,
                    &tokens,
                    &tokens,
                );
                assert_eq!(
                    PARSE_MARKDOWN_SUBSET_CALLS.with(|count| count.get()),
                    expected
                );
                assert_eq!(fallback.len(), expected);
                assert_eq!(fallback.contains_key(&key), expected == 1);
            }
            authoritative.prime(&content, &tokens);
        }
    }

    #[test]
    fn significant_degradation_preserves_hidden_tiles_and_opaques_visible_tiles() {
        for (op, lvl, want) in [
            (0.0, DegradationLevel::Simplified, 0.0),
            (0.35, DegradationLevel::Simplified, 1.0),
            (0.35, DegradationLevel::Nominal, 0.35),
        ] {
            assert_eq!(degradation_tile_opacity(op, lvl), want);
        }
    }
}
