use super::*;

#[tokio::test]
async fn notification_progress_and_copy_admission() {
    use crate::proto::{NotificationActionProto, NotificationPayload, ZoneContent, zone_content};
    let (mut client, server, state) =
        setup_test_with_state_and_render_wake(Default::default()).await;
    let scene = state.lock().await.scene.clone();
    scene.lock().await.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
    let (tx, _, mut stream) = handshake(&mut client, "card-publisher", "test-key").await;
    let progress_hint = "notification.progress must be a number in 0..1";
    let copy_hint = "action copy must contain 1 to 2048 UTF-8 bytes";
    let nul_hint = "action copy cannot contain NUL";
    let target_hint = "action needs one of callback_id, url, copy or reply";
    let cases = [
        (Some(-0.01), None, "", "", Some(progress_hint)),
        (Some(1.01), None, "", "", Some(progress_hint)),
        (Some(f32::NAN), None, "", "", Some(progress_hint)),
        (Some(f32::INFINITY), None, "", "", Some(progress_hint)),
        (None, Some(String::new()), "", "", Some(copy_hint)),
        (None, Some("é".repeat(1025)), "", "", Some(copy_hint)),
        (None, Some("\0job".into()), "", "", Some(nul_hint)),
        (None, Some("job\0suffix".into()), "", "", Some(nul_hint)),
        (None, Some("job".into()), "go", "", Some(target_hint)),
        (
            None,
            Some("job".into()),
            "",
            "https://example.com/",
            Some(target_hint),
        ),
        (Some(0.0), Some("é".repeat(1024)), "", "", None),
        (
            Some(1.0),
            Some("cargo test -p example\n会社 — café".into()),
            "",
            "",
            None,
        ),
    ];
    let mut sequence = 2;
    for delay in [0, 1_000_000] {
        for (progress, copy, callback_id, url, hint) in &cases {
            let before = {
                let scene = scene.lock().await;
                (scene.version, scene.scheduled_publications.len())
            };
            let result = request(
                &tx,
                &mut stream,
                sequence,
                ClientPayload::Publish(Publish {
                    surface: "zone:notification-area".into(),
                    key: "progress".into(),
                    content: Some(ZoneContent {
                        payload: Some(zone_content::Payload::Notification(NotificationPayload {
                            text: "Deploy".into(),
                            progress: *progress,
                            actions: vec![NotificationActionProto {
                                label: "Action".into(),
                                copy: copy.clone(),
                                reply: None,
                                callback_id: (*callback_id).into(),
                                url: (*url).into(),
                            }],
                            ..Default::default()
                        })),
                    }),
                    present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                    ..Default::default()
                }),
            )
            .await;
            let scene = scene.lock().await;
            if let Some(hint) = hint {
                assert_eq!(
                    (result.ok, result.code.as_str()),
                    (false, "INVALID_ARGUMENT")
                );
                assert_eq!(
                    result.hint,
                    super::verbs::fail(sequence, "INVALID_ARGUMENT", *hint).hint
                );
                assert_eq!((scene.version, scene.scheduled_publications.len()), before);
            } else {
                assert!(result.ok, "{result:?}");
                let content = if delay == 0 {
                    &scene.zone_registry.active_for_zone("notification-area")[0].content
                } else {
                    let tze_hud_scene::Publication::Zone { content, .. } =
                        &scene.scheduled_publications.last().unwrap().publication
                    else {
                        panic!("expected a scheduled zone publication");
                    };
                    content
                };
                let tze_hud_scene::ZoneContent::Notification(card) = content else {
                    panic!("expected a notification");
                };
                assert_eq!(card.progress, *progress);
                assert_eq!(card.actions[0].copy, *copy);
                assert_eq!(card.actions[0].callback_id, None);
            }
            sequence += 1;
        }
    }
    drop(server);
}

#[tokio::test]
async fn notification_reply_admission() {
    use crate::proto::{NotificationActionProto, NotificationPayload, ZoneContent, zone_content};
    let (mut client, _server, state) =
        setup_test_with_state_and_render_wake(Default::default()).await;
    let scene = state.lock().await.scene.clone();
    scene.lock().await.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
    let (tx, _, mut stream) = handshake(&mut client, "card-publisher", "test-key").await;
    let reply = |callback: &str| NotificationActionProto {
        label: "Other…".into(),
        reply: Some(callback.into()),
        ..Default::default()
    };
    let cases = [
        (
            vec![NotificationActionProto {
                callback_id: "approve".into(),
                ..reply("other")
            }],
            Some("action needs one of callback_id, url, copy or reply"),
        ),
        (
            vec![reply("first"), reply("second")],
            Some("notification allows at most one reply action"),
        ),
        (
            vec![reply("")],
            Some("action reply needs a non-empty callback ID"),
        ),
        (
            vec![NotificationActionProto {
                label: String::new(),
                ..reply("other")
            }],
            Some("reply action needs a label"),
        ),
        (vec![reply("other")], None),
    ];
    let mut sequence = 2;
    for delay in [0, 60_000_000] {
        for (actions, hint) in &cases {
            let before = {
                let scene = scene.lock().await;
                (scene.version, scene.scheduled_publications.len())
            };
            let result = request(
                &tx,
                &mut stream,
                sequence,
                ClientPayload::Publish(Publish {
                    surface: "zone:notification-area".into(),
                    content: Some(ZoneContent {
                        payload: Some(zone_content::Payload::Notification(NotificationPayload {
                            text: "Which database?".into(),
                            actions: actions.clone(),
                            ..Default::default()
                        })),
                    }),
                    present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                    ..Default::default()
                }),
            )
            .await;
            let scene = scene.lock().await;
            if let Some(hint) = hint {
                assert_eq!(
                    (result.ok, result.code.as_str()),
                    (false, "INVALID_ARGUMENT")
                );
                assert_eq!(
                    result.hint,
                    super::verbs::fail(sequence, "INVALID_ARGUMENT", *hint).hint
                );
                assert_eq!((scene.version, scene.scheduled_publications.len()), before);
            } else {
                assert!(result.ok, "{result:?}");
                let content = if delay == 0 {
                    &scene
                        .zone_registry
                        .active_for_zone("notification-area")
                        .last()
                        .unwrap()
                        .content
                } else {
                    let tze_hud_scene::Publication::Zone { content, .. } =
                        &scene.scheduled_publications.last().unwrap().publication
                    else {
                        panic!("expected a scheduled zone publication");
                    };
                    content
                };
                let tze_hud_scene::ZoneContent::Notification(card) = content else {
                    panic!("expected a notification");
                };
                assert_eq!(card.actions[0].reply.as_deref(), Some("other"));
                assert_eq!(card.actions[0].callback_id, None);
            }
            sequence += 1;
        }
    }
}

#[tokio::test]
async fn test_zone_publish_result() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tze_hud_scene::types::MAX_NOTIFICATION_ACTIONS;
    let wakes = Arc::new(AtomicUsize::new(0));
    let observed = wakes.clone();
    let (mut client, server, state) = setup_test_with_state_and_render_wake(
        tze_hud_scene::render_wake::RenderWakeNotifier::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .await;
    let scene = state.lock().await.scene.clone();
    scene.lock().await.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
    let (tx, _init_messages, mut stream) =
        handshake(&mut client, "zone-publisher", "test-key").await;

    // Send a ZonePublish — expect ZonePublishResult correlated by client sequence
    let client_seq: u64 = 2;
    tx.send(ClientMessage {
        sequence: client_seq,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "zone:status".to_string(),
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::StreamText(
                    "hello zone".to_string(),
                )),
            }),
            ttl_ms: 0,
            key: String::new(),
            breakpoints: Vec::new(),
            present_at_us: 0,
            expires_at_us: 0,
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let msg = stream.next().await.unwrap().unwrap();
    match &msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            // request_sequence must echo the client envelope sequence
            assert_eq!(
                result.seq, client_seq,
                "ZonePublishResult.request_sequence must correlate with client ZonePublish sequence"
            );
            // Zone "status" doesn't exist in the default scene graph so it
            // will be rejected; we just verify the sequence correlation and
            // that error_code is populated on rejection.
            if !result.ok {
                assert!(
                    !result.code.is_empty(),
                    "rejected result must carry an error_code"
                );
            }
        }
        other => panic!("Expected ZonePublishResult, got: {other:?}"),
    }

    // A notification with no title and no body would render an empty card.
    tx.send(ClientMessage {
        sequence: 3,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "zone:notification-area".to_string(),
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::Notification(
                    Default::default(),
                )),
            }),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    match stream.next().await.unwrap().unwrap().payload {
        Some(ServerPayload::RequestResult(r)) => {
            assert_eq!(
                (r.seq, r.ok, r.code.as_str()),
                (3, false, "INVALID_ARGUMENT")
            );
            assert!(r.hint.contains("title or body"), "{}", r.hint);
        }
        other => panic!("Expected RequestResult, got: {other:?}"),
    }

    let (other_tx, _, mut other_stream) =
        handshake(&mut client, "other-publisher", "test-key").await;
    let foreign = request(
        &other_tx,
        &mut other_stream,
        2,
        ClientPayload::Publish(Publish {
            surface: "zone:subtitle".into(),
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::StreamText(
                    "other holding".into(),
                )),
            }),
            ..Default::default()
        }),
    )
    .await;
    assert!(foreign.ok, "{foreign:?}");
    // Seeding a full stack legitimately queues displaced receipts, so the
    // snapshot captures queued input: a rejected publish must not add any.
    let snapshot = |scene: &SceneGraph| {
        (
            format!("{:?}", scene.pending_actions),
            serde_json::to_value(scene).unwrap(),
            scene
                .scheduled_publications
                .iter()
                .map(|s| (s.present_at_wall_us, s.id))
                .collect::<Vec<_>>(),
            scene.next_timed_content_wall_us(),
        )
    };
    let mut seq = 4;
    // Both unset legacy target strings plus absent copy leave no gRPC target.
    for delay in [0, 1_000_000] {
        let sequence = seq;
        seq += 1;
        let before = snapshot(&*scene.lock().await);
        let result = request(
            &tx,
            &mut stream,
            sequence,
            ClientPayload::Publish(Publish {
                surface: "zone:notification-area".into(),
                content: Some(crate::proto::ZoneContent {
                    payload: Some(crate::proto::zone_content::Payload::Notification(
                        crate::proto::NotificationPayload {
                            text: "No target".into(),
                            actions: vec![crate::proto::NotificationActionProto {
                                label: "Open".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                    )),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert!(!result.ok, "empty target must reject: {result:?}");
        assert_eq!(result.code, "INVALID_ARGUMENT");
        assert_eq!(
            result.hint,
            super::verbs::fail(
                sequence,
                "INVALID_ARGUMENT",
                "action needs one of callback_id, url, copy or reply"
            )
            .hint
        );
        assert_eq!(snapshot(&*scene.lock().await), before);
    }
    for delay_us in [0, 1_000_000] {
        let publish = |count| {
            ClientPayload::Publish(Publish {
                surface: "zone:notification-area".into(),
                content: Some(crate::proto::ZoneContent {
                    payload: Some(crate::proto::zone_content::Payload::Notification(
                        crate::proto::NotificationPayload {
                            text: "Choose".into(),
                            actions: (0..count)
                                .map(|i| crate::proto::NotificationActionProto {
                                    copy: None,
                                    reply: None,
                                    label: format!("Option {i}"),
                                    callback_id: if i % 2 == 0 {
                                        format!("answer-{i}")
                                    } else {
                                        String::new()
                                    },
                                    url: if i % 2 == 1 {
                                        format!("https://example.com/{i}")
                                    } else {
                                        String::new()
                                    },
                                })
                                .collect(),
                            ..Default::default()
                        },
                    )),
                }),
                present_at_us: if delay_us == 0 {
                    0
                } else {
                    now_wall_us() + delay_us
                },
                ..Default::default()
            })
        };
        // Reject before the caller's first publication, then with own/other state present.
        for seeded in [false, true] {
            if seeded {
                for count in [MAX_NOTIFICATION_ACTIONS - 1, MAX_NOTIFICATION_ACTIONS] {
                    let result = request(&tx, &mut stream, seq, publish(count)).await;
                    assert_eq!(result.seq, seq);
                    assert!(result.ok, "{result:?}");
                    seq += 1;
                    let scene = scene.lock().await;
                    let content = if delay_us == 0 {
                        &scene.zone_registry.active_publishes["notification-area"]
                            .last()
                            .unwrap()
                            .content
                    } else {
                        match &scene.scheduled_publications.last().unwrap().publication {
                            tze_hud_scene::Publication::Zone { content, .. } => content,
                            _ => panic!("expected zone publication"),
                        }
                    };
                    match content {
                        tze_hud_scene::types::ZoneContent::Notification(n) => {
                            assert_eq!(n.actions.len(), count)
                        }
                        _ => panic!("expected notification"),
                    }
                }
            }
            let before = snapshot(&*scene.lock().await);
            let wake_count = wakes.load(Ordering::Relaxed);
            for _ in 0..2 {
                let result =
                    request(&tx, &mut stream, seq, publish(MAX_NOTIFICATION_ACTIONS + 1)).await;
                assert_eq!(
                    (result.seq, result.ok, result.code.as_str()),
                    (seq, false, "INVALID_ARGUMENT")
                );
                assert_eq!(
                    result.hint,
                    super::verbs::fail(
                        seq,
                        "INVALID_ARGUMENT",
                        format!("notification allows at most {MAX_NOTIFICATION_ACTIONS} actions"),
                    )
                    .hint
                );
                seq += 1;
                assert_eq!(snapshot(&*scene.lock().await), before);
                assert_eq!(wakes.load(Ordering::Relaxed), wake_count);
            }
        }
        let result = request(&tx, &mut stream, seq, publish(0)).await;
        assert_eq!(result.seq, seq);
        assert!(result.ok, "valid publish after rejection: {result:?}");
        seq += 1;
    }

    // Real tonic admission and scheduling share the scene target/URL validator.
    let prefix = "https://example.com/";
    let boundary = format!("{prefix}{}", "a".repeat(2048 - prefix.len()));
    let unicode_boundary = format!("{prefix}{}", "é".repeat((2048 - prefix.len()) / 2));
    let mut cases: Vec<(String, String, Option<&str>)> = vec![
        (
            "go".into(),
            "https://example.com/".into(),
            Some("action needs one of callback_id, url, copy or reply"),
        ),
        (
            "".into(),
            "".into(),
            Some("action needs one of callback_id, url, copy or reply"),
        ),
        ("legacy".into(), "".into(), None),
        ("".into(), boundary.clone(), None),
        ("".into(), unicode_boundary.clone(), None),
        ("".into(), "https://éxample.com/a\"b".into(), None),
    ];
    for url in [
        "http://example.com/".into(),
        "file:///a".into(),
        "javascript:alert(1)".into(),
        "/relative".into(),
        "https://".into(),
        "https://[bad]/".into(),
        format!("{boundary}a"),
        format!("{unicode_boundary}é"),
    ] {
        cases.push(("".into(), url, Some("action url must be https")));
    }
    for delay in [0, 1_000_000] {
        for (callback_id, url, hint) in &cases {
            let before = snapshot(&*scene.lock().await);
            let wake_count = wakes.load(Ordering::Relaxed);
            let result = request(
                &tx,
                &mut stream,
                seq,
                ClientPayload::Publish(Publish {
                    surface: "zone:notification-area".into(),
                    content: Some(crate::proto::ZoneContent {
                        payload: Some(crate::proto::zone_content::Payload::Notification(
                            crate::proto::NotificationPayload {
                                text: "Targets".into(),
                                actions: vec![
                                    crate::proto::NotificationActionProto {
                                        copy: None,
                                        reply: None,
                                        label: "Legacy".into(),
                                        callback_id: "legacy".into(),
                                        url: String::new(),
                                    },
                                    // Blank labels on gRPC retain their existing semantics.
                                    crate::proto::NotificationActionProto {
                                        copy: None,
                                        reply: None,
                                        label: String::new(),
                                        callback_id: callback_id.clone(),
                                        url: url.clone(),
                                    },
                                ],
                                ..Default::default()
                            },
                        )),
                    }),
                    present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                    ..Default::default()
                }),
            )
            .await;
            assert_eq!(result.seq, seq);
            if let Some(hint) = hint {
                assert!(!result.ok, "{result:?}");
                assert_eq!(result.code, "INVALID_ARGUMENT");
                assert_eq!(
                    result.hint,
                    super::verbs::fail(seq, "INVALID_ARGUMENT", *hint).hint
                );
                assert_eq!(snapshot(&*scene.lock().await), before);
                assert_eq!(wakes.load(Ordering::Relaxed), wake_count);
            } else {
                assert!(result.ok, "{result:?}");
                let scene = scene.lock().await;
                let content = if delay == 0 {
                    &scene
                        .zone_registry
                        .active_for_zone("notification-area")
                        .last()
                        .unwrap()
                        .content
                } else {
                    match &scene.scheduled_publications.last().unwrap().publication {
                        tze_hud_scene::Publication::Zone { content, .. } => content,
                        _ => panic!("publish"),
                    }
                };
                let tze_hud_scene::ZoneContent::Notification(n) = content else {
                    panic!("notification")
                };
                assert_eq!(
                    n.actions[1].url.as_deref(),
                    (!url.is_empty()).then_some(url.as_str())
                );
                if url == "https://éxample.com/a\"b" {
                    assert_eq!(
                        n.actions[1].encoded_url().unwrap(),
                        "https://xn--xample-9ua.com/a%22b"
                    );
                }
                if url == &unicode_boundary {
                    assert_eq!(
                        n.actions[1].encoded_url().unwrap(),
                        format!("{prefix}{}", "%C3%A9".repeat((2048 - prefix.len()) / 2))
                    );
                }
            }
            seq += 1;
        }
    }

    scene
        .lock()
        .await
        .zone_registry
        .zones
        .get_mut("notification-area")
        .unwrap()
        .ephemeral = false;
    let keyed = |key: String, delay: u64| {
        ClientPayload::Publish(Publish {
            surface: "zone:notification-area".into(),
            key,
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::Notification(
                    crate::proto::NotificationPayload {
                        text: "keyed".into(),
                        ..Default::default()
                    },
                )),
            }),
            present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
            ..Default::default()
        })
    };
    for key in [
        "x".repeat(256),
        "é".repeat(128),
        "A".into(),
        "a".into(),
        " ".into(),
        "é".into(),
        "e\u{301}".into(),
    ] {
        assert!(
            request(
                &tx,
                &mut stream,
                seq,
                ClientPayload::Clear(Clear {
                    surface: "zone:notification-area".into(),
                    key: String::new()
                })
            )
            .await
            .ok
        );
        seq += 1;
        for _ in 0..2 {
            assert!(
                request(&tx, &mut stream, seq, keyed(key.clone(), 0))
                    .await
                    .ok
            );
            seq += 1;
        }
        let current = scene.lock().await;
        let own: Vec<_> = current
            .zone_registry
            .active_for_zone("notification-area")
            .iter()
            .filter(|r| r.publisher_namespace == "zone-publisher")
            .collect();
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].merge_key.as_ref(), Some(&key));
    }
    for key in ["x".repeat(257), format!("{}x", "é".repeat(128))] {
        let before = {
            let scene = scene.lock().await;
            (
                scene.zone_registry.active_publishes.clone(),
                scene.scheduled_publications.len(),
            )
        };
        for delay in [0, 60_000_000] {
            let result = request(&tx, &mut stream, seq, keyed(key.clone(), delay)).await;
            seq += 1;
            assert_eq!(result.code, "INVALID_ARGUMENT");
        }
        let result = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Clear(Clear {
                surface: "zone:notification-area".into(),
                key,
            }),
        )
        .await;
        seq += 1;
        assert_eq!(result.code, "INVALID_ARGUMENT");
        let scene = scene.lock().await;
        assert_eq!(
            (
                scene.zone_registry.active_publishes.clone(),
                scene.scheduled_publications.len()
            ),
            before
        );
    }

    // The same wire key belongs independently to each authenticated session.
    assert!(
        request(&other_tx, &mut other_stream, 3, keyed("shared".into(), 0))
            .await
            .ok
    );
    for key in ["shared", "sibling"] {
        assert!(
            request(&tx, &mut stream, seq, keyed(key.into(), 0))
                .await
                .ok
        );
        seq += 1;
    }
    let foreign = scene
        .lock()
        .await
        .zone_registry
        .active_for_zone("notification-area")
        .iter()
        .find(|record| record.publisher_namespace == "other-publisher")
        .unwrap()
        .clone();
    assert!(
        request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Clear(Clear {
                surface: "zone:notification-area".into(),
                key: "shared".into(),
            })
        )
        .await
        .ok
    );
    {
        let scene = scene.lock().await;
        let records = scene.zone_registry.active_for_zone("notification-area");
        assert!(
            records.contains(&foreign),
            "selective clear leaves the foreign same-key record unchanged"
        );
        assert!(
            !records
                .iter()
                .any(|record| record.publisher_namespace == "zone-publisher"
                    && record.merge_key.as_deref() == Some("shared"))
        );
        assert!(
            records
                .iter()
                .any(|record| record.publisher_namespace == "zone-publisher"
                    && record.merge_key.as_deref() == Some("sibling"))
        );
    }
    server.abort();
}

// ─── Zone publish acknowledgement ────────────────────────────────────────────

/// Scenario: Ephemeral zone publish is fire-and-forget — no ZonePublishResult.
/// WHEN agent publishes to an ephemeral zone (zone.ephemeral=true)
/// THEN runtime does NOT send a ZonePublishResult
#[tokio::test]
async fn test_ephemeral_zone_no_publish_result() {
    use tze_hud_scene::types::{
        ContentionPolicy, GeometryPolicy, LayerAttachment, RenderingPolicy, ZoneDefinition,
        ZoneMediaType,
    };
    let scene = SceneGraph::new(800.0, 600.0);
    let service = HudSessionImpl::new(scene, "test-key");

    // Register an ephemeral zone in the scene
    {
        let st = service.state.lock().await;
        st.scene
            .lock()
            .await
            .zone_registry
            .register(ZoneDefinition {
                id: tze_hud_scene::SceneId::new(),
                name: "live-caption".to_string(),
                description: "Ephemeral caption zone".to_string(),
                geometry_policy: GeometryPolicy::Relative {
                    x_pct: 0.1,
                    y_pct: 0.8,
                    width_pct: 0.8,
                    height_pct: 0.1,
                },
                accepted_media_types: vec![ZoneMediaType::StreamText],
                rendering_policy: RenderingPolicy::default(),
                contention_policy: ContentionPolicy::LatestWins,
                max_publishers: 1,
                auto_clear_ms: None,
                ephemeral: true, // <-- ephemeral zone
                layer_attachment: LayerAttachment::Content,
            });
    }

    let (mut client, handle) = serve_test(service).await;

    let (tx, _init_messages, mut stream) =
        handshake(&mut client, "ephemeral-publisher", "test-key").await;

    // Publish to the ephemeral zone
    tx.send(ClientMessage {
        sequence: 2,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "zone:live-caption".to_string(),
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::StreamText(
                    "caption text".to_string(),
                )),
            }),
            ttl_ms: 0,
            key: String::new(),
            breakpoints: Vec::new(),
            present_at_us: 0,
            expires_at_us: 0,
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    // Send a heartbeat so we can verify the next message is a heartbeat echo
    // (meaning no ZonePublishResult was sent for the ephemeral zone publish)
    tx.send(ClientMessage {
        sequence: 3,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Heartbeat(Heartbeat {
            timestamp_mono_us: 99999,
        })),
    })
    .await
    .unwrap();

    // The first message after the ephemeral zone publish should be the heartbeat echo,
    // NOT a ZonePublishResult (ephemeral zones are fire-and-forget)
    let next_msg = stream.next().await.unwrap().unwrap();
    match &next_msg.payload {
        Some(ServerPayload::RequestResult(_)) => {
            panic!("Ephemeral zone publish must NOT produce a ZonePublishResult")
        }
        Some(ServerPayload::Heartbeat(hb)) => {
            assert_eq!(hb.timestamp_mono_us, 99999, "expected heartbeat echo");
        }
        other => panic!("Expected Heartbeat echo (no ZonePublishResult), got: {other:?}"),
    }
    drop(handle);
}

/// Scenario: Durable zone publish is acknowledged.
/// WHEN agent publishes to a durable zone (zone.ephemeral=false)
/// THEN runtime sends a ZonePublishResult.
#[tokio::test]
async fn test_durable_zone_publish_result() {
    use tze_hud_scene::types::{
        ContentionPolicy, GeometryPolicy, LayerAttachment, RenderingPolicy, ZoneDefinition,
        ZoneMediaType,
    };
    let scene = SceneGraph::new(800.0, 600.0);
    let service = HudSessionImpl::new(scene, "test-key");

    // Register a durable zone
    {
        let st = service.state.lock().await;
        st.scene
            .lock()
            .await
            .zone_registry
            .register(ZoneDefinition {
                id: tze_hud_scene::SceneId::new(),
                name: "status-text".to_string(),
                description: "Durable status text zone".to_string(),
                geometry_policy: GeometryPolicy::Relative {
                    x_pct: 0.0,
                    y_pct: 0.0,
                    width_pct: 1.0,
                    height_pct: 0.05,
                },
                accepted_media_types: vec![ZoneMediaType::StreamText],
                rendering_policy: RenderingPolicy::default(),
                contention_policy: ContentionPolicy::LatestWins,
                max_publishers: 4,
                auto_clear_ms: None,
                ephemeral: false, // <-- durable zone
                layer_attachment: LayerAttachment::Content,
            });
    }

    let (mut client, handle) = serve_test(service).await;

    let (tx, _init_messages, mut stream) =
        handshake(&mut client, "durable-publisher", "test-key").await;

    let client_seq: u64 = 2;
    tx.send(ClientMessage {
        sequence: client_seq,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::Publish(Publish {
            surface: "zone:status-text".to_string(),
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::StreamText(
                    "status: ok".to_string(),
                )),
            }),
            ttl_ms: 0,
            key: String::new(),
            breakpoints: Vec::new(),
            present_at_us: 0,
            expires_at_us: 0,
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    // Durable zone: should receive ZonePublishResult
    let msg = stream.next().await.unwrap().unwrap();
    match &msg.payload {
        Some(ServerPayload::RequestResult(result)) => {
            assert_eq!(result.seq, client_seq);
            assert!(result.ok, "durable zone publish should be accepted");
        }
        other => panic!("Expected ZonePublishResult for durable zone, got: {other:?}"),
    }
    drop(handle);
}

/// R10.1 S1 on gRPC: admitting a delayed or immediate keyed notification cancels
/// only the same publisher's pending notifications with that key in that zone.
#[tokio::test]
async fn grpc_keyed_notification_reschedules_pending_same_key() {
    let (mut client, server, state) =
        setup_test_with_state_and_render_wake(Default::default()).await;
    let scene = state.lock().await.scene.clone();
    {
        let mut s = scene.lock().await;
        s.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
        s.zone_registry
            .zones
            .get_mut("notification-area")
            .unwrap()
            .ephemeral = false;
    }
    let (tx, _, mut stream) = handshake(&mut client, "zone-publisher", "test-key").await;
    let (other_tx, _, mut other_stream) =
        handshake(&mut client, "other-publisher", "test-key").await;
    let keyed = |text: &str, delay_us: u64| {
        ClientPayload::Publish(Publish {
            surface: "zone:notification-area".into(),
            key: "stall".into(),
            content: Some(crate::proto::ZoneContent {
                payload: Some(crate::proto::zone_content::Payload::Notification(
                    crate::proto::NotificationPayload {
                        text: text.into(),
                        ..Default::default()
                    },
                )),
            }),
            present_at_us: if delay_us == 0 {
                0
            } else {
                now_wall_us() + delay_us
            },
            ..Default::default()
        })
    };

    assert!(
        request(&other_tx, &mut other_stream, 2, keyed("peer", 60_000_000))
            .await
            .ok
    );
    assert!(
        request(&tx, &mut stream, 2, keyed("first", 60_000_000))
            .await
            .ok
    );
    assert!(
        request(&tx, &mut stream, 3, keyed("second", 120_000_000))
            .await
            .ok
    );
    {
        let s = scene.lock().await;
        let own: Vec<_> = s
            .scheduled_publications
            .iter()
            .filter(|p| p.publisher.namespace == "zone-publisher")
            .collect();
        assert_eq!(own.len(), 1, "second delayed publish cancels first");
        assert!(matches!(
            &own[0].publication,
            tze_hud_scene::Publication::Zone {
                content: tze_hud_scene::ZoneContent::Notification(n),
                ..
            } if n.text == "second"
        ));
        assert!(
            s.scheduled_publications
                .iter()
                .any(|p| p.publisher.namespace == "other-publisher"),
            "other publisher's same key survives"
        );
    }

    assert!(request(&tx, &mut stream, 4, keyed("immediate", 0)).await.ok);
    {
        let s = scene.lock().await;
        assert!(
            !s.scheduled_publications
                .iter()
                .any(|p| p.publisher.namespace == "zone-publisher"),
            "immediate keyed publish cancels pending same key"
        );
        assert_eq!(s.scheduled_publications.len(), 1, "peer still pending");
    }
    server.abort();
}

#[tokio::test]
async fn block_cards_grpc_admission_zone_rejection_and_raster_authorization() {
    use crate::proto::{
        BlockCardPayloadProto, BlockToneProto, CardBlockProto, ImageBlockProto,
        NotificationPayload, TextBlockProto, ZoneContent, card_block_proto, zone_content,
    };
    let (mut client, server, state) =
        setup_test_with_state_and_render_wake(Default::default()).await;
    let scene = state.lock().await.scene.clone();
    scene.lock().await.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
    let (tx, _, mut stream) = handshake(&mut client, "block-grpc", "test-key").await;

    let text_block = || CardBlockProto {
        block: Some(card_block_proto::Block::Text(TextBlockProto {
            text: "Build status".into(),
            tone: BlockToneProto::BlockToneOk as i32,
            max_lines: Some(2),
        })),
    };

    let mut seq = 2u64;

    // 1. Immediate & delayed BlockCard on zone:pip and Notification.blocks on zone:notification-area succeed.
    for delay in [0u64, 15_000_000] {
        let pip_res = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:pip".into(),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::BlockCard(BlockCardPayloadProto {
                        title: Some("PIP".into()),
                        blocks: vec![text_block()],
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert!(
            pip_res.ok,
            "pip BlockCard delay={delay} failed: {pip_res:?}"
        );
        seq += 1;

        let notif_res = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:notification-area".into(),
                key: format!("blk-{delay}"),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::Notification(NotificationPayload {
                        blocks: vec![text_block()],
                        ..Default::default()
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert!(
            notif_res.ok,
            "notification-area blocks delay={delay} failed: {notif_res:?}"
        );
        seq += 1;
    }

    // 2. Immediate & delayed CONTENT_REJECTED on zone:alert-banner for both Notification.blocks and BlockCard.
    for delay in [0u64, 15_000_000] {
        let before = {
            let s = scene.lock().await;
            (s.version, s.scheduled_publications.len())
        };
        let banner_blocks = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:alert-banner".into(),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::Notification(NotificationPayload {
                        title: "Banner".into(),
                        blocks: vec![text_block()],
                        ..Default::default()
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(
            (banner_blocks.ok, banner_blocks.code.as_str()),
            (false, "CONTENT_REJECTED"),
            "alert-banner Notification.blocks delay={delay} must be CONTENT_REJECTED: {banner_blocks:?}"
        );
        seq += 1;

        let banner_card = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:alert-banner".into(),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::BlockCard(BlockCardPayloadProto {
                        title: Some("No".into()),
                        blocks: vec![text_block()],
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(
            (banner_card.ok, banner_card.code.as_str()),
            (false, "CONTENT_REJECTED"),
            "alert-banner BlockCard delay={delay} must be CONTENT_REJECTED: {banner_card:?}"
        );
        seq += 1;

        let after = {
            let s = scene.lock().await;
            (s.version, s.scheduled_publications.len())
        };
        assert_eq!(
            after, before,
            "rejected publishes must neither mutate scene nor schedule"
        );
    }

    // 3. Unknown/unauthorized raster fails closed with INVALID_ARGUMENT on immediate & delayed gRPC publishes.
    let unknown_id = tze_hud_scene::ResourceId::of(b"grpc-unknown-raster");
    let img_block = |id_bytes: Vec<u8>| CardBlockProto {
        block: Some(card_block_proto::Block::Image(ImageBlockProto {
            resource_id: id_bytes,
            aspect_ratio: None,
            max_height_dp: None,
            caption: Some("Shot".into()),
            annotations: vec![],
        })),
    };
    for delay in [0u64, 15_000_000] {
        let rej = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:pip".into(),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::BlockCard(BlockCardPayloadProto {
                        title: None,
                        blocks: vec![img_block(unknown_id.as_bytes().to_vec())],
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(
            (rej.ok, rej.code.as_str()),
            (false, "INVALID_ARGUMENT"),
            "unauthorized raster delay={delay} must fail closed: {rej:?}"
        );
        seq += 1;
    }

    // 4. Upload a real 1x1 PNG via ResourceUploadStart and publish immediate & delayed image block cards.
    let png = super::resource_upload::tiny_png_1x1_rgba();
    let hash = blake3::hash(&png).as_bytes().to_vec();
    tx.send(ClientMessage {
        sequence: seq,
        timestamp_wall_us: now_wall_us(),
        payload: Some(ClientPayload::ResourceUploadStart(ResourceUploadStart {
            expected_hash: hash,
            resource_type: 2, // IMAGE_PNG
            total_size_bytes: png.len() as u64,
            metadata: Some(ResourceMetadata::default()),
            inline_data: png,
        })),
    })
    .await
    .unwrap();
    seq += 1;

    let uploaded_bytes = match next_server_msg(&mut stream).await.payload {
        Some(ServerPayload::ResourceStored(stored)) => stored.resource_id.unwrap().bytes,
        other => panic!("expected ResourceStored, got {other:?}"),
    };

    for delay in [0u64, 15_000_000] {
        let ok_pip_img = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:pip".into(),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::BlockCard(BlockCardPayloadProto {
                        title: Some("Frame".into()),
                        blocks: vec![img_block(uploaded_bytes.clone())],
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert!(
            ok_pip_img.ok,
            "authorized gRPC pip image delay={delay} failed: {ok_pip_img:?}"
        );
        seq += 1;

        let ok_notif_img = request(
            &tx,
            &mut stream,
            seq,
            ClientPayload::Publish(Publish {
                surface: "zone:notification-area".into(),
                key: format!("img-{delay}"),
                content: Some(ZoneContent {
                    payload: Some(zone_content::Payload::Notification(NotificationPayload {
                        blocks: vec![img_block(uploaded_bytes.clone())],
                        ..Default::default()
                    })),
                }),
                present_at_us: if delay == 0 { 0 } else { now_wall_us() + delay },
                ..Default::default()
            }),
        )
        .await;
        assert!(
            ok_notif_img.ok,
            "authorized gRPC notif image delay={delay} failed: {ok_notif_img:?}"
        );
        seq += 1;
    }

    {
        let s = scene.lock().await;
        let pip_rec = s.zone_registry.active_for_zone("pip").last().unwrap();
        assert!(
            pip_rec.resident_raster.is_some(),
            "active pip image block card must hold ResidentRasterSource"
        );
        let notif_rec = s
            .zone_registry
            .active_for_zone("notification-area")
            .iter()
            .find(|r| r.merge_key.as_deref() == Some("img-0"))
            .unwrap();
        assert!(
            notif_rec.resident_raster.is_some(),
            "active notification image block card must hold ResidentRasterSource"
        );
        assert!(
            s.scheduled_publications
                .iter()
                .filter(|p| p.publisher.resident_raster.is_some())
                .count()
                >= 2,
            "delayed image block cards must schedule with ResidentRasterSource"
        );
    }

    server.abort();
}
