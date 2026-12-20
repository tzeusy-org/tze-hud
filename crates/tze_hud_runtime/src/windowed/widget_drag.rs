//! Direct move-handle and corner-resize-grip handling for owner-placed widgets.

use std::collections::HashMap;
use std::path::Path;

use tze_hud_config::WidgetUpdate;
use tze_hud_input::{DragEventOutcome, InputProcessor, PointerEvent, PointerEventKind};
use tze_hud_scene::types::{DragHandleElementKind, GeometryPolicy, ZoneInteractionKind};
use tze_hud_scene::{HitResult, Rect, SceneGraph, SceneId};

use super::WinitApp;
use super::portal::{DragRelease, reconcile_drag_feedback};

pub(super) const WIDGET_MIN_SIDE_DP: f32 = 48.0;

pub(super) struct WidgetDragRelease {
    pub(super) tab_name: String,
    pub(super) instance_name: String,
    pub(super) geometry: WidgetUpdate,
}

pub(super) fn widget_resize_min(tokens: &HashMap<String, String>) -> (f32, f32) {
    let side = WIDGET_MIN_SIDE_DP * tze_hud_config::tokens::px_scale(tokens);
    (side, side)
}

/// `start` scaled uniformly as its `grip` corner (`(left, top)`) moves by
/// `(dx, dy)`: the opposite corner stays put, the width/height ratio is kept,
/// and the box stays on screen and at least `min` (or its start size, if
/// smaller).
pub(super) fn aspect_locked_resize(
    start: Rect,
    (grip_left, grip_top): (bool, bool),
    (dx, dy): (f32, f32),
    (min_w, min_h): (f32, f32),
    (display_w, display_h): (f32, f32),
) -> Rect {
    if start.width <= 0.0 || start.height <= 0.0 {
        return start;
    }
    let (right, bottom) = (start.x + start.width, start.y + start.height);
    // Average the two axes' scale so a diagonal drag tracks the pointer and
    // a mostly-horizontal or mostly-vertical one still resizes.
    let scale_x = if grip_left { -dx } else { dx } / start.width + 1.0;
    let scale_y = if grip_top { -dy } else { dy } / start.height + 1.0;
    let room_w = if grip_left {
        right
    } else {
        display_w - start.x
    };
    let room_h = if grip_top {
        bottom
    } else {
        display_h - start.y
    };
    let max_scale = (room_w / start.width)
        .min(room_h / start.height)
        .max(f32::EPSILON);
    let min_scale = (min_w / start.width)
        .max(min_h / start.height)
        .min(1.0)
        .min(max_scale);
    let s = ((scale_x + scale_y) * 0.5).clamp(min_scale, max_scale);
    let (w, h) = (start.width * s, start.height * s);
    Rect::new(
        if grip_left { right - w } else { start.x },
        if grip_top { bottom - h } else { start.y },
        w,
        h,
    )
}

pub(super) fn capture(scene: &SceneGraph, id: SceneId) -> Option<String> {
    let w = scene
        .widget_registry
        .instances
        .values()
        .find(|w| w.id == id)?;
    is_live(scene, &w.instance_name, id).then(|| w.instance_name.clone())
}

pub(super) fn is_live(scene: &SceneGraph, name: &str, id: SceneId) -> bool {
    let r = &scene.widget_registry;
    let inst = r.instances.get(name);
    let active = r.active_publishes.get(name).is_some_and(|p| !p.is_empty());
    scene.widgets_shown()
        && !scene.is_dock_widget(name)
        && active
        && inst.is_some_and(|w| w.id == id && scene.active_tab == Some(w.tab_id))
}

pub(super) fn bounds(
    scene: &SceneGraph,
    name: &str,
    id: SceneId,
    sw: f32,
    sh: f32,
) -> Option<Rect> {
    let r = &scene.widget_registry;
    let w = r.instances.get(name).filter(|w| w.id == id)?;
    tze_hud_widget::resolve_widget_drawn_rect(r, w, sw, sh)
}

/// Filter widget `PointerDown` hits against active/revealed handles and select resize minimum.
pub(super) fn prepare_drag_hit<'a>(
    snapshot: &crate::pipeline::HitTestSnapshot,
    input: &InputProcessor,
    ev: &PointerEvent,
    hit: &'a HitResult,
    active_hover: Option<SceneId>,
    tokens: &HashMap<String, String>,
) -> (&'a HitResult, (f32, f32)) {
    use DragHandleElementKind::Widget;
    let (down_widget, widget_id) = match (ev.kind == PointerEventKind::Down, hit) {
        (
            true,
            HitResult::ZoneInteraction {
                kind:
                    ZoneInteractionKind::DragHandle {
                        element_id,
                        element_kind: Widget,
                        ..
                    },
                ..
            },
        ) => (true, Some(*element_id)),
        _ => (false, None),
    };
    if let Some(id) = widget_id
        && !snapshot
            .active_drag_handles(ev.x, ev.y, active_hover)
            .any(|h| h.element_id == id)
    {
        return (
            &HitResult::Passthrough,
            super::portal::zone_resize_min(tokens),
        );
    }
    let is_w = down_widget
        || input
            .drag_states
            .get(&ev.device_id)
            .is_some_and(|s| s.element_kind == Widget);
    let min = if is_w {
        widget_resize_min(tokens)
    } else {
        super::portal::zone_resize_min(tokens)
    };
    (hit, min)
}

/// Invert `GeometryPolicy::zoomed(zoom)` back to 100%-scale relative fractions.
pub(super) fn unzoom_relative_rect(drawn: Rect, (dw, dh): (f32, f32), zoom: f32) -> GeometryPolicy {
    let inv = |s_px: f32, l_px: f32, dim: f32| {
        let dim = dim.max(1.0);
        let len = (l_px / dim).clamp(1e-5, 1.0);
        let start = (s_px / dim).clamp(0.0, (1.0 - len).max(0.0));
        if !zoom.is_finite() || zoom <= 0.0 || (zoom - 1.0).abs() <= f32::EPSILON {
            return (start, len);
        }
        let u_len = (len / zoom).clamp(1e-5, 1.0);
        let max_s = (1.0 - u_len).max(0.0);
        let u_start = if start <= 1e-4 {
            0.0
        } else if start + len >= 1.0 - 1e-4 {
            max_s
        } else {
            let raw = start + (len - u_len) * 0.5;
            let hi = if u_len <= 0.998 {
                (max_s - 1e-3).max(1e-3)
            } else {
                max_s
            };
            raw.clamp(if u_len <= 0.998 { 1e-3 } else { 0.0 }, hi)
        };
        (u_start.clamp(0.0, max_s), u_len)
    };
    let (x_pct, width_pct) = inv(drawn.x, drawn.width, dw);
    let (y_pct, height_pct) = inv(drawn.y, drawn.height, dh);
    GeometryPolicy::Relative {
        x_pct,
        y_pct,
        width_pct,
        height_pct,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_outcome(
    input: &mut InputProcessor,
    scene: &mut SceneGraph,
    name: &str,
    ev: &PointerEvent,
    outcome: DragEventOutcome,
    grip: Option<(Rect, (bool, bool), f32, f32)>,
    el: Rect,
    display: (f32, f32),
    min: (f32, f32),
) -> Option<DragRelease> {
    use DragEventOutcome::{Moved, Released};
    let rect = match (grip, &outcome) {
        (Some((st, c, px, py)), Moved { .. } | Released { .. }) => Some(aspect_locked_resize(
            st,
            c,
            (ev.x - px, ev.y - py),
            min,
            display,
        )),
        (
            None,
            Moved {
                new_x: x, new_y: y, ..
            }
            | Released {
                final_x: x,
                final_y: y,
                ..
            },
        ) => Some(Rect::new(*x, *y, el.width, el.height)),
        _ => None,
    };
    let applied = rect.map(|r| {
        let p = unzoom_relative_rect(r, display, scene.widget_registry.zoom);
        scene.set_widget_geometry(name, p);
        p
    });
    reconcile_drag_feedback(input, scene);
    let (
        Released { .. },
        Some(GeometryPolicy::Relative {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        }),
    ) = (outcome, applied)
    else {
        return None;
    };
    let tab = scene
        .tabs
        .get(&scene.widget_registry.instances.get(name)?.tab_id)?
        .name
        .clone();
    let geometry = WidgetUpdate::Geometry {
        x_pct,
        y_pct,
        width_pct,
        height_pct,
    };
    Some(DragRelease::Widget(WidgetDragRelease {
        tab_name: tab,
        instance_name: name.into(),
        geometry,
    }))
}

fn save_widget_release(path: Option<&Path>, rel: &WidgetDragRelease) {
    let Some(path) = path else {
        tracing::debug!(widget = %rel.instance_name, tab = %rel.tab_name, "widget drag: session-only");
        return;
    };
    if let Err(error) =
        tze_hud_config::set_widget(path, &rel.tab_name, &rel.instance_name, &rel.geometry)
    {
        tracing::warn!(widget = %rel.instance_name, tab = %rel.tab_name, %error, "widget drag: applied until restart; config save failed");
    }
}

impl WinitApp {
    pub(super) fn persist_widget_drag_release(&mut self, rel: WidgetDragRelease) {
        self.refresh_widget_hover_tracking();
        let Some(path) = self.state.config.config_file_path.clone() else {
            return save_widget_release(None, &rel);
        };
        let _ = std::thread::Builder::new()
            .name("widget-drag-persist".into())
            .spawn(move || save_widget_release(Some(Path::new(&path)), &rel));
    }
}

#[cfg(test)]
mod tests {
    use super::super::portal::apply_drag_handle_pointer_event;
    use super::super::test_support::make_windowed_keyboard_test_app;
    use super::*;
    use crate::window::WindowMode;
    use std::sync::{Arc, atomic::Ordering};
    use tze_hud_input::{FocusManager, PortalCursor};
    use tze_hud_scene::types::*;

    fn mk_scene(
        name: &str,
        r: [f32; 4],
        trig_h: Option<f32>,
        aspect: Option<f32>,
    ) -> (SceneGraph, SceneId) {
        let trigger = trig_h.map(|h| ([0., 0., 1., h], 0));
        let (mut s, id) = crate::widget_hover::tests::widget_scene(name, r, trigger, aspect);
        let wb = bounds(&s, name, id, 1e3, 1e3).unwrap();
        let c = tze_hud_scene::rect_corner_toward(wb, 500.0, 500.0);
        let gb = Rect::new(
            if c.0 { wb.x } else { wb.x + wb.width - 24.0 },
            if c.1 { wb.y } else { wb.y + wb.height - 24.0 },
            24.0,
            24.0,
        );
        let mb = Rect::new(
            wb.x + wb.width * 0.5 - 16.0,
            (wb.y - 20.0).max(0.0),
            32.0,
            12.0,
        );
        let reg = |b, iid: &str, g| DragHandleHitRegion {
            element_id: id,
            element_kind: DragHandleElementKind::Widget,
            bounds: b,
            element_bounds: Some(wb),
            interaction_id: iid.into(),
            hit_region: HitRegionNode {
                bounds: b,
                accepts_pointer: true,
                ..Default::default()
            },
            tab_order: 0,
            is_header_band: false,
            resize_grip: g,
        };
        s.overlay.drag_handle_hit_regions = vec![reg(gb, "rg", Some(c)), reg(mb, "dh", None)];
        (s, id)
    }

    fn drag(s: &mut SceneGraph, pts: &[(PointerEventKind, f32, f32)]) -> Option<DragRelease> {
        let mut inp = InputProcessor::new();
        let min = widget_resize_min(&HashMap::new());
        let mut out = None;
        for (i, (k, x, y)) in pts.iter().enumerate() {
            let ev = PointerEvent {
                device_id: 0,
                kind: k.clone(),
                x: *x,
                y: *y,
                timestamp: None,
            };
            let hit = if i == 0 {
                s.hit_test(*x, *y)
            } else {
                HitResult::Passthrough
            };
            out = apply_drag_handle_pointer_event(&mut inp, &ev, &hit, s, 1e3, 1e3, min);
        }
        out
    }

    fn rel(gp: GeometryPolicy) -> [f32; 4] {
        match gp {
            GeometryPolicy::Relative {
                x_pct: x,
                y_pct: y,
                width_pct: w,
                height_pct: h,
            } => [x, y, w, h],
            _ => unreachable!(),
        }
    }

    fn ovr(s: &SceneGraph, name: &str) -> [f32; 4] {
        rel(s.widget_registry.instances[name].geometry_override.unwrap())
    }

    fn near(a: [f32; 4], b: [f32; 4], eps: f32) -> bool {
        (0..4).all(|i| (a[i] - b[i]).abs() < eps)
    }

    /// REQ-widget-handles-002/003: bare-click, move clamp, TOML persist + fallback,
    /// corner resize aspect lock (including mismatched stale config -> natural SVG
    /// viewBox aspect ratio), 48 dp floor, and smaller-widget grandfathering.
    #[test]
    fn widget_move_resize_bare_click_and_config_persistence() {
        use PointerEventKind::{Down as D, Move as M, Up as U};
        let (mut s, _) = mk_scene("g", [0.1, 0.2, 0.2, 0.1], None, None);
        assert_eq!(widget_resize_min(&HashMap::new()), (48.0, 48.0));
        assert!(drag(&mut s, &[(D, 200.0, 185.0), (U, 200.0, 185.0)]).is_none());
        assert!(s.widget_registry.instances["g"].geometry_override.is_none());

        let mv = [(D, 200.0, 185.0), (M, 220.0, 205.0), (U, 2500.0, 2500.0)];
        let Some(DragRelease::Widget(moved)) = drag(&mut s, &mv) else {
            panic!()
        };
        assert!(moved.geometry.validate().is_ok());
        assert_eq!(ovr(&s, "g"), [0.8, 0.9, 0.2, 0.1]);

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("hud.toml");
        let toml = "# keep\n[[tabs]]\nname = \"main\"\n[[tabs.widgets]]\nwidget_type = \"g\"\ninstance_id = \"g\"\ngeometry = { x_pct = 0.1, y_pct = 0.2, width_pct = 0.2, height_pct = 0.1 }\n";
        std::fs::write(&cfg, toml).unwrap();
        save_widget_release(Some(&cfg), &moved);
        let txt = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            txt.contains("# keep") && txt.contains("x_pct = 0.8") && txt.contains("y_pct = 0.9")
        );
        save_widget_release(None, &moved);
        save_widget_release(Some(&dir.path().join("missing.toml")), &moved);

        let (mut s, _) = mk_scene("g", [0.1, 0.2, 0.2, 0.1], None, None);
        let rs = [(D, 290.0, 290.0), (M, 200.0, 200.0), (U, 100.0, 100.0)];
        assert!(matches!(drag(&mut s, &rs), Some(DragRelease::Widget(_))));
        assert!(near(ovr(&s, "g"), [0.1, 0.2, 0.096, 0.048], 5e-4));

        // Stale 108x336 gauge config resizes and moves at its 128:132 viewBox ratio.
        let ratio = 128.0 / 132.0;
        let (mut stale, sid) = mk_scene("g", [0.05, 0.1, 0.108, 0.336], None, Some(ratio));
        let sb = bounds(&stale, "g", sid, 1e3, 1e3).unwrap();
        assert!((sb.width - 108.0).abs() < 0.1 && (sb.height - 111.375).abs() < 0.2);
        let gx = sb.x + sb.width - 6.0;
        let gy = sb.y + sb.height - 6.0;
        let Some(DragRelease::Widget(resized)) = drag(
            &mut stale,
            &[
                (D, gx, gy),
                (M, gx + 100.0, gy + 100.0),
                (U, gx + 142.0, gy + 146.0),
            ],
        ) else {
            panic!()
        };
        let r = ovr(&stale, "g");
        assert!((r[2] / r[3] - ratio).abs() < 1e-4 && r[2] > 0.2);
        assert!(matches!(
            resized.geometry,
            WidgetUpdate::Geometry { width_pct, height_pct, .. } if (width_pct / height_pct - ratio).abs() < 1e-4
        ));
        let (mut stale_mv, smid) = mk_scene("g", [0.05, 0.1, 0.108, 0.336], None, Some(ratio));
        let mb = bounds(&stale_mv, "g", smid, 1e3, 1e3).unwrap();
        let mx = mb.x + mb.width * 0.5;
        let my = mb.y - 14.0;
        assert!(matches!(
            drag(
                &mut stale_mv,
                &[
                    (D, mx, my),
                    (M, mx + 20.0, my + 20.0),
                    (U, mx + 40.0, my + 30.0)
                ]
            ),
            Some(DragRelease::Widget(_))
        ));
        let m = ovr(&stale_mv, "g");
        assert!((m[2] - 0.108).abs() < 1e-4 && (m[2] / m[3] - ratio).abs() < 1e-4);

        let (mut tiny, _) = mk_scene("t", [0.1, 0.1, 0.03, 0.03], None, None);
        let trs = [(D, 120.0, 120.0), (M, 110.0, 110.0), (U, 101.0, 101.0)];
        drag(&mut tiny, &trs);
        assert!(near(ovr(&tiny, "t"), [0.1, 0.1, 0.03, 0.03], 1e-4));
    }

    /// REQ-widget-handles-002: unzoom round-trips and validates under zoom 0.8..1.5,
    /// including the IEEE 754 `u_len == 0.998` boundary (`798.4` at `zoom = 0.8`).
    #[test]
    fn unzoom_round_trips_and_validates_across_zoom_factors() {
        let rects = [
            Rect::new(250.0, 300.0, 180.0, 120.0),
            Rect::new(0.0, 0.0, 160.0, 100.0),
            Rect::new(840.0, 900.0, 160.0, 100.0),
            Rect::new(8.0, 12.0, 160.0, 100.0),
            Rect::new(50.0, 50.0, 798.4, 798.4),
        ];
        for z in [0.8_f32, 1.0, 1.25, 1.5] {
            for d in rects {
                let stored = unzoom_relative_rect(d, (1e3, 1e3), z);
                let u = rel(stored);
                let g = WidgetUpdate::Geometry {
                    x_pct: u[0],
                    y_pct: u[1],
                    width_pct: u[2],
                    height_pct: u[3],
                };
                assert!(g.validate().is_ok());
                let (rx, ry, rw, rh) =
                    tze_hud_scene::resolve_zone_geometry(&stored.zoomed(z), 1e3, 1e3);
                let r = Rect::new(rx, ry, rw, rh);
                assert!(near(u, rel(unzoom_relative_rect(r, (1e3, 1e3), z)), 1e-5));
                if !(z < 1.0 && d.x > 0.0 && d.x < 50.0) && d.width < 700.0 {
                    assert!(near([rx, ry, rw, rh], [d.x, d.y, d.width, d.height], 0.5));
                }
            }
        }
    }

    fn hover_app(scene: SceneGraph) -> WinitApp {
        let snap = crate::pipeline::HitTestSnapshot::from_scene(&scene);
        let mut app =
            make_windowed_keyboard_test_app(scene, FocusManager::new(), InputProcessor::new());
        app.state.config.window.width = 1000;
        app.state.config.window.height = 1000;
        app.state.effective_mode = WindowMode::Overlay;
        app.state.pipeline.hit_test_snapshot.store(Arc::new(snap));
        app.refresh_widget_hover_tracking();
        app
    }

    #[test]
    fn standalone_widget_hover_waits_for_scene_availability() {
        use super::super::{
            PortalProjectionDrain,
            wake::waiter::Step::{Delivered, Started},
        };
        use crate::widget_hover::next_hover_deadline;
        let drained = PortalProjectionDrain::Completed {
            scene_changed: false,
        };
        for hold_shared in [false, true] {
            let (scene, _) = mk_scene("s", [0.7, 0.1, 0.2, 0.2], Some(0.323), None);
            let publications = scene.widget_registry.active_publishes.clone();
            let mut app = hover_app(scene);
            let shared = app.state.shared_state.clone();
            let scene = shared.blocking_lock().scene.clone();
            let point = |app: &mut WinitApp, inside: bool| {
                (app.state.cursor_x, app.state.cursor_y) =
                    if inside { (750., 120.) } else { (0., 0.) };
                app.tick_widget_hover_tracking();
            };
            // The second move can supersede either a blocked show or a blocked hide.
            for (inside, cancel) in [(true, true), (true, false), (false, true), (false, false)] {
                let before = scene.blocking_lock().version;
                let held_shared = hold_shared.then(|| shared.blocking_lock());
                let held_scene = (!hold_shared).then(|| scene.blocking_lock());
                let expect = app.state.wake.observe_waiters();
                point(&mut app, inside);
                assert!(app.has_deferred_scene_work(&drained));
                assert_eq!(next_hover_deadline(&app.state.widget_hover_trackers), None);
                app.schedule_shared_scene_availability_wake();
                expect(Started, 1);
                if cancel {
                    point(&mut app, !inside);
                    assert!(!app.has_deferred_scene_work(&drained));
                }
                drop((held_shared, held_scene));
                expect(Delivered, 1);
                app.refresh_widget_hover_tracking();
                app.tick_widget_hover_tracking();
                assert!(!app.has_deferred_scene_work(&drained));
                let sc = scene.blocking_lock();
                let status = sc
                    .widget_registry
                    .get_occupancy("s", sc.active_tab.unwrap())
                    .unwrap();
                assert_eq!(
                    status.effective_params["tip"],
                    WidgetParameterValue::F32(if inside != cancel { 1. } else { 0. })
                );
                assert_eq!(sc.version, before + u64::from(!cancel));
                assert_eq!(sc.widget_registry.active_publishes, publications);
            }
        }
    }

    #[test]
    fn standalone_widget_hover_rechecks_visibility() {
        use Change::*;
        #[derive(Debug)]
        enum Change {
            Clear,
            ClearBeforeRefresh,
            Expire,
            Hide,
            Replace,
        }
        for change in [Clear, ClearBeforeRefresh, Expire, Hide, Replace] {
            let (scene, _) = mk_scene("s", [0.7, 0.1, 0.2, 0.2], Some(0.323), None);
            let mut app = hover_app(scene);
            let scene = app.state.shared_state.blocking_lock().scene.clone();
            let mut held = scene.blocking_lock();
            (app.state.cursor_x, app.state.cursor_y) = (750., 120.);
            app.tick_widget_hover_tracking();
            assert!(app.state.widget_hover_trackers["s"].pending());
            match change {
                Clear | ClearBeforeRefresh => {
                    held.clear_widget_for_publisher("s", "agent").unwrap()
                }
                Expire => {
                    held.publish_to_widget("s", HashMap::new(), "agent", None, 0, Some(0))
                        .unwrap();
                    assert_eq!(held.drain_expired_widget_publications(), 1);
                }
                Hide => assert!(held.set_owner_hidden(tze_hud_scene::graph::SurfaceClasses::ALL)),
                Replace => held.widget_registry.instances.get_mut("s").unwrap().id = SceneId::new(),
            }
            let version = held.version;
            drop(held);
            if matches!(change, ClearBeforeRefresh) {
                app.refresh_widget_hover_tracking();
                assert!(app.state.widget_hover_trackers.is_empty());
            }
            app.tick_widget_hover_tracking();
            let mut sc = scene.blocking_lock();
            assert_eq!(sc.version, version, "stale write after {change:?}");
            if matches!(change, Clear | ClearBeforeRefresh | Expire) {
                sc.publish_to_widget("s", HashMap::new(), "agent", None, 0, None)
                    .unwrap();
                assert_eq!(
                    sc.widget_registry.instances["s"].current_params["tip"],
                    WidgetParameterValue::F32(0.)
                );
            }
        }
    }

    /// REQ-widget-handles-004: transparent-tooltip click-through safety, hover
    /// suppression on handles, foreground overlap priority, stale-hover clear,
    /// guaranteed-feedback spin gate, and safe-mode disarm.
    #[test]
    fn transparent_tooltip_safety_hover_suppression_and_safe_mode_disarm() {
        use super::super::lifecycle::pointer_down_starts_guaranteed_feedback_gesture as spin;
        use PortalCursor::{Default as Def, NeswResize as Nesw};
        let (mut scene, id) = mk_scene("s", [0.7, 0.1, 0.2, 0.2], Some(0.323), None);
        let tab = scene.active_tab.unwrap();
        let snap = crate::pipeline::HitTestSnapshot::from_scene(&scene);
        let tok = tze_hud_input::PortalWindowTokens::default();
        assert!(!spin(&snap, 705.0, 295.0, tok, None) && spin(&snap, 705.0, 295.0, tok, Some(id)));

        let mut app = hover_app(scene.clone());
        let at = |app: &mut WinitApp, x, y, hover| {
            (app.state.cursor_x, app.state.cursor_y) = (x, y);
            if hover {
                app.push_drag_handle_hover();
            }
            app.update_overlay_cursor_hittest();
            app.update_portal_cursor_icon();
            app.tick_widget_hover_tracking();
            let st = app.state.shared_state.try_lock().unwrap();
            let sc = st.scene.try_lock().unwrap();
            let tip = matches!(
                sc.widget_registry.instances["s"].current_params.get("tip"),
                Some(WidgetParameterValue::F32(v)) if *v > 0.5
            );
            (
                app.state.overlay_capturing,
                app.state.cursor_tracker.current(),
                tip,
            )
        };
        assert_eq!(at(&mut app, 705.0, 295.0, false), (false, Def, false));
        app.enqueue_pointer_event(PointerEventKind::Down);
        assert!(app.state.input_processor.drag_states.is_empty());

        assert_eq!(at(&mut app, 750.0, 120.0, true), (false, Def, true));
        assert_eq!(*app.state.drag_handle_hover_state.lock().unwrap(), Some(id));
        assert_eq!(at(&mut app, 705.0, 295.0, false), (true, Nesw, false));
        assert_eq!(at(&mut app, 10.0, 10.0, false), (false, Def, false));
        assert_eq!(app.active_drag_hover(), None);

        let (lease, fg) = (
            scene.grant_lease("agent", 60_000),
            Rect::new(690.0, 70.0, 220.0, 240.0),
        );
        let tile = scene.create_tile(tab, "agent", lease, fg, 10).unwrap();
        scene.tiles.get_mut(&tile).unwrap().input_mode = InputMode::Capture;
        let pts = [(705.0, 295.0), (800.0, 85.0)];
        for (x, y) in pts {
            assert!(
                matches!(scene.hit_test(x, y), HitResult::TileHit { tile_id } if tile_id == tile)
            );
        }
        let fg_snap = crate::pipeline::HitTestSnapshot::from_scene(&scene);
        assert!(
            fg_snap
                .active_drag_handles(705.0, 295.0, Some(id))
                .next()
                .is_none()
        );
        scene.tiles.get_mut(&tile).unwrap().input_mode = InputMode::Passthrough;
        scene.overlay.zone_hit_regions.push(ZoneHitRegion {
            zone_name: "notifications".into(),
            published_at_wall_us: 1,
            publisher_namespace: "agent".into(),
            publication_id: SceneId::new(),
            interaction_id: "card-btn".into(),
            kind: ZoneInteractionKind::Dismiss,
            bounds: fg,
            tab_order: 0,
        });
        for (x, y) in pts {
            assert!(matches!(
                scene.hit_test(x, y),
                HitResult::ZoneInteraction {
                    kind: ZoneInteractionKind::Dismiss,
                    ..
                }
            ));
        }

        app.state.safe_mode_atomic.store(true, Ordering::Release);
        app.sync_safe_mode_interaction();
        assert!(!app.state.overlay_capturing && app.state.cursor_tracker.current() == Def);
    }
}
