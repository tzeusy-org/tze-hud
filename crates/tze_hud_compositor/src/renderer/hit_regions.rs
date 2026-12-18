//! Hit-region population methods for the compositor.
//!
//! ## Methods in this file
//!
//! - `populate_drag_handle_hit_regions_from` — populate drag-handle hit regions
//!   from the `collect_drag_handle_entries` result a frame already holds.
//! - `collect_context_menu` — build vertices for the drag-handle reset
//!   context menu popup when one is showing.
//! - `populate_zone_hit_regions` — recompute zone interaction hit regions
//!   (dismiss and action buttons) for the current frame. Also recomputes the
//!   runtime "jump to latest" pill hit region for scrolled-back portal tiles
//!   via `populate_jump_to_latest_hit_regions`.

use std::collections::HashMap;

use tze_hud_scene::DegradationLevel;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::graph::overlay::{NotificationControl, NotificationGeometry};
use tze_hud_scene::types::*;

use super::Compositor;
use super::draw_cmds::DragHandleEntry;
use super::token_colors::{
    canonical_color, canonical_number, resolve_jump_to_latest_tokens,
    resolve_scroll_indicator_tokens, resolve_tile_close_tokens, resolve_token_color,
    tile_close_button_bounds,
};
use crate::pipeline::{RoundedRectBorder, RoundedRectDrawCmd};

/// Interaction id for the right-click "Reset to default" context menu item in
/// `SceneGraph::overlay.chrome_states`.
pub const CONTEXT_MENU_RESET_INTERACTION_ID: &str = "context-menu:reset";

impl Compositor {
    /// Populate drag-handle hit regions from a `collect_drag_handle_entries`
    /// result (called by `render_frame_headless` and the windowed frame path).
    pub(super) fn populate_drag_handle_hit_regions_from(
        &self,
        scene: &mut SceneGraph,
        handles: Vec<DragHandleEntry>,
    ) {
        scene.overlay.drag_handle_hit_regions.clear();
        for (tab_order, entry) in (0_u32..).zip(handles.into_iter()) {
            let hit_region = HitRegionNode {
                bounds: entry.bounds,
                interaction_id: entry.interaction_id.clone(),
                accepts_focus: false,
                accepts_pointer: true,
                auto_capture: false,
                ..Default::default()
            };
            scene
                .overlay
                .drag_handle_hit_regions
                .push(DragHandleHitRegion {
                    element_id: entry.element_id,
                    element_kind: entry.element_kind,
                    bounds: entry.bounds,
                    element_bounds: Some(entry.element_bounds),
                    interaction_id: entry.interaction_id,
                    hit_region,
                    tab_order,
                    is_header_band: entry.is_header_band,
                    resize_grip: entry.resize_grip,
                });
        }

        prune_chrome_states(scene);
    }

    // ── Chrome context menu rendering ─────────────────────────────

    /// Resolve the single-item menu once for this frame. Its one action rect is
    /// also its painted footprint and OS capture region; no invisible padding
    /// can activate a different surface. Text shares the compositor's font owner.
    pub(super) fn collect_context_menu(
        &mut self,
        scene: &mut SceneGraph,
        sw: f32,
        sh: f32,
    ) -> (Vec<RoundedRectDrawCmd>, Vec<crate::text::TextItem>) {
        let Some(menu) = scene.overlay.drag_handle_context_menu.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        if !self
            .collect_drag_handle_entries(scene, sw, sh)
            .iter()
            .any(|h| h.element_id == menu.element_id)
        {
            scene.overlay.drag_handle_context_menu = None;
            scene.bump_geometry_epoch();
            return (Vec::new(), Vec::new());
        }
        let viewport = menu.viewport.unwrap_or(Rect::new(0.0, 0.0, sw, sh));
        let scale = menu
            .px_scale
            .unwrap_or_else(|| tze_hud_config::tokens::px_scale(&self.token_map));
        let token_num = |key: &str| {
            self.token_map
                .get(key)
                .and_then(|s| tze_hud_config::tokens::parse_numeric(s))
                .filter(|n| *n >= 0.0)
                .unwrap_or_else(|| canonical_number(key))
        };
        let font_px = token_num("type.body.m.size") * scale;
        let line_h = token_num("type.body.m.line_height") * scale;
        let weight = (token_num("type.body.m.weight") as u16).clamp(100, 900);
        let padding = token_num("space.s") * scale;
        let min_h = token_num("space.xxl") * scale;
        let radius = if self.degradation_policy.level >= DegradationLevel::Simplified {
            0.0
        } else {
            token_num("shape.s") * scale
        };
        let border_w = token_num("stroke.border.width") * scale;
        let Some(tr) = self.text_rasterizer.as_mut() else {
            scene
                .overlay
                .drag_handle_context_menu
                .as_mut()
                .unwrap()
                .reset_button_rect = None;
            return (Vec::new(), Vec::new());
        };
        let label = "Reset to default";
        let label_w = tr
            .measure_single_line(label, font_px, FontFamily::SystemSansSerif, weight)
            .ceil()
            + 1.0;
        let w = (label_w + padding * 2.0)
            .max(min_h)
            .min(viewport.width.max(1.0));
        let h = min_h.max(line_h + padding).min(viewport.height.max(1.0));
        let rect = Rect::new(
            menu.anchor_x
                .clamp(viewport.x, viewport.x + (viewport.width - w).max(0.0)),
            menu.anchor_y
                .clamp(viewport.y, viewport.y + (viewport.height - h).max(0.0)),
            w,
            h,
        );
        let color = |key| {
            resolve_token_color(&self.token_map, key)
                .or_else(|| canonical_color(key))
                .expect("canonical context menu color")
        };
        let mut background = color("color.surface.container.highest");
        let foreground = color("color.on_surface");
        let outline = color("color.outline");
        let local = scene
            .overlay
            .chrome_states
            .get(CONTEXT_MENU_RESET_INTERACTION_ID)
            .copied()
            .unwrap_or_default();
        let state_alpha = if local.pressed {
            token_num("state.pressed.opacity").clamp(0.0, 1.0)
        } else if local.hovered {
            token_num("state.hover.opacity").clamp(0.0, 1.0)
        } else {
            0.0
        };
        if state_alpha > 0.0 {
            background = Rgba::new(
                background.r + (foreground.r - background.r) * state_alpha,
                background.g + (foreground.g - background.g) * state_alpha,
                background.b + (foreground.b - background.b) * state_alpha,
                background.a + (1.0 - background.a) * state_alpha,
            );
        }
        let policy = RenderingPolicy {
            font_size_px: Some(font_px),
            font_weight: Some(weight),
            text_color: Some(foreground),
            margin_px: Some(0.0),
            ..Default::default()
        };
        let mut text = crate::text::TextItem::from_zone_policy(
            label,
            rect.x + padding,
            rect.y + (rect.height - line_h) * 0.5,
            (w - padding * 2.0).max(1.0),
            line_h,
            &policy,
            1.0,
            1.0,
        );
        text.line_height_multiplier = if font_px > 0.0 { line_h / font_px } else { 1.0 };
        text.clip_pixel_x = rect.x;
        text.clip_pixel_y = rect.y;
        text.clip_bounds_width = rect.width;
        text.clip_bounds_height = rect.height;
        scene
            .overlay
            .drag_handle_context_menu
            .as_mut()
            .unwrap()
            .reset_button_rect = Some(rect);
        let cmd = RoundedRectDrawCmd {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            radius: radius.min(rect.width * 0.5).min(rect.height * 0.5).max(0.0),
            color: self.gpu_color(background),
            border: (border_w > 0.0).then(|| RoundedRectBorder {
                width: border_w,
                color: self.gpu_color(outline),
            }),
            clip: None,
        };
        (vec![cmd], vec![text])
    }

    /// Recompute the zone interaction hit regions for the current frame:
    /// notification dismiss and action buttons (see
    /// [`populate_notification_hit_regions`]), then the runtime "jump to latest"
    /// pill for scrolled-back portal tiles.
    ///
    /// # Called by
    ///
    /// Called after a frame render completes to refresh `scene.overlay.zone_hit_regions`
    /// for the next frame's hit-testing.  This prepares `SceneGraph::hit_test` to
    /// return `ZoneInteraction` for zone affordances based on the most recently
    /// rendered layout.
    pub fn populate_zone_hit_regions(&self, scene: &mut SceneGraph, sw: f32, sh: f32) {
        let mut tab_order = populate_notification_hit_regions_in(
            scene,
            &self.display_layout,
            sw,
            sh,
            &self.token_map,
            &self.notification_layouts,
            Some(&self.notification_reply_visual_layout),
        );
        let now = self
            .last_animation_frame_at
            .unwrap_or_else(std::time::Instant::now);
        self.publish_notification_reveal_geometry(scene);
        for card in &mut scene.overlay.notification_geometry {
            let zone = self.zone_animation_states.get(&card.zone_name);
            let publication = self
                .pub_animation_states
                .get(&card.zone_name)
                .and_then(|states| states.get(&card.publication_id));
            // The renderer bypasses both zone and publication fades at this
            // degradation level; retained animation state did not affect pixels.
            card.state = if self.degradation_policy.level >= DegradationLevel::Simplified {
                "shown"
            } else if publication.is_some_and(|s| s.fade_start.is_some())
                || zone.is_some_and(|s| s.target_opacity == 0.0)
            {
                "exiting"
            } else if zone.is_some_and(|s| !s.is_complete_at(now)) {
                "entering"
            } else {
                "shown"
            };
        }

        // ── Jump-to-latest pill hit region ───────────────────────
        // Foreground drawing and hit targets share exposed pieces. A higher
        // card's body must cover both, including while drag changes its order.
        let indicator = resolve_scroll_indicator_tokens(&self.token_map);
        let tokens = resolve_jump_to_latest_tokens(&self.token_map);
        let regions: Vec<_> =
            Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene)
                .into_iter()
                .rev()
                .map(|tile| {
                    (
                        tile.id,
                        self.jump_to_latest_visible_regions(tile, scene, &tokens, &indicator),
                    )
                })
                .collect();
        for (tile_id, pieces) in regions {
            for bounds in &pieces {
                scene.overlay.zone_hit_regions.push(ZoneHitRegion {
                    publication_id: tze_hud_scene::SceneId::null(),
                    zone_name: "__chrome_jump_to_latest__".to_string(),
                    published_at_wall_us: 0,
                    publisher_namespace: "runtime".to_string(),
                    bounds: *bounds,
                    kind: ZoneInteractionKind::JumpToLatest { tile_id },
                    interaction_id: format!("jump-to-latest:{tile_id}"),
                    tab_order,
                });
            }
            if !pieces.is_empty() {
                tab_order += 1;
            }
        }

        // ── Viewer close button hit region ────────────────────
        // Only the hovered tile has a button, at the exact bounds the renderer
        // draws (`tile_close_button_bounds`). Pointer-up on it dismisses the
        // tile locally; the agent never sees the press.
        if let Some(tile) = self.tile_close_target(scene) {
            let tile_id = tile.id;
            let bounds =
                tile_close_button_bounds(tile.bounds, &resolve_tile_close_tokens(&self.token_map));
            scene.overlay.zone_hit_regions.insert(
                0,
                ZoneHitRegion {
                    publication_id: tze_hud_scene::SceneId::null(),
                    zone_name: "__chrome_tile_close__".to_string(),
                    published_at_wall_us: 0,
                    publisher_namespace: "runtime".to_string(),
                    bounds,
                    kind: ZoneInteractionKind::DismissTile { tile_id },
                    interaction_id: format!("tile-close:{tile_id}"),
                    tab_order,
                },
            );
        }

        // ── Dock roster close (`×`) and collapsed summary hit regions ──
        populate_dock_hit_regions(scene);
    }
}

/// Append runtime-owned dock roster hit regions (`×` on the currently hovered
/// row, and the collapsed summary line when expandable) onto `zone_hit_regions`.
/// Dock controls are pointer-only and never participate in keyboard focus.
pub fn populate_dock_hit_regions(scene: &mut SceneGraph) {
    if !scene.widgets_shown() {
        return;
    }
    let Some(roster) = scene.dock_roster_view() else {
        return;
    };
    if let Some(hovered_ns) = scene.overlay.dock_hovered_row.as_deref()
        && let Some(row) = roster
            .rows
            .iter()
            .find(|r| r.drawn && r.namespace == hovered_ns)
        && let Some(bounds) = row.close_rect
    {
        if let Ok(turn) = scene.dock_reply_target(&row.namespace)
            && let Some(caption) = row.caption_rect
        {
            let send = scene
                .overlay
                .dock_reply
                .as_ref()
                .is_some_and(|view| view.publication_id == turn);
            scene.overlay.zone_hit_regions.push(ZoneHitRegion {
                publication_id: turn,
                zone_name: "__chrome_dock_reply__".into(),
                published_at_wall_us: 0,
                publisher_namespace: row.namespace.clone(),
                bounds: caption,
                kind: ZoneInteractionKind::DockReply { send },
                interaction_id: format!("dock-reply:{turn}:{send}"),
                tab_order: u32::MAX,
            });
        }
        scene.overlay.zone_hit_regions.push(ZoneHitRegion {
            publication_id: tze_hud_scene::SceneId::null(),
            zone_name: "__chrome_dock_close__".to_string(),
            published_at_wall_us: 0,
            publisher_namespace: row.namespace.clone(),
            bounds,
            kind: ZoneInteractionKind::DockCloseSession {
                namespace: row.namespace.clone(),
            },
            interaction_id: format!("dock-close:{}", row.namespace),
            tab_order: u32::MAX,
        });
    }
    if let Some(summary) = &roster.summary
        && summary.expandable
        && summary.rect.width >= 1.0
        && summary.rect.height >= 1.0
    {
        scene.overlay.zone_hit_regions.push(ZoneHitRegion {
            publication_id: tze_hud_scene::SceneId::null(),
            zone_name: "__chrome_dock_expand__".to_string(),
            published_at_wall_us: 0,
            publisher_namespace: "runtime".to_string(),
            bounds: summary.rect,
            kind: ZoneInteractionKind::DockExpandRoster,
            interaction_id: "dock-roster-expand".to_string(),
            tab_order: u32::MAX,
        });
    }
}

/// Recompute the notification hit regions for the current frame.
///
/// Clears `scene.overlay.zone_hit_regions` then repopulates it with dismiss (×)
/// buttons and action buttons for every visible notification slot in every
/// Stack zone that contains `ZoneContent::Notification` publications.
///
/// # Layout
///
/// For each notification slot (heights from `Compositor::zone_slot_layout_with_tokens`, the same layout the renderer uses):
///
/// - **Dismiss button**: a square in the slot's title row at the padding.
///   See `notification_style::dismiss_bounds`.
///
/// - **Action buttons**: a horizontal row at the bottom of the slot.
///   See `NotificationActionLayout::bounds` (shared with the renderer);
///   `n_actions` is capped at `MAX_NOTIFICATION_ACTIONS`.
///
/// Tab order within a slot: dismiss button first, then actions left-to-right.
/// Slots follow the shared zone priority order from top to bottom, matching rendering.
///
/// # Called by
///
/// [`Compositor::populate_zone_hit_regions`] after each rendered frame. The
/// geometry needs no GPU state, so GPU-free harnesses call it directly to make
/// notification buttons clickable through `SceneGraph::hit_test`.
///
/// Returns the next free tab-order index.
pub fn populate_notification_hit_regions(
    scene: &mut SceneGraph,
    sw: f32,
    sh: f32,
    token_map: &HashMap<String, String>,
) -> u32 {
    populate_notification_hit_regions_in(
        scene,
        &crate::display::DisplayLayout::default(),
        sw,
        sh,
        token_map,
        &Default::default(),
        None,
    )
}

/// [`populate_notification_hit_regions`] across the displays of `layout`:
/// per-display stacks, as a windowed frame draws them.
pub fn populate_notification_hit_regions_on(
    scene: &mut SceneGraph,
    layout: &crate::display::DisplayLayout,
    sw: f32,
    sh: f32,
    token_map: &HashMap<String, String>,
    reply_layout: Option<&super::notification_reply::NotificationReplyVisualLayoutHandle>,
) -> u32 {
    populate_notification_hit_regions_in(
        scene,
        layout,
        sw,
        sh,
        token_map,
        &Default::default(),
        reply_layout,
    )
}

/// [`populate_notification_hit_regions`] with zones resolved through a
/// multi-display `layout` (regions land in scene coordinates).
fn populate_notification_hit_regions_in(
    scene: &mut SceneGraph,
    layout: &crate::display::DisplayLayout,
    sw: f32,
    sh: f32,
    token_map: &HashMap<String, String>,
    layouts: &std::cell::RefCell<super::notification_layout::NotificationLayoutCache>,
    reply_layout_out: Option<&super::notification_reply::NotificationReplyVisualLayoutHandle>,
) -> u32 {
    layouts.borrow_mut().retain(scene);
    scene.prune_notification_feedback();
    scene.overlay.zone_hit_regions.clear();
    scene.overlay.notification_geometry.clear();
    let mut tab_order: u32 = 0;
    let mut published_reply_layout = None;

    // Sort zone names for deterministic tab-order assignment across frames.
    // HashMap iteration order is nondeterministic; sorting ensures keyboard
    // focus cycling is stable when multiple interactive zones are present.
    let paint_order: HashMap<String, usize> = scene
        .shown_zone_publishes()
        .enumerate()
        .map(|(rank, (name, _))| (name.clone(), rank))
        .collect();
    let mut zone_names: Vec<_> = paint_order.keys().cloned().collect();
    zone_names.sort_unstable();

    let active = &scene.zone_registry.active_publishes;
    let stacks: Vec<_> = zone_names
        .iter()
        .filter_map(|name| active.get_key_value(name))
        .flat_map(|(name, publishes)| super::zone_stacks_for(layout, name, publishes))
        .collect();
    let split_ranks: Vec<(String, HashMap<tze_hud_scene::SceneId, usize>)> = zone_names
        .iter()
        .filter(|name| stacks.iter().filter(|s| s.name == *name).count() > 1)
        .filter_map(|name| {
            let publishes = active.get(name)?;
            let ranks = Compositor::stack_order(scene, name, publishes)
                .into_iter()
                .enumerate()
                .map(|(rank, index)| (publishes[index].publication_id, rank))
                .collect();
            Some((name.clone(), ranks))
        })
        .collect();
    for stack in &stacks {
        let (zone_name, publishes) = (stack.name, &*stack.publishes);
        if publishes.is_empty() {
            continue;
        }
        let zone_def = match scene.zone_registry.zones.get(zone_name) {
            Some(z) => z,
            None => continue,
        };
        // Only Stack zones with Notification content get interactive regions.
        if !matches!(zone_def.contention_policy, ContentionPolicy::Stack { .. }) {
            continue;
        }

        let policy = super::policy_for_stack(&zone_def.rendering_policy, token_map, stack);
        let policy = policy.as_ref();
        let zone_tokens = tze_hud_config::tokens::for_zone(token_map, &stack.token_key());
        let (zx, zy, zw, zh) = super::stack_geometry_in(
            layout,
            stack,
            &scene.effective_zone_geometry(zone_def),
            sw,
            sh,
        );
        let usable_h = (super::stack_display_bottom_in(layout, stack, sh) - zy).max(1.0);
        let slot_layout = Compositor::zone_slot_layout_with_tokens(
            &zone_tokens,
            scene,
            zone_name,
            publishes,
            policy,
            (zw, zh, usable_h),
            layouts,
        );

        for (pub_idx, card) in slot_layout.iter_visible(Rect::new(zx, zy, zw, zh)) {
            let record = &publishes[pub_idx];
            let n_payload = match &record.content {
                ZoneContent::Notification(n) => n,
                _ => continue, // Only notifications get interactive affordances.
            };

            // ── Dismiss (×) button ────────────────────────────────────────
            // Top-right corner of the slot; same bounds the renderer draws.
            let dismiss_bounds = super::notification_style::dismiss_bounds(
                zone_name,
                &zone_tokens,
                policy,
                card,
                record.caption.as_deref(),
            );
            let dismiss_id = notification_dismiss_interaction_id(zone_name, record);
            let style = super::notification_style::NotificationStyle::for_zone(
                zone_name,
                &zone_tokens,
                policy,
            );
            let font_family = policy.font_family.unwrap_or(FontFamily::SystemSansSerif);
            let goto = {
                let mut cache = layouts.borrow_mut();
                let fonts = cache.fallback_fonts(&zone_tokens);
                super::notification_style::go_to_control(
                    scene,
                    record,
                    &style,
                    card,
                    font_family,
                    fonts,
                )
                .map(|(rect, _)| rect)
            };
            let goto_id = goto.map(|_| notification_go_to_interaction_id(zone_name, record));
            let action_layout = layouts
                .borrow_mut()
                .resolve(&zone_tokens, zone_name, record, policy, card.width)
                .with_reply_height(
                    scene,
                    record,
                    slot_layout.reply_height(record.publication_id),
                );
            let action_rects = action_layout.bounds(card.x, card.y, card.width, card.height);
            let reply = action_layout.reply_bounds(card, &action_rects);
            let reply_caret = reply
                .zip(scene.overlay.notification_reply.as_ref())
                .and_then(|(field, draft)| {
                    let mut cache = layouts.borrow_mut();
                    let (r_style, geom) = super::notification_reply::resolve_reply_geometry(
                        &mut cache,
                        scene,
                        zone_name,
                        &zone_tokens,
                        policy,
                        field,
                        draft,
                    );
                    if reply_layout_out.is_some() {
                        published_reply_layout = Some(super::notification_reply::layout_snapshot(
                            &mut cache,
                            &zone_tokens,
                            draft,
                            field,
                            &r_style,
                            &geom,
                        ));
                    }
                    geom.caret
                });
            let choice = scene
                .overlay
                .notification_choices
                .get(&record.publication_id);
            let chosen = (0..action_rects.len()).find(|&index| {
                choice
                    == Some(&notification_action_interaction_id(
                        zone_name, record, index,
                    ))
            });
            let focus = if scene.overlay.notification_focus.as_ref() == Some(&dismiss_id) {
                Some(NotificationControl::Close)
            } else if goto_id
                .as_ref()
                .is_some_and(|id| Some(id) == scene.overlay.notification_focus.as_ref())
            {
                Some(NotificationControl::GoTo)
            } else {
                (0..action_rects.len())
                    .find(|&index| {
                        scene.overlay.notification_focus.as_ref()
                            == Some(&notification_action_interaction_id(
                                zone_name, record, index,
                            ))
                    })
                    .map(NotificationControl::Action)
            };
            scene
                .overlay
                .notification_geometry
                .push(NotificationGeometry {
                    zone_name: zone_name.clone(),
                    publication_id: record.publication_id,
                    bounds: card,
                    actions: action_rects.clone(),
                    close: dismiss_bounds,
                    goto,
                    reply,
                    reply_caret,
                    has_window_caption: record.window_token.is_some()
                        && style.caption(record.caption.as_deref()).is_some(),
                    focus,
                    chosen,
                    state: "shown",
                });
            // Chosen cards still draw their finite exit, but take no input.
            if choice.is_some() {
                continue;
            }
            if let Some(bounds) = reply {
                scene.overlay.zone_hit_regions.push(ZoneHitRegion {
                    zone_name: zone_name.clone(),
                    publication_id: record.publication_id,
                    published_at_wall_us: record.published_at_wall_us,
                    publisher_namespace: record.publisher_namespace.clone(),
                    bounds,
                    kind: ZoneInteractionKind::ReplyField,
                    interaction_id: format!("zone:{zone_name}:reply:{}", record.publication_id),
                    tab_order,
                });
                tab_order += 1;
            }
            scene.overlay.zone_hit_regions.push(ZoneHitRegion {
                zone_name: zone_name.clone(),
                publication_id: record.publication_id,
                published_at_wall_us: record.published_at_wall_us,
                publisher_namespace: record.publisher_namespace.clone(),
                bounds: dismiss_bounds,
                kind: ZoneInteractionKind::Dismiss,
                interaction_id: dismiss_id,
                tab_order,
            });
            tab_order += 1;
            if let Some((bounds, interaction_id)) = goto.zip(goto_id) {
                scene.overlay.zone_hit_regions.push(ZoneHitRegion {
                    zone_name: zone_name.clone(),
                    publication_id: record.publication_id,
                    published_at_wall_us: record.published_at_wall_us,
                    publisher_namespace: record.publisher_namespace.clone(),
                    bounds,
                    kind: ZoneInteractionKind::GoTo,
                    interaction_id,
                    tab_order,
                });
                tab_order += 1;
            }

            // ── Action buttons ────────────────────────────────────────────
            let n_actions = n_payload.actions.len().min(MAX_NOTIFICATION_ACTIONS);
            if n_actions > 0 {
                for (index, (_action, action_bounds)) in
                    n_payload.actions.iter().zip(action_rects).enumerate()
                {
                    let action_id = notification_action_interaction_id(zone_name, record, index);
                    scene.overlay.zone_hit_regions.push(ZoneHitRegion {
                        zone_name: zone_name.clone(),
                        publication_id: record.publication_id,
                        published_at_wall_us: record.published_at_wall_us,
                        publisher_namespace: record.publisher_namespace.clone(),
                        bounds: action_bounds,
                        kind: ZoneInteractionKind::Action { index },
                        interaction_id: action_id,
                        tab_order,
                    });
                    tab_order += 1;
                }
            }
        }
    }
    if let Some(handle) = reply_layout_out
        && let Ok(mut guard) = handle.lock()
    {
        *guard = published_reply_layout;
    }
    // A zone split across displays tabs through its cards in the one stack
    // order its cards would draw in on a single display, crossing windows.
    for (zone_name, ranks) in split_ranks {
        let members: Vec<usize> = (0..scene.overlay.zone_hit_regions.len())
            .filter(|&i| scene.overlay.zone_hit_regions[i].zone_name == zone_name)
            .collect();
        let regions = &mut scene.overlay.zone_hit_regions;
        let mut orders: Vec<u32> = members.iter().map(|&i| regions[i].tab_order).collect();
        orders.sort_unstable();
        let mut by_stack = members.clone();
        by_stack.sort_by_key(|&i| {
            (
                ranks.get(&regions[i].publication_id).copied(),
                regions[i].tab_order,
            )
        });
        let reordered: Vec<_> = by_stack.iter().map(|&i| regions[i].clone()).collect();
        for ((&slot, mut region), order) in members.iter().zip(reordered).zip(orders) {
            region.tab_order = order;
            regions[slot] = region;
        }
    }
    // Pointer queries are vector-first: later-painted zone groups go first.
    // Stable sorting preserves publication/control precedence inside a zone;
    // tab_order keeps the independent ascending-name keyboard traversal.
    // Runtime jump/close controls are appended/inserted by the caller later.
    scene
        .overlay
        .zone_hit_regions
        .sort_by_key(|region| std::cmp::Reverse(paint_order[&region.zone_name]));
    prune_chrome_states(scene);
    tab_order
}

/// Interaction id of a notification's dismiss (×) button; also the key of its
/// local hover/press state in `scene.overlay.chrome_states`.
pub(super) fn notification_dismiss_interaction_id(
    zone_name: &str,
    record: &ZonePublishRecord,
) -> String {
    format!(
        "zone:{}:dismiss:{}:{}",
        zone_name, record.publication_id, record.publisher_namespace,
    )
}

pub(super) fn notification_go_to_interaction_id(
    zone_name: &str,
    record: &ZonePublishRecord,
) -> String {
    format!(
        "zone:{}:goto:{}:{}",
        zone_name, record.publication_id, record.publisher_namespace
    )
}

/// Interaction id of one notification action button; also the key of its
/// local hover/press state in `scene.overlay.chrome_states`.
pub(super) fn notification_action_interaction_id(
    zone_name: &str,
    record: &ZonePublishRecord,
    index: usize,
) -> String {
    format!(
        "zone:{}:action:{}:{}:{}",
        zone_name, record.publication_id, record.publisher_namespace, index,
    )
}

/// Drop local hover/press state for chrome controls whose hit region is gone
/// (a dismissed notification, a removed tile's drag handle), so stale
/// feedback never outlives its control.
fn prune_chrome_states(scene: &mut SceneGraph) {
    let widgets_shown = scene.widgets_shown();
    let overlay = &mut scene.overlay;
    overlay.chrome_states.retain(|k, _| {
        overlay
            .notification_choices
            .values()
            .any(|chosen| chosen == k)
            || overlay
                .drag_handle_hit_regions
                .iter()
                .any(|r| &r.interaction_id == k)
            || overlay
                .zone_hit_regions
                .iter()
                .any(|r| &r.interaction_id == k)
            || (k == CONTEXT_MENU_RESET_INTERACTION_ID && overlay.drag_handle_context_menu.is_some())
            || (widgets_shown
                && k.strip_prefix("dock-close:")
                    .is_some_and(|ns| overlay.dock_hovered_row.as_deref() == Some(ns)))
    });
}
