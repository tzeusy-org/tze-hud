use super::test_helpers::{make_gauge_definition, scene_with_gauge, scene_with_gauge_and_clock};
use super::*;
use crate::types::{ContentionPolicy, SceneId, WidgetInstance, WidgetParameterValue};

#[test]
fn widget_audiences_reject_agent_writes_and_survive_publication_lifecycle() {
    use crate::types::WidgetParamAudience::{Owner, Runtime};
    for policy in [
        ContentionPolicy::LatestWins,
        ContentionPolicy::Replace,
        ContentionPolicy::Stack { max_depth: 3 },
        ContentionPolicy::MergeByKey { max_keys: 3 },
    ] {
        let (mut scene, tab, clock) = scene_with_gauge_and_clock(policy);
        let schema = &mut scene
            .widget_registry
            .definitions
            .get_mut("gauge")
            .unwrap()
            .parameter_schema;
        schema[1].audience = Owner;
        schema[2].audience = Runtime;
        let owner = WidgetParameterValue::String("owner label".into());
        scene
            .widget_registry
            .instances
            .get_mut("gauge")
            .unwrap()
            .current_params
            .insert("label".into(), owner.clone());
        scene
            .set_widget_param_local(
                "gauge",
                "severity",
                WidgetParameterValue::Enum("warning".into()),
            )
            .unwrap();
        let before = scene.widget_registry.instances["gauge"]
            .current_params
            .clone();
        for hidden in ["label", "severity"] {
            let version = scene.version;
            let result = scene.publish_to_widget(
                "gauge",
                std::collections::HashMap::from([
                    ("level".into(), WidgetParameterValue::F32(0.8)),
                    (hidden.into(), before[hidden].clone()),
                ]),
                "agent.test",
                None,
                0,
                None,
            );
            assert!(
                matches!(
                    result,
                    Err(ValidationError::WidgetParameterInvalidValue { .. })
                ),
                "{result:?}"
            );
            assert_eq!(scene.version, version);
            assert_eq!(
                scene.widget_registry.instances["gauge"].current_params,
                before
            );
            assert!(scene.widget_registry.active_for_widget("gauge").is_empty());
        }
        scene
            .publish_to_widget(
                "gauge",
                std::collections::HashMap::from([("level".into(), WidgetParameterValue::F32(0.8))]),
                "agent.test",
                None,
                0,
                None,
            )
            .unwrap();
        for clear in [false, true] {
            if clear {
                scene
                    .clear_widget_for_publisher("gauge", "agent.test")
                    .unwrap();
            }
            let effective = scene
                .widget_registry
                .get_occupancy("gauge", tab)
                .unwrap()
                .effective_params;
            assert_eq!(effective["label"], owner);
            assert_eq!(
                effective["severity"],
                WidgetParameterValue::Enum("warning".into())
            );
        }
        scene
            .publish_to_widget(
                "gauge",
                HashMap::from([("level".into(), WidgetParameterValue::F32(0.4))]),
                "agent.test",
                None,
                0,
                Some(scene.now_wall_us() + 1_000),
            )
            .unwrap();
        clock.advance(1);
        assert_eq!(scene.drain_expired_widget_publications(), 1);
        let effective = scene
            .widget_registry
            .get_occupancy("gauge", tab)
            .unwrap()
            .effective_params;
        assert_eq!(effective["label"], owner);
        assert_eq!(
            effective["severity"],
            WidgetParameterValue::Enum("warning".into())
        );
    }
}

/// A Suspended lease (safe mode) blocks widget publishes; resuming restores them.
#[test]
fn widget_publish_with_suspended_lease_is_safe_mode_active() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let lease = scene.grant_lease("agent.test", 300_000);
    let params =
        || std::collections::HashMap::from([("level".to_string(), WidgetParameterValue::F32(0.5))]);
    scene.suspend_lease(&lease, 1).unwrap();
    let result = scene.publish_to_widget("gauge", params(), "agent.test", None, 0, None);
    assert!(
        matches!(
            result,
            Err(ValidationError::ZonePublishSafeModeActive { .. })
        ),
        "got: {result:?}"
    );
    scene.resume_lease(&lease, 2).unwrap();
    assert!(
        scene
            .publish_to_widget("gauge", params(), "agent.test", None, 0, None)
            .is_ok()
    );
}

// ── WidgetParameterValue validation ───────────────────────────────────────

/// WHEN an f32 NaN or infinity is submitted THEN publish_to_widget returns
/// WidgetParameterInvalidValue.
#[test]
fn widget_publish_f32_nan_rejected() {
    for (label, value) in [
        ("NaN", f32::NAN),
        ("positive infinity", f32::INFINITY),
        ("negative infinity", f32::NEG_INFINITY),
    ] {
        let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
        let params = std::collections::HashMap::from([(
            "level".to_string(),
            WidgetParameterValue::F32(value),
        )]);
        let result = scene.publish_to_widget("gauge", params, "agent.test", None, 0, None);
        assert!(
            matches!(
                result,
                Err(ValidationError::WidgetParameterInvalidValue { .. })
            ),
            "{label} f32 should produce WidgetParameterInvalidValue, got: {result:?}"
        );
    }
    for (min, max, value, accepted) in [
        (Some(0.0), None, -0.1, false),
        (Some(0.0), None, 0.0, true),
        (Some(0.0), None, 2.0, true),
        (None, Some(1.0), 1.1, false),
        (None, Some(1.0), 1.0, true),
        (None, Some(1.0), -2.0, true),
        (None, None, f32::MAX, true),
        (None, None, f32::INFINITY, false),
    ] {
        let (mut scene, _) = scene_with_gauge(ContentionPolicy::LatestWins);
        let constraints = scene
            .widget_registry
            .definitions
            .get_mut("gauge")
            .unwrap()
            .parameter_schema[0]
            .constraints
            .as_mut()
            .unwrap();
        constraints.f32_min = min;
        constraints.f32_max = max;
        let result = scene.publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(value),
            )]),
            "agent.test",
            None,
            0,
            None,
        );
        assert_eq!(result.is_ok(), accepted, "{min:?}..{max:?} {value}");
        if accepted {
            assert_eq!(
                scene.widget_registry.instances["gauge"].current_params["level"],
                WidgetParameterValue::F32(value)
            );
        }
    }
}

/// WHEN a string value is submitted for an f32 parameter THEN type mismatch error.
#[test]
fn widget_publish_f32_type_mismatch_rejected() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let params = std::collections::HashMap::from([(
        "level".to_string(),
        WidgetParameterValue::String("not a float".to_string()),
    )]);
    let result = scene.publish_to_widget("gauge", params, "agent.test", None, 0, None);
    assert!(
        matches!(
            result,
            Err(ValidationError::WidgetParameterTypeMismatch { .. })
        ),
        "string for f32 param should produce WidgetParameterTypeMismatch, got: {result:?}"
    );
}

/// WHEN an enum value outside allowed_values is submitted THEN invalid value error.
#[test]
fn widget_publish_enum_out_of_allowed_values_rejected() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let params = std::collections::HashMap::from([(
        "severity".to_string(),
        WidgetParameterValue::Enum("critical".to_string()),
    )]);
    let result = scene.publish_to_widget("gauge", params, "agent.test", None, 0, None);
    assert!(
        matches!(
            result,
            Err(ValidationError::WidgetParameterInvalidValue { .. })
        ),
        "enum value outside allowed_values should produce WidgetParameterInvalidValue, got: {result:?}"
    );
}

/// WHEN an enum value within allowed_values is submitted THEN publish succeeds.
#[test]
fn widget_publish_enum_in_allowed_values_accepted() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let params = std::collections::HashMap::from([(
        "severity".to_string(),
        WidgetParameterValue::Enum("warning".to_string()),
    )]);
    let result = scene.publish_to_widget("gauge", params, "agent.test", None, 0, None);
    assert!(
        result.is_ok(),
        "valid enum value should be accepted, got: {result:?}"
    );
}

/// WHEN an f32 value is within [min, max] THEN it is accepted unchanged.
#[test]
fn widget_publish_f32_in_range_accepted_unchanged() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let params =
        std::collections::HashMap::from([("level".to_string(), WidgetParameterValue::F32(0.75))]);
    let result = scene.publish_to_widget("gauge", params, "agent.test", None, 0, None);
    assert!(result.is_ok(), "in-range f32 should be accepted");
}

/// Invalid numeric params reject the whole update, without publication changes.
#[test]
fn widget_publish_out_of_range_values_rejected() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    scene
        .widget_registry
        .definitions
        .get_mut("gauge")
        .unwrap()
        .parameter_schema
        .push(crate::types::WidgetParameterDeclaration {
            audience: Default::default(),
            name: "color".into(),
            param_type: crate::types::WidgetParamType::Color,
            default_value: WidgetParameterValue::Color(Rgba::WHITE),
            constraints: None,
        });
    for boundary in [0.0, 0.4, 1.0] {
        scene
            .publish_to_widget(
                "gauge",
                std::collections::HashMap::from([(
                    "level".into(),
                    WidgetParameterValue::F32(boundary),
                )]),
                "agent.test",
                None,
                20,
                None,
            )
            .unwrap();
        assert_eq!(
            scene.widget_registry.instances["gauge"].current_params["level"],
            WidgetParameterValue::F32(boundary)
        );
    }
    let before = scene.widget_registry.instances["gauge"]
        .current_params
        .clone();
    let version = scene.version;
    let mut invalid = vec![
        ("level", WidgetParameterValue::F32(-0.1)),
        ("level", WidgetParameterValue::F32(2.5)),
    ];
    for channel in 0..4 {
        for value in [-0.1, 1.1, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut channels = [0.5; 4];
            channels[channel] = value;
            invalid.push((
                "color",
                WidgetParameterValue::Color(Rgba::new(
                    channels[0],
                    channels[1],
                    channels[2],
                    channels[3],
                )),
            ));
        }
    }
    for (param, value) in invalid {
        for _ in 0..2 {
            let result = scene.publish_to_widget(
                "gauge",
                std::collections::HashMap::from([
                    (
                        "label".into(),
                        WidgetParameterValue::String("changed".into()),
                    ),
                    (param.into(), value.clone()),
                ]),
                "agent.test",
                None,
                100,
                None,
            );
            assert!(
                matches!(
                    result,
                    Err(ValidationError::WidgetParameterInvalidValue { .. })
                ),
                "{result:?}"
            );
            assert_eq!(scene.version, version);
            assert_eq!(
                scene.widget_registry.instances["gauge"].current_params,
                before
            );
            let pubs = scene.widget_registry.active_for_widget("gauge");
            assert_eq!(pubs.len(), 1);
            assert_eq!(pubs[0].transition_ms, 20);
            assert_eq!(pubs[0].params["level"], WidgetParameterValue::F32(1.0));
        }
        assert!(scene.set_widget_param_local("gauge", param, value).is_err());
        assert_eq!(
            scene.widget_registry.instances["gauge"].current_params,
            before
        );
    }
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([
                ("level".into(), WidgetParameterValue::F32(0.5)),
                (
                    "color".into(),
                    WidgetParameterValue::Color(Rgba::new(0.0, 1.0, 0.5, 1.0)),
                ),
            ]),
            "agent.test",
            None,
            0,
            None,
        )
        .unwrap();
}

/// WHEN a parameter name is not in the widget schema THEN unknown-parameter error.
#[test]
fn widget_publish_unknown_parameter_rejected() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let params = std::collections::HashMap::from([(
        "bogus_param".to_string(),
        WidgetParameterValue::F32(0.5),
    )]);
    let result = scene.publish_to_widget("gauge", params, "agent.test", None, 0, None);
    assert!(
        matches!(result, Err(ValidationError::WidgetUnknownParameter { .. })),
        "unknown param name should produce WidgetUnknownParameter, got: {result:?}"
    );
}

/// WHEN a widget instance is not found THEN WidgetNotFound error.
#[test]
fn widget_publish_nonexistent_widget_rejected() {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    let params =
        std::collections::HashMap::from([("level".to_string(), WidgetParameterValue::F32(0.5))]);
    let result = scene.publish_to_widget("no-such-widget", params, "agent", None, 0, None);
    assert!(
        matches!(result, Err(ValidationError::WidgetNotFound { .. })),
        "nonexistent widget should produce WidgetNotFound, got: {result:?}"
    );
}

// ── Widget registry unit tests ─────────────────────────────────────────────

/// WHEN a widget definition is registered THEN it can be retrieved by id.
#[test]
fn widget_registry_register_and_retrieve_definition() {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    let def = make_gauge_definition();
    scene.widget_registry.register_definition(def.clone());

    let retrieved = scene.widget_registry.get_definition("gauge");
    assert!(
        retrieved.is_some(),
        "registered definition should be retrievable"
    );
    assert_eq!(retrieved.unwrap().id, "gauge");
    assert_eq!(retrieved.unwrap().parameter_schema.len(), 3);
}

/// WHEN a widget instance is registered THEN it can be retrieved by instance_name.
#[test]
fn widget_registry_register_and_retrieve_instance() {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    let tab_id = scene.create_tab("Main", 0).unwrap();

    scene
        .widget_registry
        .register_definition(make_gauge_definition());
    let instance = WidgetInstance {
        id: SceneId::new(),
        widget_type_name: "gauge".to_string(),
        tab_id,
        geometry_override: None,
        contention_override: None,
        instance_name: "cpu-gauge".to_string(),
        current_params: Default::default(),
        auto_clear_ms: None,
    };
    scene.widget_registry.register_instance(instance);

    let retrieved = scene.widget_registry.get_instance("cpu-gauge");
    assert!(retrieved.is_some());
    assert_eq!(retrieved.unwrap().instance_name, "cpu-gauge");
    assert_eq!(retrieved.unwrap().widget_type_name, "gauge");
}

/// WHEN a definition is registered with the same id THEN it overwrites the old one.
#[test]
fn widget_registry_definition_overwrites_on_duplicate_id() {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    let mut def1 = make_gauge_definition();
    def1.description = "first".to_string();
    let mut def2 = make_gauge_definition();
    def2.description = "second".to_string();

    scene.widget_registry.register_definition(def1);
    scene.widget_registry.register_definition(def2);

    let retrieved = scene.widget_registry.get_definition("gauge").unwrap();
    assert_eq!(
        retrieved.description, "second",
        "second registration should win"
    );
}

#[test]
fn widget_registry_runtime_svg_handle_round_trip() {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    scene
        .widget_registry
        .register_runtime_svg_handle("gauge", "fill.svg", "asset:runtime-handle");
    assert_eq!(
        scene
            .widget_registry
            .runtime_svg_handle("gauge", "fill.svg"),
        Some("asset:runtime-handle")
    );
}

#[test]
fn pending_widget_svg_queue_drains_in_fifo_order() {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    scene.enqueue_widget_svg_asset("gauge", "a.svg", vec![1, 2, 3]);
    scene.enqueue_widget_svg_asset("gauge", "b.svg", vec![4, 5]);

    let drained = scene.drain_pending_widget_svg_assets();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].0, "gauge");
    assert_eq!(drained[0].1, "a.svg");
    assert_eq!(drained[0].2, vec![1, 2, 3]);
    assert_eq!(drained[1].1, "b.svg");
    assert!(scene.drain_pending_widget_svg_assets().is_empty());
}

/// WHEN querying occupancy with no active publications THEN effective_params
/// falls back to the definition's parameter defaults.
#[test]
fn widget_registry_occupancy_defaults_when_no_publications() {
    let (scene, tab_id) = scene_with_gauge(ContentionPolicy::LatestWins);

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(occ.occupant_count, 0);
    assert_eq!(occ.active_publications.len(), 0);

    // Should fall back to definition defaults for all three declared parameters.
    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.0).abs() < 1e-6),
        "default level should be 0.0, got: {level:?}"
    );
    let label = occ.effective_params.get("label");
    assert!(
        matches!(label, Some(WidgetParameterValue::String(s)) if s.is_empty()),
        "default label should be empty string, got: {label:?}"
    );
    let severity = occ.effective_params.get("severity");
    assert!(
        matches!(severity, Some(WidgetParameterValue::Enum(s)) if s == "info"),
        "default severity should be 'info', got: {severity:?}"
    );
}

/// WHEN querying occupancy for an unknown instance THEN None is returned.
#[test]
fn widget_registry_occupancy_unknown_instance_returns_none() {
    let (scene, tab_id) = scene_with_gauge(ContentionPolicy::LatestWins);
    let occ = scene.widget_registry.get_occupancy("no-such-gauge", tab_id);
    assert!(occ.is_none(), "unknown instance should return None");
}

// ── get_occupancy per-policy effective_params tests ───────────────────────

/// LatestWins: WHEN one publication is active THEN effective_params = that
/// publication's params merged over schema defaults.
///
#[test]
fn widget_occupancy_latest_wins_merges_over_defaults() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::LatestWins);

    // Publish only "level"; "label" and "severity" should fall back to defaults.
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.75),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(occ.occupant_count, 1);

    // Published param should reflect the publication value.
    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.75).abs() < 1e-6),
        "LatestWins level should be 0.75, got: {level:?}"
    );

    // Unpublished params should retain schema defaults.
    let label = occ.effective_params.get("label");
    assert!(
        matches!(label, Some(WidgetParameterValue::String(s)) if s.is_empty()),
        "LatestWins: missing label should fall back to default empty string, got: {label:?}"
    );
    let severity = occ.effective_params.get("severity");
    assert!(
        matches!(severity, Some(WidgetParameterValue::Enum(s)) if s == "info"),
        "LatestWins: missing severity should fall back to default 'info', got: {severity:?}"
    );
}

/// LatestWins: WHEN two sequential publishes arrive THEN effective_params
/// reflects only the most recent one (merged over defaults).
#[test]
fn widget_occupancy_latest_wins_uses_most_recent() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::LatestWins);

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([
                ("level".to_string(), WidgetParameterValue::F32(0.2)),
                (
                    "label".to_string(),
                    WidgetParameterValue::String("CPU".into()),
                ),
            ]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    let label = |scene: &SceneGraph| {
        scene
            .widget_registry
            .get_occupancy("gauge", tab_id)
            .unwrap()
            .effective_params
            .get("label")
            .cloned()
    };
    assert_eq!(
        label(&scene),
        Some(WidgetParameterValue::String("CPU".into()))
    );
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.9),
            )]),
            "agent.b",
            None,
            0,
            None,
        )
        .unwrap();

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(
        occ.occupant_count, 1,
        "LatestWins retains only 1 publication"
    );
    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.9).abs() < 1e-6),
        "LatestWins: most recent level (0.9) should win, got: {level:?}"
    );
    assert_eq!(
        label(&scene),
        Some(WidgetParameterValue::String(String::new())),
        "LatestWins uses the schema default for a label omitted by the newest publisher"
    );
}

/// Stack: WHEN three publishes arrive THEN effective_params reflects the
/// top-of-stack (most recent) publication merged over defaults.
///
#[test]
fn widget_occupancy_stack_uses_top_of_stack() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 5 });

    for (i, level) in [0.1f32, 0.5f32, 0.8f32].iter().enumerate() {
        scene
            .publish_to_widget(
                "gauge",
                std::collections::HashMap::from([(
                    "level".to_string(),
                    WidgetParameterValue::F32(*level),
                )]),
                &format!("agent.{i}"),
                None,
                0,
                None,
            )
            .unwrap();
    }

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(
        occ.occupant_count, 3,
        "Stack should have 3 active publications"
    );

    // Top-of-stack = most recent = last pushed = 0.8.
    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.8).abs() < 1e-6),
        "Stack: top-of-stack level should be 0.8, got: {level:?}"
    );

    // Unpublished params should fall back to schema defaults.
    let label = occ.effective_params.get("label");
    assert!(
        matches!(label, Some(WidgetParameterValue::String(s)) if s.is_empty()),
        "Stack: missing label should fall back to default empty string, got: {label:?}"
    );
}

/// Stack: WHEN stack exceeds max_depth THEN effective_params still reflects
/// the most recent (top-of-stack) publication.
#[test]
fn widget_occupancy_stack_top_after_depth_cap() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 3 });

    // Push 5 publications; oldest 2 will be evicted, leaving levels [0.2, 0.3, 0.4].
    for (i, level) in [0.0f32, 0.1f32, 0.2f32, 0.3f32, 0.4f32].iter().enumerate() {
        scene
            .publish_to_widget(
                "gauge",
                std::collections::HashMap::from([(
                    "level".to_string(),
                    WidgetParameterValue::F32(*level),
                )]),
                &format!("agent.{i}"),
                None,
                0,
                None,
            )
            .unwrap();
    }

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(
        occ.occupant_count, 3,
        "Stack(3) should cap at 3 publications"
    );

    // Top-of-stack is the most recent surviving publication (0.4).
    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.4).abs() < 1e-6),
        "Stack: top-of-stack after depth cap should be 0.4, got: {level:?}"
    );
}

/// MergeByKey: WHEN two different-keyed publications are active THEN
/// effective_params merges both over defaults.
///
#[test]
fn widget_occupancy_merge_by_key_merges_all_keys_over_defaults() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::MergeByKey { max_keys: 8 });

    // The newer key wins for the shared level and leaves the older label intact.
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([
                ("level".to_string(), WidgetParameterValue::F32(0.4)),
                (
                    "label".to_string(),
                    WidgetParameterValue::String("cpu".into()),
                ),
            ]),
            "agent.a",
            Some("cpu".to_string()),
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.6),
            )]),
            "agent.b",
            Some("mem".to_string()),
            0,
            None,
        )
        .unwrap();

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(
        occ.occupant_count, 2,
        "MergeByKey should have 2 active publications"
    );

    // "mem" was pushed after "cpu", so its level (0.6) wins for "level".
    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.6).abs() < 1e-6),
        "MergeByKey: last-inserted key's level (0.6) should win, got: {level:?}"
    );

    // The later publication omits the older key’s label.
    let label = occ.effective_params.get("label");
    assert!(
        matches!(label, Some(WidgetParameterValue::String(s)) if s == "cpu"),
        "MergeByKey: label from the older key should be 'cpu', got: {label:?}"
    );

    // "severity" was not set by either key — should fall back to schema default.
    let severity = occ.effective_params.get("severity");
    assert!(
        matches!(severity, Some(WidgetParameterValue::Enum(s)) if s == "info"),
        "MergeByKey: missing severity should fall back to default 'info', got: {severity:?}"
    );
}

/// MergeByKey: WHEN the same key is updated THEN effective_params reflects
/// the updated value.
#[test]
fn widget_occupancy_merge_by_key_updated_key_reflects_latest_value() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::MergeByKey { max_keys: 8 });

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.3),
            )]),
            "agent.a",
            Some("cpu".to_string()),
            0,
            None,
        )
        .unwrap();
    // Same key — should replace the previous value in-place.
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.7),
            )]),
            "agent.a",
            Some("cpu".to_string()),
            0,
            None,
        )
        .unwrap();

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(
        occ.occupant_count, 1,
        "Same-key update should not add a second record"
    );

    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.7).abs() < 1e-6),
        "MergeByKey: updated key level should be 0.7, got: {level:?}"
    );
}

/// Replace: WHEN a publication is active THEN effective_params = that
/// publication's params only (no defaults for missing keys).
///
#[test]
fn widget_occupancy_replace_no_default_fallback_for_missing_keys() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::Replace);

    // Publish only "level" — "label" and "severity" are omitted intentionally.
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.5),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(occ.occupant_count, 1);

    let level = occ.effective_params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.5).abs() < 1e-6),
        "Replace level should be 0.5, got: {level:?}"
    );

    // Replace must NOT include defaults for missing keys.
    assert!(
        !occ.effective_params.contains_key("label"),
        "Replace: absent keys must NOT be filled from defaults (label), got: {:?}",
        occ.effective_params.get("label")
    );
    assert!(
        !occ.effective_params.contains_key("severity"),
        "Replace: absent keys must NOT be filled from defaults (severity), got: {:?}",
        occ.effective_params.get("severity")
    );
}

/// Replace: WHEN two sequential publishes arrive THEN effective_params
/// reflects only the most recent one (no merge, no defaults).
#[test]
fn widget_occupancy_replace_uses_most_recent_params_only() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::Replace);

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.1),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "label".to_string(),
                WidgetParameterValue::String("replaced".to_string()),
            )]),
            "agent.b",
            None,
            0,
            None,
        )
        .unwrap();

    let occ = scene
        .widget_registry
        .get_occupancy("gauge", tab_id)
        .unwrap();
    assert_eq!(occ.occupant_count, 1, "Replace retains only 1 publication");

    // Second publish only set "label"; "level" must NOT appear (not in params,
    // and Replace does not fall back to defaults).
    assert!(
        !occ.effective_params.contains_key("level"),
        "Replace: prior 'level' must be gone after Replace by second publish, got: {:?}",
        occ.effective_params.get("level")
    );
    let label = occ.effective_params.get("label");
    assert!(
        matches!(label, Some(WidgetParameterValue::String(s)) if s == "replaced"),
        "Replace: label from second publish should be 'replaced', got: {label:?}"
    );
}

/// WHEN a publish is recorded THEN active_for_widget returns it.
#[test]
fn widget_registry_publish_recorded_in_active_for_widget() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);
    let params =
        std::collections::HashMap::from([("level".to_string(), WidgetParameterValue::F32(0.8))]);
    scene
        .publish_to_widget("gauge", params, "agent.a", None, 0, None)
        .unwrap();

    let active = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(active.len(), 1);
    let level = active[0].params.get("level");
    assert!(
        matches!(level, Some(WidgetParameterValue::F32(v)) if (*v - 0.8).abs() < 1e-6),
        "recorded level should be 0.8, got: {level:?}"
    );
}

/// WHEN snapshot() is called THEN it includes all registered types and instances.
#[test]
fn widget_registry_snapshot_includes_all_types_and_instances() {
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::LatestWins);

    // Add a second instance
    scene.widget_registry.register_instance(WidgetInstance {
        id: SceneId::new(),
        widget_type_name: "gauge".to_string(),
        tab_id,
        geometry_override: None,
        contention_override: None,
        instance_name: "mem-gauge".to_string(),
        current_params: Default::default(),
        auto_clear_ms: None,
    });

    let snapshot = scene.widget_registry.snapshot();
    assert_eq!(snapshot.widget_types.len(), 1, "one type registered");
    assert_eq!(snapshot.widget_instances.len(), 2, "two instances");
}

// ── Widget contention policy tests ─────────────────────────────────────────

/// LatestWins: WHEN two publishes arrive THEN only the latest is retained.
#[test]
fn widget_contention_latest_wins_replaces_previous() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.3),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.7),
            )]),
            "agent.b",
            None,
            0,
            None,
        )
        .unwrap();

    let active = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(active.len(), 1, "LatestWins keeps only one publication");
    assert!(
        matches!(active[0].params.get("level"), Some(WidgetParameterValue::F32(v)) if (*v - 0.7).abs() < 1e-6),
        "latest publish (0.7) should win"
    );
}

/// Replace: identical to LatestWins in effect — only one record retained.
#[test]
fn widget_contention_replace_retains_only_latest() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::Replace);

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.1),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.9),
            )]),
            "agent.b",
            None,
            0,
            None,
        )
        .unwrap();

    let active = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(active.len(), 1, "Replace keeps only one publication");
    assert!(
        matches!(active[0].params.get("level"), Some(WidgetParameterValue::F32(v)) if (*v - 0.9).abs() < 1e-6),
    );
}

/// Stack: WHEN max_depth=3 and 4 publishes arrive THEN oldest is evicted.
#[test]
fn widget_contention_stack_evicts_oldest_at_max_depth() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 3 });

    for i in 0u32..4 {
        scene
            .publish_to_widget(
                "gauge",
                std::collections::HashMap::from([(
                    "level".to_string(),
                    WidgetParameterValue::F32(i as f32 * 0.25),
                )]),
                &format!("agent.{i}"),
                None,
                0,
                None,
            )
            .unwrap();
    }

    let active = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(active.len(), 3, "Stack(3) should keep at most 3 records");

    // The oldest (i=0, level=0.0) should have been evicted.
    let has_zero = active.iter().any(|r| {
        matches!(r.params.get("level"), Some(WidgetParameterValue::F32(v)) if (*v).abs() < 1e-6)
    });
    assert!(!has_zero, "oldest publish (level=0.0) should be evicted");

    // The correct items (i=1,2,3) should all be present.
    let levels: std::collections::BTreeSet<u32> = active
        .iter()
        .filter_map(|r| {
            if let Some(WidgetParameterValue::F32(v)) = r.params.get("level") {
                Some((v * 4.0).round() as u32)
            } else {
                None
            }
        })
        .collect();
    let expected_levels: std::collections::BTreeSet<u32> = [1, 2, 3].into();
    assert_eq!(
        levels, expected_levels,
        "Stack(3) should contain levels for i=1, 2, 3"
    );
}

/// Stack: WHEN max_depth=0 THEN every publish is immediately trimmed out,
/// leaving the stack empty.
///
/// Canonical semantics (matches zone publish_to_zone behavior): the push is
/// followed by a trim that drains all entries when max_depth == 0, so the
/// record is silently discarded.  The old widget implementation had a
/// diverged `if max > 0 &&` guard that made max_depth=0 unbounded instead —
/// that was a bug corrected by extracting apply_contention.
#[test]
fn widget_contention_stack_max_depth_zero_discards_all() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 0 });

    for i in 0u32..3 {
        scene
            .publish_to_widget(
                "gauge",
                std::collections::HashMap::from([(
                    "level".to_string(),
                    WidgetParameterValue::F32(i as f32 * 0.1),
                )]),
                &format!("agent.{i}"),
                None,
                0,
                None,
            )
            .unwrap();
    }

    let active = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(
        active.len(),
        0,
        "Stack(0) trims to 0: all publishes must be discarded (canonical semantics)"
    );
}

/// MergeByKey: WHEN same key is published twice THEN the record is replaced.
/// WHEN a different key is published THEN both records coexist.
#[test]
fn widget_contention_merge_by_key_replaces_same_key() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::MergeByKey { max_keys: 8 });

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.4),
            )]),
            "agent.a",
            Some("cpu".to_string()),
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.6),
            )]),
            "agent.b",
            Some("mem".to_string()),
            0,
            None,
        )
        .unwrap();
    // Overwrite "cpu" key
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.2),
            )]),
            "agent.a",
            Some("cpu".to_string()),
            0,
            None,
        )
        .unwrap();

    let active = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(active.len(), 2, "MergeByKey should keep one record per key");

    let cpu_pub = active
        .iter()
        .find(|r| r.merge_key.as_deref() == Some("cpu"))
        .unwrap();
    assert!(
        matches!(cpu_pub.params.get("level"), Some(WidgetParameterValue::F32(v)) if (*v - 0.2).abs() < 1e-6),
        "cpu key should have updated to 0.2"
    );

    // The mem key must remain unaffected at its original value (0.6).
    let mem_pub = active
        .iter()
        .find(|r| r.merge_key.as_deref() == Some("mem"))
        .unwrap();
    assert!(
        matches!(mem_pub.params.get("level"), Some(WidgetParameterValue::F32(v)) if (*v - 0.6).abs() < 1e-6),
        "mem key should be unaffected and still be 0.6"
    );
}

/// WHEN drain_expired_widget_publications is called before any expiry time
/// has elapsed THEN no publications are removed.
///
#[test]
fn widget_ttl_publication_not_expired_before_deadline() {
    let (mut scene, _tab, _clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);

    // Publish with an expiry 10 s in the future (clock is at 1 000 ms = 1 000 000 µs).
    let expires_at = 1_000_000u64 + 10_000_000u64; // +10 s
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.5),
            )]),
            "agent.test",
            None,
            0,
            Some(expires_at),
        )
        .unwrap();

    // Drain without advancing the clock — publication must survive.
    let removed = scene.drain_expired_widget_publications();
    assert_eq!(removed, 0, "no publications should expire before deadline");
    assert_eq!(
        scene.widget_registry.active_for_widget("gauge").len(),
        1,
        "publication must still be present"
    );
}

/// WHEN drain_expired_widget_publications is called after the expiry time
/// has elapsed THEN the publication is removed.
///
#[test]
fn widget_ttl_publication_expires_after_deadline() {
    let (mut scene, _tab, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);

    // Publish with a 1 s TTL (expires 1 s after t=1 000 ms).
    let expires_at = 1_000_000u64 + 1_000_000u64; // expires at t=2 000 ms
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.5),
            )]),
            "agent.test",
            None,
            0,
            Some(expires_at),
        )
        .unwrap();

    // Advance clock past the expiry point.
    clock.advance(1_001); // now at t=2 001 ms = 2 001 000 µs

    let removed = scene.drain_expired_widget_publications();
    assert_eq!(removed, 1, "one publication should have expired");
    assert_eq!(
        scene.widget_registry.active_for_widget("gauge").len(),
        0,
        "expired publication must be removed"
    );
}

/// WHEN drain_expired_widget_publications removes all publications from a
/// widget THEN the active_publishes entry is cleaned up (no empty Vec left).
///
#[test]
fn widget_ttl_empty_entry_cleaned_up_after_expiry() {
    let (mut scene, _tab, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);

    let expires_at = 1_000_000u64 + 500_000u64; // +500 ms
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.75),
            )]),
            "agent.test",
            None,
            0,
            Some(expires_at),
        )
        .unwrap();

    clock.advance(600); // advance 600 ms past expiry
    scene.drain_expired_widget_publications();

    // The HashMap entry itself must be gone (no empty Vec).
    assert!(
        !scene.widget_registry.active_publishes.contains_key("gauge"),
        "empty widget publication entry must be removed after expiry"
    );
}

/// WHEN a publication with no expiry and one with an expiry coexist (Stack
/// policy) THEN only the expired publication is removed.
///
#[test]
fn widget_ttl_only_expired_publication_removed_when_mixed() {
    let (mut scene, _tab, clock) =
        scene_with_gauge_and_clock(ContentionPolicy::Stack { max_depth: 10 });

    let now_us = 1_000_000u64; // clock starts at t=1 000 ms
    let expires_soon = now_us + 500_000u64; // expires in 500 ms

    // Publish the soon-to-expire record first.
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.1),
            )]),
            "agent.short",
            None,
            0,
            Some(expires_soon),
        )
        .unwrap();

    // Publish a permanent record (no expiry).
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.9),
            )]),
            "agent.permanent",
            None,
            0,
            None,
        )
        .unwrap();

    assert_eq!(
        scene.widget_registry.active_for_widget("gauge").len(),
        2,
        "both publications should be present before expiry"
    );

    // Advance clock past the short expiry.
    clock.advance(600);

    let removed = scene.drain_expired_widget_publications();
    assert_eq!(removed, 1, "only the TTL publication should expire");

    let remaining = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(remaining.len(), 1, "one publication should remain");
    assert_eq!(
        remaining[0].publisher_namespace, "agent.permanent",
        "the permanent publication should survive"
    );

    // A temporary peer can cover a partially updated owner. Expiry must
    // restore that owner's full publication rather than schema defaults.
    let (mut scene, tab, clock) =
        scene_with_gauge_and_clock(ContentionPolicy::Stack { max_depth: 4 });
    scene
        .publish_to_widget(
            "gauge",
            HashMap::from([
                ("level".into(), WidgetParameterValue::F32(0.3)),
                ("label".into(), WidgetParameterValue::String("CPU".into())),
            ]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            HashMap::from([("level".into(), WidgetParameterValue::F32(0.8))]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            HashMap::from([
                ("level".into(), WidgetParameterValue::F32(0.9)),
                ("label".into(), WidgetParameterValue::String("peer".into())),
            ]),
            "agent.short",
            None,
            0,
            Some(1_500_000),
        )
        .unwrap();
    assert_eq!(scene.widget_registry.active_for_widget("gauge").len(), 3);
    clock.advance(600);
    assert_eq!(scene.drain_expired_widget_publications(), 1);
    let remaining = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|r| r.publisher_namespace == "agent.a"));
    assert_eq!(
        remaining.last().unwrap().params["level"],
        WidgetParameterValue::F32(0.8)
    );
    let expected = WidgetParameterValue::String("CPU".into());
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["label"], expected,
        "TTL cleanup restores omitted publication values"
    );
    assert_eq!(
        scene
            .widget_registry
            .get_occupancy("gauge", tab)
            .unwrap()
            .effective_params["label"],
        expected
    );
}

/// WHEN drain_expired_widget_publications removes a publication THEN the
/// scene version is incremented.
///
#[test]
fn widget_ttl_expiry_bumps_scene_version() {
    let (mut scene, _tab, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);

    let expires_at = 1_000_000u64 + 200_000u64;
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.3),
            )]),
            "agent.test",
            None,
            0,
            Some(expires_at),
        )
        .unwrap();

    let version_before = scene.version;
    clock.advance(300);
    scene.drain_expired_widget_publications();

    assert!(
        scene.version > version_before,
        "scene version must be incremented when a widget publication expires"
    );
}

/// WHEN drain_expired_widget_publications is called with no publications
/// THEN it returns 0 and does not panic.
///
#[test]
fn widget_ttl_drain_with_no_publications_is_noop() {
    let (mut scene, _tab, _clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);

    let removed = scene.drain_expired_widget_publications();
    assert_eq!(removed, 0, "draining an empty registry must return 0");
}

// ── clear_widget_for_publisher tests ──────────────────────────────────────

/// WHEN clear_widget_for_publisher is called with the publishing namespace
/// THEN that agent's publications are removed and the widget reverts to defaults.
#[test]
fn clear_widget_for_publisher_removes_own_publications() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);

    // Publish as "agent.a"
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.9),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    assert_eq!(scene.widget_registry.active_for_widget("gauge").len(), 1);

    // Clear as "agent.a" — should remove the publication
    scene
        .clear_widget_for_publisher("gauge", "agent.a")
        .unwrap();
    assert_eq!(
        scene.widget_registry.active_for_widget("gauge").len(),
        0,
        "agent.a's publication should be cleared"
    );
    match scene.widget_registry.instances["gauge"]
        .current_params
        .get("level")
    {
        Some(WidgetParameterValue::F32(v)) => {
            assert!(
                (*v - 0.0).abs() < f32::EPSILON,
                "level should reset to default after clear, got {v}"
            )
        }
        other => panic!("expected default F32 level after clear, got {other:?}"),
    }
}

/// WHEN the top stacked widget publication is cleared THEN current_params
/// refresh to the remaining publication instead of retaining stale pixels.
#[test]
fn clear_widget_for_publisher_refreshes_current_params_from_remaining_publish() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 4 });

    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.3),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.7),
            )]),
            "agent.b",
            None,
            0,
            None,
        )
        .unwrap();

    scene
        .clear_widget_for_publisher("gauge", "agent.b")
        .unwrap();

    match scene.widget_registry.instances["gauge"]
        .current_params
        .get("level")
    {
        Some(WidgetParameterValue::F32(v)) => {
            assert!(
                (*v - 0.3).abs() < f32::EPSILON,
                "level should refresh to remaining publication, got {v}"
            )
        }
        other => panic!("expected remaining F32 level after clear, got {other:?}"),
    }

    // Publication-local values must survive every cleanup that restores a
    // remaining owner. Current instance values alone do not establish this.
    let mut failures = Vec::new();
    for (policy, cleanup) in [
        (ContentionPolicy::LatestWins, "none"),
        (ContentionPolicy::Replace, "none"),
        (ContentionPolicy::Stack { max_depth: 4 }, "clear"),
        (ContentionPolicy::Stack { max_depth: 4 }, "lease"),
        (ContentionPolicy::Stack { max_depth: 4 }, "origin"),
        (ContentionPolicy::MergeByKey { max_keys: 4 }, "clear"),
    ] {
        let (mut scene, tab, clock) = scene_with_gauge_and_clock(policy);
        let origin = SceneId::new();
        let cpu = WidgetParameterValue::String("CPU".into());
        scene
            .publish_to_widget_for_origin(
                "gauge",
                HashMap::from([
                    ("level".into(), WidgetParameterValue::F32(0.3)),
                    ("label".into(), cpu.clone()),
                ]),
                "agent.a",
                Some("cpu".into()),
                0,
                None,
                None,
                Some(origin),
            )
            .unwrap();
        clock.advance(10);
        scene
            .publish_to_widget_for_origin(
                "gauge",
                HashMap::from([("level".into(), WidgetParameterValue::F32(0.8))]),
                "agent.a",
                Some("cpu".into()),
                120,
                Some(7_000_000),
                None,
                Some(origin),
            )
            .unwrap();
        let records = scene.widget_registry.active_for_widget("gauge");
        let expected_count = if matches!(policy, ContentionPolicy::Stack { .. }) {
            2
        } else {
            1
        };
        assert_eq!(
            records.len(),
            expected_count,
            "preserve {policy:?} record count"
        );
        let newest = records.last().unwrap();
        assert_eq!(newest.params["level"], WidgetParameterValue::F32(0.8));
        assert_eq!(newest.merge_key.as_deref(), Some("cpu"));
        assert_eq!(newest.publication_origin, Some(origin));
        assert_eq!(newest.published_at_wall_us, 1_010_000);
        assert_eq!(newest.expires_at_wall_us, Some(7_000_000));
        assert_eq!(newest.transition_ms, 120);
        let expected_label = if policy == ContentionPolicy::Replace {
            None
        } else {
            Some(&cpu)
        };
        let occupancy = scene.widget_registry.get_occupancy("gauge", tab).unwrap();
        for (source, params) in [
            ("record", &newest.params),
            ("occupancy", &occupancy.effective_params),
        ] {
            if params.get("label") != expected_label {
                failures.push(format!(
                    "{policy:?}/{cleanup} {source} lost publication label: {params:?}"
                ));
            }
        }
        // A failed mixed update must not overwrite any retained publication.
        let before = serde_json::to_value(&scene).unwrap();
        assert!(
            scene
                .publish_to_widget_for_origin(
                    "gauge",
                    HashMap::from([
                        ("level".into(), WidgetParameterValue::F32(f32::NAN)),
                        (
                            "label".into(),
                            WidgetParameterValue::String("invalid".into())
                        ),
                    ]),
                    "agent.a",
                    Some("cpu".into()),
                    0,
                    None,
                    None,
                    Some(origin)
                )
                .is_err()
        );
        assert_eq!(serde_json::to_value(&scene).unwrap(), before);
        if cleanup == "none" {
            continue;
        }
        let peer_origin = SceneId::new();
        let peer_lease = SceneId::new();
        scene
            .publish_to_widget_for_origin(
                "gauge",
                HashMap::from([
                    ("level".into(), WidgetParameterValue::F32(0.9)),
                    ("label".into(), WidgetParameterValue::String("peer".into())),
                ]),
                "agent.b",
                Some("peer".into()),
                0,
                None,
                (cleanup == "lease").then_some(peer_lease),
                Some(peer_origin),
            )
            .unwrap();
        match cleanup {
            "clear" => scene
                .clear_widget_for_publisher("gauge", "agent.b")
                .unwrap(),
            "lease" => scene.clear_publications_for_lease(peer_lease),
            "origin" => {
                scene.clear_publications_for_origin(peer_origin);
            }
            _ => unreachable!(),
        }
        assert_eq!(
            scene.widget_registry.active_for_widget("gauge").len(),
            expected_count
        );
        assert_eq!(
            scene.widget_registry.instances["gauge"].current_params["level"],
            WidgetParameterValue::F32(0.8)
        );
        if scene.widget_registry.instances["gauge"].current_params["label"] != cpu {
            failures.push(format!(
                "{policy:?}/{cleanup} restored defaults instead of CPU"
            ));
        }
    }
    // Identity is exact, even where MergeByKey itself treats None/empty keys
    // alike. Lease-bound origins normalize away; preclaim origins do not.
    for (identity, retain) in [
        ("same", true),
        ("namespace", false),
        ("key", false),
        ("empty-key", false),
        ("lease", false),
        ("origin", false),
        ("absent-origin", false),
        ("leased-origin", true),
        ("owner-audience", false),
        ("runtime-audience", false),
    ] {
        let (mut scene, tab) = scene_with_gauge(ContentionPolicy::LatestWins);
        let origin = SceneId::new();
        let lease = SceneId::new();
        let bound_lease = (identity == "leased-origin").then_some(lease);
        scene
            .publish_to_widget_for_origin(
                "gauge",
                HashMap::from([
                    ("level".into(), WidgetParameterValue::F32(0.3)),
                    ("label".into(), WidgetParameterValue::String("CPU".into())),
                ]),
                "agent.a",
                None,
                0,
                None,
                bound_lease,
                Some(origin),
            )
            .unwrap();
        let protected = match identity {
            "owner-audience" => Some(crate::WidgetParamAudience::Owner),
            "runtime-audience" => Some(crate::WidgetParamAudience::Runtime),
            _ => None,
        };
        if let Some(audience) = protected {
            scene
                .widget_registry
                .definitions
                .get_mut("gauge")
                .unwrap()
                .parameter_schema[1]
                .audience = audience;
            scene
                .set_widget_param_local(
                    "gauge",
                    "label",
                    WidgetParameterValue::String("authoritative".into()),
                )
                .unwrap();
        }
        let namespace = if identity == "namespace" {
            "agent.b"
        } else {
            "agent.a"
        };
        let key = match identity {
            "key" => Some("new".into()),
            "empty-key" => Some(String::new()),
            _ => None,
        };
        let next_lease = if identity == "lease" {
            Some(lease)
        } else {
            bound_lease
        };
        let next_origin = match identity {
            "origin" | "leased-origin" => Some(SceneId::new()),
            "absent-origin" => None,
            _ => Some(origin),
        };
        scene
            .publish_to_widget_for_origin(
                "gauge",
                HashMap::from([("level".into(), WidgetParameterValue::F32(0.8))]),
                namespace,
                key,
                0,
                None,
                next_lease,
                next_origin,
            )
            .unwrap();
        let record = &scene.widget_registry.active_for_widget("gauge")[0];
        let expected = retain.then(|| WidgetParameterValue::String("CPU".into()));
        if record.params.get("label") != expected.as_ref() {
            failures.push(format!(
                "{identity} inherited outside exact model identity: {:?}",
                record.params
            ));
        }
        let effective = scene
            .widget_registry
            .get_occupancy("gauge", tab)
            .unwrap()
            .effective_params;
        let expected = WidgetParameterValue::String(
            if protected.is_some() {
                "authoritative"
            } else if retain {
                "CPU"
            } else {
                ""
            }
            .into(),
        );
        if effective["label"] != expected {
            failures.push(format!(
                "{identity} occupancy crossed identity/audience: {effective:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "publication-local partial failures: {failures:?}"
    );
}

/// WHEN clear_widget_for_publisher is called with a different namespace
/// THEN only the matching publisher's records are removed.
#[test]
fn clear_widget_for_publisher_only_affects_own_publications() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::Stack { max_depth: 4 });

    // Publish as "agent.a" and "agent.b"
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.3),
            )]),
            "agent.a",
            None,
            0,
            None,
        )
        .unwrap();
    scene
        .publish_to_widget(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.7),
            )]),
            "agent.b",
            None,
            0,
            None,
        )
        .unwrap();
    assert_eq!(scene.widget_registry.active_for_widget("gauge").len(), 2);

    // Clear as "agent.a" — only "agent.a"'s publication should be removed
    scene
        .clear_widget_for_publisher("gauge", "agent.a")
        .unwrap();
    let remaining = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(
        remaining.len(),
        1,
        "only agent.a's publication should be cleared"
    );
    assert_eq!(
        remaining[0].publisher_namespace, "agent.b",
        "agent.b's publication should remain"
    );
}

/// WHEN clear_widget_for_publisher is called for a namespace with no publications
/// THEN it succeeds as a no-op.
#[test]
fn clear_widget_for_publisher_noop_when_no_publications() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);

    // No publications yet — clear should succeed silently
    let result = scene.clear_widget_for_publisher("gauge", "agent.nobody");
    assert!(
        result.is_ok(),
        "should succeed even when no publications exist"
    );
    assert_eq!(scene.widget_registry.active_for_widget("gauge").len(), 0);
}

/// WHEN clear_widget_for_publisher is called with an unknown widget name
/// THEN it returns WidgetNotFound.
#[test]
fn clear_widget_for_publisher_widget_not_found() {
    let (mut scene, _tab) = scene_with_gauge(ContentionPolicy::LatestWins);

    let result = scene.clear_widget_for_publisher("nonexistent", "agent.a");
    assert!(
        matches!(result, Err(ValidationError::WidgetNotFound { .. })),
        "unknown widget should produce WidgetNotFound, got: {result:?}"
    );
}

/// WHEN clear_publications_for_lease is called
/// THEN ALL widget publications under that lease are removed across all widgets,
/// and publications under other leases remain.
#[test]
fn clear_publications_for_lease_removes_only_that_leases_widget_pubs() {
    let (lease_a, lease_b) = (SceneId::new(), SceneId::new());
    let (mut scene, tab_id) = scene_with_gauge(ContentionPolicy::LatestWins);

    // Register a second widget instance using the same definition
    scene.widget_registry.register_instance(WidgetInstance {
        id: SceneId::new(),
        widget_type_name: "gauge".to_string(),
        tab_id,
        geometry_override: None,
        contention_override: None,
        instance_name: "mem-gauge".to_string(),
        current_params: Default::default(),
        auto_clear_ms: None,
    });

    // Publish as "agent.a" to both widgets
    scene
        .publish_to_widget_for_lease(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.5),
            )]),
            "agent.a",
            None,
            0,
            None,
            Some(lease_a),
        )
        .unwrap();
    scene
        .publish_to_widget_for_lease(
            "mem-gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.8),
            )]),
            "agent.a",
            None,
            0,
            None,
            Some(lease_a),
        )
        .unwrap();

    // Publish as "agent.b" to "gauge" only
    scene
        .publish_to_widget_for_lease(
            "gauge",
            std::collections::HashMap::from([(
                "level".to_string(),
                WidgetParameterValue::F32(0.9),
            )]),
            "agent.b",
            None,
            0,
            None,
            Some(lease_b),
        )
        .unwrap();

    // Clear ALL of lease_a's publications
    scene.clear_publications_for_lease(lease_a);

    // "agent.a"'s publication on "gauge" is gone; "agent.b"'s remains
    let gauge_pubs = scene.widget_registry.active_for_widget("gauge");
    assert_eq!(
        gauge_pubs.len(),
        1,
        "only agent.b's gauge pub should remain"
    );
    assert_eq!(gauge_pubs[0].publisher_namespace, "agent.b");

    // "agent.a"'s publication on "mem-gauge" is gone
    let mem_pubs = scene.widget_registry.active_for_widget("mem-gauge");
    assert_eq!(
        mem_pubs.len(),
        0,
        "agent.a's mem-gauge pub should be cleared"
    );
    match scene.widget_registry.instances["mem-gauge"]
        .current_params
        .get("level")
    {
        Some(WidgetParameterValue::F32(v)) => {
            assert!(
                (*v - 0.0).abs() < f32::EPSILON,
                "mem-gauge should reset to default, got {v}"
            )
        }
        other => {
            panic!("expected default level for mem-gauge after namespace clear, got {other:?}")
        }
    }
}

/// The owner's auto-clear limit clears a publication that has no expiry of its
/// own, applies to what is showing when it is set, and never extends an
/// earlier agent expiry.
#[test]
fn widget_auto_clear_caps_each_publication() {
    let (mut scene, _tab, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
    let level = |v| HashMap::from([("level".to_string(), WidgetParameterValue::F32(v))]);
    scene
        .publish_to_widget("gauge", level(0.5), "agent.test", None, 0, None)
        .unwrap();
    assert_eq!(scene.next_publication_expiry_wall_us(), None);

    let version = scene.version;
    assert!(scene.set_widget_auto_clear("gauge", Some(5_000)));
    assert!(scene.version > version, "the scheduler re-reads the expiry");
    assert_eq!(scene.next_publication_expiry_wall_us(), Some(6_000_000));
    clock.advance(4_999);
    assert_eq!(scene.drain_expired_widget_publications(), 0);
    clock.advance(1);
    assert_eq!(scene.drain_expired_widget_publications(), 1);

    // An agent expiry sooner than the limit still wins.
    scene
        .publish_to_widget("gauge", level(0.7), "agent.test", None, 0, Some(7_000_000))
        .unwrap();
    assert_eq!(scene.next_publication_expiry_wall_us(), Some(7_000_000));
    assert!(!scene.set_widget_auto_clear("missing", Some(1)));
    assert!(scene.set_widget_auto_clear("gauge", None));
    assert_eq!(scene.next_publication_expiry_wall_us(), Some(7_000_000));
}

fn add_test_deadline(scene: &mut SceneGraph) {
    scene
        .widget_registry
        .definitions
        .get_mut("gauge")
        .unwrap()
        .parameter_schema
        .push(crate::WidgetParameterDeclaration {
            name: "ends_in_ms".into(),
            audience: Default::default(),
            param_type: crate::WidgetParamType::Deadline,
            default_value: WidgetParameterValue::Deadline(crate::WidgetDeadline::relative(0)),
            constraints: None,
        });
}

#[test]
fn widget_deadline_presentation_retention_cadence_and_safe_mode() {
    use crate::{Clock, WidgetDeadline};
    let (mut scene, _, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
    add_test_deadline(&mut scene);
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    scene
        .widget_registry
        .instances
        .get_mut("gauge")
        .unwrap()
        .auto_clear_ms = Some(20_000);
    scene
        .publish_to_widget(
            "gauge",
            HashMap::from([(
                "ends_in_ms".into(),
                WidgetParameterValue::Deadline(WidgetDeadline::relative(300_000)),
            )]),
            "a",
            None,
            0,
            Some(clock.now_us() + 10_000_000),
        )
        .unwrap();
    let deadline = scene.widget_registry.instances["gauge"].current_params["ends_in_ms"].clone();
    let WidgetParameterValue::Deadline(ref d) = deadline else {
        panic!("deadline")
    };
    assert_eq!(d.at_wall_us, Some(clock.now_us() + 300_000_000));
    assert_eq!(d.display_at(clock.now_us()), "5 min");
    assert_eq!(
        scene.next_widget_deadline_wall_us(),
        Some(clock.now_us() + 60_000_000)
    );
    clock.advance(1_000);
    scene
        .publish_to_widget(
            "gauge",
            HashMap::from([(
                "label".into(),
                WidgetParameterValue::String("renamed".into()),
            )]),
            "a",
            None,
            0,
            Some(clock.now_us() + 10_000_000),
        )
        .unwrap();
    scene.refresh_widget_current_params("gauge");
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["ends_in_ms"],
        deadline
    );
    let published = scene.widget_registry.active_for_widget("gauge")[0].published_at_wall_us;
    let expiry = scene.widget_expiry(&scene.widget_registry.active_for_widget("gauge")[0]);
    scene.pause_widget_ttls();
    scene.pause_widget_ttls();
    clock.advance(240_000);
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    assert_eq!(scene.next_publication_expiry_wall_us(), None);
    assert_eq!(scene.drain_expired_widget_publications(), 0);
    assert_eq!(
        scene.widget_expiry(&scene.widget_registry.active_for_widget("gauge")[0]),
        expiry.map(|at| at + 240_000_000)
    );
    scene.resume_widget_ttls();
    scene.resume_widget_ttls();
    assert_eq!(
        scene.widget_registry.active_for_widget("gauge")[0].published_at_wall_us,
        published
    );
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["ends_in_ms"],
        deadline
    );
    assert_eq!(d.display_at(clock.now_us()), "0:59");
    assert_eq!(
        scene.next_widget_deadline_wall_us(),
        Some(clock.now_us() + 1_000_000)
    );
    scene.overlay.owner_hidden.widgets = true;
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    scene.overlay.owner_hidden.widgets = false;
    scene.hold_widget_publications("gauge", "a", None);
    // The owner's auto-clear remains authoritative even after holding.
    clock.advance(20_000);
    assert_eq!(scene.drain_expired_widget_publications(), 1);
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    scene
        .publish_to_widget(
            "gauge",
            HashMap::from([(
                "ends_in_ms".into(),
                WidgetParameterValue::Deadline(WidgetDeadline::relative(0)),
            )]),
            "a",
            None,
            0,
            None,
        )
        .unwrap();
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    scene.clear_widget_for_publisher("gauge", "a").unwrap();
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
}

/// The count-up twin: admission copies the direction from the declaration
/// (a transport cannot set it), the start is snapshotted at presentation,
/// label-only republishes keep it and resending the value restarts it. It
/// wakes only for a visible display change, never while hidden or paused,
/// and stops waking once cleared.
#[test]
fn widget_elapsed_presentation_retention_cadence_and_safe_mode() {
    use crate::{Clock, WidgetDeadline};
    let (mut scene, _, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
    scene
        .widget_registry
        .definitions
        .get_mut("gauge")
        .unwrap()
        .parameter_schema
        .push(crate::WidgetParameterDeclaration {
            name: "started_ms_ago".into(),
            audience: Default::default(),
            param_type: crate::WidgetParamType::Deadline,
            default_value: WidgetParameterValue::Deadline(WidgetDeadline::relative(0)),
            constraints: Some(crate::WidgetParamConstraints {
                deadline_counts_up: true,
                ..Default::default()
            }),
        });
    let elapsed = |scene: &SceneGraph| {
        let WidgetParameterValue::Deadline(d) =
            &scene.widget_registry.instances["gauge"].current_params["started_ms_ago"]
        else {
            panic!("deadline")
        };
        d.clone()
    };
    let publish = |scene: &mut SceneGraph, name: &str, value: WidgetParameterValue| {
        scene
            .publish_to_widget(
                "gauge",
                HashMap::from([(name.to_string(), value)]),
                "a",
                None,
                0,
                None,
            )
            .unwrap();
        scene.refresh_widget_current_params("gauge");
    };
    assert_eq!(
        scene.next_widget_deadline_wall_us(),
        None,
        "never published"
    );
    // A transport-supplied direction is ignored; the declaration decides.
    publish(
        &mut scene,
        "started_ms_ago",
        WidgetParameterValue::Deadline(WidgetDeadline::relative(600_000)),
    );
    let started = elapsed(&scene);
    assert!(started.counts_up);
    assert_eq!(started.display_at(clock.now_us()), "10 min");
    assert_eq!(
        scene.next_widget_deadline_wall_us(),
        Some(clock.now_us() + 60_000_000),
        "one wake per minute past two minutes"
    );
    clock.advance(90_000);
    publish(
        &mut scene,
        "label",
        WidgetParameterValue::String("renamed".into()),
    );
    assert_eq!(elapsed(&scene), started, "a label-only republish keeps it");
    assert_eq!(elapsed(&scene).display_at(clock.now_us()), "11 min");
    publish(
        &mut scene,
        "started_ms_ago",
        WidgetParameterValue::Deadline(WidgetDeadline::relative(0)),
    );
    assert_eq!(
        elapsed(&scene).display_at(clock.now_us()),
        "0:00",
        "resent restarts"
    );
    assert_eq!(
        scene.next_widget_deadline_wall_us(),
        Some(clock.now_us() + 1_000_000)
    );
    scene.pause_widget_ttls();
    assert_eq!(scene.next_widget_deadline_wall_us(), None, "paused");
    clock.advance(42_000);
    scene.resume_widget_ttls();
    assert_eq!(
        elapsed(&scene).display_at(clock.now_us()),
        "0:42",
        "the clock kept going"
    );
    scene.overlay.owner_hidden.widgets = true;
    assert_eq!(scene.next_widget_deadline_wall_us(), None, "hidden");
    scene.overlay.owner_hidden.widgets = false;
    assert!(scene.next_widget_deadline_wall_us().is_some());
    scene.clear_widget_for_publisher("gauge", "a").unwrap();
    assert_eq!(scene.next_widget_deadline_wall_us(), None, "cleared");
}

#[test]
fn scheduled_widget_snapshots_at_late_apply_and_clear_cancels_only_its_publisher() {
    use crate::{Clock, Publication, Publisher, WidgetDeadline};
    let (mut scene, _, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
    add_test_deadline(&mut scene);
    let gauge = || Publication::Widget {
        widget_name: "gauge".into(),
        params: HashMap::from([(
            "ends_in_ms".into(),
            WidgetParameterValue::Deadline(WidgetDeadline::relative(300_000)),
        )]),
        merge_key: None,
        transition_ms: 0,
        ttl_us: Some(10_000_000),
        expires_at_wall_us: None,
    };
    let due = clock.now_us() + 10_000_000;
    let origin = SceneId::new();
    let from_session = Publisher {
        origin: Some(origin),
        ..Publisher::namespace("a")
    };
    scene.schedule_publication(due, from_session, gauge());
    scene.schedule_publication(due, Publisher::namespace("b"), gauge());
    assert_eq!(scene.agent_holdings("a").widgets, 1);
    assert!(scene.hold_widget_publications("gauge", "a", Some(clock.now_us() + 20_000_000)));
    scene.pause_widget_ttls();
    scene.clear_widget_for_publisher("gauge", "b").unwrap();
    assert_eq!(scene.scheduled_publications.len(), 1);
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    clock.advance(15_000);
    assert!(scene.apply_due_publications().is_empty());
    assert_eq!(scene.scheduled_publications.len(), 1);
    assert_eq!(scene.next_timed_content_wall_us(), None);
    scene.resume_widget_ttls();
    let results = scene.apply_due_publications();
    assert!(results.iter().all(|r| r.result.is_ok()));
    let record = &scene.widget_registry.active_for_widget("gauge")[0];
    assert_eq!(record.publication_origin, Some(origin));
    assert_eq!(record.expires_at_wall_us, Some(clock.now_us() + 20_000_000));
    let WidgetParameterValue::Deadline(d) = &record.params["ends_in_ms"] else {
        panic!("deadline")
    };
    assert_eq!(d.at_wall_us, Some(clock.now_us() + 300_000_000));
    assert_eq!(d.display_at(clock.now_us()), "5 min");
    // A due publication that no longer validates changes nothing.
    let invalid = Publication::Widget {
        widget_name: "missing".into(),
        params: HashMap::new(),
        merge_key: None,
        transition_ms: 0,
        ttl_us: None,
        expires_at_wall_us: None,
    };
    let before = record.clone();
    scene.schedule_publication(clock.now_us(), Publisher::namespace("a"), invalid);
    assert!(scene.apply_due_publications()[0].result.is_err());
    assert_eq!(
        scene.widget_registry.active_for_widget("gauge")[0].params,
        before.params
    );
    scene.schedule_publication(
        clock.now_us() + 10_000_000,
        Publisher::namespace("a"),
        gauge(),
    );
    scene.clear_widget_for_publisher("gauge", "a").unwrap();
    assert!(scene.scheduled_publications.is_empty());
    assert_eq!(scene.next_timed_content_wall_us(), None);

    // Terminal ownership ends even while a due batch is waiting for resume.
    // Revocation and the suspension safety bound share the same cleanup seam.
    for suspension_timeout in [false, true] {
        let (mut scene, _, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
        add_test_deadline(&mut scene);
        let lease = scene.grant_lease("a", 86_400_000);
        let owned = Publisher {
            lease_id: Some(lease),
            ..Publisher::namespace("a")
        };
        let peer_origin = SceneId::new();
        let peer = Publisher {
            origin: Some(peer_origin),
            ..Publisher::namespace("b")
        };
        let due = clock.now_us() + 10_000_000;
        scene.schedule_publication(due, owned, gauge());
        let peer_id = scene.schedule_publication(due, peer, gauge());
        scene.pause_widget_ttls();
        scene.suspend_all_leases(clock.now_millis());
        clock.advance(if suspension_timeout {
            SceneGraph::DEFAULT_MAX_SUSPENSION_MS + 1
        } else {
            10_000
        });
        assert!(scene.apply_due_publications().is_empty());
        assert_eq!(scene.scheduled_publications.len(), 2);
        if suspension_timeout {
            let expired = scene.expire_leases();
            assert_eq!(expired.len(), 1);
            assert_eq!(expired[0].lease_id, lease);
        } else {
            scene.revoke_lease(lease).unwrap();
        }
        assert_eq!(scene.scheduled_publications.len(), 1);
        assert_eq!(scene.scheduled_publications[0].id, peer_id);
        assert_eq!(scene.agent_holdings("a").widgets, 0);
        assert_eq!(scene.agent_holdings("b").widgets, 1);
        assert_eq!(scene.next_timed_content_wall_us(), None);
        scene.resume_all_leases(clock.now_millis());
        scene.resume_widget_ttls();
        let results = scene.apply_due_publications();
        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_ok());
        let records = scene.widget_registry.active_for_widget("gauge");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].publisher_namespace, "b");
        assert_eq!(records[0].publication_origin, Some(peer_origin));
        assert!(scene.apply_due_publications().is_empty());
        assert_eq!(scene.agent_holdings("a").widgets, 0);
    }
}

#[test]
fn widget_v2_series_and_items_admission_validation_and_handoff() {
    use crate::{
        WidgetItem, WidgetParamConstraints, WidgetParamType, WidgetParameterDeclaration,
        WidgetParameterValue,
    };
    let (mut scene, _tab, clock) = scene_with_gauge_and_clock(ContentionPolicy::LatestWins);
    let def = scene.widget_registry.definitions.get_mut("gauge").unwrap();
    def.parameter_schema.push(WidgetParameterDeclaration {
        audience: Default::default(),
        name: "series".into(),
        param_type: WidgetParamType::F32Series,
        default_value: WidgetParameterValue::F32Series(vec![]),
        constraints: Some(WidgetParamConstraints {
            f32_min: Some(0.0),
            f32_max: Some(100.0),
            series_max_len: Some(4),
            ..Default::default()
        }),
    });
    def.parameter_schema.push(WidgetParameterDeclaration {
        audience: Default::default(),
        name: "items".into(),
        param_type: WidgetParamType::Items,
        default_value: WidgetParameterValue::Items(vec![]),
        constraints: Some(WidgetParamConstraints {
            items_max_len: Some(2),
            item_label_max_bytes: Some(8),
            item_value_min: Some(0.0),
            item_value_max: Some(10.0),
            item_allowed_states: vec!["ok".into(), "warn".into()],
            ..Default::default()
        }),
    });

    let lease = scene.grant_lease("agent-v2", 60_000);
    let series_val = WidgetParameterValue::F32Series(vec![10.0, 25.5, 80.0]);
    let items_val = WidgetParameterValue::Items(vec![WidgetItem {
        label: "build".into(),
        value: Some(4.5),
        state: Some("ok".into()),
    }]);
    scene
        .publish_to_widget_for_lease(
            "gauge",
            HashMap::from([
                ("series".into(), series_val.clone()),
                ("items".into(), items_val.clone()),
            ]),
            "agent-v2",
            None,
            0,
            Some(clock.now_us() + 30_000_000),
            Some(lease),
        )
        .expect("valid v2 publish");
    scene.refresh_widget_current_params("gauge");
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["series"],
        series_val
    );
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["items"],
        items_val
    );

    // Partial republish preserves omitted v2 params.
    scene
        .publish_to_widget_for_lease(
            "gauge",
            HashMap::from([("label".into(), WidgetParameterValue::String("cpu".into()))]),
            "agent-v2",
            None,
            0,
            Some(clock.now_us() + 30_000_000),
            Some(lease),
        )
        .expect("partial publish");
    scene.refresh_widget_current_params("gauge");
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["series"],
        series_val
    );

    // Strict non-clamping rejection leaves prior values intact.
    let invalid_cases = [
        ("series", WidgetParameterValue::F32Series(vec![f32::NAN])),
        ("series", WidgetParameterValue::F32Series(vec![101.0])),
        (
            "series",
            WidgetParameterValue::F32Series(vec![1.0, 2.0, 3.0, 4.0, 5.0]),
        ),
        (
            "items",
            WidgetParameterValue::Items(vec![WidgetItem {
                label: "too-long-label".into(),
                value: None,
                state: Some("ok".into()),
            }]),
        ),
        (
            "items",
            WidgetParameterValue::Items(vec![WidgetItem {
                label: "a".into(),
                value: Some(1.0),
                state: Some("bogus".into()),
            }]),
        ),
    ];
    for (k, v) in invalid_cases {
        assert!(
            scene
                .publish_to_widget_for_lease(
                    "gauge",
                    HashMap::from([(k.into(), v)]),
                    "agent-v2",
                    None,
                    0,
                    None,
                    Some(lease),
                )
                .is_err(),
            "invalid {k} must be rejected without clamping"
        );
    }
    assert_eq!(
        scene.widget_registry.instances["gauge"].current_params["series"],
        series_val
    );

    // Restart handoff round-trip preserves v2 values and remaining expiry.
    let owners = std::collections::HashSet::from(["agent-v2".to_string()]);
    let blob = scene.handoff(&owners);
    clock.advance(5_000);
    let mut restored = SceneGraph::new_with_clock(1920.0, 1080.0, std::sync::Arc::new(clock));
    let rtab = restored.create_tab("Main", 0).unwrap();
    restored
        .widget_registry
        .register_definition(scene.widget_registry.definitions["gauge"].clone());
    restored.widget_registry.register_instance(WidgetInstance {
        id: SceneId::new(),
        widget_type_name: "gauge".into(),
        tab_id: rtab,
        geometry_override: None,
        contention_override: None,
        instance_name: "gauge".into(),
        current_params: HashMap::new(),
        auto_clear_ms: None,
    });
    assert!(restored.restore_handoff(&owners, blob));
    restored.refresh_widget_current_params("gauge");
    assert_eq!(
        restored.widget_registry.instances["gauge"].current_params["series"],
        series_val
    );
    assert_eq!(
        restored.widget_registry.instances["gauge"].current_params["items"],
        items_val
    );
}
