use std::collections::HashMap;
use std::num::NonZeroU64;

use super::test_helpers::{make_gauge_definition, scene_with_gauge_and_clock};
use super::*;
use crate::clock::TestClock;
use crate::dock::{DockLayout, DockMetrics, DockPublishError};
use crate::scope::scoped_namespace;
use crate::widget_deadline::WidgetDeadline;

const PROGRESS: &str = "progress-bar";
const COUNTDOWN: &str = "countdown";

fn configure(scene: &mut SceneGraph, max_rows: usize, cap_ms: u64) {
    let layout = DockLayout::new(
        scene.display_area,
        max_rows,
        DockMetrics {
            row_height: 52.0,
            caption_width: 96.0,
            gap: 8.0,
        },
        [360.0 / 52.0, 160.0 / 52.0],
    );
    scene.configure_dock(
        vec![PROGRESS.into(), COUNTDOWN.into()],
        layout,
        NonZeroU64::new(cap_ms).unwrap(),
    );
}

fn setup(max_rows: usize) -> (SceneGraph, TestClock) {
    let (mut scene, _, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
    for widget_type in [PROGRESS, COUNTDOWN] {
        let mut definition = make_gauge_definition();
        definition.id = widget_type.into();
        definition.default_contention_policy = ContentionPolicy::Stack { max_depth: 2 };
        definition
            .parameter_schema
            .push(WidgetParameterDeclaration {
                name: "hover".into(),
                audience: WidgetParamAudience::Runtime,
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: None,
            });
        if widget_type == COUNTDOWN {
            definition
                .parameter_schema
                .push(WidgetParameterDeclaration {
                    name: "ends_in_ms".into(),
                    audience: WidgetParamAudience::Model,
                    param_type: WidgetParamType::Deadline,
                    default_value: WidgetParameterValue::Deadline(WidgetDeadline::relative(0)),
                    constraints: None,
                });
        }
        scene.widget_registry.register_definition(definition);
    }
    configure(&mut scene, max_rows, 5_000);
    (scene, clock)
}

fn level(value: f32) -> HashMap<String, WidgetParameterValue> {
    HashMap::from([("level".into(), WidgetParameterValue::F32(value))])
}

fn record<'a>(scene: &'a SceneGraph, namespace: &str, ty: &str) -> &'a WidgetPublishRecord {
    let name = &scene.dock_instance(namespace, ty).unwrap().instance_name;
    let records = scene.widget_registry.active_for_widget(name);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].publisher_namespace, namespace);
    &records[0]
}

#[test]
fn dock_identity_and_order_survive_updates_and_rejected_admission() {
    let (mut scene, clock) = setup(3);
    let a = scoped_namespace("agent", "a");
    let b = scoped_namespace("agent", "b");
    let a_id = scene
        .publish_to_dock(PROGRESS, level(0.25), &a, None, 120, 0)
        .unwrap();
    let b_id = scene
        .publish_to_dock(PROGRESS, level(0.5), &b, None, 0, 0)
        .unwrap();
    let bare = scene
        .publish_to_dock(PROGRESS, level(1.0), "agent", None, 0, 0)
        .unwrap();
    assert_ne!(a_id, b_id);
    assert_ne!(a_id, bare);
    assert_ne!(b_id, bare);
    assert_eq!(
        scene
            .dock_rows()
            .iter()
            .map(|row| row.namespace.as_str())
            .collect::<Vec<_>>(),
        [a.as_str(), b.as_str(), "agent"]
    );
    let a_progress = record(&scene, &a, PROGRESS);
    assert_eq!(a_progress.transition_ms, 120);
    let a_name = a_progress.widget_name.clone();
    let initial = scene.take_snapshot(clock.now_us(), clock.monotonic_us());
    let version = scene.version;
    assert!(matches!(
        scene.publish_to_dock(PROGRESS, level(2.0), &a, None, 0, 0),
        Err(DockPublishError::Widget(
            ValidationError::WidgetParameterInvalidValue { .. }
        ))
    ));
    assert!(matches!(
        scene.publish_to_dock("gauge", level(0.0), &a, None, 0, 0),
        Err(DockPublishError::Widget(
            ValidationError::WidgetNotFound { .. }
        ))
    ));
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.0), "new-agent", None, 0, 0),
        Err(DockPublishError::Full)
    );
    assert_eq!(scene.version, version);
    assert_eq!(
        scene.take_snapshot(clock.now_us(), clock.monotonic_us()),
        initial
    );
    assert_eq!(scene.dock_rows()[0].widgets[0].instance_name, a_name);
    assert_eq!(scene.dock_rows()[0].widgets.len(), 1);
    let deadline = HashMap::from([(
        "ends_in_ms".into(),
        WidgetParameterValue::Deadline(WidgetDeadline::relative(300_000)),
    )]);
    let countdown_id = scene
        .publish_to_dock(COUNTDOWN, deadline, &a, None, 0, 0)
        .unwrap();
    let original_deadline = record(&scene, &a, COUNTDOWN).params["ends_in_ms"].clone();
    let WidgetParameterValue::Deadline(deadline) = &original_deadline else {
        panic!("snapshot countdown deadline")
    };
    assert_eq!(deadline.at_wall_us, Some(clock.now_us() + 300_000_000));
    clock.advance(250);
    let label = HashMap::from([(
        "label".into(),
        WidgetParameterValue::String("updated".into()),
    )]);
    assert_eq!(
        scene.publish_to_dock(COUNTDOWN, label.clone(), &a, None, 0, 0),
        Ok(countdown_id)
    );
    let countdown = record(&scene, &a, COUNTDOWN);
    assert_eq!(countdown.params["ends_in_ms"], original_deadline);
    assert_eq!(countdown.params["label"], label["label"]);
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.9), &a, None, 0, 0),
        Ok(a_id)
    );
    assert_eq!(record(&scene, &a, PROGRESS).params, level(0.9));
    assert_eq!(record(&scene, &b, PROGRESS).params, level(0.5));
    assert_eq!(record(&scene, "agent", PROGRESS).params, level(1.0));
    assert_eq!(
        scene.dock_rows()[0]
            .widgets
            .iter()
            .map(|widget| widget.widget_type.as_str())
            .collect::<Vec<_>>(),
        [PROGRESS, COUNTDOWN]
    );
    assert_eq!(scene.dock_rows()[0].widgets[0].instance_name, a_name);

    // A smaller display hides the excess rows later in presentation, without
    // evicting the scene publications or interfering with their updates.
    configure(&mut scene, 1, 5_000);
    assert_eq!(scene.dock_rows().len(), 3);
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.6), &b, None, 0, 0),
        Ok(b_id)
    );
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.0), "new-agent", None, 0, 0),
        Err(DockPublishError::Full)
    );
}

#[test]
fn dock_hold_and_expiry_use_the_cap_captured_by_each_publish() {
    let (mut scene, clock) = setup(3);
    let a_id = scene
        .publish_to_dock(PROGRESS, level(0.0), "a", None, 80, 0)
        .unwrap();
    let short_id = scene
        .publish_to_dock(PROGRESS, level(0.0), "b", None, 0, 1_000)
        .unwrap();
    scene
        .publish_to_dock(PROGRESS, level(0.0), "c", None, 0, 50_000)
        .unwrap();
    let initial = clock.now_us();
    let expiry = |scene: &SceneGraph, owner| scene.widget_expiry(record(scene, owner, PROGRESS));
    assert_eq!(expiry(&scene, "a"), Some(initial + 5_000_000));
    assert_eq!(expiry(&scene, "b"), Some(initial + 1_000_000));
    assert_eq!(expiry(&scene, "c"), Some(initial + 5_000_000));

    clock.advance(250);
    configure(&mut scene, 3, 2_000);
    assert!(scene.hold_dock_widget("c", PROGRESS, 0));
    assert_eq!(expiry(&scene, "c"), Some(initial + 5_000_000));
    assert!(scene.hold_dock_widget("a", PROGRESS, 500));
    assert_eq!(expiry(&scene, "a"), Some(initial + 750_000));
    assert!(scene.hold_dock_widget("a", PROGRESS, 60_000));
    assert_eq!(expiry(&scene, "a"), Some(initial + 5_000_000));
    assert!(
        scene
            .publish_to_dock(PROGRESS, level(2.0), "a", None, 0, 0)
            .is_err()
    );
    assert_eq!(expiry(&scene, "a"), Some(initial + 5_000_000));
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.25), "a", None, 0, 0),
        Ok(a_id)
    );
    assert_eq!(expiry(&scene, "a"), Some(initial + 2_250_000));

    let expired_widget = record(&scene, "b", PROGRESS).widget_name.clone();
    scene.pause_widget_ttls();
    clock.advance(10_000);
    assert_eq!(scene.next_publication_expiry_wall_us(), None);
    assert_eq!(scene.drain_expired_widget_publications(), 0);
    scene.resume_widget_ttls();
    assert_eq!(expiry(&scene, "a"), Some(initial + 12_250_000));
    assert_eq!(expiry(&scene, "b"), Some(initial + 11_000_000));
    clock.advance(749);
    assert_eq!(scene.drain_expired_widget_publications(), 0);
    clock.advance(1);
    assert_eq!(scene.drain_expired_widget_publications(), 1);
    assert!(
        !scene
            .widget_registry
            .instances
            .contains_key(&expired_widget)
    );
    assert!(
        !scene
            .widget_registry
            .active_publishes
            .contains_key(&expired_widget)
    );
    assert_eq!(scene.dock_rows().len(), 2);
    let readmitted = scene
        .publish_to_dock(PROGRESS, level(0.0), "b", None, 0, 0)
        .unwrap();
    assert_ne!(readmitted, short_id);
    assert_eq!(scene.dock_rows()[2].namespace, "b");
}

#[test]
fn dock_named_ingress_cannot_bypass_scope_and_cleanup_reclaims_exact_owners() {
    let (mut scene, _) = setup(3);
    let a = scoped_namespace("agent", "a");
    let b = scoped_namespace("agent", "b");
    let lease_a = scene.grant_lease(&a, 60_000);
    let lease_b = scene.grant_lease(&b, 60_000);
    scene
        .publish_to_widget("gauge", level(0.9), "unrelated", None, 0, None)
        .unwrap();
    let a_id = scene
        .publish_to_dock(PROGRESS, level(0.1), &a, Some(lease_a), 0, 0)
        .unwrap();
    scene
        .publish_to_dock(COUNTDOWN, HashMap::new(), &a, Some(lease_a), 0, 0)
        .unwrap();
    scene
        .publish_to_dock(PROGRESS, level(0.3), &b, Some(lease_b), 0, 0)
        .unwrap();
    scene
        .publish_to_dock(PROGRESS, level(0.4), "unrelated", None, 0, 0)
        .unwrap();
    let name_a = record(&scene, &a, PROGRESS).widget_name.clone();
    let name_a_countdown = record(&scene, &a, COUNTDOWN).widget_name.clone();
    let name_b = record(&scene, &b, PROGRESS).widget_name.clone();
    let version = scene.version;
    assert!(matches!(
        scene.validate_widget_params(&name_a, &level(1.0)),
        Err(ValidationError::WidgetNotFound { .. })
    ));
    for caller in [a.as_str(), b.as_str(), "unrelated"] {
        assert!(matches!(
            scene.publish_to_widget_for_origin(
                &name_a,
                level(1.0),
                caller,
                None,
                0,
                None,
                None,
                Some(SceneId::new())
            ),
            Err(ValidationError::WidgetNotFound { .. })
        ));
        assert!(!scene.hold_widget_publications(&name_a, caller, Some(1)));
        assert!(matches!(
            scene.clear_widget_for_publisher(&name_a, caller),
            Err(ValidationError::WidgetNotFound { .. })
        ));
    }
    assert!(!scene.set_widget_auto_clear(&name_a, None));
    assert!(matches!(
        scene.publish_to_dock(PROGRESS, level(1.0), &a, Some(lease_b), 0, 0),
        Err(DockPublishError::Widget(
            ValidationError::ZonePublishLeaseNotFound { .. }
        ))
    ));
    assert_eq!(scene.version, version);
    assert_eq!(record(&scene, &a, PROGRESS).params, level(0.1));
    scene
        .set_widget_param_local(&name_a, "hover", WidgetParameterValue::F32(1.0))
        .unwrap();
    assert_eq!(record(&scene, &a, PROGRESS).params, level(0.1));
    assert_eq!(
        scene.dock_instance(&a, PROGRESS).unwrap().current_params["hover"],
        WidgetParameterValue::F32(1.0)
    );

    scene.clear_dock_widget(&a, COUNTDOWN);
    assert!(
        !scene
            .widget_registry
            .instances
            .contains_key(&name_a_countdown)
    );
    assert_eq!(scene.dock_rows()[0].widgets.len(), 1);

    // A new exact-owner lease reuses the instance but receives fresh defaults.
    let later_lease = scene.grant_lease(&a, 60_000);
    assert_eq!(
        scene.publish_to_dock(PROGRESS, HashMap::new(), &a, Some(later_lease), 0, 0),
        Ok(a_id)
    );
    assert_eq!(record(&scene, &a, PROGRESS).lease_id, Some(later_lease));
    assert_eq!(
        scene.dock_instance(&a, PROGRESS).unwrap().current_params["level"],
        WidgetParameterValue::F32(0.0)
    );
    assert_eq!(
        scene.dock_instance(&a, PROGRESS).unwrap().current_params["hover"],
        WidgetParameterValue::F32(1.0)
    );
    scene.revoke_lease(lease_a).unwrap();
    assert_eq!(scene.dock_instance(&a, PROGRESS).unwrap().id, a_id);
    assert_eq!(scene.release_scope(&a).cleared.widgets, 1);
    assert!(!scene.widget_registry.instances.contains_key(&name_a));
    assert!(scene.dock_instance(&b, PROGRESS).is_some());
    assert!(
        scene
            .publish_to_dock(PROGRESS, level(1.0), &a, Some(later_lease), 0, 0)
            .is_err()
    );
    assert_eq!(scene.reclaim_agent("agent").cleared.widgets, 1);
    assert!(!scene.widget_registry.instances.contains_key(&name_b));
    assert_eq!(scene.dock_rows().len(), 1);
    assert_eq!(scene.dock_rows()[0].namespace, "unrelated");
    assert_eq!(record(&scene, "unrelated", PROGRESS).params, level(0.4));
    assert_eq!(
        scene.widget_registry.active_for_widget("gauge")[0].params,
        level(0.9)
    );
}

fn named_projection(scene: &SceneGraph, height: f32) -> crate::dock::DockProjection {
    let aspect_ratios = vec![
        (PROGRESS.into(), 360.0 / 52.0),
        (COUNTDOWN.into(), 160.0 / 52.0),
    ];
    crate::dock::DockProjection {
        target: Some("DOCK".into()),
        layout: DockLayout::new(
            Rect::new(-1920.0, 0.0, scene.display_area.width.max(1920.0), height),
            3,
            DockMetrics {
                row_height: 52.0,
                caption_width: 96.0,
                gap: 8.0,
            },
            aspect_ratios.iter().map(|(_, aspect)| *aspect),
        ),
        pixels_per_dp: 1.0,
        aspect_ratios,
    }
}

fn place(scene: &mut SceneGraph, projection: Option<crate::dock::DockProjection>) {
    scene.set_dock_projection(
        &[PROGRESS.into(), COUNTDOWN.into()],
        projection,
        NonZeroU64::new(5_000).unwrap(),
    );
}

fn slots(scene: &SceneGraph, row: usize, name: &str) -> (Rect, Rect) {
    use crate::dock::DockWidgetSlot;
    let DockWidgetSlot::Placed(widget) = scene.dock_widget_slot(name) else {
        panic!("placed {name}")
    };
    (
        scene.dock_caption_rect(row).expect("placed caption"),
        widget,
    )
}

#[test]
fn dock_holds_live_sparse_slots_and_compacts_only_after_outside() {
    use crate::dock::DockPointer;

    let (mut scene, clock) = setup(3);
    let projection = named_projection(&scene, 240.0);
    assert_eq!(projection.layout.capacity, 3);
    place(&mut scene, Some(projection.clone()));
    scene
        .publish_to_dock(PROGRESS, level(0.3), "a", None, 0, 10)
        .unwrap();
    for (widget, owner) in [(PROGRESS, "b"), (COUNTDOWN, "b"), (PROGRESS, "c")] {
        scene
            .publish_to_dock(widget, HashMap::new(), owner, None, 0, 0)
            .unwrap();
    }

    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    let pointer = scene.dock_passive_column().unwrap().clone();
    assert!(pointer.observe(DockPointer::Inside));
    let b = record(&scene, "b", COUNTDOWN).widget_name.clone();
    let a = record(&scene, "a", PROGRESS).widget_name.clone();
    let b_progress = record(&scene, "b", PROGRESS).widget_name.clone();
    let held = slots(&scene, 1, &b);
    clock.advance(10);
    assert_eq!(scene.drain_expired_widget_publications(), 1);
    assert!(!scene.widget_registry.instances.contains_key(&a));
    scene.clear_dock_widget("b", PROGRESS);
    assert!(
        !scene
            .widget_registry
            .active_publishes
            .contains_key(&b_progress)
    );
    let epoch = scene.geometry_epoch;
    let ease = |t: f32| 1.0 - (1.0 - t) * (1.0 - t);
    assert!(!scene.advance_dock_compaction(true, 120_000, ease));
    assert_eq!(scene.geometry_epoch, epoch);
    assert_eq!(slots(&scene, 0, &b), held);
    scene
        .publish_to_dock(PROGRESS, level(0.4), "b", None, 0, 0)
        .unwrap();
    let appended = record(&scene, "b", PROGRESS).widget_name.clone();
    assert_ne!(appended, b_progress);
    assert!(matches!(
        scene.dock_widget_slot(&appended),
        crate::dock::DockWidgetSlot::Hidden
    ));
    assert_eq!(slots(&scene, 0, &b), held);

    let d_lease = scene.grant_lease("d", 60_000);
    let leases = scene.leases.clone();
    let snapshot = scene.take_snapshot(clock.now_us(), clock.monotonic_us());
    let version = scene.version;
    assert_eq!(scene.dock_rows().len(), 2);
    assert_eq!(
        scene.validate_dock_publish(PROGRESS, &level(0.4), "d"),
        Err(DockPublishError::Full)
    );
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.4), "d", Some(d_lease), 0, 0),
        Err(DockPublishError::Full)
    );
    assert_eq!(scene.version, version);
    assert_eq!(scene.geometry_epoch, epoch);
    assert_eq!(scene.leases, leases);
    assert_eq!(
        scene.take_snapshot(clock.now_us(), clock.monotonic_us()),
        snapshot
    );
    assert_eq!(slots(&scene, 0, &b), held);
    scene.clear_dock_widget("c", PROGRESS);
    assert_eq!(
        scene
            .validate_dock_publish(PROGRESS, &level(0.4), "d")
            .map(drop),
        Ok(())
    );
    scene
        .publish_to_dock(PROGRESS, level(0.4), "d", None, 0, 0)
        .unwrap();
    let d = record(&scene, "d", PROGRESS).widget_name.clone();
    assert_eq!(slots(&scene, 1, &d).0, projection.layout.caption(2));

    assert!(pointer.observe(DockPointer::Outside));
    assert!(scene.advance_dock_compaction(true, 120_000, ease));
    clock.advance(60);
    assert!(scene.advance_dock_compaction(true, 120_000, ease));
    let partial = slots(&scene, 0, &b);
    assert!(partial.0.y < held.0.y && partial.1.x < held.1.x);
    assert_eq!(partial.0.y, partial.1.y);
    // An enter/exit pair that coalesces still restarts from the committed pose.
    assert!(pointer.observe(DockPointer::Inside));
    clock.advance(100);
    assert!(pointer.observe(DockPointer::Outside));
    assert!(scene.advance_dock_compaction(true, 120_000, ease));
    assert_eq!(slots(&scene, 0, &b), partial);
    clock.advance_us(119_999);
    assert!(scene.advance_dock_compaction(true, 120_000, ease));
    let near_end = slots(&scene, 0, &b);
    assert!(scene.advance_dock_compaction(true, 120_000, ease));
    assert_eq!(slots(&scene, 0, &b), near_end);
    let epoch = scene.geometry_epoch;
    clock.advance_us(1);
    assert!(!scene.advance_dock_compaction(true, 120_000, ease));
    assert_eq!(scene.geometry_epoch, epoch + 1);
    assert_eq!(
        slots(&scene, 0, &b),
        (
            projection.layout.caption(0),
            projection.layout.widget(0, [], 160.0 / 52.0)
        )
    );
    assert_eq!(slots(&scene, 1, &d).0, projection.layout.caption(1));
    assert_eq!(
        slots(&scene, 0, &appended).1,
        projection.layout.widget(0, [160.0 / 52.0], 360.0 / 52.0)
    );

    // A sufficient live/physical gap accepts another row after compaction.
    scene
        .publish_to_dock(PROGRESS, level(0.4), "e", None, 0, 0)
        .unwrap();
    scene.clear_dock_widget("d", PROGRESS);
    scene.clear_dock_widget("e", PROGRESS);
    let epoch = scene.geometry_epoch;
    assert!(!scene.advance_dock_compaction(true, 120_000, ease));
    assert_eq!(scene.geometry_epoch, epoch, "no displaced survivor");
}

#[test]
fn dock_admits_a_sparse_append_beyond_the_live_cap_ordinal() {
    use crate::dock::DockPointer;

    let (mut scene, _) = setup(3);
    let projection = named_projection(&scene, 360.0);
    assert_eq!(projection.layout.capacity, 3);
    place(&mut scene, Some(projection.clone()));
    for owner in ["a", "b", "c"] {
        scene
            .publish_to_dock(PROGRESS, level(0.3), owner, None, 0, 0)
            .unwrap();
    }
    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    assert!(
        scene
            .dock_passive_column()
            .unwrap()
            .observe(DockPointer::Inside)
    );
    scene.clear_dock_widget("a", PROGRESS);
    let names = ["b", "c"].map(|owner| record(&scene, owner, PROGRESS).widget_name.clone());
    let held = [slots(&scene, 0, &names[0]), slots(&scene, 1, &names[1])];

    let version = scene.version;
    assert_eq!(
        scene
            .validate_dock_publish(PROGRESS, &level(0.4), "d")
            .map(drop),
        Ok(())
    );
    assert_eq!(scene.version, version);
    assert!(scene.dock_instance("d", PROGRESS).is_none());
    scene
        .publish_to_dock(PROGRESS, level(0.4), "d", None, 0, 0)
        .unwrap();
    let d = &record(&scene, "d", PROGRESS).widget_name;
    assert_eq!(slots(&scene, 2, d).0, projection.layout.caption(3));
    assert_eq!(
        [slots(&scene, 0, &names[0]), slots(&scene, 1, &names[1])],
        held
    );
    assert_eq!(
        scene.validate_dock_publish(PROGRESS, &level(0.4), "e"),
        Err(DockPublishError::Full)
    );
}

#[test]
fn dock_closes_held_gaps_at_admission_unless_the_pointer_is_inside() {
    use crate::dock::DockPointer;

    // The column fits one more row than the live cap, so two held gaps reach
    // its physical end while only two rows are live.
    for inside in [false, true] {
        let (mut scene, _) = setup(3);
        let projection = named_projection(&scene, 360.0);
        place(&mut scene, Some(projection.clone()));
        for owner in ["a", "b", "c"] {
            scene
                .publish_to_dock(PROGRESS, level(0.3), owner, None, 0, 0)
                .unwrap();
        }
        // A fresh certification has not observed the pointer yet.
        scene.certify_dock_passive_column("DOCK", projection.layout.display);
        if inside {
            assert!(
                scene
                    .dock_passive_column()
                    .unwrap()
                    .observe(DockPointer::Inside)
            );
        }
        scene.clear_dock_widget("a", PROGRESS);
        scene
            .publish_to_dock(PROGRESS, level(0.4), "d", None, 0, 0)
            .unwrap();
        scene.clear_dock_widget("b", PROGRESS);
        assert_eq!(scene.dock_rows().len(), 2);
        let survivors = ["c", "d"].map(|owner| record(&scene, owner, PROGRESS).widget_name.clone());
        let held = [
            slots(&scene, 0, &survivors[0]),
            slots(&scene, 1, &survivors[1]),
        ];
        let geometry = scene.geometry_epoch;
        let admitted = scene.publish_to_dock(PROGRESS, level(0.5), "e", None, 0, 0);
        if inside {
            assert_eq!(admitted.unwrap_err(), DockPublishError::Full);
            assert_eq!(
                [
                    slots(&scene, 0, &survivors[0]),
                    slots(&scene, 1, &survivors[1])
                ],
                held,
                "rows never move under the pointer"
            );
            continue;
        }
        admitted.unwrap();
        assert!(scene.geometry_epoch > geometry);
        let e = record(&scene, "e", PROGRESS).widget_name.clone();
        for (row, name) in [&survivors[0], &survivors[1], &e].into_iter().enumerate() {
            assert_eq!(slots(&scene, row, name).0, projection.layout.caption(row));
        }
    }
}

#[test]
fn dock_publish_keeps_the_admission_validation_granted() {
    use crate::dock::DockPointer;

    for pointer in [DockPointer::Outside, DockPointer::Unknown] {
        let (mut scene, _) = setup(3);
        let projection = named_projection(&scene, 360.0);
        place(&mut scene, Some(projection.clone()));
        for owner in ["a", "b", "c"] {
            scene
                .publish_to_dock(PROGRESS, level(0.3), owner, None, 0, 0)
                .unwrap();
        }
        scene.certify_dock_passive_column("DOCK", projection.layout.display);
        let column = scene.dock_passive_column().unwrap().clone();
        column.observe(pointer);
        scene.clear_dock_widget("a", PROGRESS);
        scene
            .publish_to_dock(PROGRESS, level(0.4), "d", None, 0, 0)
            .unwrap();
        scene.clear_dock_widget("b", PROGRESS);
        let admitted = scene
            .validate_dock_publish(PROGRESS, &level(0.5), "e")
            .expect("held gaps close at admission while the pointer is not inside");
        // The window loop sees the pointer enter between validation and publish.
        assert!(column.observe(DockPointer::Inside));
        assert_eq!(
            scene.validate_dock_publish(PROGRESS, &level(0.5), "e"),
            Err(DockPublishError::Full),
            "a fresh decision now waits for the pointer"
        );
        scene
            .publish_admitted_to_dock(Some(admitted), PROGRESS, level(0.5), "e", None, 0, 0)
            .expect("publish keeps the validated admission");
        let e = record(&scene, "e", PROGRESS).widget_name.clone();
        assert_eq!(slots(&scene, 2, &e).0, projection.layout.caption(2));
    }
}

#[test]
fn dock_revokes_stale_samples_and_keeps_existing_rows_on_display_loss() {
    use crate::dock::DockPointer;
    use crate::graph::visibility::SurfaceClasses;

    let (mut scene, _) = setup(3);
    let projection = named_projection(&scene, 240.0);
    place(&mut scene, Some(projection.clone()));
    scene
        .publish_to_dock(PROGRESS, level(0.3), "a", None, 0, 0)
        .unwrap();
    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    let old = scene.dock_passive_column().unwrap().clone();
    assert!(old.observe(DockPointer::Outside));

    place(&mut scene, None);
    let version = scene.version;
    let epoch = scene.geometry_epoch;
    let leases = scene.leases.clone();
    let progress = scene.dock_instance("a", PROGRESS).unwrap().id;
    assert_eq!(
        scene
            .validate_dock_publish(PROGRESS, &level(0.4), "a")
            .map(drop),
        Ok(())
    );
    assert_eq!(
        scene
            .validate_dock_publish(COUNTDOWN, &HashMap::new(), "a")
            .map(drop),
        Ok(())
    );
    assert!(matches!(
        scene.validate_dock_publish(PROGRESS, &level(2.0), "a"),
        Err(DockPublishError::Widget(
            ValidationError::WidgetParameterInvalidValue { .. }
        ))
    ));
    assert_eq!(
        scene.validate_dock_publish(PROGRESS, &level(0.4), "b"),
        Err(DockPublishError::Full)
    );
    assert_eq!(record(&scene, "a", PROGRESS).params, level(0.3));
    assert!(scene.dock_instance("a", COUNTDOWN).is_none());
    assert_eq!(scene.version, version);
    assert_eq!(scene.geometry_epoch, epoch);
    assert_eq!(scene.leases, leases);
    assert_eq!(scene.dock_rows().len(), 1);
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.4), "a", None, 0, 0),
        Ok(progress)
    );
    let countdown = scene
        .publish_to_dock(COUNTDOWN, HashMap::new(), "a", None, 0, 0)
        .unwrap();
    assert!(matches!(
        scene.dock_widget_slot(&record(&scene, "a", COUNTDOWN).widget_name),
        crate::dock::DockWidgetSlot::Hidden
    ));
    assert!(scene.dock_passive_column().is_none());
    place(&mut scene, Some(projection.clone()));
    assert_eq!(scene.dock_instance("a", COUNTDOWN).unwrap().id, countdown);
    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    scene.set_owner_hidden(SurfaceClasses {
        widgets: true,
        ..SurfaceClasses::NONE
    });
    scene.set_owner_hidden(SurfaceClasses::NONE);
    assert!(scene.dock_passive_column().is_none());
    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    let before_empty = scene.dock_passive_column().unwrap().clone();

    scene.clear_dock_widget("a", PROGRESS);
    scene.clear_dock_widget("a", COUNTDOWN);
    assert!(scene.dock_passive_column().is_none());
    for owner in ["b", "c"] {
        scene
            .publish_to_dock(PROGRESS, level(0.3), owner, None, 0, 0)
            .unwrap();
    }
    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    before_empty.observe(DockPointer::Outside);
    old.observe(DockPointer::Inside);
    old.observe(DockPointer::Outside);
    scene.clear_dock_widget("b", PROGRESS);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    assert_eq!(
        scene.dock_caption_rect(0),
        Some(projection.layout.caption(1))
    );
    assert!(!scene.advance_dock_compaction(false, 0, |t| t));
    assert_eq!(
        scene.dock_caption_rect(0),
        Some(projection.layout.caption(0)),
        "headless has no pointer"
    );
}

#[test]
fn dock_roster_rows_order_section_moves_compaction_and_killed_adapter() {
    use crate::dock::{DockPointer, DockRowSection};
    use crate::scope::scoped_namespace;

    let (mut scene, clock) = setup(16);
    let projection = named_projection(&scene, 1080.0);
    place(&mut scene, Some(projection.clone()));

    let a = scoped_namespace("claude", "s-a");
    let b = scoped_namespace("claude", "s-b");
    let c = scoped_namespace("claude", "s-c");
    let d = scoped_namespace("claude", "s-d");
    let reg = |scene: &mut SceneGraph, ns: &str, name: &str| {
        scene.register_scope(
            ns,
            None,
            Some(crate::scope::SessionLabel {
                caption: name.into(),
                window_token: None,
            }),
            None,
        );
    };

    // R10.6 S7: roster = off keeps dock_roster_view None and behaves as signed .10.
    reg(&mut scene, &a, "alpha");
    assert!(scene.dock_roster_view().is_none());

    // Enable roster: A, B, C initialize in order -> caption-only rows A, B, C.
    assert!(scene.set_dock_roster_enabled(true));
    reg(&mut scene, &b, "beta");
    reg(&mut scene, &c, "gamma");
    let labels = |scene: &SceneGraph| -> Vec<(Option<String>, DockRowSection)> {
        scene
            .dock_roster_view()
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.session, r.section))
            .collect()
    };
    assert_eq!(
        labels(&scene),
        vec![
            (Some("alpha".into()), DockRowSection::Roster),
            (Some("beta".into()), DockRowSection::Roster),
            (Some("gamma".into()), DockRowSection::Roster),
        ]
    );

    // R10.6 S2: B ends while pointer is inside -> C holds its slot; D appends below C;
    // when pointer leaves, C and D compact up once.
    scene.certify_dock_passive_column("DOCK", projection.layout.display);
    let column = scene.dock_passive_column().unwrap().clone();
    column.observe(DockPointer::Inside);
    let gamma_y_before = scene.dock_roster_view().unwrap().rows[2]
        .caption_rect
        .unwrap()
        .y;
    scene.release_scope(&b);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    let after_b = scene.dock_roster_view().unwrap();
    assert_eq!(after_b.rows.len(), 2);
    assert_eq!(after_b.rows[1].caption_rect.unwrap().y, gamma_y_before);
    reg(&mut scene, &d, "delta");
    let after_d = scene.dock_roster_view().unwrap();
    assert!(after_d.rows[2].caption_rect.unwrap().y > gamma_y_before);
    column.observe(DockPointer::Outside);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    let compacted = scene.dock_roster_view().unwrap();
    let expected_gamma_y = projection
        .layout
        .roster_caption_at(projection.layout.column.y, 1.0)
        .y;
    assert_eq!(compacted.rows[1].caption_rect.unwrap().y, expected_gamma_y);
    assert_eq!(
        compacted.rows[2].caption_rect.unwrap().y,
        projection
            .layout
            .roster_caption_at(projection.layout.column.y, 2.0)
            .y
    );

    // R10.6 S3: A publishes a widget (top of widget section), then C publishes a widget
    // (appends to bottom of widget section; A stays put). Clearing C returns C to its
    // arrival slot between A (if cleared) and D.
    scene
        .publish_to_dock(PROGRESS, level(0.5), &a, None, 0, 0)
        .unwrap();
    let a_widget_y = scene.dock_caption_rect(0).unwrap().y;
    scene
        .publish_to_dock(PROGRESS, level(0.7), &c, None, 0, 0)
        .unwrap();
    assert_eq!(scene.dock_caption_rect(0).unwrap().y, a_widget_y);
    assert_eq!(
        labels(&scene),
        vec![
            (Some("alpha".into()), DockRowSection::Widget),
            (Some("gamma".into()), DockRowSection::Widget),
            (Some("delta".into()), DockRowSection::Roster),
        ]
    );
    // Compact after alpha and gamma leave roster so delta sits at roster slot 0.
    column.observe(DockPointer::Outside);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    // Deferred compaction across sections: while the pointer is inside, removing the bottom
    // widget row (gamma) while alpha remains must hold the roster section top until the
    // pointer leaves.
    column.observe(DockPointer::Inside);
    let roster_top_under_two_widgets = scene.dock_roster_view().unwrap().rows[2]
        .caption_rect
        .unwrap()
        .y;
    scene.clear_dock_widget(&c, PROGRESS);
    assert_eq!(
        labels(&scene),
        vec![
            (Some("alpha".into()), DockRowSection::Widget),
            (Some("gamma".into()), DockRowSection::Roster),
            (Some("delta".into()), DockRowSection::Roster),
        ]
    );
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    assert_eq!(
        scene.dock_roster_view().unwrap().rows[1]
            .caption_rect
            .unwrap()
            .y,
        roster_top_under_two_widgets,
        "roster section top must stay held under pointer when bottom widget row leaves"
    );
    column.observe(DockPointer::Outside);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    assert!(
        scene.dock_roster_view().unwrap().rows[1]
            .caption_rect
            .unwrap()
            .y
            < roster_top_under_two_widgets,
        "roster section compacts up once pointer leaves"
    );
    // Also verify when the departing bottom widget row (delta) returns AFTER an existing
    // roster row (gamma): gamma keeps the exact same y while pointer is inside.
    scene
        .publish_to_dock(PROGRESS, level(0.8), &d, None, 0, 0)
        .unwrap();
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    let gamma_y_under_two_widgets = scene.dock_roster_view().unwrap().rows[2]
        .caption_rect
        .unwrap()
        .y;
    column.observe(DockPointer::Inside);
    scene.clear_dock_widget(&d, PROGRESS);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    assert_eq!(
        scene.dock_roster_view().unwrap().rows[1]
            .caption_rect
            .unwrap()
            .y,
        gamma_y_under_two_widgets,
        "existing roster row must not snap upward under pointer when bottom widget row leaves"
    );
    column.observe(DockPointer::Outside);
    assert!(!scene.advance_dock_compaction(true, 0, |t| t));
    assert!(
        scene.dock_roster_view().unwrap().rows[1]
            .caption_rect
            .unwrap()
            .y
            < gamma_y_under_two_widgets
    );

    // R10.2 S2 (amended): A's adapter killed -> A's widget expires after auto_clear_ms,
    // and A stays as a caption-only row at its arrival slot until release_scope ends it.
    clock.advance(10_001);
    scene.drain_expired_widget_publications();
    assert!(scene.dock_rows().is_empty());
    assert_eq!(
        labels(&scene),
        vec![
            (Some("alpha".into()), DockRowSection::Roster),
            (Some("gamma".into()), DockRowSection::Roster),
            (Some("delta".into()), DockRowSection::Roster),
        ]
    );
    scene.release_scope(&a);
    assert_eq!(
        labels(&scene),
        vec![
            (Some("gamma".into()), DockRowSection::Roster),
            (Some("delta".into()), DockRowSection::Roster),
        ]
    );

    // R10.6 S4: display_name updates caption and bumps version.
    let before_v = scene.version;
    scene.set_session_label(&c, Some("release bot".into()));
    assert!(scene.version > before_v);
    assert_eq!(
        scene.dock_roster_view().unwrap().rows[0].session.as_deref(),
        Some("release bot")
    );

    // R10.6 S5: unscoped widget row has no roster entry and no caption.
    scene
        .publish_to_dock(PROGRESS, level(0.2), "unscoped-agent", None, 0, 0)
        .unwrap();
    assert_eq!(scene.dock_rows().len(), 1);
    assert!(scene.dock_caption("unscoped-agent").is_none());
    assert!(
        scene
            .dock_roster_view()
            .unwrap()
            .rows
            .iter()
            .all(|r| r.namespace != "unscoped-agent")
    );
}

#[test]
fn dock_roster_waiting_sibling_unread_capacity_and_overflow() {
    use crate::dock::DockRowSection;
    use crate::scope::scoped_namespace;
    use crate::types::{
        ContentionPolicy, GeometryPolicy, LayerAttachment, NotificationAction, NotificationPayload,
        PortalDisplayState, PortalIdentity, PortalLifecycleState, PortalPeerClass, PortalSurface,
        RenderingPolicy, ZoneContent, ZoneDefinition, ZoneMediaType,
    };

    let (mut scene, clock) = setup(2);
    scene.register_zone(ZoneDefinition {
        id: crate::SceneId::new(),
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
        contention_policy: ContentionPolicy::Stack { max_depth: 2 },
        max_publishers: 8,
        auto_clear_ms: None,
        layer_attachment: LayerAttachment::Chrome,
        ephemeral: false,
    });
    let proj_1080 = named_projection(&scene, 1080.0);
    place(&mut scene, Some(proj_1080));
    assert!(scene.set_dock_roster_enabled(true));

    let a = scoped_namespace("claude", "s-a");
    let sib = scoped_namespace("claude", "s-sib");
    scene.register_scope(
        &a,
        None,
        Some(crate::scope::SessionLabel {
            caption: "tze-hud".into(),
            window_token: None,
        }),
        None,
    );
    // R10.6 S12: linked sibling gets no row; its unanswered card marks A waiting.
    scene.register_scope(&sib, Some(a.clone()), None, None);
    let view = scene.dock_roster_view().unwrap();
    assert_eq!(view.rows.len(), 1);
    assert!(!view.rows[0].waiting);

    let card = |actions: Vec<NotificationAction>| {
        ZoneContent::Notification(NotificationPayload {
            text: "Confirm?".into(),
            actions,
            ..Default::default()
        })
    };
    let cb_action = NotificationAction {
        label: "Yes".into(),
        callback_id: Some("yes".into()),
        url: None,
        copy: None,
        reply: None,
        role: None,
    };
    let url_action = NotificationAction {
        label: "Open".into(),
        callback_id: None,
        url: Some("https://example.invalid/pr".into()),
        copy: None,
        reply: None,
        role: None,
    };
    let reply_action = NotificationAction {
        label: "Reply".into(),
        callback_id: None,
        url: None,
        copy: None,
        reply: Some("Type...".into()),
        role: None,
    };

    // Sibling callback card marks parent A waiting; clearing clears it.
    scene
        .publish_to_zone(
            "notification-area",
            card(vec![cb_action.clone()]),
            &sib,
            Some("sib-q".into()),
            None,
            None,
        )
        .unwrap();
    assert!(scene.scope_is_waiting(&a));
    scene
        .clear_zone_for_publisher("notification-area", &sib)
        .unwrap();
    assert!(!scene.scope_is_waiting(&a));

    // R10.7 S2: URL-only card -> not waiting.
    scene
        .publish_to_zone(
            "notification-area",
            card(vec![url_action]),
            &a,
            Some("url".into()),
            None,
            None,
        )
        .unwrap();
    assert!(!scene.scope_is_waiting(&a));

    // R10.7 S3: reply-field card (.11) -> waiting; replacing with action-less card clears it.
    scene
        .publish_to_zone(
            "notification-area",
            card(vec![reply_action]),
            &a,
            Some("q1".into()),
            None,
            None,
        )
        .unwrap();
    assert!(scene.scope_is_waiting(&a));
    scene
        .publish_to_zone(
            "notification-area",
            card(vec![]),
            &a,
            Some("q1".into()),
            None,
            None,
        )
        .unwrap();
    assert!(!scene.scope_is_waiting(&a));

    // R10.7 S1: callback card -> waiting; answered, expired, displaced all clear it.
    scene
        .publish_to_zone(
            "notification-area",
            card(vec![cb_action.clone()]),
            &a,
            Some("exp".into()),
            Some(clock.now_us() + 5_000_000),
            None,
        )
        .unwrap();
    let exp_id = scene
        .zone_registry
        .active_publishes
        .get("notification-area")
        .unwrap()
        .iter()
        .find(|r| r.merge_key.as_deref() == Some("exp"))
        .unwrap()
        .publication_id;
    assert!(scene.scope_is_waiting(&a));
    scene
        .overlay
        .notification_choices
        .insert(exp_id, "yes".into());
    assert!(!scene.scope_is_waiting(&a));
    scene.overlay.notification_choices.remove(&exp_id);
    assert!(scene.scope_is_waiting(&a));
    clock.advance(5_001);
    assert!(!scene.scope_is_waiting(&a));
    scene.drain_expired_zone_publications();

    // R10.7 S2 & S4: attached portal -> not waiting; unread > 0 reflects and resets to 0.
    let tab = scene.active_tab.unwrap();
    let lease = scene.grant_lease(&a, 60_000);
    let tile = scene
        .create_tile(tab, &a, lease, Rect::new(0.0, 0.0, 400.0, 300.0), 1)
        .unwrap();
    scene
        .set_portal_surface(
            tile,
            PortalSurface {
                identity: PortalIdentity {
                    session_id: format!("text-stream://portal/{a}/main"),
                    display_name: "tze-hud".into(),
                    peer_class: PortalPeerClass::ResidentLlm,
                },
                lifecycle: PortalLifecycleState::Active,
                display_state: PortalDisplayState::Expanded,
                parts: Vec::new(),
            },
            &a,
        )
        .unwrap();
    assert!(!scene.scope_is_waiting(&a));
    scene.set_tile_unread_count(tile, 3);
    assert_eq!(scene.scope_unread_count(&a), 3);
    scene.set_tile_unread_count(tile, 0);
    assert_eq!(scene.scope_unread_count(&a), 0);

    // R10.8 S2: 12 caption-only sessions on 1920x1080/100% -> all 12 draw (424 <= 788 dp).
    for i in 1..12 {
        let ns = scoped_namespace("claude", &format!("s-{i}"));
        scene.register_scope(
            &ns,
            None,
            Some(crate::scope::SessionLabel {
                caption: format!("sess-{i}"),
                window_token: None,
            }),
            None,
        );
    }
    let view12 = scene.dock_roster_view().unwrap();
    assert_eq!(view12.rows.len(), 12);
    assert!(
        view12
            .rows
            .iter()
            .all(|r| r.drawn && r.section == DockRowSection::Roster)
    );
    assert!(view12.summary.is_none());

    // R10.4 clarification & R10.8 S1: 12 caption-only rows never block widget publishes
    // while widget rows < max_rows (3 in named_projection), and 4th widget row fails Full.
    let w1 = scoped_namespace("claude", "s-1");
    let w2 = scoped_namespace("claude", "s-2");
    let w3 = scoped_namespace("claude", "s-3");
    let w4 = scoped_namespace("claude", "s-4");
    for w in [&w1, &w2, &w3] {
        scene
            .publish_to_dock(PROGRESS, level(0.5), w, None, 0, 0)
            .unwrap();
    }
    assert_eq!(
        scene.publish_to_dock(PROGRESS, level(0.5), &w4, None, 0, 0),
        Err(DockPublishError::Full)
    );
    assert_eq!(scene.dock_rows().len(), 3);

    // R10.8 S3: clear widgets and keep 9 roster rows with height for 4 slots ->
    // first 3 draw, 4th slot reads "+6 sessions · k waiting", nothing removed.
    for w in [&w1, &w2, &w3] {
        scene.clear_dock_widget(w, PROGRESS);
    }
    for i in 9..12 {
        scene.release_scope(&scoped_namespace("claude", &format!("s-{i}")));
    }
    // 4 roster rows = 4*28 + 3*8 = 136 dp; column height = 73% of display -> 136 / 0.73 = 187 px.
    // Make two of the undrawn rows (indices 4 and 7) waiting.
    let wait_a = scoped_namespace("claude", "s-4");
    let wait_b = scoped_namespace("claude", "s-7");
    for ns in [&wait_a, &wait_b] {
        scene
            .publish_to_zone(
                "notification-area",
                card(vec![cb_action.clone()]),
                ns,
                Some("w".into()),
                None,
                None,
            )
            .unwrap();
    }
    let short = named_projection(&scene, 190.0);
    assert_eq!(short.layout.roster_capacity_below(0.0), 4);
    place(&mut scene, Some(short));
    let overflow_view = scene.dock_roster_view().unwrap();
    assert_eq!(overflow_view.rows.len(), 9, "nothing removed on overflow");
    assert_eq!(overflow_view.rows.iter().filter(|r| r.drawn).count(), 3);
    assert_eq!(overflow_view.rows.iter().filter(|r| !r.drawn).count(), 6);
    assert_eq!(
        overflow_view.summary.as_ref().map(|s| s.text.as_str()),
        Some("+6 sessions · 2 waiting")
    );
}

#[test]
fn dock_roster_collapse_settle_summary_and_session_hue() {
    use crate::dock::{DockPointer, DockRosterMode, DockRowSection};
    use crate::scope::scoped_namespace;
    use crate::types::{
        ContentionPolicy, GeometryPolicy, LayerAttachment, NotificationAction, NotificationPayload,
        PortalDisplayState, PortalIdentity, PortalLifecycleState, PortalPeerClass, PortalSurface,
        RenderingPolicy, ZoneContent, ZoneDefinition, ZoneMediaType,
    };

    let (mut scene, clock) = setup(4);
    scene.register_zone(ZoneDefinition {
        id: crate::SceneId::new(),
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
        contention_policy: ContentionPolicy::Stack { max_depth: 4 },
        max_publishers: 8,
        auto_clear_ms: None,
        layer_attachment: LayerAttachment::Chrome,
        ephemeral: false,
    });
    let proj = named_projection(&scene, 1080.0);
    place(&mut scene, Some(proj.clone()));
    assert!(scene.set_dock_roster_mode(DockRosterMode::Collapsed));

    // Register 1 widget session + 9 caption-only sessions; 2 of the 9 have portal unread.
    let w = scoped_namespace("claude", "w-0");
    scene.register_scope(
        &w,
        None,
        Some(crate::scope::SessionLabel {
            caption: "widget-sess".into(),
            window_token: None,
        }),
        None,
    );
    scene
        .publish_to_dock(PROGRESS, level(0.5), &w, None, 0, 0)
        .unwrap();
    let widget_y = scene.dock_caption_rect(0).unwrap().y;

    let tab = scene.active_tab.unwrap();
    let mut folded = Vec::new();
    for i in 0..9 {
        let ns = scoped_namespace("claude", &format!("f-{i}"));
        scene.register_scope(
            &ns,
            None,
            Some(crate::scope::SessionLabel {
                caption: format!("s-{i}"),
                window_token: None,
            }),
            None,
        );
        if i < 2 {
            let lease = scene.grant_lease(&ns, 60_000);
            let tile = scene
                .create_tile(tab, &ns, lease, Rect::new(0.0, 0.0, 100.0, 100.0), 10)
                .unwrap();
            scene.overlay.portal_surfaces.insert(
                tile,
                PortalSurface {
                    identity: PortalIdentity {
                        session_id: format!("text-stream://portal/{ns}/p"),
                        display_name: "p".into(),
                        peer_class: PortalPeerClass::ResidentLlm,
                    },
                    lifecycle: PortalLifecycleState::Active,
                    display_state: PortalDisplayState::Expanded,
                    parts: Vec::new(),
                },
            );
            scene.set_tile_unread_count(tile, i + 1);
        }
        folded.push(ns);
    }

    // R10.10 S1: 9 caption-only sessions, none waiting, 2 with unread -> collapsed summary.
    let collapsed = scene.dock_roster_view().unwrap();
    assert!(!collapsed.expanded);
    assert_eq!(
        collapsed
            .summary
            .as_ref()
            .map(|s| (s.text.as_str(), s.expandable)),
        Some(("9 sessions · 2 unread", true))
    );
    assert_eq!(
        collapsed
            .rows
            .iter()
            .filter(|r| r.section == DockRowSection::Widget && r.drawn)
            .count(),
        1
    );
    assert_eq!(
        collapsed
            .rows
            .iter()
            .filter(|r| r.section == DockRowSection::Roster && r.drawn)
            .count(),
        0
    );

    let question = || {
        ZoneContent::Notification(NotificationPayload {
            text: "Confirm?".into(),
            actions: vec![NotificationAction {
                label: "Yes".into(),
                callback_id: Some("yes".into()),
                url: None,
                copy: None,
                reply: None,
                role: None,
            }],
            ..Default::default()
        })
    };

    // R10.10 S2: widget row turning waiting must NOT expand the collapsed roster.
    scene
        .publish_to_zone(
            "notification-area",
            question(),
            &w,
            Some("wq".into()),
            None,
            None,
        )
        .unwrap();
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(!scene.dock_roster_view().unwrap().expanded);

    // R10.10 S2: caption-only row turning waiting expands in that frame; widget row stays put.
    scene
        .publish_to_zone(
            "notification-area",
            question(),
            &folded[3],
            Some("fq".into()),
            None,
            None,
        )
        .unwrap();
    assert!(scene.reconcile_dock_roster_collapse(true));
    let expanded = scene.dock_roster_view().unwrap();
    assert!(expanded.expanded);
    assert_eq!(scene.dock_caption_rect(0).unwrap().y, widget_y);
    assert_eq!(
        expanded
            .rows
            .iter()
            .filter(|r| r.section == DockRowSection::Roster && r.drawn)
            .count(),
        9
    );

    // R10.10 S3: wait clears -> settles after 3 s; new wait within 3 s keeps it expanded.
    scene.certify_dock_passive_column("DOCK", proj.layout.display);
    let col = scene.dock_passive_column().unwrap().clone();
    col.observe(DockPointer::Outside);
    scene
        .clear_zone_for_publisher("notification-area", &folded[3])
        .unwrap();
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.next_dock_roster_collapse_due_us().is_some());
    clock.advance(2_000);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.dock_roster_view().unwrap().expanded);
    scene
        .publish_to_zone(
            "notification-area",
            question(),
            &folded[4],
            Some("fq2".into()),
            None,
            None,
        )
        .unwrap();
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.next_dock_roster_collapse_due_us().is_none());
    clock.advance(5_000);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.dock_roster_view().unwrap().expanded);

    // Pointer inside column defers collapse until 3 s after pointer leaves.
    col.observe(DockPointer::Inside);
    scene
        .clear_zone_for_publisher("notification-area", &folded[4])
        .unwrap();
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.next_dock_roster_collapse_due_us().is_none());
    clock.advance(10_000);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.dock_roster_view().unwrap().expanded);
    col.observe(DockPointer::Outside);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.next_dock_roster_collapse_due_us().is_some());
    clock.advance(2_999);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    assert!(scene.dock_roster_view().unwrap().expanded);
    clock.advance(1);
    assert!(scene.reconcile_dock_roster_collapse(true));
    assert!(!scene.dock_roster_view().unwrap().expanded);

    // R10.10 S4: owner presses summary -> expands, then collapses 3 s after pointer leaves.
    assert!(scene.expand_dock_roster());
    assert!(scene.dock_roster_view().unwrap().expanded);
    col.observe(DockPointer::Inside);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    col.observe(DockPointer::Outside);
    assert!(!scene.reconcile_dock_roster_collapse(true));
    clock.advance(3_000);
    assert!(scene.reconcile_dock_roster_collapse(true));
    assert!(!scene.dock_roster_view().unwrap().expanded);

    // R10.10 S6: session_hue = false -> no hue; true -> lowest free 1..=8, reused after end.
    assert!(
        scene
            .dock_roster_view()
            .unwrap()
            .rows
            .iter()
            .all(|r| r.hue_index.is_none())
    );
    assert!(scene.set_dock_session_hue(true));
    let view = scene.dock_roster_view().unwrap();
    assert_eq!(view.rows[0].hue_index, Some(1));
    assert_eq!(view.rows[1].hue_index, Some(2));
    assert_eq!(view.rows[2].hue_index, Some(3));
    // Drop folded[7..9] so only slots 1..=8 are held (1..=8 distinct), then release folded[0]
    // (hue 2): a newcomer must reuse slot 2 while folded[1] keeps slot 3.
    scene.release_scope(&folded[7]);
    scene.release_scope(&folded[8]);
    scene.release_scope(&folded[0]);
    let newcomer = scoped_namespace("claude", "newcomer");
    scene.register_scope(&newcomer, None, None, None);
    let after = scene.dock_roster_view().unwrap();
    assert_eq!(
        after
            .rows
            .iter()
            .find(|r| r.namespace == newcomer)
            .unwrap()
            .hue_index,
        Some(2)
    );
    assert_eq!(
        after
            .rows
            .iter()
            .find(|r| r.namespace == folded[1])
            .unwrap()
            .hue_index,
        Some(3)
    );
}

#[test]
fn dock_roster_hook_marks_precedence_blocked_expand_same_state_noop_and_done_expiry() {
    use crate::dock::{
        DockBlockedReason, DockPointer, DockReportedState, DockRosterMode, DockRowMark,
        ROSTER_DONE_EXPIRY_US,
    };
    use crate::scope::scoped_namespace;
    use crate::types::{
        ContentionPolicy, GeometryPolicy, LayerAttachment, NotificationAction, NotificationPayload,
        RenderingPolicy, ZoneContent, ZoneDefinition, ZoneMediaType,
    };

    let (mut scene, clock) = setup(4);
    scene.register_zone(ZoneDefinition {
        id: crate::SceneId::new(),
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
        contention_policy: ContentionPolicy::Stack { max_depth: 4 },
        max_publishers: 8,
        auto_clear_ms: None,
        layer_attachment: LayerAttachment::Chrome,
        ephemeral: false,
    });
    let proj = named_projection(&scene, 1080.0);
    let display = proj.layout.display;
    place(&mut scene, Some(proj));
    assert!(scene.set_dock_roster_mode(DockRosterMode::Collapsed));

    let widget_ns = scoped_namespace("claude", "w");
    let a = scoped_namespace("claude", "a");
    let b = scoped_namespace("claude", "b");
    for (ns, label) in [(&widget_ns, "wid"), (&a, "alpha"), (&b, "beta")] {
        scene.register_scope(
            ns,
            None,
            Some(crate::scope::SessionLabel {
                caption: label.into(),
                window_token: None,
            }),
            None,
        );
    }
    scene
        .publish_to_dock(PROGRESS, level(0.5), &widget_ns, None, 0, 0)
        .unwrap();
    scene.certify_dock_passive_column("DOCK", display);
    let col = scene.dock_passive_column().unwrap().clone();
    col.observe(DockPointer::Outside);

    let mark_of = |s: &SceneGraph, ns: &str| {
        s.dock_roster_view()
            .unwrap()
            .rows
            .into_iter()
            .find(|r| r.namespace == ns)
            .and_then(|r| r.mark)
    };

    // Widget row turning blocked does NOT expand the collapsed roster (only folded rows do).
    assert!(scene.set_scope_presence(
        &widget_ns,
        DockReportedState::Blocked(DockBlockedReason::Input),
        1_000
    ));
    assert_eq!(
        mark_of(&scene, &widget_ns),
        Some(DockRowMark::Blocked(DockBlockedReason::Input))
    );
    assert!(!scene.dock_roster_view().unwrap().expanded);

    // R10.11 S1 & S5: working -> Working mark, roster stays collapsed; duplicate same state is a no-op.
    assert!(scene.set_scope_presence(&a, DockReportedState::Working, 1_000));
    assert_eq!(mark_of(&scene, &a), Some(DockRowMark::Working));
    assert!(!scene.dock_roster_view().unwrap().expanded);
    let version_before_dup = scene.version;
    assert!(!scene.set_scope_presence(&a, DockReportedState::Working, 2_000));
    assert_eq!(scene.version, version_before_dup);

    // R10.11 S1: folded caption-only row turning blocked expands collapsed roster in same frame.
    assert!(scene.set_scope_presence(
        &a,
        DockReportedState::Blocked(DockBlockedReason::Permission),
        2_000
    ));
    let view = scene.dock_roster_view().unwrap();
    assert!(view.expanded, "folded blocked row must expand roster");
    assert_eq!(
        mark_of(&scene, &a),
        Some(DockRowMark::Blocked(DockBlockedReason::Permission))
    );
    assert!(mark_of(&scene, &a).unwrap().is_amber());

    // R10.11 S3: precedence — waiting overrides blocked in the mark slot; once card clears, blocked returns.
    let card = ZoneContent::Notification(NotificationPayload {
        text: "Approve?".into(),
        actions: vec![NotificationAction {
            label: "Yes".into(),
            callback_id: Some("yes".into()),
            ..Default::default()
        }],
        ..Default::default()
    });
    scene
        .publish_to_zone("notification-area", card, &a, Some("q".into()), None, None)
        .unwrap();
    let row_both = scene
        .dock_roster_view()
        .unwrap()
        .rows
        .into_iter()
        .find(|r| r.namespace == a)
        .unwrap();
    assert_eq!(row_both.mark, Some(DockRowMark::Waiting));
    assert_eq!(
        row_both.reported.map(|p| p.state),
        Some(DockReportedState::Blocked(DockBlockedReason::Permission))
    );
    scene
        .clear_zone_for_publisher("notification-area", &a)
        .unwrap();
    assert_eq!(
        mark_of(&scene, &a),
        Some(DockRowMark::Blocked(DockBlockedReason::Permission))
    );

    // R10.11 S2: done is never amber, settles collapse after 3 s, and clears 10 min after since via one wake.
    assert!(scene.set_scope_presence(&a, DockReportedState::Done, 3_000));
    assert_eq!(mark_of(&scene, &a), Some(DockRowMark::Done));
    assert!(!mark_of(&scene, &a).unwrap().is_amber());
    let done_due = scene
        .next_dock_roster_done_due_us()
        .expect("done schedules one expiry deadline");
    assert_eq!(done_due, scene.now_monotonic_us() + ROSTER_DONE_EXPIRY_US);
    // Clearing blocked starts the 3 s collapse settle timer.
    assert!(!scene.reconcile_dock_roster_collapse(true));
    clock.advance(3_000);
    assert!(scene.reconcile_dock_roster_collapse(true));
    assert!(!scene.dock_roster_view().unwrap().expanded);

    // Still Done 1 ms before 10 min (599,999 ms total since Done), then clears at exact 10 min.
    clock.advance(596_999);
    assert!(!scene.expire_dock_roster_done());
    assert_eq!(mark_of(&scene, &a), Some(DockRowMark::Done));
    clock.advance(1);
    assert!(scene.expire_dock_roster_done());
    assert_eq!(mark_of(&scene, &a), None);
    assert_eq!(scene.next_dock_roster_done_due_us(), None);

    // Next state before 10 min clears the pending Done deadline immediately.
    assert!(scene.set_scope_presence(&b, DockReportedState::Done, 603_000));
    assert!(scene.next_dock_roster_done_due_us().is_some());
    assert!(scene.set_scope_presence(&b, DockReportedState::Working, 604_000));
    assert_eq!(mark_of(&scene, &b), Some(DockRowMark::Working));
    assert_eq!(scene.next_dock_roster_done_due_us(), None);

    // R10.11 S4: releasing scope removes its mark; re-registered scope starts with no mark.
    scene.release_scope(&b);
    let b2 = scoped_namespace("claude", "b2");
    scene.register_scope(
        &b2,
        None,
        Some(crate::scope::SessionLabel {
            caption: "beta".into(),
            window_token: None,
        }),
        None,
    );
    assert_eq!(mark_of(&scene, &b2), None);

    // When roster is Off, set_scope_presence records state without bumping scene.version,
    // and toggling roster back on displays the recorded mark immediately.
    assert!(scene.set_dock_roster_mode(DockRosterMode::Off));
    let version_off = scene.version;
    assert!(!scene.set_scope_presence(&b2, DockReportedState::Working, 605_000));
    assert_eq!(scene.version, version_off);
    assert!(scene.set_dock_roster_mode(DockRosterMode::Expanded));
    assert_eq!(mark_of(&scene, &b2), Some(DockRowMark::Working));
}
