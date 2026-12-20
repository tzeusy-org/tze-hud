use super::*;

/// Scenario: Durable WidgetPublish with valid params receives WidgetPublishResult(accepted=true).
#[tokio::test]
async fn test_durable_widget_publish_receives_result() {
    let service = setup_widget_service().await;
    let scene_ref = service.state.lock().await.scene.clone();
    let clock = tze_hud_scene::TestClock::new(now_ms());
    {
        let mut scene = scene_ref.lock().await;
        let mut timed = SceneGraph::new_with_clock(800.0, 600.0, Arc::new(clock.clone()));
        timed.widget_registry = scene.widget_registry.clone();
        timed.tabs = scene.tabs.clone();
        timed.active_tab = scene.active_tab;
        *scene = timed;
        let def = scene.widget_registry.definitions.get_mut("gauge").unwrap();
        def.parameter_schema[0].constraints = Some(tze_hud_scene::WidgetParamConstraints {
            f32_min: Some(0.0),
            f32_max: Some(1.0),
            ..Default::default()
        });
        def.parameter_schema
            .push(tze_hud_scene::WidgetParameterDeclaration {
                audience: Default::default(),
                name: "color".into(),
                param_type: tze_hud_scene::WidgetParamType::Color,
                default_value: tze_hud_scene::WidgetParameterValue::Color(
                    tze_hud_scene::Rgba::WHITE,
                ),
                constraints: None,
            });
        def.parameter_schema
            .push(tze_hud_scene::WidgetParameterDeclaration {
                name: "ends_in_ms".into(),
                audience: Default::default(),
                param_type: tze_hud_scene::WidgetParamType::Deadline,
                default_value: tze_hud_scene::WidgetParameterValue::Deadline(
                    tze_hud_scene::WidgetDeadline::relative(0),
                ),
                constraints: None,
            });
        def.parameter_schema
            .push(tze_hud_scene::WidgetParameterDeclaration {
                name: "started_ms_ago".into(),
                audience: Default::default(),
                param_type: tze_hud_scene::WidgetParamType::Deadline,
                default_value: tze_hud_scene::WidgetParameterValue::Deadline(
                    tze_hud_scene::WidgetDeadline::relative(0),
                ),
                constraints: Some(tze_hud_scene::WidgetParamConstraints {
                    deadline_counts_up: true,
                    ..Default::default()
                }),
            });
        def.parameter_schema
            .push(tze_hud_scene::WidgetParameterDeclaration {
                name: "count".into(),
                audience: Default::default(),
                param_type: tze_hud_scene::WidgetParamType::F32,
                default_value: tze_hud_scene::WidgetParameterValue::F32(0.0),
                constraints: Some(tze_hud_scene::WidgetParamConstraints {
                    f32_min: Some(0.0),
                    f32_max: Some(12.0),
                    f32_integer: true,
                    ..Default::default()
                }),
            });
        for (name, audience) in [
            ("fill_color", tze_hud_scene::WidgetParamAudience::Owner),
            ("theme", tze_hud_scene::WidgetParamAudience::Owner),
            (
                "tooltip_visible",
                tze_hud_scene::WidgetParamAudience::Runtime,
            ),
        ] {
            def.parameter_schema
                .push(tze_hud_scene::WidgetParameterDeclaration {
                    name: name.into(),
                    audience,
                    param_type: tze_hud_scene::WidgetParamType::F32,
                    default_value: tze_hud_scene::WidgetParameterValue::F32(0.0),
                    constraints: None,
                });
        }
    }
    let (mut client, _handle) = serve_test(service).await;

    let (tx, init_msgs, mut stream) = handshake(&mut client, "widget-agent", "test-key").await;

    // Send a WidgetPublish for the durable "gauge" widget
    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".to_string(),
            params: vec![crate::proto::WidgetParameterValueProto {
                param_name: "level".to_string(),
                value: Some(crate::proto::widget_parameter_value_proto::Value::F32Value(
                    0.75,
                )),
            }],
            transition_ms: 0,
            key: String::new(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let result_msg = next_server_msg(&mut stream).await;
    match &result_msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert!(
                result.ok,
                "Durable widget publish must be accepted, got error: {}",
                result.code
            );
            assert!(result.code.is_empty(), "No error code on success");
            assert_eq!(result.seq, 2, "request_sequence must echo client sequence");
        }
        other => panic!("Expected WidgetPublishResult, got: {other:?}"),
    }

    use crate::proto::widget_parameter_value_proto::Value as Param;
    let before = {
        let scene = scene_ref.lock().await;
        (
            scene.version,
            scene.widget_registry.instances["gauge"]
                .current_params
                .clone(),
        )
    };
    let mut bad: Vec<_> = vec![
        ("level", Param::F32Value(-0.1), "0..1"),
        ("level", Param::F32Value(1.1), "0..1"),
        ("ends_in_ms", Param::DeadlineMs(-1), "deadline<=24h"),
        ("ends_in_ms", Param::DeadlineMs(86400001), "deadline<=24h"),
        ("ends_in_ms", Param::F32Value(1.5), "deadline<=24h"),
        (
            "ends_in_ms",
            Param::StringValue("300000".into()),
            "deadline<=24h",
        ),
        ("count", Param::F32Value(2.5), "must be an integer in 0..12"),
        ("started_ms_ago", Param::DeadlineMs(-1), "elapsed<=24h"),
        (
            "started_ms_ago",
            Param::DeadlineMs(86400001),
            "elapsed<=24h",
        ),
        ("started_ms_ago", Param::F32Value(1.5), "elapsed<=24h"),
        (
            "count",
            Param::F32Value(13.0),
            "must be an integer in 0..12",
        ),
        ("level", Param::F32Value(f32::NAN), "finite"),
        ("level", Param::F32Value(f32::INFINITY), "finite"),
        ("fill_color", Param::F32Value(0.5), "severity"),
        ("theme", Param::F32Value(0.5), "owner-set"),
        ("tooltip_visible", Param::F32Value(0.5), "runtime-set"),
    ]
    .into_iter()
    .map(|(name, value, hint)| (name, Some(value), hint))
    .collect();
    for channel in 0..4 {
        for value in [-0.1, 1.1, f32::NAN, f32::INFINITY] {
            let mut c = [0.5; 4];
            c[channel] = value;
            bad.push((
                "color",
                Some(Param::ColorValue(crate::proto::Rgba {
                    r: c[0],
                    g: c[1],
                    b: c[2],
                    a: c[3],
                })),
                "0..1",
            ));
        }
    }
    for (name, hint) in [
        ("fill_color", "owner-set"),
        ("theme", "owner-set"),
        ("tooltip_visible", "runtime-set"),
        ("level", "f32"),
        ("ends_in_ms", "deadline<=24h"),
    ] {
        bad.push((name, None, hint));
    }
    for (index, (param, value, hint)) in bad.into_iter().enumerate() {
        let sequence = 3 + index as u64;
        let mut params = vec![crate::proto::WidgetParameterValueProto {
            param_name: param.into(),
            value,
        }];
        params.push(if param == "level" {
            crate::proto::WidgetParameterValueProto {
                param_name: "color".into(),
                value: Some(Param::ColorValue(crate::proto::Rgba {
                    r: 0.2,
                    g: 0.3,
                    b: 0.4,
                    a: 1.0,
                })),
            }
        } else {
            crate::proto::WidgetParameterValueProto {
                param_name: "level".into(),
                value: Some(Param::F32Value(0.5)),
            }
        });
        tx.send(ClientMessage {
            sequence,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ClientPayload::Publish(Publish {
                surface: "widget:gauge".into(),
                transition_ms: 100,
                params,
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let message = next_server_msg(&mut stream).await;
        let Some(ServerPayload::RequestResult(result)) = message.payload else {
            panic!("request result")
        };
        assert!(!result.ok);
        assert_eq!(result.seq, sequence);
        assert_eq!(result.code, "WIDGET_PARAMETER_INVALID");
        assert!(
            result.hint.contains(param) && result.hint.contains(hint),
            "{}",
            result.hint
        );
        let scene = scene_ref.lock().await;
        assert_eq!(scene.version, before.0);
        assert_eq!(
            scene.widget_registry.instances["gauge"].current_params,
            before.1
        );
        let pubs = &scene.widget_registry.active_publishes["gauge"];
        assert_eq!(pubs.len(), 1);
        assert_eq!(pubs[0].transition_ms, 0);
        assert_eq!(
            pubs[0].params["level"],
            tze_hud_scene::WidgetParameterValue::F32(0.75)
        );
    }
    for (sequence, level) in [(40, 0.0), (41, 1.0)] {
        tx.send(ClientMessage {
            sequence,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ClientPayload::Publish(Publish {
                surface: "widget:gauge".into(),
                params: vec![
                    crate::proto::WidgetParameterValueProto {
                        param_name: "level".into(),
                        value: Some(Param::F32Value(level)),
                    },
                    crate::proto::WidgetParameterValueProto {
                        param_name: "color".into(),
                        value: Some(Param::ColorValue(crate::proto::Rgba {
                            r: 0.0,
                            g: 1.0,
                            b: 0.5,
                            a: 1.0,
                        })),
                    },
                ],
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let message = next_server_msg(&mut stream).await;
        assert!(matches!(message.payload, Some(ServerPayload::RequestResult(result)) if result.ok));
        assert_eq!(
            scene_ref.lock().await.widget_registry.instances["gauge"].current_params["level"],
            tze_hud_scene::WidgetParameterValue::F32(level)
        );
    }
    let origin = match &init_msgs[0].payload {
        Some(ServerPayload::SessionEstablished(e)) => bytes_to_scene_id(&e.session_id).unwrap(),
        other => panic!("expected establishment, got {other:?}"),
    };
    let held = request(
        &tx,
        &mut stream,
        42,
        ClientPayload::Hold(Hold {
            surface: "widget:gauge".into(),
            ttl_ms: 100,
        }),
    )
    .await;
    assert!(held.ok);
    assert_eq!(held.ttl_ms, 100);
    let finite_expiry = clock.now_us() + 100_000;
    {
        let scene = scene_ref.lock().await;
        let publication = &scene.widget_registry.active_publishes["gauge"][0];
        assert_eq!(publication.expires_at_wall_us, Some(finite_expiry));
        assert_eq!(publication.publication_origin, Some(origin));
    }
    let mut foreign = client.clone();
    let (foreign_tx, _, mut foreign_stream) =
        handshake(&mut foreign, "other-widget-agent", "test-key").await;
    let rejected = request(
        &foreign_tx,
        &mut foreign_stream,
        2,
        ClientPayload::Hold(Hold {
            surface: "widget:gauge".into(),
            ttl_ms: 0,
        }),
    )
    .await;
    assert_eq!(rejected.code, "NOT_HELD");
    assert_eq!(
        scene_ref.lock().await.widget_registry.active_publishes["gauge"][0].expires_at_wall_us,
        Some(finite_expiry)
    );
    let held = request(
        &tx,
        &mut stream,
        43,
        ClientPayload::Hold(Hold {
            surface: "widget:gauge".into(),
            ttl_ms: 0,
        }),
    )
    .await;
    assert!(held.ok);
    assert_eq!(held.ttl_ms, 0);
    {
        let mut scene = scene_ref.lock().await;
        clock.advance(60_000);
        assert_eq!(scene.drain_expired_widget_publications(), 0);
        let publication = &scene.widget_registry.active_publishes["gauge"][0];
        assert_eq!(publication.expires_at_wall_us, None);
        assert_eq!(publication.publication_origin, Some(origin));
    }
    assert!(
        request(
            &tx,
            &mut stream,
            44,
            ClientPayload::Clear(Clear {
                key: String::new(),
                surface: "widget:gauge".into()
            })
        )
        .await
        .ok
    );
    assert!(
        scene_ref
            .lock()
            .await
            .widget_registry
            .active_publishes
            .get("gauge")
            .is_none_or(Vec::is_empty)
    );
    // Relative countdown and TTL both begin at actual (late) presentation.
    let delayed = Publish {
        surface: "widget:gauge".into(),
        present_at_us: clock.now_us() + 10_000_000,
        ttl_ms: 20_000,
        params: vec![crate::proto::WidgetParameterValueProto {
            param_name: "ends_in_ms".into(),
            value: Some(Param::DeadlineMs(86_399_999)),
        }],
        ..Default::default()
    };
    assert!(
        request(
            &tx,
            &mut stream,
            45,
            ClientPayload::Publish(delayed.clone())
        )
        .await
        .ok
    );
    {
        let scene = scene_ref.lock().await;
        assert_eq!(scene.scheduled_publications.len(), 1);
        assert_eq!(scene.agent_holdings("widget-agent").widgets, 1);
        assert!(scene.widget_registry.active_for_widget("gauge").is_empty());
    }
    {
        let mut scene = scene_ref.lock().await;
        assert_eq!(scene.scheduled_publications[0].publisher.lease_id, None);
        scene.pause_widget_ttls();
        scene.suspend_all_leases(clock.now_millis());
    }
    clock.advance(15_000);
    {
        let mut scene = scene_ref.lock().await;
        assert!(
            scene.apply_due_publications().is_empty(),
            "unleased gRPC widget cannot snapshot during pause"
        );
        assert_eq!(scene.scheduled_publications.len(), 1);
        assert_eq!(scene.next_timed_content_wall_us(), None);
        assert!(scene.widget_registry.active_for_widget("gauge").is_empty());
    }
    clock.advance(45_000);
    {
        let mut scene = scene_ref.lock().await;
        scene.resume_all_leases(clock.now_millis());
        scene.resume_widget_ttls();
        assert!(scene.apply_due_publications()[0].result.is_ok());
        let record = &scene.widget_registry.active_for_widget("gauge")[0];
        let tze_hud_scene::WidgetParameterValue::Deadline(deadline) = &record.params["ends_in_ms"]
        else {
            panic!("deadline")
        };
        assert_eq!(deadline.at_wall_us, Some(clock.now_us() + 86_399_999_000));
        assert_eq!(record.expires_at_wall_us, Some(clock.now_us() + 20_000_000));
        assert_eq!(record.publication_origin, Some(origin));
        assert_eq!(record.ttl_paused_us, 0);
        assert!(scene.scheduled_publications.is_empty());
    }
    assert!(
        request(
            &tx,
            &mut stream,
            46,
            ClientPayload::Publish(Publish {
                present_at_us: clock.now_us() + 10_000_000,
                ..delayed
            })
        )
        .await
        .ok
    );
    assert!(
        request(
            &tx,
            &mut stream,
            47,
            ClientPayload::Clear(Clear {
                surface: "widget:gauge".into(),
                ..Default::default()
            })
        )
        .await
        .ok
    );
    assert!(scene_ref.lock().await.scheduled_publications.is_empty());
    for (index, ttl_ms) in [18_446_744_073_709_552, u64::MAX].into_iter().enumerate() {
        for (delayed_index, delayed) in [false, true].into_iter().enumerate() {
            let sequence = 100 + index as u64 * 10 + delayed_index as u64 * 3;
            assert!(
                request(
                    &tx,
                    &mut stream,
                    sequence,
                    ClientPayload::Publish(Publish {
                        surface: "widget:gauge".into(),
                        present_at_us: if delayed {
                            clock.now_us() + 1_000_000
                        } else {
                            0
                        },
                        params: vec![crate::proto::WidgetParameterValueProto {
                            param_name: "level".into(),
                            value: Some(Param::F32Value(0.75)),
                        }],
                        ..Default::default()
                    })
                )
                .await
                .ok
            );
            let hold_now = clock.now_us();
            let payload = ClientPayload::Hold(Hold {
                surface: "widget:gauge".into(),
                ttl_ms,
            });
            let result = request(&tx, &mut stream, sequence + 1, payload.clone()).await;
            assert!(result.ok, "large widget Hold: {result:?}");
            assert_eq!(result.ttl_ms, ttl_ms);
            assert_eq!(
                request(&tx, &mut stream, sequence + 1, payload).await,
                result
            );
            {
                let mut scene = scene_ref.lock().await;
                if delayed {
                    let tze_hud_scene::Publication::Widget {
                        ttl_us,
                        expires_at_wall_us,
                        ..
                    } = &scene.scheduled_publications[0].publication
                    else {
                        panic!("pending widget")
                    };
                    assert_eq!(*ttl_us, Some(u64::MAX - hold_now));
                    assert_eq!(*expires_at_wall_us, None);
                    clock.advance(2_000);
                    assert!(scene.apply_due_publications()[0].result.is_ok());
                }
                let record = &scene.widget_registry.active_for_widget("gauge")[0];
                assert_eq!(record.expires_at_wall_us, Some(u64::MAX));
                assert_eq!(record.publication_origin, Some(origin));
                clock.advance(1);
                assert_eq!(scene.drain_expired_widget_publications(), 0);
            }
            assert!(
                request(
                    &tx,
                    &mut stream,
                    sequence + 2,
                    ClientPayload::Clear(Clear {
                        surface: "widget:gauge".into(),
                        ..Default::default()
                    })
                )
                .await
                .ok
            );
        }
    }
    drop(tx);
}

/// Scenario: WidgetPublish with missing capability receives WIDGET_CAPABILITY_MISSING.
#[tokio::test]
async fn test_widget_publish_missing_capability_rejected() {
    let (mut client, _handle) = setup_widget_test().await;

    // Handshake WITHOUT publish_widget:gauge capability
    let (tx, _init_msgs, mut stream) =
        handshake(&mut client, "widget-no-cap-agent", "test-key").await;

    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".to_string(),
            params: vec![],
            transition_ms: 0,
            key: String::new(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let result_msg = next_server_msg(&mut stream).await;
    match &result_msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert!(!result.ok, "Expected rejection");
            assert_eq!(
                result.code, "NOT_ALLOWED",
                "Expected NOT_ALLOWED, got: {}",
                result.code
            );
            assert_eq!(result.seq, 2);
            assert!(result.hint.contains("widget:gauge"));
            assert!(result.hint.contains("operator"));
            assert!(result.hint.contains("allow"));
            assert!(result.hint.contains("reconnect"));
            assert!(result.hint.contains("fresh SessionInit"));
            assert!(result.hint.contains("retry"));
        }
        other => panic!("Expected WidgetPublishResult(rejected), got: {other:?}"),
    }

    drop(tx);
}

/// Scenario: wildcard publish_widget capability authorizes any widget publish.
#[tokio::test]
async fn test_widget_publish_wildcard_capability_allows_publish() {
    let (mut client, _handle) = setup_widget_test().await;

    let (tx, _init_msgs, mut stream) =
        handshake(&mut client, "widget-wildcard-agent", "test-key").await;

    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".to_string(),
            params: vec![],
            transition_ms: 0,
            key: String::new(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let result_msg = next_server_msg(&mut stream).await;
    match &result_msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert!(
                result.ok,
                "Expected wildcard capability to authorize publish"
            );
        }
        other => panic!("Expected WidgetPublishResult, got: {other:?}"),
    }

    // A widget wildcard must not accidentally grant global access.
    let denied = request(
        &tx,
        &mut stream,
        3,
        ClientPayload::Clear(Clear {
            surface: "zone:subtitle".into(),
            key: String::new(),
        }),
    )
    .await;
    assert!(!denied.ok);
    assert_eq!(denied.code, "NOT_ALLOWED");

    drop(tx);
}

/// Scenario: WidgetPublish targeting unknown widget receives WIDGET_NOT_FOUND.
#[tokio::test]
async fn test_widget_publish_not_found() {
    let (mut client, _handle) = setup_widget_test().await;

    let (tx, _init_msgs, mut stream) =
        handshake(&mut client, "widget-notfound-agent", "test-key").await;

    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:nonexistent".to_string(),
            params: vec![],
            transition_ms: 0,
            key: String::new(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let result_msg = next_server_msg(&mut stream).await;
    match &result_msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert!(!result.ok, "Expected rejection");
            assert_eq!(
                result.code, "WIDGET_NOT_FOUND",
                "Expected WIDGET_NOT_FOUND, got: {}",
                result.code
            );
            assert_eq!(result.seq, 2);
            assert!(result.hint.contains("nonexistent"), "{result:?}");
            assert!(
                result.hint.contains("Use a registered widget name"),
                "{result:?}"
            );
            assert!(result.hint.contains("resend Publish"), "{result:?}");
        }
        other => panic!("Expected WidgetPublishResult(WIDGET_NOT_FOUND), got: {other:?}"),
    }

    drop(tx);
}

/// Scenario: WidgetPublish with unknown parameter receives WIDGET_UNKNOWN_PARAMETER.
#[tokio::test]
async fn test_widget_publish_unknown_parameter() {
    let (mut client, _handle) = setup_widget_test().await;

    let (tx, _init_msgs, mut stream) =
        handshake(&mut client, "widget-badparam-agent", "test-key").await;

    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".to_string(),
            params: vec![crate::proto::WidgetParameterValueProto {
                param_name: "bogus_param".to_string(),
                value: Some(crate::proto::widget_parameter_value_proto::Value::F32Value(
                    0.5,
                )),
            }],
            transition_ms: 0,
            key: String::new(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let result_msg = next_server_msg(&mut stream).await;
    match &result_msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert!(!result.ok, "Expected rejection");
            assert_eq!(
                result.code, "WIDGET_PARAMETER_INVALID",
                "Expected WIDGET_PARAMETER_INVALID, got: {}",
                result.code
            );
            assert_eq!(result.seq, 2);
            assert!(result.hint.contains("bogus_param"), "{result:?}");
            assert!(result.hint.contains("widget definition"), "{result:?}");
            assert!(result.hint.contains("resend Publish"), "{result:?}");
        }
        other => {
            panic!("Expected WidgetPublishResult(WIDGET_UNKNOWN_PARAMETER), got: {other:?}")
        }
    }

    // Follow the correction on the same outbound channel and permission set.
    tx.send(ClientMessage {
        sequence: 3,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".to_string(),
            params: vec![crate::proto::WidgetParameterValueProto {
                param_name: "level".to_string(),
                value: Some(crate::proto::widget_parameter_value_proto::Value::F32Value(
                    0.5,
                )),
            }],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    match next_server_msg(&mut stream).await.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert!(result.ok, "{result:?}");
            assert_eq!(result.seq, 3);
            assert!(result.code.is_empty());
            assert!(result.hint.is_empty());
        }
        other => panic!("Expected corrected widget Publish result, got: {other:?}"),
    }
    drop(tx);
}

/// Scenario: repeated durable WidgetPublish requests to the same widget are
/// unambiguously correlated by request_sequence.
#[tokio::test]
async fn test_durable_widget_publish_repeated_requests_are_correlated() {
    let (mut client, _handle) = setup_widget_test().await;

    let (tx, _init_msgs, mut stream) =
        handshake(&mut client, "widget-correlation-agent", "test-key").await;

    for (sequence, level) in [(2u64, 0.25f32), (3u64, 0.75f32)] {
        tx.send(ClientMessage {
            sequence,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ClientPayload::Publish(Publish {
                surface: "widget:gauge".to_string(),
                params: vec![crate::proto::WidgetParameterValueProto {
                    param_name: "level".to_string(),
                    value: Some(crate::proto::widget_parameter_value_proto::Value::F32Value(
                        level,
                    )),
                }],
                transition_ms: 0,
                key: String::new(),
                ..Default::default()
            })),
        })
        .await
        .unwrap();

        let result_msg = next_server_msg(&mut stream).await;
        match &result_msg.payload {
            Some(ServerPayload::RequestResult(result)) => {
                assert_eq!(result.seq, sequence);
                assert!(result.ok, "expected durable publish to be accepted");
                assert!(result.code.is_empty());
                assert!(result.hint.is_empty());
            }
            other => panic!("Expected WidgetPublishResult, got: {other:?}"),
        }
    }

    drop(tx);
}

/// Scenario: Ephemeral WidgetPublish is fire-and-forget (no WidgetPublishResult).
#[tokio::test]
async fn test_ephemeral_widget_no_publish_result() {
    use tze_hud_scene::types::{
        ContentionPolicy, GeometryPolicy, RenderingPolicy, WidgetDefinition, WidgetInstance,
        WidgetParamType, WidgetParameterDeclaration, WidgetParameterValue,
    };

    let scene = SceneGraph::new(800.0, 600.0);
    let service = HudSessionImpl::new(scene, "test-key");
    {
        let st = service.state.lock().await;
        let mut s = st.scene.lock().await;

        // Register an EPHEMERAL widget type
        s.widget_registry.register_definition(WidgetDefinition {
            id: "live-bar".to_string(),
            name: "LiveBar".to_string(),
            description: "Ephemeral bar widget".to_string(),
            parameter_schema: vec![WidgetParameterDeclaration {
                audience: Default::default(),
                name: "value".to_string(),
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: None,
            }],
            layers: vec![],
            gpu_layers: Vec::new(),
            view_box: None,
            default_geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.0,
                y_pct: 0.8,
                width_pct: 1.0,
                height_pct: 0.05,
            },
            default_rendering_policy: RenderingPolicy::default(),
            default_contention_policy: ContentionPolicy::LatestWins,
            max_publishers: WidgetDefinition::default_max_publishers(),
            ephemeral: true, // ephemeral!
            hover_behavior: None,
        });

        let tab_id = s.create_tab("main", 0).unwrap();
        s.widget_registry.register_instance(WidgetInstance {
            id: SceneId::new(),
            widget_type_name: "live-bar".to_string(),
            tab_id,
            geometry_override: None,
            contention_override: None,
            instance_name: "live-bar".to_string(),
            current_params: std::collections::HashMap::new(),
            auto_clear_ms: None,
        });
    }

    let (mut client, handle) = serve_test(service).await;

    let (tx, _init_msgs, mut stream) =
        handshake(&mut client, "ephemeral-widget-agent", "test-key").await;

    // Publish to ephemeral widget
    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:live-bar".to_string(),
            params: vec![crate::proto::WidgetParameterValueProto {
                param_name: "value".to_string(),
                value: Some(crate::proto::widget_parameter_value_proto::Value::F32Value(
                    0.9,
                )),
            }],
            transition_ms: 0,
            key: String::new(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    // Send a heartbeat — the next response should be the echo (no WidgetPublishResult)
    tx.send(ClientMessage {
        sequence: 3,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Heartbeat(Heartbeat {
            timestamp_mono_us: 77777,
        })),
    })
    .await
    .unwrap();

    let next_msg = stream.next().await.unwrap().unwrap();
    match &next_msg.payload {
        Some(ServerPayload::RequestResult(_)) => {
            panic!("Ephemeral widget publish must NOT produce a WidgetPublishResult")
        }
        Some(ServerPayload::Heartbeat(hb)) => {
            assert_eq!(hb.timestamp_mono_us, 77777, "expected heartbeat echo");
        }
        other => panic!("Expected Heartbeat echo, got: {other:?}"),
    }

    drop(handle);
}

/// hud-ljhku.13 R13.4 S1: while the Windows animation preference is off
/// (`widget_registry.reduce_motion`), a gRPC publish's explicit
/// `transition_ms` snaps to 0; with it on the value is kept.
#[tokio::test]
async fn grpc_transition_ms_snaps_to_zero_while_os_reduces_motion() {
    use crate::proto::widget_parameter_value_proto::Value as Param;
    let service = setup_widget_service().await;
    let scene_ref = service.state.lock().await.scene.clone();
    let (mut client, _handle) = serve_test(service).await;
    let (tx, _init, mut stream) = handshake(&mut client, "widget-agent", "test-key").await;
    for (sequence, reduce_motion, level, expected) in
        [(2u64, true, 0.25f32, 0u32), (3, false, 0.5, 150)]
    {
        scene_ref.lock().await.widget_registry.reduce_motion = reduce_motion;
        tx.send(ClientMessage {
            sequence,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ClientPayload::Publish(Publish {
                surface: "widget:gauge".into(),
                transition_ms: 150,
                params: vec![crate::proto::WidgetParameterValueProto {
                    param_name: "level".into(),
                    value: Some(Param::F32Value(level)),
                }],
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let Some(ServerPayload::RequestResult(result)) = next_server_msg(&mut stream).await.payload
        else {
            panic!("request result")
        };
        assert!(result.ok, "{}", result.code);
        let scene = scene_ref.lock().await;
        let pubs = &scene.widget_registry.active_publishes["gauge"];
        assert_eq!(pubs.last().unwrap().transition_ms, expected);
    }
}

#[tokio::test]
async fn grpc_widget_v2_series_and_items_round_trip_and_invalid_rejection() {
    use crate::proto::widget_parameter_value_proto::Value as Param;
    use crate::proto::{
        F32SeriesProto, WidgetItemProto, WidgetItemsProto, WidgetParameterValueProto,
    };
    use tze_hud_scene::{
        WidgetItem, WidgetParamConstraints, WidgetParamType, WidgetParameterDeclaration,
        WidgetParameterValue,
    };

    let service = setup_widget_service().await;
    let scene_ref = service.state.lock().await.scene.clone();
    {
        let mut s = scene_ref.lock().await;
        let def = s.widget_registry.definitions.get_mut("gauge").unwrap();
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
                item_label_max_bytes: Some(12),
                item_allowed_states: vec!["ok".into(), "warn".into()],
                ..Default::default()
            }),
        });
    }
    let (mut client, _handle) = serve_test(service).await;
    let (tx, _init, mut stream) = handshake(&mut client, "widget-agent", "test-key").await;

    // Valid f32_series + items publish.
    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".into(),
            params: vec![
                WidgetParameterValueProto {
                    param_name: "series".into(),
                    value: Some(Param::F32SeriesValue(F32SeriesProto {
                        values: vec![1.0, 25.5, 99.0],
                    })),
                },
                WidgetParameterValueProto {
                    param_name: "items".into(),
                    value: Some(Param::ItemsValue(WidgetItemsProto {
                        items: vec![WidgetItemProto {
                            label: "build".into(),
                            value: Some(3.0),
                            state: Some("ok".into()),
                        }],
                    })),
                },
            ],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let Some(ServerPayload::RequestResult(res)) = next_server_msg(&mut stream).await.payload else {
        panic!("expected RequestResult");
    };
    assert!(
        res.ok,
        "valid v2 gRPC publish failed: {} {}",
        res.code, res.hint
    );
    {
        let s = scene_ref.lock().await;
        let inst = &s.widget_registry.instances["gauge"];
        assert_eq!(
            inst.current_params["series"],
            WidgetParameterValue::F32Series(vec![1.0, 25.5, 99.0])
        );
        assert_eq!(
            inst.current_params["items"],
            WidgetParameterValue::Items(vec![WidgetItem {
                label: "build".into(),
                value: Some(3.0),
                state: Some("ok".into()),
            }])
        );
    }

    // Invalid NaN series must fail with WIDGET_PARAMETER_INVALID and preserve prior params.
    tx.send(ClientMessage {
        sequence: 3,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "widget:gauge".into(),
            params: vec![WidgetParameterValueProto {
                param_name: "series".into(),
                value: Some(Param::F32SeriesValue(F32SeriesProto {
                    values: vec![f32::NAN],
                })),
            }],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let Some(ServerPayload::RequestResult(err_res)) = next_server_msg(&mut stream).await.payload
    else {
        panic!("expected RequestResult");
    };
    assert!(!err_res.ok);
    assert_eq!(err_res.code, "WIDGET_PARAMETER_INVALID");

    // Invalid items (oversized label & disallowed state) must also fail with WIDGET_PARAMETER_INVALID.
    for (seq, item) in [
        (
            4u64,
            WidgetItemProto {
                label: "way-too-long-label-for-12b".into(),
                value: None,
                state: Some("ok".into()),
            },
        ),
        (
            5u64,
            WidgetItemProto {
                label: "ok".into(),
                value: None,
                state: Some("bogus".into()),
            },
        ),
    ] {
        tx.send(ClientMessage {
            sequence: seq,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ClientPayload::Publish(Publish {
                surface: "widget:gauge".into(),
                params: vec![WidgetParameterValueProto {
                    param_name: "items".into(),
                    value: Some(Param::ItemsValue(WidgetItemsProto { items: vec![item] })),
                }],
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let Some(ServerPayload::RequestResult(r)) = next_server_msg(&mut stream).await.payload
        else {
            panic!("expected RequestResult");
        };
        assert!(!r.ok);
        assert_eq!(r.code, "WIDGET_PARAMETER_INVALID");
    }
}
