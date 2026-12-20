//! Runtime-managed widget hover behavior.
//!
//! This module converts declarative `WidgetDefinition.hover_behavior` metadata
//! into concrete cursor hit-regions and delayed parameter mutations.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tze_hud_scene::{SceneGraph, SceneId, WidgetHoverBehavior, WidgetParameterValue};

use crate::window::HitRegion;

/// A dwell can finish while the scene is busy. Keep the latest desired
/// visibility separate from the last successful local write.
#[derive(Clone, Debug)]
pub(crate) struct WidgetHoverTracker {
    id: SceneId,
    pub region: HitRegion,
    behavior: WidgetHoverBehavior,
    hover_started_at: Option<Instant>,
    desired: bool,
    applied: bool,
}

impl WidgetHoverTracker {
    pub(crate) fn pending(&self) -> bool {
        self.desired != self.applied
    }

    pub(crate) fn suspend(&mut self) {
        self.hover_started_at = None;
        self.desired = self.applied;
    }

    fn deadline(&self) -> Option<Instant> {
        if self.desired {
            return None;
        }
        Some(self.hover_started_at? + Duration::from_millis(self.behavior.delay_ms.into()))
    }

    pub(crate) fn tick(&mut self, x: f32, y: f32, now: Instant) {
        if self.region.contains(x, y) {
            self.hover_started_at.get_or_insert(now);
            if self.deadline().is_some_and(|due| now >= due) {
                self.desired = true;
            }
        } else {
            self.leave();
        }
    }

    fn leave(&mut self) {
        self.hover_started_at = None;
        self.desired = false;
    }

    pub(crate) fn apply(&mut self, name: &str, scene: &mut SceneGraph) {
        if !self.pending() {
            return;
        }
        // Clear and expiry can retire a publication without replacing the
        // instance. Only a hide may clean up a now-undrawn widget.
        if scene
            .widget_registry
            .instances
            .get(name)
            .is_none_or(|w| w.id != self.id || (self.desired && !scene.widget_visible(w)))
        {
            self.suspend();
            return;
        }
        let b = &self.behavior;
        let value = if self.desired {
            b.visible_value
        } else {
            b.hidden_value
        };
        if let Err(error) = scene.set_widget_param_local(
            name,
            &b.visibility_param,
            WidgetParameterValue::F32(value),
        ) {
            tracing::debug!(%error, widget = name, param = %b.visibility_param, "widget hover local write rejected");
            self.suspend();
        } else {
            self.applied = self.desired;
        }
    }
}

/// Build hover trackers for all widget instances that declare hover behavior.
///
/// Existing tracker timing/visibility state is preserved when the same instance
/// remains present after recomputation.
pub(crate) fn build_hover_trackers(
    scene: &SceneGraph,
    surf_w: f32,
    surf_h: f32,
    existing: &HashMap<String, WidgetHoverTracker>,
) -> HashMap<String, WidgetHoverTracker> {
    let mut trackers = HashMap::new();
    for (instance_name, instance) in &scene.widget_registry.instances {
        // Dock hover uses its actual placed and presented card, never default geometry.
        if scene.is_dock_widget(instance_name) || !scene.widget_visible(instance) {
            continue;
        }
        let Some(definition) = scene
            .widget_registry
            .definitions
            .get(&instance.widget_type_name)
        else {
            continue;
        };
        let Some(hover) = definition.hover_behavior.as_ref() else {
            continue;
        };

        let Some(rect) = tze_hud_widget::resolve_widget_drawn_rect(
            &scene.widget_registry,
            instance,
            surf_w,
            surf_h,
        ) else {
            continue;
        };
        let Some(region) =
            resolve_trigger_region(rect.x, rect.y, rect.width, rect.height, hover.trigger_rect)
        else {
            continue;
        };

        let prev = existing
            .get(instance_name)
            .filter(|t| t.id == instance.id && t.behavior == *hover);
        trackers.insert(
            instance_name.clone(),
            WidgetHoverTracker {
                id: instance.id,
                region,
                behavior: hover.clone(),
                hover_started_at: prev.and_then(|t| t.hover_started_at),
                desired: prev.is_some_and(|t| t.desired),
                applied: prev.is_some_and(|t| t.applied),
            },
        );
    }
    trackers
}

/// Hide under the same scene lock used to discover removal.
pub(crate) fn hide_removed(
    previous: &mut HashMap<String, WidgetHoverTracker>,
    next: &HashMap<String, WidgetHoverTracker>,
    scene: &mut SceneGraph,
) {
    for (name, tracker) in previous {
        if !next.contains_key(name) {
            tracker.leave();
            tracker.apply(name, scene);
        }
    }
}

pub(crate) fn next_hover_deadline(
    trackers: &HashMap<String, WidgetHoverTracker>,
) -> Option<Instant> {
    trackers
        .values()
        .filter_map(WidgetHoverTracker::deadline)
        .min()
}

fn resolve_trigger_region(
    widget_x: f32,
    widget_y: f32,
    widget_w: f32,
    widget_h: f32,
    rect: tze_hud_scene::types::WidgetNormalizedRect,
) -> Option<HitRegion> {
    let x = widget_x + widget_w * rect.x_pct;
    let y = widget_y + widget_h * rect.y_pct;
    let w = widget_w * rect.width_pct;
    let h = widget_h * rect.height_pct;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(HitRegion::new(x, y, w, h))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tze_hud_scene::{
        ContentionPolicy, Rect, RenderingPolicy, rect_to_relative_geometry_policy as relative,
    };

    pub(crate) fn widget_scene(
        name: &str,
        [x, y, w, h]: [f32; 4],
        trigger: Option<([f32; 4], u32)>,
        aspect: Option<f32>,
    ) -> (SceneGraph, SceneId) {
        let mut s = SceneGraph::new(1e3, 1e3);
        let tab = s.create_tab("main", 0).unwrap();
        let hover = trigger.map(|([x, y, w, h], delay_ms)| {
            serde_json::json!({
                "trigger_rect": {"x_pct": x, "y_pct": y, "width_pct": w, "height_pct": h},
                "delay_ms": delay_ms, "visibility_param": "tip", "hidden_value": 0., "visible_value": 1.
            })
        });
        let def = serde_json::from_value(serde_json::json!({
            "id": "w", "name": "W", "description": "", "layers": [], "max_publishers": 1,
            "hover_behavior": hover, "parameter_schema": [{
                "name": "tip", "param_type": "F32", "default_value": {"F32": 0.},
                "audience": "runtime"
            }],
            "default_geometry_policy": {"Relative": {
                "x_pct": x, "y_pct": y, "width_pct": w, "height_pct": h
            }},
            "default_rendering_policy": RenderingPolicy::default(),
            "default_contention_policy": ContentionPolicy::LatestWins
        }))
        .unwrap();
        let registry = &mut s.widget_registry;
        registry.register_definition(def);
        if let Some(aspect) = aspect {
            registry.natural_aspect_ratios.insert("w".into(), aspect);
        }
        let id = SceneId::new();
        let inst = serde_json::from_value(serde_json::json!({
            "id": id, "widget_type_name": "w", "tab_id": tab,
            "instance_name": name, "current_params": {}
        }))
        .unwrap();
        registry.register_instance(inst);
        s.publish_to_widget(name, HashMap::new(), "agent", None, 0, None)
            .unwrap();
        (s, id)
    }

    pub(crate) fn publish_clone(scene: &mut SceneGraph, source: &str, name: &str) {
        let mut widget = scene.widget_registry.instances[source].clone();
        widget.instance_name = name.into();
        widget.id = SceneId::new();
        scene.widget_registry.register_instance(widget);
        scene
            .publish_to_widget(name, HashMap::new(), "agent", None, 0, None)
            .unwrap();
    }

    fn build_test_scene() -> SceneGraph {
        let rect = [1660. / 1920., 8. / 1080., 252. / 1920., 96. / 1080.];
        let trigger = ([0.88, 0.06, 0.08, 0.22], 3_000);
        widget_scene("main-status", rect, Some(trigger), None).0
    }

    #[test]
    fn tick_hover_transitions_after_delay_and_hides_on_leave() {
        let mut scene = build_test_scene();
        let mut trackers = build_hover_trackers(&scene, 1920., 1080., &HashMap::new());
        let t = trackers.get_mut("main-status").unwrap();
        let start = Instant::now();
        let due = start + Duration::from_millis(3_000);
        let value = |s: &SceneGraph| {
            s.widget_registry.instances["main-status"].current_params["tip"].clone()
        };
        t.tick(1890., 20., start);
        assert_eq!(next_hover_deadline(&trackers), Some(due));
        let t = trackers.get_mut("main-status").unwrap();
        t.tick(1890., 20., due - Duration::from_nanos(1));
        assert!(!t.pending());
        t.tick(1890., 20., due);
        assert!(t.pending() && t.deadline().is_none());
        t.apply("main-status", &mut scene);
        assert_eq!(value(&scene), WidgetParameterValue::F32(1.0));
        t.tick(0., 0., due);
        t.apply("main-status", &mut scene);
        assert_eq!(value(&scene), WidgetParameterValue::F32(0.0));

        // Rejection neither commits visibility nor schedules an immediate retry.
        t.behavior.visibility_param.clear();
        t.behavior.delay_ms = 0;
        t.tick(1890., 20., due);
        t.apply("main-status", &mut scene);
        assert!(!t.applied && !t.pending() && t.deadline().is_none());
    }

    fn region(scene: &SceneGraph, w: f32, h: f32) -> HitRegion {
        build_hover_trackers(scene, w, h, &HashMap::new())["main-status"]
            .region
            .clone()
    }

    /// Hover follows the widget as zoom draws it (`drawn_geometry`).
    #[test]
    fn hover_regions_follow_zoom() {
        let mut scene = build_test_scene();
        let one = region(&scene, 1920., 1080.);
        scene.widget_registry.zoom = 1.5;
        let zoomed = region(&scene, 1920., 1080.);
        assert!(
            (zoomed.width - one.width * 1.5).abs() < 0.01
                && (zoomed.height - one.height * 1.5).abs() < 0.01
        );
    }

    #[test]
    fn build_hover_trackers_resolves_widget_trigger_geometry() {
        let r = region(&build_test_scene(), 1920., 1080.);
        assert!(
            (1880.0..=1905.0).contains(&r.x)
                && (12.0..=18.0).contains(&r.y)
                && (19.0..=21.0).contains(&r.width)
        );

        // Mismatched 108x336 box fits hover target to 128:132 (no phantom margins).
        let full = [0., 0., 1., 1.];
        let (mut scene, _) = widget_scene("main-status", full, Some((full, 0)), Some(128. / 132.));
        scene.set_widget_geometry(
            "main-status",
            relative(Rect::new(48., 882., 108., 336.), 3840., 2160.),
        );
        let fitted = region(&scene, 3840., 2160.);
        assert!(
            (fitted.y - 994.3).abs() < 0.5
                && (fitted.height - 111.375).abs() < 0.5
                && (fitted.width - 108.0).abs() < 0.5
        );
    }

    #[test]
    fn hidden_mutations_for_removed_emits_hide_for_visible_trackers_only() {
        let mut scene = build_test_scene();
        publish_clone(&mut scene, "main-status", "hidden");
        let mut trackers = build_hover_trackers(&scene, 1920., 1080., &HashMap::new());
        assert_eq!(trackers.len(), 2);
        let visible = trackers.get_mut("main-status").unwrap();
        visible.desired = true;
        visible.apply("main-status", &mut scene);
        let before = scene.version;
        hide_removed(&mut trackers, &HashMap::new(), &mut scene);
        assert_eq!(scene.version, before + 1);
        assert_eq!(
            scene.widget_registry.instances["main-status"].current_params["tip"],
            WidgetParameterValue::F32(0.0)
        );
    }
}
