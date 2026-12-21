//! Widget and drag-handle geometry methods for the compositor.
//!
//! ## Methods in this file
//!
//! - `resolve_widget_geometry` — convert a `WidgetInstance`/`WidgetDefinition`
//!   pair to pixel bounds using the instance's geometry policy (or the
//!   definition's default).
//! - `scene_id_hex` — format a `SceneId` as a lowercase hex string.
//! - `drag_handle_bounds` — compute the drag-handle rect for an element given
//!   its bounds and the configured `DragHandleStyle`.
//! - `collect_drag_handle_entries` — build the full `Vec<DragHandleEntry>` for
//!   the current frame covering owner-placed widgets, tiles, and zones.
//! - `drag_highlight_cmds` — SDF border commands for the active-drag highlight.
//! - `drag_pill_cmds` — hover-only SDF move pills.
//! - `append_drag_handle_vertices` — resize dots and widget hover hairlines.

use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::*;

use super::Compositor;
use super::draw_cmds::DragHandleEntry;
use super::notification_style::{color as token_color, dp as token_dp, number as token_number};
use super::token_colors::resolve_resize_grip_tokens;
use crate::pipeline::{RectVertex, RoundedRectDrawCmd, rect_vertices};
use tze_hud_config::tokens::DesignTokenMap;

/// Resolved component roles. Defaults live only in the canonical token table.
struct DragHandleStyle {
    width: f32,
    height: f32,
    hit_height: f32,
    gap: f32,
    resize_target: f32,
    radius: f32,
    color: Rgba,
    hover_opacity: f32,
    active_opacity: f32,
    highlight: Rgba,
    highlight_width: f32,
    highlight_radius: f32,
}

impl DragHandleStyle {
    fn resolve(tokens: &DesignTokenMap) -> Self {
        let mut highlight = token_color(tokens, "color.primary");
        highlight.a *= token_number(tokens, "opacity.drag.highlight").clamp(0.0, 1.0);
        Self {
            width: token_dp(tokens, "size.drag.handle_width"),
            height: token_dp(tokens, "size.drag.handle_height"),
            hit_height: token_dp(tokens, "size.drag.hit_height"),
            gap: token_dp(tokens, "space.s"),
            resize_target: token_dp(tokens, "size.drag.resize_target"),
            radius: token_dp(tokens, "shape.full"),
            color: token_color(tokens, "color.on_surface.variant"),
            hover_opacity: token_number(tokens, "opacity.drag.hover").clamp(0.0, 1.0),
            active_opacity: token_number(tokens, "opacity.drag.active").clamp(0.0, 1.0),
            highlight,
            highlight_width: token_dp(tokens, "stroke.border.width"),
            highlight_radius: token_dp(tokens, "shape.l"),
        }
    }
}

impl Compositor {
    fn scene_id_hex(id: SceneId) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(32);
        for b in id.to_bytes_le() {
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Clamp a display-space rect so it stays fully on screen without changing
    /// its top-left anchoring (used for the header-band drag handle, which is the
    /// frame's top strip — not centered like the grip)..
    fn clamp_rect_to_display(r: Rect, sw: f32, sh: f32) -> Rect {
        let x = r.x.clamp(0.0, sw.max(0.0));
        let y = r.y.clamp(0.0, sh.max(0.0));
        let w = r.width.max(1.0).min((sw - x).max(1.0));
        let h = r.height.max(1.0).min((sh - y).max(1.0));
        Rect::new(x, y, w, h)
    }

    /// The move hit row, centred above the element. Drag handles win
    /// hit-testing over banner controls, so a row that would land on a
    /// top-edge alert banner (`avoid`) flips below the element instead.
    fn drag_handle_bounds(
        element_bounds: Rect,
        style: &DragHandleStyle,
        sw: f32,
        sh: f32,
        avoid: &[Rect],
    ) -> Rect {
        let w = style.width.max(1.0).min(sw.max(1.0));
        let h = style.hit_height.max(1.0).min(sh.max(1.0));
        let x = (element_bounds.x + (element_bounds.width - w) * 0.5).clamp(0.0, (sw - w).max(0.0));
        let y_max = (sh - h).max(0.0);
        let above = Rect::new(
            x,
            (element_bounds.y - h - style.gap).clamp(0.0, y_max),
            w,
            h,
        );
        if !avoid.iter().any(|r| r.intersects(&above)) {
            return above;
        }
        let below = element_bounds.y + element_bounds.height + style.gap;
        Rect::new(x, below.clamp(0.0, y_max), w, h)
    }

    /// The drawn extent of each alert-banner stack (zone width, height grown
    /// to its banners): drag hit rows keep off it.
    fn alert_banner_rects(&self, scene: &SceneGraph, sw: f32, sh: f32) -> Vec<Rect> {
        let Some((name, publishes)) = scene
            .zone_registry
            .active_publishes
            .get_key_value("alert-banner")
            .filter(|(_, p)| !p.is_empty())
        else {
            return Vec::new();
        };
        let Some(zone) = scene.zone_registry.zones.get(name) else {
            return Vec::new();
        };
        super::zone_stacks_for(&self.display_layout, name, publishes)
            .iter()
            .map(|stack| {
                let policy =
                    super::policy_for_stack(&zone.rendering_policy, &self.token_map, stack);
                let (x, y, w, h) = super::stack_geometry_in(
                    &self.display_layout,
                    stack,
                    &scene.effective_zone_geometry(zone),
                    sw,
                    sh,
                );
                let layout = self.zone_slot_layout_for_stack(scene, stack, &policy, (y, w, h), sh);
                Rect::new(x, y, w, layout.effective_h)
            })
            .collect()
    }

    /// The pip resize grip: a token-sized square (at most half
    /// the element), inside the element's `(left, top)` corner.
    fn resize_grip_bounds(
        element_bounds: Rect,
        (left, top): (bool, bool),
        style: &DragHandleStyle,
    ) -> Rect {
        let side = style
            .resize_target
            .min(element_bounds.width * 0.5)
            .min(element_bounds.height * 0.5)
            .max(1.0);
        let x = if left {
            element_bounds.x
        } else {
            element_bounds.x + element_bounds.width - side
        };
        let y = if top {
            element_bounds.y
        } else {
            element_bounds.y + element_bounds.height - side
        };
        Rect::new(x, y, side, side)
    }

    pub(super) fn collect_drag_handle_entries(
        &self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
    ) -> Vec<DragHandleEntry> {
        let style = DragHandleStyle::resolve(&self.token_map);
        let scale = tze_hud_config::tokens::px_scale(&self.token_map);
        let banners = self.alert_banner_rects(scene, sw, sh);
        let mut entries: Vec<DragHandleEntry> = Vec::new();

        // Owner-placed widgets are emitted first (paint order) so reverse-order
        // hover traversal gives overlapping tiles and notification cards priority.
        if scene.widgets_shown()
            && let Some(active_tab) = scene.active_tab
        {
            let mut widget_names: Vec<_> = scene
                .widget_registry
                .instances
                .iter()
                .filter(|(name, w)| {
                    !scene.is_dock_widget(name)
                        && w.tab_id == active_tab
                        && scene
                            .widget_registry
                            .active_publishes
                            .get(*name)
                            .is_some_and(|p| !p.is_empty())
                })
                .map(|(name, _)| name.as_str())
                .collect();
            widget_names.sort_unstable();
            for name in widget_names {
                let w = &scene.widget_registry.instances[name];
                let Some(widget_bounds) =
                    tze_hud_widget::resolve_widget_drawn_rect(&scene.widget_registry, w, sw, sh)
                else {
                    continue;
                };
                let id_hex = Self::scene_id_hex(w.id);
                let corner = scene
                    .is_drag_active(w.id)
                    .then(|| {
                        scene
                            .overlay
                            .drag_handle_hit_regions
                            .iter()
                            .filter(|r| r.element_id == w.id)
                            .find_map(|r| r.resize_grip)
                    })
                    .flatten()
                    .unwrap_or_else(|| rect_corner_toward(widget_bounds, sw * 0.5, sh * 0.5));
                entries.push(DragHandleEntry {
                    element_id: w.id,
                    element_kind: DragHandleElementKind::Widget,
                    bounds: Self::resize_grip_bounds(widget_bounds, corner, &style),
                    element_bounds: widget_bounds,
                    interaction_id: format!("{RESIZE_GRIP_PREFIX}{id_hex}"),
                    is_header_band: false,
                    resize_grip: Some(corner),
                });
                entries.push(DragHandleEntry {
                    element_id: w.id,
                    element_kind: DragHandleElementKind::Widget,
                    bounds: Self::drag_handle_bounds(widget_bounds, &style, sw, sh, &banners),
                    element_bounds: widget_bounds,
                    interaction_id: format!("drag-handle:{id_hex}"),
                    is_header_band: false,
                    resize_grip: None,
                });
            }
        }

        // Whole-dock handle stays in the widget paint layer so overlapping
        // portals and notification cards keep hover-reveal priority.
        let primary_target =
            crate::FrameTarget::primary(sw.round().max(1.0) as u32, sh.round().max(1.0) as u32);
        if scene.widgets_shown()
            && scene.dock_has_visible_rows()
            && self
                .dock_draw_display(scene, &primary_target)
                .is_some_and(|d| d.primary)
            && let (Some(dock_id), Some(dock_bounds)) =
                (scene.dock_element_id(), scene.dock_visual_bounds())
        {
            let bounds = Self::drag_handle_bounds(dock_bounds, &style, sw, sh, &banners);
            let id_hex = Self::scene_id_hex(dock_id);
            entries.push(DragHandleEntry {
                element_id: dock_id,
                element_kind: DragHandleElementKind::Zone,
                bounds,
                element_bounds: dock_bounds,
                interaction_id: format!("drag-handle:{id_hex}"),
                is_header_band: false,
                resize_grip: None,
            });
        }

        // Portal frame tiles get a full-width HEADER BAND drag handle instead of
        // the small centered grip — the whole top strip drags like a Windows
        // titlebar. The band height is token-driven; the anchor set
        // comes from the shared structural portal-group resolution so only the
        // frame/anchor tile (not the panes) gets the band.
        let band_h = self
            .token_map
            .get(tze_hud_scene::types::PORTAL_HEADER_DRAG_BAND_TOKEN)
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(tze_hud_scene::types::PORTAL_HEADER_DRAG_BAND_PX_DEFAULT)
            * scale;
        let band_rects: std::collections::HashMap<SceneId, Rect> = scene
            .portal_header_band_anchors(band_h)
            .into_iter()
            .collect();

        for tile in self.policy_visible_tiles(scene) {
            let interaction_id = format!("drag-handle:{}", Self::scene_id_hex(tile.id));
            if let Some(band_rect) = band_rects.get(&tile.id) {
                // Header-band handle: clamp the frame-relative band rect to the
                // display like the grip does, but keep it full-width at the top
                // of the frame (no centering / top-edge straddle).
                let bounds = Self::clamp_rect_to_display(*band_rect, sw, sh);
                entries.push(DragHandleEntry {
                    element_id: tile.id,
                    element_kind: DragHandleElementKind::Tile,
                    bounds,
                    element_bounds: tile.bounds,
                    interaction_id,
                    is_header_band: true,
                    resize_grip: None,
                });
                continue;
            }
            let bounds = Self::drag_handle_bounds(tile.bounds, &style, sw, sh, &banners);
            entries.push(DragHandleEntry {
                element_id: tile.id,
                element_kind: DragHandleElementKind::Tile,
                bounds,
                element_bounds: tile.bounds,
                interaction_id,
                is_header_band: false,
                resize_grip: None,
            });
        }

        let mut zone_names: Vec<_> = scene.shown_zone_publishes().map(|(name, _)| name).collect();
        zone_names.sort_unstable();
        for zone_name in zone_names {
            if zone_name == "ambient-background" {
                continue;
            }
            if scene
                .zone_registry
                .active_publishes
                .get(zone_name)
                .is_none_or(|p| p.is_empty())
            {
                continue;
            }
            let zone_def = match scene.zone_registry.zones.get(zone_name) {
                Some(z) => z,
                None => continue,
            };
            // Drag handles clamp to the primary display; zones placed on
            // another display are not draggable.
            if self.display_layout.zone_display_rect(zone_name).is_some() {
                continue;
            }
            let (x, y, w, h) =
                Self::resolve_zone_geometry(&scene.effective_zone_geometry(zone_def), sw, sh);
            // A status-bar card's handle sits on the card it draws, not on the
            // maximum region the card may grow to.
            let zone_rect = Rect::new(x, y, w, h);
            let records = scene.zone_registry.active_publishes.get(zone_name);
            let card = records.and_then(|publishes| {
                self.status_bar_card(
                    zone_name,
                    publishes,
                    zone_def.contention_policy,
                    &zone_def.rendering_policy,
                    zone_rect,
                )
            });
            if card.is_none()
                && records
                    .and_then(|p| p.last())
                    .is_some_and(|r| matches!(r.content, ZoneContent::StatusBar(_)))
            {
                continue;
            }
            let element_bounds_zone = card.map_or(zone_rect, |c| c.rect);
            let element_bounds_zone = if zone_name == "subtitle" {
                let Some(ZoneContent::StreamText(text)) = scene
                    .zone_registry
                    .active_publishes
                    .get(zone_name)
                    .and_then(|records| records.last())
                    .map(|r| &r.content)
                else {
                    continue;
                };
                let Some(pill) =
                    self.subtitle_layout(zone_name, text, &zone_def.rendering_policy, zone_rect)
                else {
                    continue;
                };
                pill.rect
            } else {
                element_bounds_zone
            };
            // The banner's own row keeps its place; others keep off it.
            let avoid: &[Rect] = if super::token_colors::is_alert_banner_zone(zone_name) {
                &[]
            } else {
                &banners
            };
            let bounds = Self::drag_handle_bounds(element_bounds_zone, &style, sw, sh, avoid);
            let id_hex = Self::scene_id_hex(zone_def.id);
            entries.push(DragHandleEntry {
                element_id: zone_def.id,
                element_kind: DragHandleElementKind::Zone,
                bounds,
                element_bounds: element_bounds_zone,
                interaction_id: format!("drag-handle:{id_hex}"),
                is_header_band: false,
                resize_grip: None,
            });
            if zone_name.as_str() == PIP_ZONE {
                // The grip faces the display centre, but keeps the corner it
                // was pressed in while a drag is active: a pip grown across
                // the centre must not move its grip out from under the pointer.
                // A plain move freezes it too; intended, as the runtime pins
                // the grip's own corner from the press.
                let corner = scene
                    .is_drag_active(zone_def.id)
                    .then(|| {
                        scene
                            .overlay
                            .drag_handle_hit_regions
                            .iter()
                            .filter(|r| r.element_id == zone_def.id)
                            .find_map(|r| r.resize_grip)
                    })
                    .flatten()
                    .unwrap_or_else(|| rect_corner_toward(element_bounds_zone, sw * 0.5, sh * 0.5));
                entries.push(DragHandleEntry {
                    element_id: zone_def.id,
                    element_kind: DragHandleElementKind::Zone,
                    bounds: Self::resize_grip_bounds(element_bounds_zone, corner, &style),
                    element_bounds: element_bounds_zone,
                    interaction_id: format!("{RESIZE_GRIP_PREFIX}{id_hex}"),
                    is_header_band: false,
                    resize_grip: Some(corner),
                });
            }
        }

        entries
    }

    /// The active-drag highlight: a token-driven inside border
    /// on the dragged element (occupied slots for notification stacks), drawn just before
    /// the drag-handle pass (so above widgets). Per the drag-to-reposition
    /// spec: no drop shadows, scale pulses, or animated transitions.
    pub(super) fn drag_highlight_cmds(
        &self,
        scene: &SceneGraph,
        handles: &[DragHandleEntry],
    ) -> Vec<RoundedRectDrawCmd> {
        let style = DragHandleStyle::resolve(&self.token_map);
        handles
            .iter()
            // The pip's grip shares its element with the move handle: one
            // border per element.
            .filter(|entry| entry.resize_grip.is_none() && scene.is_drag_active(entry.element_id))
            .filter_map(|entry| {
                let mut bounds = entry.element_bounds;
                let mut radius = style.highlight_radius;
                if entry.element_kind == DragHandleElementKind::Zone {
                    if scene.dock_element_id() == Some(entry.element_id) {
                        radius = if self.degradation_policy.level
                            >= tze_hud_scene::DegradationLevel::Simplified
                        {
                            0.0
                        } else {
                            token_dp(&self.token_map, "shape.m")
                        };
                    } else {
                        let zone = scene.zone_by_id(entry.element_id)?;
                        let publishes = scene.zone_registry.active_publishes.get(&zone.name)?;
                        let zone_tokens = self.zone_tokens(&zone.name);
                        if matches!(zone.contention_policy, ContentionPolicy::Stack { .. })
                            && publishes
                                .iter()
                                .any(|p| matches!(p.content, ZoneContent::Notification(_)))
                        {
                            let slots = self.zone_slot_layout(
                                scene,
                                &zone.name,
                                publishes,
                                &zone.rendering_policy,
                                bounds.height,
                                bounds.width,
                            );
                            let (_, card) = slots.iter_visible(bounds).last()?;
                            bounds.height = card.y + card.height - bounds.y;
                        }
                        radius = if self.degradation_policy.level
                            >= tze_hud_scene::DegradationLevel::Simplified
                            || zone.name == PIP_ZONE
                        {
                            0.0
                        } else if zone.name == "subtitle" {
                            token_dp(zone_tokens, "shape.l")
                        } else if publishes
                            .last()
                            .is_some_and(|p| matches!(p.content, ZoneContent::StatusBar(_)))
                        {
                            super::status_bar::StatusStyle::resolve(
                                zone_tokens,
                                &zone.rendering_policy,
                            )
                            .radius
                        } else if let Some(r) = zone.rendering_policy.backdrop_radius {
                            r
                        } else if super::token_colors::is_alert_banner_zone(&zone.name) {
                            token_dp(zone_tokens, "shape.alert")
                        } else {
                            token_dp(zone_tokens, "shape.notification")
                        };
                    }
                }
                Some(
                    self.border_only_cmd(
                        bounds,
                        radius
                            .min(bounds.width * 0.5)
                            .min(bounds.height * 0.5)
                            .max(0.0),
                        style.highlight_width,
                        style.highlight,
                    ),
                )
            })
            .collect()
    }

    /// A single SDF pill, shown by element hover or an active press/drag. The
    /// full portal band retains its input precedence but never paints a slab.
    pub(super) fn drag_pill_cmds(
        &self,
        scene: &SceneGraph,
        handles: &[DragHandleEntry],
    ) -> Vec<RoundedRectDrawCmd> {
        let style = DragHandleStyle::resolve(&self.token_map);
        handles
            .iter()
            .filter_map(|entry| {
                if entry.resize_grip.is_some() {
                    return None;
                }
                let local = scene
                    .overlay
                    .chrome_states
                    .get(&entry.interaction_id)
                    .copied()
                    .unwrap_or_default();
                let active = local.pressed || scene.is_drag_active(entry.element_id);
                if !active && !local.hovered && self.drag_handle_hover != Some(entry.element_id) {
                    return None;
                }
                let width = style.width.min(entry.bounds.width);
                let height = style.height.min(entry.bounds.height);
                let row = if entry.is_header_band {
                    style.hit_height.min(entry.bounds.height)
                } else {
                    entry.bounds.height
                };
                let mut color = style.color;
                color.a *= if active {
                    style.active_opacity
                } else {
                    style.hover_opacity
                };
                Some(RoundedRectDrawCmd {
                    x: entry.bounds.x + (entry.bounds.width - width) * 0.5,
                    y: entry.bounds.y + (row - height) * 0.5,
                    width,
                    height,
                    radius: style.radius.min(width * 0.5).min(height * 0.5),
                    color: self.gpu_color(color),
                    border: None,
                    clip: None,
                })
            })
            .collect()
    }

    /// Resize dot marks (always shown on `pip`, hover-revealed with a
    /// `stroke.border.width` bounding hairline on owner-placed widgets).
    pub(super) fn append_drag_handle_vertices(
        &self,
        scene: &SceneGraph,
        handles: &[DragHandleEntry],
        vertices: &mut Vec<RectVertex>,
        sw: f32,
        sh: f32,
    ) {
        let style = DragHandleStyle::resolve(&self.token_map);
        let tokens = resolve_resize_grip_tokens(&self.token_map);
        for entry in handles {
            let Some(corner) = entry.resize_grip else {
                continue;
            };
            let local = scene
                .overlay
                .chrome_states
                .get(&entry.interaction_id)
                .copied()
                .unwrap_or_default();
            let active = local.hovered || local.pressed || scene.is_drag_active(entry.element_id);
            if entry.element_kind == DragHandleElementKind::Widget {
                if !active && self.drag_handle_hover != Some(entry.element_id) {
                    continue;
                }
                let mut line_color = style.color;
                line_color.a *= style.hover_opacity;
                let line = self.gpu_color_raw(line_color.to_array());
                let b = entry.element_bounds;
                let w = style.highlight_width;
                if w > 0.0 {
                    for (rx, ry, rw, rh) in [
                        (b.x, b.y, b.width, w),
                        (b.x, (b.y + b.height - w).max(b.y), b.width, w),
                        (b.x, b.y, w, b.height),
                        ((b.x + b.width - w).max(b.x), b.y, w, b.height),
                    ] {
                        vertices.extend_from_slice(&rect_vertices(rx, ry, rw, rh, sw, sh, line));
                    }
                }
            }
            let (side, color) = if entry.element_kind == DragHandleElementKind::Zone {
                // PIP resize grip: semantic surface scrim + on_surface dots (>=3:1 over any media).
                let side = token_dp(&self.token_map, "space.m")
                    .min(entry.bounds.width)
                    .min(entry.bounds.height);
                let mut scrim = token_color(&self.token_map, "color.surface");
                scrim.a = token_number(&self.token_map, "opacity.scrim").clamp(0.80, 1.0);
                let pad = token_dp(&self.token_map, "stroke.border.width");
                let (left, top) = corner;
                let gx = if left {
                    entry.bounds.x
                } else {
                    entry.bounds.x + entry.bounds.width - side
                };
                let gy = if top {
                    entry.bounds.y
                } else {
                    entry.bounds.y + entry.bounds.height - side
                };
                let sx = (gx - pad).max(entry.bounds.x);
                let sy = (gy - pad).max(entry.bounds.y);
                let sw_box = (gx + side + pad).min(entry.bounds.x + entry.bounds.width) - sx;
                let sh_box = (gy + side + pad).min(entry.bounds.y + entry.bounds.height) - sy;
                if sw_box > 0.0 && sh_box > 0.0 {
                    vertices.extend_from_slice(&rect_vertices(
                        sx,
                        sy,
                        sw_box,
                        sh_box,
                        sw,
                        sh,
                        self.gpu_color(scrim),
                    ));
                }
                let mut fg = token_color(&self.token_map, "color.on_surface");
                fg.a = if active { 1.0 } else { 0.90 };
                (side, self.gpu_color(fg))
            } else {
                let side = tokens
                    .size_px
                    .min(entry.bounds.width)
                    .min(entry.bounds.height);
                (side, self.gpu_color_raw(tokens.mark_color(active)))
            };
            for dot in Self::resize_grip_dot_rects(entry.bounds, side, corner) {
                if dot.width > 0.0 {
                    vertices.extend_from_slice(&rect_vertices(
                        dot.x, dot.y, dot.width, dot.height, sw, sh, color,
                    ));
                }
            }
        }
    }
}
