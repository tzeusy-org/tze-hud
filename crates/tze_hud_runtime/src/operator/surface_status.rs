//! Admin-only surface observations for real-input validation. JSON is built
//! on request from last-frame geometry and a small main-thread mirror, under
//! one bounded scene acquisition. It never wakes or advances the renderer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::{Value, json};
use tze_hud_compositor::markdown_node_tail_cursor_color;
use tze_hud_scene::{
    HitResult, NodeData, PortalDocumentLayout, PortalPartKind, Rect, SceneGraph, SceneId,
    TextMarkdownNode, ZoneInteractionKind,
};

/// Reads all admin-only UI blocks together; a busy scene yields null geometry blocks.
#[derive(Clone)]
pub struct SurfaceProbe(Arc<dyn Fn() -> SurfaceSnapshot + Send + Sync>);

#[derive(Default)]
pub(crate) struct SurfaceSnapshot {
    pub(crate) portals: Value,
    pub(crate) notifications: Value,
    pub(crate) widgets: Value,
    pub(crate) dock: Option<Value>,
    pub(crate) link_launches: u64,
    /// The overlaid display showing the open control panel.
    pub(crate) panel_display: Option<String>,
    pub(crate) window_activations: u64,
    /// The pointer shape the runtime last applied, or `None` while the app
    /// beneath the overlay owns the pointer.
    pub(crate) cursor: Option<&'static str>,
    /// The pressed link's local feedback: `opening`, `opened` or `failed`.
    pub(crate) link_feedback: Option<&'static str>,
}

impl SurfaceProbe {
    pub(crate) fn read(&self) -> SurfaceSnapshot {
        (self.0)()
    }
}

impl std::fmt::Debug for SurfaceProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SurfaceProbe")
    }
}

/// Keyboard focus and draft length as the main thread last saw them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UiMirror {
    /// Focused `(tile, node)`; `node` is `None` for a tile-level stop.
    pub(crate) focus: Option<(SceneId, Option<SceneId>)>,
    /// Characters in each unsent draft by composer node, focused or kept.
    pub(crate) drafts: HashMap<SceneId, usize>,
    /// Actual runtime hover targets, including their configured trigger inset.
    pub(crate) hover_targets: HashMap<String, Rect>,
    /// OUTPUT reading observations per portal tile (hud-ljhku.2); absent
    /// tiles report `arrow`, no hint and no selection.
    pub(crate) reading: HashMap<SceneId, ReadingUi>,
    /// [`SurfaceSnapshot::panel_display`].
    pub(crate) panel_display: Option<String>,
    /// [`SurfaceSnapshot::cursor`].
    pub(crate) cursor: Option<&'static str>,
    /// The pressed link's local feedback: `opening`, `opened` or `failed`.
    pub(crate) link_feedback: Option<&'static str>,
    pub(crate) window_activations: u64,
}

/// Admin-only OUTPUT reading state of one portal: no text crosses here.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ReadingUi {
    /// `ibeam`, `hand` or `arrow`: the cursor the runtime last resolved.
    pub(crate) cursor: &'static str,
    /// The host the link hover hint shows.
    pub(crate) link_hint: Option<String>,
    /// Characters in the OUTPUT selection.
    pub(crate) selection_chars: usize,
}

/// The main thread's [`UiMirror`], written each settle.
pub(crate) type UiHandle = Arc<StdMutex<UiMirror>>;

/// The admin name of a link feedback state (never the URL).
pub(crate) fn link_feedback_name(state: tze_hud_scene::LinkFeedbackState) -> &'static str {
    match state {
        tze_hud_scene::LinkFeedbackState::Opening => "opening",
        tze_hud_scene::LinkFeedbackState::Opened => "opened",
        tze_hud_scene::LinkFeedbackState::Failed => "failed",
    }
}

/// The admin name of a cursor shape.
pub(crate) fn cursor_name(cursor: tze_hud_input::PortalCursor) -> &'static str {
    use tze_hud_input::PortalCursor as C;
    match cursor {
        C::Default => "arrow",
        C::Pointer => "hand",
        C::Text => "ibeam",
        C::Grab => "grab",
        C::Grabbing => "grabbing",
        C::EwResize => "ew-resize",
        C::NsResize => "ns-resize",
        C::NeswResize => "nesw-resize",
        C::NwseResize => "nwse-resize",
    }
}

/// The status probe for one runtime: reads `scene` (only the scene lock, as
/// the compositor does, waiting up to 100 ms) and the main thread's `ui`.
pub(crate) fn probe(
    scene: Arc<tokio::sync::Mutex<SceneGraph>>,
    ui: UiHandle,
    link_launches: Arc<AtomicU64>,
) -> SurfaceProbe {
    SurfaceProbe(Arc::new(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        loop {
            if let Ok(scene) = scene.try_lock() {
                let ui = ui.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let displays = crate::operator::status::display_rects();
                return SurfaceSnapshot {
                    portals: portals_json(&scene, &ui, &displays),
                    notifications: notifications_json(&scene, &displays),
                    widgets: widgets_json(&scene, &ui, &displays),
                    dock: dock_json(&scene),
                    panel_display: ui.panel_display,
                    link_launches: link_launches.load(Ordering::Relaxed),
                    window_activations: ui.window_activations,
                    cursor: ui.cursor,
                    link_feedback: ui.link_feedback,
                };
            }
            if std::time::Instant::now() >= deadline {
                let ui = ui.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return SurfaceSnapshot {
                    link_launches: link_launches.load(Ordering::Relaxed),
                    panel_display: ui.panel_display,
                    window_activations: ui.window_activations,
                    cursor: ui.cursor,
                    link_feedback: ui.link_feedback,
                    ..Default::default()
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }))
}

fn rect_json(r: Rect) -> Value {
    json!({"x": r.x.round(), "y": r.y.round(), "w": r.width.round(), "h": r.height.round()})
}

fn display_index(r: Rect, displays: &[Rect]) -> Option<usize> {
    displays
        .iter()
        .position(|d| d.contains_point(r.x + r.width / 2., r.y + r.height / 2.))
}

fn notifications_json(scene: &SceneGraph, displays: &[Rect]) -> Value {
    use tze_hud_scene::graph::overlay::{NotificationControl, NotificationRevealField};
    let field = |field| match field {
        NotificationRevealField::Title => json!("title"),
        NotificationRevealField::Body => json!("body"),
        NotificationRevealField::Action(index) => json!(index),
    };
    let overlay = &scene.overlay;
    overlay.notification_geometry.iter()
        .filter_map(|card| {
            let record = scene
                .zone_registry
                .active_publishes
                .get(&card.zone_name)?
                .iter()
                .find(|r| r.publication_id == card.publication_id)?;
            let tze_hud_scene::ZoneContent::Notification(payload) = &record.content else {
                return None;
            };
            let actions: Vec<Value> = payload
                .actions
                .iter()
                .zip(&card.actions)
                .enumerate()
                .map(|(index, (action, rect))| {
                    let kind = if action.copy.is_some() {
                        "copy"
                    } else if action.url.is_some() {
                        "url"
                    } else if action.reply.is_some() {
                        "reply"
                    } else {
                        "callback"
                    };
                    let mut entry =
                        json!({"label": action.label, "kind": kind, "rect": rect_json(*rect)});
                    if let Some(feedback) = scene.overlay.notification_copy_feedback
                        && kind == "copy"
                        && feedback.publication_id == card.publication_id
                        && feedback.index == index
                    {
                        entry["feedback"] = json!(if feedback.succeeded {
                            "copied"
                        } else {
                            "copy_failed"
                        });
                    }
                    entry
                })
                .collect();
            let focus = match card.focus {
                Some(NotificationControl::Action(index)) => json!(index),
                Some(NotificationControl::Close) => json!("close"),
                Some(NotificationControl::GoTo) => json!("goto"),
                None => Value::Null,
            };
            let mut entry = json!({
                "s": format!("zone:{}", card.zone_name),
                "key": record.merge_key,
                "rect": rect_json(card.bounds),
                "display": display_index(card.bounds, displays),
                "actions": actions,
                "close": rect_json(card.close),
                "goto": card.goto.map(rect_json),
                "focus": focus,
                "chosen": card.chosen,
                "state": card.state,
                "guarded": scene.overlay.notification_press_guard == Some(card.publication_id),
            });
            if let Some(field) = card.reply {
                entry["reply_field"] = rect_json(field);
            }
            let mut sources = Vec::new();
            for region in &overlay.notification_reveal_regions {
                if region.target.publication_id == card.publication_id {
                    sources.push(json!({"field": field(region.target.field), "rect": rect_json(region.bounds)}));
                }
            }
            if !sources.is_empty() {
                entry["reveal_sources"] = json!(sources);
            }
            if let (Some(panel), Some(request)) = (
                scene.overlay.notification_reveal_panel,
                scene.overlay.notification_reveal,
            ) && panel.target == request.target
                && panel.target.publication_id == card.publication_id
            {
                entry["reveal"] = json!({
                    "field": field(panel.target.field),
                    "rect": rect_json(panel.bounds),
                    "scrollable": panel.max_scroll > 0.0,
                    "scrolled": request.scroll > 0.0,
                });
            }
            Some(entry)
        })
        .collect()
}

fn dock_json(scene: &SceneGraph) -> Option<Value> {
    scene.dock_auto_clear_ms()?;
    let rows = scene.dock_rows();
    let projection = scene.dock_projection();
    let overflow: Vec<_> = rows
        .iter()
        .enumerate()
        .filter(|(index, _)| scene.dock_caption_rect(*index).is_none())
        .map(|(_, row)| {
            json!({
                "agent": tze_hud_scene::scope::owner_agent(&row.namespace),
                "session": scene.dock_caption(&row.namespace),
            })
        })
        .collect();
    let mut dock = json!({
        "rows": rows.len(),
        "capacity": projection.map_or(0, |p| p.layout.capacity),
        "overflow": overflow,
        "scale": projection.map(|p| p.layout.scale),
    });
    if let Some(roster) = scene.dock_roster_view() {
        let mut roster_rows = Vec::with_capacity(roster.rows.len());
        let editor = scene.overlay.dock_reply.as_ref();
        for row in roster.rows {
            let marks = [
                row.waiting.then_some("waiting"),
                row.reported.map(|p| p.state.as_str()),
            ];
            let (mut close, mut reply, mut draft) = (None, None, None);
            for hit in &scene.overlay.zone_hit_regions {
                use ZoneInteractionKind::{DockCloseSession, DockReply};
                let turn = hit.publication_id;
                match &hit.kind {
                    DockCloseSession { namespace } if *namespace == row.namespace => {
                        close = Some(hit.bounds)
                    }
                    DockReply { send }
                        if hit.publisher_namespace == row.namespace
                            && row.drawn
                            && scene.widgets_shown()
                            && row.reply_rect == Some(hit.bounds)
                            && (*send
                                || scene.overlay.dock_hovered_row.as_ref()
                                    == Some(&row.namespace))
                            && scene.dock_reply_target(&row.namespace) == Ok(turn) =>
                    {
                        let active = editor.filter(|v| v.publication_id == turn);
                        let r = hit.bounds;
                        let center = scene.hit_test(r.x + r.width / 2., r.y + r.height / 2.);
                        if *send == active.is_some()
                            && matches!(center, HitResult::ZoneInteraction { interaction_id, .. }
                                if interaction_id == hit.interaction_id)
                        {
                            reply = Some(r);
                            draft = active.map(|v| v.text.chars().count());
                        }
                    }
                    _ => {}
                }
            }
            roster_rows.push(json!({
                "agent": row.agent,
                "session": row.session,
                "section": row.section.as_str(),
                "marks": marks.into_iter().flatten().collect::<Vec<_>>(),
                "unread": row.unread,
                "drawn": row.drawn,
                "rect": row.caption_rect.map(rect_json),
                "row_rect": row.row_rect.map(rect_json),
                "close_rect": close.map(rect_json),
                "reply_rect": reply.map(rect_json),
                "reply_send": draft.is_some(),
                "reply_draft_chars": draft,
                "hue": row.hue_index,
            }));
        }
        dock["roster"] = json!({
            "expanded": roster.expanded,
            "summary": roster.summary.as_ref().map(|s| &s.text),
            "summary_rect": roster.summary.map(|s| rect_json(s.rect)),
            "rows": roster_rows,
        });
    }
    Some(dock)
}

fn widgets_json(scene: &SceneGraph, ui: &UiMirror, displays: &[Rect]) -> Value {
    scene.overlay.widget_geometry.iter().filter_map(|geometry| {
        let instance = scene.widget_registry.instances.get(&geometry.instance_name)?;
        let visible = instance.current_params.get("tooltip_visible")
            .is_some_and(|p| matches!(p, tze_hud_scene::WidgetParameterValue::F32(value) if *value >= 0.5));
        let mut entry = json!({
            "s": format!("widget:{}", geometry.instance_name),
            "rect": rect_json(geometry.bounds),
            "display": display_index(geometry.bounds, displays),
            "hover_target": ui.hover_targets.get(&geometry.instance_name).copied().map(rect_json),
            "tooltip_visible": visible,
        });
        if let Some(row) = scene.dock_rows().iter().find(|row| {
            row.widgets.iter().any(|widget| widget.instance_name == geometry.instance_name)
        }) {
            entry["session"] = json!(scene.dock_caption(&row.namespace));
        } else {
            let handle = |grip: bool| {
                scene.overlay.drag_handle_hit_regions.iter().find(|r| {
                    r.element_id == instance.id
                        && r.element_kind == tze_hud_scene::DragHandleElementKind::Widget
                        && r.resize_grip.is_some() == grip
                }).map(|r| rect_json(r.bounds))
            };
            if let Some(h) = handle(false) { entry["handle"] = h; }
            if let Some(g) = handle(true) { entry["resize_grip"] = g; }
        }
        Some(entry)
    }).collect()
}

fn offset(base: Rect, local: Rect) -> Rect {
    Rect {
        x: base.x + local.x,
        y: base.y + local.y,
        ..local
    }
}

/// First and last visual rows of `layout` visible at `scroll_y`, as text. A
/// row ends where the next begins, so mixed row heights are measured exactly.
fn visible_rows(layout: &PortalDocumentLayout, scroll_y: f32) -> (Value, Value) {
    let rows = &layout.rows;
    let end = |i: usize| rows.get(i + 1).map_or(layout.content.len(), |r| r.0);
    let bottom_of = |i: usize| rows.get(i + 1).map_or(layout.height, |r| r.1);
    let text = |i: usize| -> Value {
        layout
            .content
            .get(rows[i].0..end(i))
            .map_or(Value::Null, |s| json!(s.trim_end_matches(['\n', '\r'])))
    };
    let bottom = scroll_y + layout.viewport.height;
    let first = (0..rows.len()).find(|&i| bottom_of(i) > scroll_y + 0.5);
    let last = (0..rows.len()).rev().find(|&i| rows[i].1 < bottom - 0.5);
    match (first, last) {
        (Some(f), Some(l)) if f <= l => (text(f), text(l)),
        _ => (Value::Null, Value::Null),
    }
}

/// The layout for `pane`, unless the scene changed since it was measured.
fn current_layout(
    scene: &SceneGraph,
    tile_id: SceneId,
    pane: PortalPartKind,
) -> Option<&PortalDocumentLayout> {
    scene
        .overlay
        .portal_document_layouts
        .get(&(tile_id, pane))
        .filter(|l| scene.portal_document_layout_is_current(tile_id, pane, l))
}

/// Largest exposed piece of a runtime control in the compositor's last-frame
/// hit regions. A hidden, covered or absent control has no target to report.
fn visible_control(scene: &SceneGraph, kind: ZoneInteractionKind) -> Option<Rect> {
    scene
        .overlay
        .zone_hit_regions
        .iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.bounds)
        .max_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height)))
}

/// Drawer chrome replaces the legacy hover button. Only expose a center
/// that dispatches to this tile's enabled control, even under occlusion.
fn portal_close(scene: &SceneGraph, tile_id: SceneId) -> Option<Rect> {
    let tile = scene.tiles.get(&tile_id)?;
    if !scene.tile_shown(tile) || Some(tile.tab_id) != scene.active_tab {
        return None;
    }
    if let Some(root) = tile.root_node.and_then(|id| scene.nodes.get(&id)) {
        for &child in &root.children {
            if let Some(NodeData::HitRegion(hr)) = scene.nodes.get(&child).map(|n| &n.data)
                && hr.interaction_id == "drawer:close"
            {
                let r = offset(tile.bounds, hr.bounds);
                let hit = scene.hit_test(r.x + r.width / 2., r.y + r.height / 2.);
                let same = matches!(hit, HitResult::NodeHit { node_id, tile_id: id, .. }
                    if node_id == child && id == tile_id);
                return (hr.accepts_pointer && !hr.accepts_composer_input && same).then_some(r);
            }
        }
    }
    visible_control(scene, ZoneInteractionKind::DismissTile { tile_id })
}

/// Read the materialized text node, not a reconstructed Hub status string.
/// Native portals put the title and documents directly under their root.
fn part_text(scene: &SceneGraph, tile: SceneId, kind: PortalPartKind) -> Option<&TextMarkdownNode> {
    let surface = scene.portal_surface(tile)?;
    let part = surface.parts.iter().find(|p| p.kind == kind)?;
    let root = scene.nodes.get(&scene.tiles.get(&tile)?.root_node?)?;
    part.node
        .into_iter()
        .chain(root.children.iter().copied())
        .find_map(|id| {
            let NodeData::TextMarkdown(text) = &scene.nodes.get(&id)?.data else {
                return None;
            };
            (text.bounds.is_within(&part.bounds)
                && (kind == PortalPartKind::Header
                    || scene.portal_document_kind(tile, id) == Some(kind)))
            .then_some(text)
        })
}

/// One entry per portal tile, ordered by surface identity.
///
/// `displays` are the overlaid display rects in scene pixels, in
/// `/admin/status` order.
pub(crate) fn portals_json(scene: &SceneGraph, ui: &UiMirror, displays: &[Rect]) -> Value {
    let mut entries = Vec::new();
    for (&tile_id, tile) in &scene.tiles {
        if scene.overlay.parked_portals.contains(&tile_id) {
            continue;
        }
        let Some(surface) = scene.portal_surface(tile_id) else {
            continue;
        };
        let b = tile.bounds;
        let part = |kind: PortalPartKind| {
            surface
                .parts
                .iter()
                .find(|p| p.kind == kind)
                .map_or(Value::Null, |p| rect_json(offset(b, p.bounds)))
        };
        let composer_node = scene.overlay.tile_composer_nodes.get(&tile_id).copied();
        let composer = composer_node.and_then(|id| match &scene.nodes.get(&id)?.data {
            NodeData::HitRegion(region) => Some(rect_json(offset(b, region.bounds))),
            _ => None,
        });
        let hovered = composer_node
            .and_then(|id| scene.hit_region_states.get(&id))
            .is_some_and(|s| s.hovered);
        let focus = match ui.focus {
            Some((t, Some(n))) if t == tile_id && Some(n) == composer_node => "composer",
            Some((t, _)) if t == tile_id => "tile",
            _ => "none",
        };
        let (first, last) = current_layout(scene, tile_id, PortalPartKind::Transcript)
            .map_or((Value::Null, Value::Null), |l| {
                visible_rows(l, scene.tile_scroll_offset_local(tile_id).1)
            });
        let input_y = scene.portal_input_scroll_offset(tile_id).1;
        let input_tail = current_layout(scene, tile_id, PortalPartKind::Composer)
            .map(|l| input_y + l.viewport.height >= l.height - 0.5);
        let reading = ui.reading.get(&tile_id).filter(|r| !r.cursor.is_empty());
        // `text-stream://portal/<agent>/<id>` is addressed as `portal:<id>`;
        // any other identity is reported as it stands.
        let session = &surface.identity.session_id;
        let s = session
            .strip_prefix("text-stream://portal/")
            .and_then(|rest| rest.split_once('/'))
            .map_or_else(|| session.clone(), |(_, id)| format!("portal:{id}"));
        entries.push((
            session,
            json!({
                "s": s,
                "state": surface.lifecycle,
                "header_text": part_text(scene, tile_id, PortalPartKind::Header).map(|t| &t.content),
                "rect": rect_json(b),
                "display": display_index(b, displays),
                // Scene-pixel rects; null when the part is not shown.
                "panes": {
                    "header": part(PortalPartKind::Header),
                    "input": part(PortalPartKind::Composer),
                    "output": part(PortalPartKind::Transcript),
                    "composer": composer,
                    "unread_badge": visible_control(scene, ZoneInteractionKind::JumpToLatest { tile_id }).map_or(Value::Null, rect_json),
                    "close": portal_close(scene, tile_id).map(rect_json),
                },
                "focus": focus,
                "hover": if hovered { "composer" } else { "none" },
                "cursor": reading.map_or("arrow", |r| r.cursor),
                "link_hint": reading.and_then(|r| r.link_hint.as_deref()),
                "selection_chars": reading.map_or(0, |r| r.selection_chars),
                "output": {
                    "first_visible_line": first,
                    "last_visible_line": last,
                    // The follow-tail flag the pill and new-output scrolling obey.
                    "at_tail": scene.tile_follow_tail_at_tail(tile_id),
                    "unread": scene.tile_unread_count(tile_id),
                    "writing_caret": part_text(scene, tile_id, PortalPartKind::Transcript)
                        .is_some_and(|t| markdown_node_tail_cursor_color(t).is_some()),
                },
                "input": {
                    "at_tail": input_tail,
                    "draft_chars": composer_node.and_then(|n| ui.drafts.get(&n)).copied().unwrap_or(0),
                },
            }),
        ));
    }
    entries.sort_by_key(|(session, _)| *session);
    Value::Array(entries.into_iter().map(|(_, v)| v).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portal::PortalDriver;
    use tze_hud_portal::hub::{PortalHub, PortalKey, Publish};
    use tze_hud_scene::TestClock;

    fn test_driver(clock: &TestClock) -> PortalDriver {
        PortalDriver::new(tze_hud_mcp::PortalHandle::new(
            PortalHub::default(),
            Arc::new(clock.clone()),
        ))
    }

    fn publish(driver: &PortalDriver, key: &PortalKey, text: &str, now: u64) {
        let content = Publish {
            text: Some(text.into()),
            ..Default::default()
        };
        driver
            .hub_mut()
            .publish(key, content, now)
            .expect("publish accepted");
    }

    fn portal_scene() -> (SceneGraph, SceneId, PortalDriver, TestClock) {
        let clock = tze_hud_scene::TestClock::from_us(200);
        let mut driver = test_driver(&clock);
        publish(&driver, &PortalKey::new("agent", "probe"), "hello", 100);
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
        let tab = scene.create_tab("Main", 0).unwrap();
        let mut processor = tze_hud_input::InputProcessor::new();
        driver.drain(&mut scene, &mut processor, Some(tab));
        let tile_id = *scene.tiles.keys().next().expect("portal tile");
        // A measured OUTPUT document in the OUTPUT pane: ten rows, 20 px tall
        // except row 2 (40 px), with 60 px visible.
        let (node_id, source) = scene
            .nodes
            .iter()
            .find_map(
                |(id, node)| match (scene.portal_document_kind(tile_id, *id), &node.data) {
                    (Some(PortalPartKind::Transcript), NodeData::TextMarkdown(t)) => {
                        Some((*id, t.clone()))
                    }
                    _ => None,
                },
            )
            .expect("transcript document");
        let pane = scene
            .portal_surface(tile_id)
            .unwrap()
            .parts
            .iter()
            .find(|p| p.kind == PortalPartKind::Transcript)
            .unwrap()
            .bounds;
        let content: String = (0..10).map(|i| format!("l{i}\n")).collect();
        let rows: Vec<(usize, f32)> = (0..10)
            .map(|i| (i * 3, i as f32 * 20.0 + if i > 2 { 20.0 } else { 0.0 }))
            .collect();
        let tile_size = (
            scene.tiles[&tile_id].bounds.width,
            scene.tiles[&tile_id].bounds.height,
        );
        scene.overlay.portal_document_layouts.insert(
            (tile_id, PortalPartKind::Transcript),
            PortalDocumentLayout {
                node_id,
                signature: [2; 32],
                source,
                tile_size,
                font_scale: scene.tile_font_scale(tile_id),
                content: content.into(),
                height: 220.0,
                viewport: Rect::new(pane.x, pane.y, pane.width, 60.0),
                line_height: 20.0,
                rows: rows.into(),
                reading: Default::default(),
            },
        );
        (scene, tile_id, driver, clock)
    }

    fn jump_region(tile_id: SceneId, bounds: Rect) -> tze_hud_scene::ZoneHitRegion {
        tze_hud_scene::ZoneHitRegion {
            publication_id: SceneId::null(),
            zone_name: "__chrome_jump_to_latest__".into(),
            published_at_wall_us: 0,
            publisher_namespace: "runtime".into(),
            bounds,
            kind: ZoneInteractionKind::JumpToLatest { tile_id },
            interaction_id: format!("jump-to-latest:{tile_id}"),
            tab_order: 0,
        }
    }

    #[test]
    fn reports_dock_capacity_overflow_and_widget_session() {
        use crate::scene_startup::{DockDisplay, run_scene_startup};
        use tze_hud_compositor::renderer::hit_regions::populate_dock_hit_regions;
        use tze_hud_scene::dock::{DockBlockedReason, DockReportedState as State, DockWidgetSlot};
        use tze_hud_scene::graph::{SurfaceClasses, overlay::WidgetGeometry};
        use tze_hud_scene::scope::scoped_namespace;

        let raw = toml::from_str(
            r#"
[dock]
accepts = ["countdown"]
max_rows = 4
roster = "off"
[[tabs]]
name = "Main"
[[tabs.widgets]]
widget_type = "countdown"
instance_id = "dock"
"#,
        )
        .unwrap();
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(TestClock::new(1_000)));
        assert_eq!(dock_json(&scene), None);
        let startup = run_scene_startup(&raw, None, &mut scene, Default::default()).unwrap();
        let policy = startup.dock.unwrap();
        assert_eq!(
            dock_json(&scene),
            Some(json!({
                "rows": 0, "capacity": 0, "overflow": [], "scale": null,
            }))
        );

        let display = |rect, scale| DockDisplay {
            target: "DOCK".into(),
            rect,
            scale,
        };
        let install = |scene: &mut SceneGraph, display: Option<DockDisplay>| {
            assert!(policy.project(scene, &startup.global_tokens, display.as_ref()));
        };
        let full = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        install(&mut scene, Some(display(full, 1.0)));
        for (owner, label) in [
            (scoped_namespace("alpha", "private-a"), Some("work")),
            (scoped_namespace("alpha", "private-b"), Some("work (2)")),
            (scoped_namespace("beta", "private-c"), Some("review")),
            ("script".to_owned(), Some("ignored unscoped label")),
        ] {
            scene.set_session_label(&owner, label.map(str::to_owned));
            scene
                .publish_to_dock("countdown", Default::default(), &owner, None, 0, 0)
                .unwrap();
            let instance_name = scene
                .dock_instance(&owner, "countdown")
                .unwrap()
                .instance_name
                .clone();
            let DockWidgetSlot::Placed(bounds) = scene.dock_widget_slot(&instance_name) else {
                panic!("full display must place all four publications");
            };
            scene.overlay.widget_geometry.push(WidgetGeometry {
                instance_name,
                bounds,
            });
        }
        let standalone = Rect::new(8.0, 10.0, 160.0, 52.0);
        scene.overlay.widget_geometry.push(WidgetGeometry {
            instance_name: "dock".into(),
            bounds: standalone,
        });
        let widgets = |scene: &SceneGraph| widgets_json(scene, &UiMirror::default(), &[full]);
        let drawn = widgets(&scene);
        assert_eq!(drawn[0]["session"], "work");
        assert_eq!(drawn[1]["session"], "work (2)");
        assert_eq!(drawn[3].get("session"), Some(&Value::Null));
        assert_eq!(
            drawn[4],
            json!({
                "s": "widget:dock", "rect": rect_json(standalone), "display": 0,
                "hover_target": null, "tooltip_visible": false,
            })
        );
        scene.set_session_label(
            &scoped_namespace("alpha", "private-b"),
            Some("renamed".into()),
        );
        assert_eq!(widgets(&scene)[1]["session"], "renamed");

        let records = serde_json::to_value(&scene.widget_registry.active_publishes).unwrap();
        let short = display(Rect::new(0.0, 0.0, 1920.0, 200.0), 1.0);
        install(&mut scene, Some(short));
        let overflow =
            json!([{"agent": "beta", "session": "review"}, {"agent": "script", "session": null}]);
        let expected = json!({"rows": 4, "capacity": 2, "overflow": overflow, "scale": 1.0});
        assert_eq!(dock_json(&scene), Some(expected.clone()));
        let hide_widgets = SurfaceClasses {
            widgets: true,
            ..SurfaceClasses::NONE
        };
        assert!(scene.set_owner_hidden(hide_widgets));
        assert_eq!(dock_json(&scene), Some(expected.clone()));
        let shared = Arc::new(tokio::sync::Mutex::new(scene));
        let version = shared.try_lock().unwrap().version;
        let observation = probe(shared.clone(), Default::default(), Default::default());
        assert_eq!(observation.read().dock, Some(expected));
        let mut scene = shared.try_lock().unwrap();
        assert_eq!(scene.version, version);

        install(&mut scene, None);
        let unavailable = dock_json(&scene).unwrap();
        assert_eq!(unavailable["capacity"], 0);
        assert_eq!(unavailable["scale"], Value::Null);
        assert_eq!(unavailable["overflow"].as_array().unwrap().len(), 4);
        assert!(!unavailable.to_string().contains("private-"));
        let narrow = display(Rect::new(0.0, 0.0, 600.0, 1080.0), 1.5);
        install(&mut scene, Some(narrow));
        let projection = scene.dock_projection().unwrap();
        let expected_scale = projection.layout.scale;
        assert!(expected_scale < 1.0 && projection.pixels_per_dp == 1.5);
        assert!(scene.set_owner_hidden(SurfaceClasses::NONE));
        assert!(
            scene
                .dock_rows()
                .iter()
                .enumerate()
                .all(|(index, _)| scene.dock_caption_rect(index).is_some())
        );
        assert_eq!(
            dock_json(&scene),
            Some(json!({
                "rows": 4, "capacity": 4, "overflow": [], "scale": expected_scale,
            }))
        );
        assert_eq!(
            serde_json::to_value(&scene.widget_registry.active_publishes).unwrap(),
            records
        );

        // With roster enabled, /admin/status dock.roster reports section, marks, unread,
        // drawn, and overflow summary without leaking session ids.
        install(
            &mut scene,
            Some(display(Rect::new(0.0, 0.0, 1920.0, 270.0), 1.0)),
        );
        assert!(scene.set_dock_roster_enabled(true));
        for i in 0..9 {
            let ns = scoped_namespace("claude", &format!("secret-{i}"));
            scene.register_scope(
                &ns,
                None,
                Some(tze_hud_scene::scope::SessionLabel {
                    caption: format!("sess-{i}"),
                    window_token: None,
                }),
                None,
            );
        }
        // Clear widget rows so all 4 fitting roster slots go to the 9 caption-only sessions.
        for owner in [
            scoped_namespace("alpha", "private-a"),
            scoped_namespace("alpha", "private-b"),
            scoped_namespace("beta", "private-c"),
            "script".to_owned(),
        ] {
            scene.clear_dock_widget(&owner, "countdown");
        }
        scene.advance_dock_compaction(false, 0, |t| t);
        let status = dock_json(&scene).unwrap();
        assert!(!status.to_string().contains("secret-"));
        let roster = &status["roster"];
        assert_eq!(roster["expanded"], true);
        assert_eq!(roster["summary"], "+6 sessions · 0 waiting");
        let roster_rows = roster["rows"].as_array().unwrap();
        assert_eq!(roster_rows.len(), 9);
        assert_eq!(roster_rows.iter().filter(|r| r["drawn"] == true).count(), 3);
        assert_eq!(roster_rows[0]["section"], "roster");
        assert_eq!(roster_rows[0]["marks"], json!([]));
        assert_eq!(roster_rows[0]["unread"], 0);
        assert!(roster_rows[0]["rect"].is_object());
        assert!(roster_rows[0]["row_rect"].is_object());
        assert!(roster_rows[0]["close_rect"].is_null());
        assert!(roster_rows[0]["hue"].is_null());
        assert!(roster_rows[3]["rect"].is_null());
        // Hovering row 0 reveals close_rect; enabling session_hue exposes hue slot.
        let first_ns = scoped_namespace("claude", "secret-0");
        let second_ns = scoped_namespace("claude", "secret-1");
        assert!(scene.set_dock_hovered_row(Some(first_ns.clone())));
        assert!(scene.set_scope_presence(&first_ns, State::Working, 1_000));
        let first_row = |scene: &SceneGraph| dock_json(scene).unwrap()["roster"]["rows"][0].clone();
        assert!(scene.set_reply_turn(&first_ns, Some((1, false))));
        assert!(first_row(&scene)["reply_rect"].is_null());
        populate_dock_hit_regions(&mut scene);
        assert!(scene.set_dock_session_hue(true));
        let hovered = &dock_json(&scene).unwrap()["roster"]["rows"];
        assert!(hovered[0]["close_rect"].is_object());
        assert!(hovered[1]["close_rect"].is_null());
        assert_eq!(hovered[0]["hue"], 1);
        let rect = scene.dock_roster_view().unwrap().rows[0]
            .reply_rect
            .unwrap();
        assert_eq!(hovered[0]["reply_rect"], rect_json(rect));
        assert_eq!(hovered[0]["reply_send"], false);
        assert_eq!(hovered[0]["rect"], roster_rows[0]["rect"]);
        assert!(hovered[1]["reply_rect"].is_null());

        // Reflow or hover exit invalidates the chip before the next paint.
        let chip = scene
            .overlay
            .zone_hit_regions
            .iter()
            .position(|hit| matches!(hit.kind, ZoneInteractionKind::DockReply { .. }))
            .unwrap();
        scene.overlay.zone_hit_regions[chip].bounds.y += rect.height;
        assert!(first_row(&scene)["reply_rect"].is_null());
        scene.overlay.zone_hit_regions[chip].bounds = rect;
        let mut cover = scene.overlay.zone_hit_regions[chip].clone();
        cover.kind = ZoneInteractionKind::DockExpandRoster;
        cover.interaction_id = "cover".into();
        scene.overlay.zone_hit_regions.insert(0, cover);
        assert!(first_row(&scene)["reply_rect"].is_null());
        scene.overlay.zone_hit_regions.remove(0);
        scene.set_dock_hovered_row(Some(second_ns.clone()));
        assert!(first_row(&scene)["reply_rect"].is_null());

        // The active editor keeps its Send chip when hover moves away.
        scene.overlay.dock_reply = Some(tze_hud_scene::graph::overlay::NotificationReplyView {
            publication_id: scene.dock_reply_target(&first_ns).unwrap(),
            text: "私abc".into(),
            action_index: 0,
            cursor_byte: 0,
            selection_anchor: 0,
            at_capacity: false,
        });
        scene.overlay.zone_hit_regions.clear();
        populate_dock_hit_regions(&mut scene);
        let active = &dock_json(&scene).unwrap()["roster"]["rows"];
        assert_eq!(active[0]["reply_send"], true);
        assert_eq!(active[0]["reply_draft_chars"], 4);
        assert!(active[1]["reply_draft_chars"].is_null());
        assert!(!active.to_string().contains("私abc"));
        assert!(scene.set_owner_hidden(hide_widgets));
        assert!(first_row(&scene)["reply_rect"].is_null());
        assert!(scene.set_owner_hidden(SurfaceClasses::NONE));
        assert_eq!(first_row(&scene)["reply_send"], true);
        // A changed turn invalidates the retained hit before the next frame.
        assert!(scene.set_reply_turn(&first_ns, Some((2, false))));
        assert!(first_row(&scene)["reply_rect"].is_null());

        assert!(scene.set_scope_presence(
            &first_ns,
            State::Blocked(DockBlockedReason::Permission),
            1_000
        ));
        assert!(scene.set_scope_presence(&second_ns, State::Done, 1_000));
        let marked_status = dock_json(&scene).unwrap();
        assert_eq!(
            marked_status["roster"]["rows"][0]["marks"],
            json!(["blocked"])
        );
        assert_eq!(marked_status["roster"]["rows"][1]["marks"], json!(["done"]));
        assert!(!marked_status.to_string().contains("secret-"));
    }

    #[test]
    fn dock_roster_unread_tracks_real_portal_driver_and_clears_at_tail() {
        use tze_hud_scene::dock::{DockLayout, DockMetrics, DockProjection};
        use tze_hud_scene::scope::scoped_namespace;

        let clock = tze_hud_scene::TestClock::from_us(1_000_000);
        let mut driver = test_driver(&clock);
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
        let tab = scene.create_tab("Main", 0).unwrap();
        scene.set_dock_projection(
            &[],
            Some(DockProjection {
                target: Some("DOCK".into()),
                layout: DockLayout::new(
                    Rect::new(0.0, 0.0, 1920.0, 1080.0),
                    4,
                    DockMetrics {
                        row_height: 52.0,
                        caption_width: 96.0,
                        gap: 8.0,
                    },
                    [],
                ),
                pixels_per_dp: 1.0,
                aspect_ratios: Vec::new(),
            }),
            std::num::NonZeroU64::new(60_000).unwrap(),
        );
        assert!(scene.set_dock_roster_enabled(true));

        let normal_ns = scoped_namespace("claude", "real-sess");
        let slash_ns = scoped_namespace("team/claude", "slash-sess");
        for (ns, label) in [(&normal_ns, "alpha"), (&slash_ns, "beta")] {
            scene.register_scope(
                ns,
                None,
                Some(tze_hud_scene::scope::SessionLabel {
                    caption: label.into(),
                    window_token: None,
                }),
                None,
            );
        }

        let normal_key = PortalKey::new(&normal_ns, "main");
        let slash_key = PortalKey::new(&slash_ns, "main");
        for (key, lines) in [
            (&normal_key, &["first", "second"][..]),
            (&slash_key, &["only"][..]),
        ] {
            for (i, line) in lines.iter().enumerate() {
                publish(&driver, key, line, 100 + i as u64);
            }
        }

        let mut processor = tze_hud_input::InputProcessor::new();
        driver.drain(&mut scene, &mut processor, Some(tab));
        // Real PortalDriver tiles live under PORTAL_DRIVER_NAMESPACE, not the agent namespace.
        assert_eq!(scene.tiles.len(), 2);
        for tile in scene.tiles.values() {
            assert_eq!(
                scene.leases[&tile.lease_id].namespace,
                crate::portal::PORTAL_DRIVER_NAMESPACE
            );
        }
        // Normal scoped session matches via PortalSurface.identity.session_id without extra sync.
        assert_eq!(scene.scope_unread_count(&normal_ns), 2);
        // Slash-containing owner uses `text-stream://portal-tile/{tile_id}` and syncs via driver.
        crate::windowed::sync_portal_tile_owners(&driver, &mut scene);
        assert_eq!(scene.scope_unread_count(&slash_ns), 1);

        let rows_before = &dock_json(&scene).unwrap()["roster"]["rows"];
        assert_eq!(rows_before[0]["session"], "alpha");
        assert_eq!(rows_before[0]["unread"], 2);
        assert_eq!(rows_before[1]["session"], "beta");
        assert_eq!(rows_before[1]["unread"], 1);

        // Measure both OUTPUT documents at tail so InputProcessor acknowledges read-to-tail.
        let tile_ids: Vec<SceneId> = scene.tiles.keys().copied().collect();
        for tile_id in tile_ids {
            let tile_size = (
                scene.tiles[&tile_id].bounds.width,
                scene.tiles[&tile_id].bounds.height,
            );
            let docs: Vec<_> = scene
                .nodes
                .iter()
                .filter_map(|(id, node)| {
                    let pane = scene.portal_document_kind(tile_id, *id)?;
                    let NodeData::TextMarkdown(source) = &node.data else {
                        return None;
                    };
                    Some((*id, pane, source.clone()))
                })
                .collect();
            for (node_id, pane, source) in docs {
                scene.overlay.portal_document_layouts.insert(
                    (tile_id, pane),
                    PortalDocumentLayout {
                        node_id,
                        signature: [2; 32],
                        content: source.content.clone().into(),
                        source,
                        tile_size,
                        font_scale: scene.tile_font_scale(tile_id),
                        height: 80.0,
                        viewport: Rect::new(0.0, 0.0, 100.0, 100.0),
                        line_height: 20.0,
                        rows: Default::default(),
                        reading: Default::default(),
                    },
                );
            }
        }
        processor.reconcile_portal_document_layouts(&mut scene);
        clock.advance(50);
        driver.drain(&mut scene, &mut processor, Some(tab));

        assert_eq!(scene.scope_unread_count(&normal_ns), 0);
        assert_eq!(scene.scope_unread_count(&slash_ns), 0);
        let rows_after = &dock_json(&scene).unwrap()["roster"]["rows"];
        assert_eq!(rows_after[0]["unread"], 0);
        assert_eq!(rows_after[1]["unread"], 0);
    }

    #[test]
    fn reports_last_frame_cards_and_widgets_without_mutating_the_scene() {
        use tze_hud_compositor::renderer::hit_regions::populate_notification_hit_regions;
        use tze_hud_scene::{
            ContentionPolicy, GeometryPolicy, LayerAttachment, NotificationAction,
            NotificationPayload, RenderingPolicy, WidgetInstance, WidgetParameterValue,
            ZoneContent, ZoneDefinition, ZoneMediaType, graph::overlay::WidgetGeometry,
        };
        let (mut scene, _, _, _) = portal_scene();
        let displays = [Rect::new(0.0, 0.0, 1920.0, 1080.0)];
        assert_eq!(notifications_json(&scene, &displays), json!([]));
        assert_eq!(
            widgets_json(&scene, &UiMirror::default(), &displays),
            json!([])
        );
        scene.register_zone(ZoneDefinition {
            id: SceneId::new(),
            name: "notification-area".into(),
            description: String::new(),
            geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.6,
                y_pct: 0.0,
                width_pct: 0.35,
                height_pct: 0.3,
            },
            accepted_media_types: vec![ZoneMediaType::ShortTextWithIcon],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::Stack { max_depth: 5 },
            max_publishers: 4,
            auto_clear_ms: None,
            layer_attachment: LayerAttachment::Chrome,
            ephemeral: false,
        });
        scene
            .publish_to_zone(
                "notification-area",
                ZoneContent::Notification(NotificationPayload {
                    text: "private body".into(),
                    urgency: 2,
                    actions: vec![
                        NotificationAction {
                            label: "Reply".into(),
                            callback_id: Some("answer".into()),
                            ..Default::default()
                        },
                        NotificationAction {
                            label: "Read".into(),
                            url: Some("https://example.invalid/?secret=value".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                "agent",
                Some("card-key".into()),
                None,
                None,
            )
            .unwrap();
        let refresh = |scene: &mut SceneGraph| {
            populate_notification_hit_regions(scene, 1920.0, 1080.0, &HashMap::new());
        };
        refresh(&mut scene);
        let card = notifications_json(&scene, &displays)[0].clone();
        assert_eq!(card["s"], "zone:notification-area");
        assert_eq!(card["key"], "card-key");
        assert_eq!(card["display"], 0);
        assert_eq!(card["actions"][0]["label"], "Reply");
        assert_eq!(card["actions"][0]["kind"], "callback");
        assert_eq!(card["actions"][1]["label"], "Read");
        assert_eq!(card["actions"][1]["kind"], "url");
        assert_eq!(card["actions"].as_array().unwrap().len(), 2);
        assert!(card["focus"].is_null());
        assert!(card["chosen"].is_null());
        assert_eq!(card["guarded"], false);
        scene.overlay.notification_press_guard =
            Some(scene.overlay.notification_geometry[0].publication_id);
        assert_eq!(notifications_json(&scene, &displays)[0]["guarded"], true);
        scene.overlay.notification_press_guard = None;
        assert!(!card.to_string().contains("private body"));
        assert!(!card.to_string().contains("secret=value"));
        for rect in [
            &card["rect"],
            &card["close"],
            &card["actions"][0]["rect"],
            &card["actions"][1]["rect"],
        ] {
            let r = Rect::new(
                rect["x"].as_f64().unwrap() as f32,
                rect["y"].as_f64().unwrap() as f32,
                rect["w"].as_f64().unwrap() as f32,
                rect["h"].as_f64().unwrap() as f32,
            );
            assert!(
                r.width > 0.0 && r.height > 0.0 && r.is_within(&displays[0]),
                "{rect}"
            );
        }
        let control = |scene: &SceneGraph, kind| {
            scene
                .overlay
                .zone_hit_regions
                .iter()
                .find(|r| r.kind == kind)
                .unwrap()
                .clone()
        };
        let action = control(&scene, ZoneInteractionKind::Action { index: 1 });
        scene.overlay.notification_focus = Some(action.interaction_id.clone());
        refresh(&mut scene);
        assert_eq!(notifications_json(&scene, &displays)[0]["focus"], 1);
        let close = control(&scene, ZoneInteractionKind::Dismiss);
        scene.overlay.notification_focus = Some(close.interaction_id);
        refresh(&mut scene);
        assert_eq!(notifications_json(&scene, &displays)[0]["focus"], "close");
        scene.overlay.notification_focus = None;
        scene
            .overlay
            .notification_choices
            .insert(action.publication_id, action.interaction_id);
        refresh(&mut scene);
        assert!(
            scene.overlay.zone_hit_regions.is_empty(),
            "chosen card takes no input"
        );
        for state in ["entering", "shown", "exiting"] {
            scene.overlay.notification_geometry[0].state = state;
            let v = notifications_json(&scene, &displays);
            assert_eq!(
                v[0]["rect"], card["rect"],
                "retain exit geometry without hit regions"
            );
            assert_eq!(v[0]["state"], state);
            assert_eq!(v[0]["chosen"], 1);
            assert!(v[0]["focus"].is_null());
        }
        // A replacement record must never inherit old bounds under new labels.
        scene
            .zone_registry
            .active_publishes
            .get_mut("notification-area")
            .unwrap()[0]
            .publication_id = SceneId::new();
        assert_eq!(notifications_json(&scene, &displays), json!([]));
        scene.widget_registry.register_instance(WidgetInstance {
            id: SceneId::new(),
            widget_type_name: "test".into(),
            tab_id: scene.active_tab.unwrap(),
            geometry_override: None,
            contention_override: None,
            instance_name: "test".into(),
            current_params: HashMap::new(),
            auto_clear_ms: None,
        });
        assert_eq!(
            widgets_json(&scene, &UiMirror::default(), &displays),
            json!([]),
            "registry instance without a drawn quad"
        );
        scene.overlay.widget_geometry.push(WidgetGeometry {
            instance_name: "test".into(),
            bounds: Rect::new(40.0, 20.0, 320.0, 100.0),
        });
        let mut ui = UiMirror::default();
        for (value, visible) in [(0.0, false), (0.499, false), (0.5, true), (1.0, true)] {
            scene
                .widget_registry
                .instances
                .get_mut("test")
                .unwrap()
                .current_params
                .insert("tooltip_visible".into(), WidgetParameterValue::F32(value));
            let v = widgets_json(&scene, &ui, &displays);
            assert_eq!(v[0]["s"], "widget:test");
            assert_eq!(v[0]["display"], 0);
            assert_eq!(v[0]["rect"], json!({"x":40.0,"y":20.0,"w":320.0,"h":100.0}));
            assert!(v[0]["hover_target"].is_null());
            assert_eq!(v[0]["tooltip_visible"], visible);
        }
        let target = Rect::new(320.0, 20.0, 40.0, 32.0);
        ui.hover_targets.insert("test".into(), target);
        let (hr, gr) = (
            Rect::new(184.0, 0.0, 32.0, 12.0),
            Rect::new(336.0, 96.0, 24.0, 24.0),
        );
        let wid = scene.widget_registry.instances["test"].id;
        let reg = |b, iid: &str, g: Option<(bool, bool)>| {
            let v = json!({"element_id": wid, "element_kind": "Widget", "bounds": b, "interaction_id": iid, "hit_region": tze_hud_scene::HitRegionNode::default(), "tab_order": 0, "resize_grip": g});
            serde_json::from_value(v).unwrap()
        };
        scene.overlay.drag_handle_hit_regions =
            vec![reg(hr, "dh", None), reg(gr, "rg", Some((false, false)))];
        let wj = &widgets_json(&scene, &ui, &displays)[0];
        assert_eq!(
            (&wj["hover_target"], &wj["handle"], &wj["resize_grip"]),
            (&rect_json(target), &rect_json(hr), &rect_json(gr))
        );
        let version = scene.version;
        let scene = Arc::new(tokio::sync::Mutex::new(scene));
        let launches = Arc::new(AtomicU64::new(7));
        let observation = probe(scene.clone(), Arc::new(StdMutex::new(ui)), launches);
        for _ in 0..3 {
            assert_eq!(observation.read().widgets.as_array().unwrap().len(), 1);
            assert_eq!(scene.try_lock().unwrap().version, version);
        }
        let _held = scene.try_lock().unwrap();
        let started = std::time::Instant::now();
        let unavailable = observation.read();
        assert!(
            unavailable.portals.is_null()
                && unavailable.notifications.is_null()
                && unavailable.widgets.is_null()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "one 100ms acquisition for all blocks"
        );
        assert_eq!(
            unavailable.link_launches, 7,
            "scene contention must not reset the monotonic counter"
        );
    }

    /// R11.1: every applied shape has its admin name; the probe reports the
    /// main thread's value even under scene contention, and `null` before the
    /// windowed runtime writes one.
    #[test]
    fn reports_the_applied_cursor_by_name() {
        use tze_hud_input::PortalCursor as C;
        for (cursor, name) in [
            (C::Default, "arrow"),
            (C::Pointer, "hand"),
            (C::Text, "ibeam"),
            (C::Grab, "grab"),
            (C::Grabbing, "grabbing"),
            (C::EwResize, "ew-resize"),
            (C::NsResize, "ns-resize"),
            (C::NeswResize, "nesw-resize"),
            (C::NwseResize, "nwse-resize"),
        ] {
            assert_eq!(cursor_name(cursor), name);
        }
        assert_eq!(SurfaceSnapshot::default().cursor, None, "before start");
        let scene = Arc::new(tokio::sync::Mutex::new(SceneGraph::new(800.0, 600.0)));
        let ui = Arc::new(StdMutex::new(UiMirror::default()));
        let observation = probe(scene.clone(), ui.clone(), Arc::new(AtomicU64::new(0)));
        assert_eq!(observation.read().cursor, None);
        ui.lock().unwrap().cursor = Some("hand");
        assert_eq!(observation.read().cursor, Some("hand"));
        let _held = scene.try_lock().unwrap();
        assert_eq!(observation.read().cursor, Some("hand"), "scene contention");
    }

    /// R3.2: link feedback is reported by state name only, never the URL.
    #[test]
    fn reports_link_feedback_by_state_name() {
        use tze_hud_scene::LinkFeedbackState as S;
        assert_eq!(
            [S::Opening, S::Opened, S::Failed].map(link_feedback_name),
            ["opening", "opened", "failed"]
        );
        let scene = Arc::new(tokio::sync::Mutex::new(SceneGraph::new(800.0, 600.0)));
        let ui = Arc::new(StdMutex::new(UiMirror::default()));
        let observation = probe(scene, ui.clone(), Arc::new(AtomicU64::new(0)));
        assert_eq!(observation.read().link_feedback, None);
        ui.lock().unwrap().link_feedback = Some("opened");
        assert_eq!(observation.read().link_feedback, Some("opened"));
    }

    #[test]
    fn reports_portal_panes_focus_and_draft_length() {
        let (mut scene, tile_id, mut driver, clock) = portal_scene();
        let composer = scene.overlay.tile_composer_nodes[&tile_id];
        scene.hit_region_states.get_mut(&composer).unwrap().hovered = true;
        let displays = [Rect::new(0.0, 0.0, 1920.0, 1080.0)];
        let focused = UiMirror {
            focus: Some((tile_id, Some(composer))),
            drafts: HashMap::from([(composer, 5)]),
            ..Default::default()
        };
        let v = portals_json(&scene, &focused, &displays);
        let p = &v[0];
        assert_eq!(p["s"], "portal:probe");
        assert!(p["header_text"].as_str().unwrap().contains("⋯ writing"));
        assert_eq!(p["output"]["writing_caret"], true);
        assert_eq!(p["display"], 0);
        for pane in ["header", "input", "output", "composer"] {
            assert!(p["panes"][pane]["w"].as_f64().unwrap() > 0.0, "{pane} rect");
        }
        assert_eq!(p["focus"], "composer");
        assert_eq!(p["hover"], "composer");
        assert_eq!(p["input"]["draft_chars"], 5);
        assert_eq!(p["input"]["at_tail"], Value::Null, "INPUT not measured yet");

        // A kept draft reports its length unfocused (a tile stop or no focus);
        // another composer's draft is not this portal's.
        let tile_stop = UiMirror {
            focus: Some((tile_id, None)),
            drafts: HashMap::from([(composer, 5), (SceneId::new(), 7)]),
            ..Default::default()
        };
        let v = portals_json(&scene, &tile_stop, &displays);
        assert_eq!(v[0]["focus"], "tile");
        assert_eq!(v[0]["input"]["draft_chars"], 5);
        let v = portals_json(&scene, &UiMirror::default(), &displays);
        assert_eq!(v[0]["focus"], "none");
        assert_eq!(v[0]["input"]["draft_chars"], 0, "no draft reports 0");

        // Observe the actual driver clearing both rendered cues, without a
        // replacement publish or reconstructed Hub deadline in the probe.
        clock.advance(2001);
        let tab = scene.active_tab;
        driver.drain(&mut scene, &mut tze_hud_input::InputProcessor::new(), tab);
        let v = portals_json(&scene, &UiMirror::default(), &displays);
        assert!(!v[0]["header_text"].as_str().unwrap().contains("⋯ writing"));
        assert_eq!(v[0]["output"]["writing_caret"], false);
    }

    #[test]
    fn reports_visible_rows_and_tail_state_as_scrolled() {
        let (mut scene, tile_id, _, _) = portal_scene();
        let out = |scene: &SceneGraph| {
            portals_json(scene, &UiMirror::default(), &[])[0]["output"].clone()
        };
        let rows = |scene: &SceneGraph| {
            let o = out(scene);
            (
                o["first_visible_line"].clone(),
                o["last_visible_line"].clone(),
            )
        };
        // Row 2 spans 40..80, so it stays first until the viewport passes 80.
        for (y, first, last) in [(0.0, "l0", "l2"), (19.6, "l1", "l2"), (65.0, "l2", "l5")] {
            scene.set_tile_scroll_offset_local(tile_id, 0.0, y).unwrap();
            assert_eq!(rows(&scene), (json!(first), json!(last)), "scroll {y}");
        }
        scene.set_tile_follow_tail_at_tail(tile_id, true);
        assert_eq!(out(&scene)["at_tail"], true);
        scene.set_tile_follow_tail_at_tail(tile_id, false);
        assert_eq!(out(&scene)["at_tail"], false);
        assert_eq!(out(&scene)["unread"], scene.tile_unread_count(tile_id));

        // A layout measured for another tile size is stale: no rows reported.
        let key = (tile_id, PortalPartKind::Transcript);
        let layout = scene.overlay.portal_document_layouts.get_mut(&key).unwrap();
        layout.tile_size.0 += 1.0;
        assert_eq!(rows(&scene), (Value::Null, Value::Null));
    }

    #[test]
    fn unread_badge_is_the_largest_exposed_pill_piece() {
        let (mut scene, tile_id, _, _) = portal_scene();
        let panes =
            |scene: &SceneGraph| portals_json(scene, &UiMirror::default(), &[])[0]["panes"].clone();
        let tile = &scene.tiles[&tile_id];
        let root = tile.root_node.unwrap();
        let (&id, rect) = scene.nodes[&root]
            .children
            .iter()
            .find_map(|c| match &scene.nodes[c].data {
                NodeData::HitRegion(h) if h.interaction_id == "drawer:close" => Some((c, h.bounds)),
                _ => None,
            })
            .unwrap();
        let actual = offset(tile.bounds, rect);
        assert_eq!(panes(&scene)["close"], rect_json(actual));
        scene
            .overlay
            .zone_hit_regions
            .push(jump_region(tile_id, actual));
        assert!(panes(&scene)["close"].is_null());
        scene.overlay.zone_hit_regions.clear();
        scene.overlay.parked_portals.insert(tile_id);
        assert_eq!(portals_json(&scene, &UiMirror::default(), &[]), json!([]));
        scene.overlay.parked_portals.remove(&tile_id);
        if let NodeData::HitRegion(h) = &mut scene.nodes.get_mut(&id).unwrap().data {
            h.accepts_pointer = false;
        }
        assert!(panes(&scene)["close"].is_null());

        // Without a drawer control, legacy compositor regions still apply.
        let root = scene.nodes.get_mut(&root).unwrap();
        root.children.retain(|c| *c != id);
        assert!(panes(&scene)["unread_badge"].is_null());
        assert!(panes(&scene)["close"].is_null());
        let other = SceneId::new();
        scene.overlay.zone_hit_regions.extend([
            jump_region(tile_id, Rect::new(10.0, 20.0, 30.0, 24.0)),
            jump_region(tile_id, Rect::new(40.0, 20.0, 66.0, 24.0)),
            jump_region(other, Rect::new(0.0, 0.0, 500.0, 500.0)),
        ]);
        assert_eq!(
            panes(&scene)["unread_badge"],
            json!({"x": 40.0, "y": 20.0, "w": 66.0, "h": 24.0})
        );
        // A close target is reported only from the compositor's exposed hit
        // regions, never guessed from a tile corner or another tile's button.
        let mut close = jump_region(tile_id, Rect::new(80.0, 20.0, 24.0, 24.0));
        close.kind = ZoneInteractionKind::DismissTile { tile_id };
        let mut foreign = close.clone();
        foreign.kind = ZoneInteractionKind::DismissTile { tile_id: other };
        foreign.bounds.width = 500.0;
        scene.overlay.zone_hit_regions.extend([close, foreign]);
        assert_eq!(
            panes(&scene)["close"],
            json!({"x": 80.0, "y": 20.0, "w": 24.0, "h": 24.0})
        );
        scene.overlay.zone_hit_regions.clear();
        assert_eq!(panes(&scene)["close"], Value::Null);
    }
}
