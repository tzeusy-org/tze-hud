//! Session scopes: each MCP session of one agent owns its own input,
//! content and portals; the agent keeps its budgets and human overrides.

use super::*;
use std::num::NonZeroU64;
use std::sync::atomic::AtomicU64;
use tze_hud_scene::dock::{DockLayout, DockMetrics, DockProjection};
use tze_hud_scene::scope::owner_agent as owner_agent_of;

/// Open a session as the test agent; returns its caller context.
async fn session(server: &McpServer, label: &str) -> CallerContext {
    open(server, json!({LABEL_META_KEY: label})).await
}

async fn open(server: &McpServer, meta: Value) -> CallerContext {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "_meta": meta},
    });
    match server.dispatch_session(&body.to_string(), &ctx()).await {
        SessionReply::Body {
            opened: Some(id), ..
        } => ctx().in_session(id),
        other => panic!("initialize opened no session: {other:?}"),
    }
}

async fn session_live(server: &McpServer, who: &CallerContext) -> bool {
    let ping = r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#;
    server.dispatch_session(ping, who).await != SessionReply::UnknownSession
}

fn scope_of(server: &McpServer, who: &CallerContext) -> Arc<crate::scopes::Scope> {
    server
        .scopes
        .touch(&psk_agent(), who.session_id.as_deref().unwrap())
        .expect("live session")
}

async fn ok(server: &McpServer, who: &CallerContext, tool: &str, args: Value) -> Value {
    let (v, is_error) = call_as(server, who, tool, args).await;
    assert!(!is_error, "{tool} failed: {v}");
    v
}

fn question(title: &str) -> Value {
    json!({"surface": "zone:notification-area", "key": "build", "content": {
        "type": "notification", "title": title,
        "actions": [{"label": "Yes", "callback_id": "yes"}],
    }})
}

fn notifications(scene: &mut SceneGraph) -> &mut tze_hud_scene::types::ZoneDefinition {
    scene
        .zone_registry
        .zones
        .get_mut("notification-area")
        .unwrap()
}

fn cards(scene: &SceneGraph) -> &[tze_hud_scene::types::ZonePublishRecord] {
    scene.zone_registry.active_for_zone("notification-area")
}

async fn card_of(server: &McpServer, namespace: &str) -> SceneId {
    cards(&*server.scene.lock().await)
        .iter()
        .find(|r| r.publisher_namespace == namespace)
        .expect("the session's card")
        .publication_id
}

async fn card_count(server: &McpServer) -> usize {
    cards(&*server.scene.lock().await).len()
}

/// `initialize` hands back a session id without changing the result body;
/// an unknown id is refused before anything runs.
#[tokio::test]
async fn initialize_opens_a_session_and_unknown_ids_never_dispatch() {
    let (server, _) = server();
    let plain = rpc(&server, &ctx(), "initialize", json!({})).await;
    let a = session(&server, "tze-hud").await;
    let scoped = rpc(&server, &a, "initialize", json!({})).await;
    assert_eq!(scoped, plain, "the initialize result is unchanged");
    assert_eq!(scope_of(&server, &a).label().as_deref(), Some("tze-hud"));

    let ghost = ctx().in_session("0123456789abcdef0123456789abcdef");
    let publish = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "hud_publish", "arguments": question("ghost")}});
    assert_eq!(
        server.dispatch_session(&publish.to_string(), &ghost).await,
        SessionReply::UnknownSession
    );
    assert_eq!(card_count(&server).await, 0, "a refused call had no effect");
    // Another agent's PSK never reaches this agent's session.
    let stranger =
        CallerContext::with_bearer("other-key").in_session(a.session_id.clone().unwrap());
    assert!(matches!(
        server
            .dispatch_session(&publish.to_string(), &stranger)
            .await,
        SessionReply::Body { .. }
    ));
    assert_eq!(card_count(&server).await, 0);
}

fn adapter_dead(nonce: u64) -> String {
    json!({"jsonrpc":"2.0", "method":ADAPTER_DEAD, "params":{"adapter":nonce}}).to_string()
}

fn adapter_ready(nonce: u64) -> String {
    json!({"jsonrpc":"2.0", "method":ADAPTER_READY, "params":{"adapter":nonce}}).to_string()
}

#[tokio::test]
async fn confirmed_takeover_keeps_old_watcher_armed_until_ready_and_recovers_after_lost_reply() {
    let (s, _) = server();

    // Case 1: Deliberately lost initialize response (no adapter-ready) leaves the old watcher armed.
    let a = session(&s, "lost").await;
    let primary_a = scope_of(&s, &a);
    let old_hook = open(&s, json!({PARENT_META_KEY: primary_a.id})).await;
    ok(&s, &a, "hud_publish", question("keep")).await;
    let staged = json!({
        RESUME_META_KEY: primary_a.id,
        ADAPTER_META_KEY: 29,
        ADAPTER_CONFIRM_META_KEY: true,
    });
    assert_eq!(open(&s, staged).await.session_id, a.session_id);
    assert!(!session_live(&s, &old_hook).await);
    // Stale sibling link from the dead adapter is refused; pending successor may link immediately.
    let stale_link = rpc(
        &s,
        &ctx(),
        "initialize",
        json!({"_meta": {PARENT_META_KEY: primary_a.id}}),
    )
    .await;
    assert_eq!(stale_link["error"]["code"], -32602);
    let pending_hook = open(
        &s,
        json!({PARENT_META_KEY: primary_a.id, ADAPTER_META_KEY: 29}),
    )
    .await;
    // Without adapter-ready(29), the pending nonce cannot close the scope, while the old watcher (0) can.
    s.dispatch(&adapter_dead(29), &a).await;
    assert!(session_live(&s, &a).await);
    s.dispatch(&adapter_dead(0), &a).await;
    assert!(primary_a.is_released());
    assert!(!session_live(&s, &a).await);
    assert!(!session_live(&s, &pending_hook).await);
    assert_eq!(card_count(&s).await, 0);

    // Case 2: Lost reply followed by Adapter #3 recovery + confirm fences both old (0) and lost (31).
    let b = session(&s, "recover").await;
    let primary_b = scope_of(&s, &b);
    ok(&s, &b, "hud_publish", question("survive")).await;
    let resume_2 = json!({
        RESUME_META_KEY: primary_b.id,
        ADAPTER_META_KEY: 31,
        ADAPTER_CONFIRM_META_KEY: true,
    });
    assert_eq!(open(&s, resume_2.clone()).await.session_id, b.session_id);
    // Reusing the already-staged nonce opens a fresh scope rather than colliding.
    let dup = open(&s, resume_2).await;
    assert_ne!(dup.session_id, b.session_id);
    assert_eq!(s.end_session(&dup).await, SessionEnd::Released);
    // Adapter #3 supersedes pending 31 with 32 before the old watcher fires.
    let resume_3 = json!({
        RESUME_META_KEY: primary_b.id,
        ADAPTER_META_KEY: 32,
        ADAPTER_CONFIRM_META_KEY: true,
    });
    assert_eq!(open(&s, resume_3).await.session_id, b.session_id);
    // Stale or malformed adapter-ready calls are ignored without promoting or regressing.
    let stale_hook = rpc(
        &s,
        &ctx(),
        "initialize",
        json!({"_meta": {PARENT_META_KEY: primary_b.id, ADAPTER_META_KEY: 31}}),
    )
    .await;
    assert_eq!(stale_hook["error"]["code"], -32602);
    let hook_3 = open(
        &s,
        json!({PARENT_META_KEY: primary_b.id, ADAPTER_META_KEY: 32}),
    )
    .await;
    let mut with_id: Value = serde_json::from_str(&adapter_ready(32)).unwrap();
    with_id["id"] = json!(1);
    s.dispatch(&with_id.to_string(), &b).await;
    s.dispatch(&adapter_ready(32), &ctx()).await;
    s.dispatch(&adapter_ready(32), &hook_3).await;
    s.dispatch(&adapter_ready(31), &b).await;
    s.dispatch(&adapter_ready(0), &b).await;
    // Still unconfirmed; now Adapter #3 confirms 32.
    assert!(s.dispatch(&adapter_ready(32), &b).await.is_empty());
    // Stale ready(31) and dead(0 / 31) are strictly fenced.
    s.dispatch(&adapter_ready(31), &b).await;
    s.dispatch(&adapter_dead(0), &b).await;
    s.dispatch(&adapter_dead(31), &b).await;
    assert!(session_live(&s, &b).await);
    assert!(session_live(&s, &hook_3).await);
    assert_eq!(card_count(&s).await, 1);
    // Confirmed owner's watcher (32) cleanly releases primary and sibling.
    s.dispatch(&adapter_dead(32), &b).await;
    assert!(primary_b.is_released());
    assert!(!session_live(&s, &hook_3).await);
    assert_eq!(card_count(&s).await, 0);

    // Case 3: Legacy resume without confirm flag rotates immediately and clears any staged pending nonce.
    let c = session(&s, "legacy-over-pending").await;
    let primary_c = scope_of(&s, &c);
    assert_eq!(
        open(
            &s,
            json!({RESUME_META_KEY: primary_c.id, ADAPTER_META_KEY: 41, ADAPTER_CONFIRM_META_KEY: true}),
        )
        .await
        .session_id,
        c.session_id
    );
    assert_eq!(
        open(
            &s,
            json!({RESUME_META_KEY: primary_c.id, ADAPTER_META_KEY: 42})
        )
        .await
        .session_id,
        c.session_id
    );
    s.dispatch(&adapter_ready(41), &c).await;
    s.dispatch(&adapter_dead(0), &c).await;
    s.dispatch(&adapter_dead(41), &c).await;
    assert!(session_live(&s, &c).await);
    s.dispatch(&adapter_dead(42), &c).await;
    assert!(primary_c.is_released());
}

#[tokio::test]
async fn resume_keeps_the_primary_and_retires_its_hook_sibling() {
    let (s, hub) = hub_portal(server().0);
    let meta = json!({LABEL_META_KEY:"original", PROJECT_META_KEY:"tze-hud"});
    let a = open(&s, meta).await;
    let primary = scope_of(&s, &a);
    let mut link = json!({PARENT_META_KEY: primary.id});
    let hook = open(&s, link.clone()).await;
    let old = scope_of(&s, &hook);
    ok(&s, &a, "hud_publish", question("keep")).await;
    let original = card_of(&s, &primary.namespace).await;
    ok(&s, &hook, "hud_publish", question("stale")).await;
    p_pub(&s, &a, "portal:main").await;
    portal_reply(&hub, &primary.namespace, "main");
    let input = ok(&s, &a, "hud_input", json!({})).await;
    assert_eq!(input["items"][0]["text"], "r");
    let meta = json!({RESUME_META_KEY: primary.id, LABEL_META_KEY: "different", PROJECT_META_KEY:"other", ADAPTER_META_KEY: 29});
    rpc(&s, &a, "initialize", json!({"_meta": meta})).await;
    assert!(!old.is_released());
    // Arm the sibling's poll before the resume that releases it.
    let (pending, resumed) = tokio::join!(biased;
        ok(&s, &hook, "hud_input", json!({"wait_ms": 30000})),
        open(&s, meta),
    );
    assert_eq!(pending, json!({"items": [], "remaining": 0}));
    s.dispatch(&adapter_dead(0), &a).await; // old watcher after recovery
    assert!(!s.state.knows(&old.namespace));
    assert!(Arc::ptr_eq(&scope_of(&s, &resumed), &primary));
    assert_eq!(primary.label().as_deref(), Some("original"));
    assert_eq!(primary.project.as_deref(), Some("tze-hud"));
    assert_eq!(hub.lock().unwrap().list(&primary.namespace).len(), 1);
    assert_eq!(ok(&s, &resumed, "hud_input", json!({})).await, input);
    assert!(old.is_released());
    assert!(!session_live(&s, &hook).await);
    assert_eq!(card_count(&s).await, 1);
    assert_eq!(card_of(&s, &primary.namespace).await, original);
    let stale = json!({PARENT_META_KEY: primary.id, ADAPTER_META_KEY: 28});
    for meta in [&link, &stale] {
        let result = rpc(&s, &ctx(), "initialize", json!({"_meta": meta})).await;
        assert_eq!(result["error"]["code"], -32602);
    }
    link[ADAPTER_META_KEY] = json!(29);
    let fresh = open(&s, link).await;
    assert_ne!(fresh.session_id, hook.session_id);
    s.dispatch(&adapter_dead(0), &fresh).await;
    s.dispatch(&adapter_dead(28), &a).await;
    assert!(session_live(&s, &fresh).await);
    s.dispatch(&adapter_dead(29), &a).await;
    assert!(!session_live(&s, &fresh).await);
    assert!(primary.is_released());
    assert_eq!(card_count(&s).await, 0);
}

#[tokio::test]
async fn invalid_resume_opens_a_fresh_scope_without_releasing_the_target() {
    let (s, _) = server();
    let a = session(&s, "same").await;
    let hook = open(&s, json!({PARENT_META_KEY: a.session_id})).await;
    let (foreign, _) = s.scopes.open("foreign", None, |_| true);
    let ended = session(&s, "ended").await;
    assert_eq!(s.end_session(&ended).await, SessionEnd::Released);
    let attempt =
        |value| json!({RESUME_META_KEY: value, LABEL_META_KEY: "same", ADAPTER_META_KEY: 29});
    for meta in [
        attempt(json!(hook.session_id)),
        attempt(json!(foreign.id)),
        attempt(json!(ended.session_id)),
        attempt(json!("unknown")),
        attempt(json!(42)),
        json!({RESUME_META_KEY: a.session_id}),
        json!({RESUME_META_KEY: a.session_id, ADAPTER_META_KEY: 0}),
        json!({RESUME_META_KEY: a.session_id, ADAPTER_META_KEY: "29"}),
    ] {
        let value = meta[RESUME_META_KEY].clone();
        let new = open(&s, meta).await;
        assert_ne!(json!(new.session_id), value);
        assert_ne!(new.session_id, a.session_id);
        assert!(scope_of(&s, &new).parent.is_none());
    }
    assert!(!foreign.is_released());
    assert!(scope_of(&s, &hook).parent.is_some());
}

#[tokio::test]
async fn handoff_keeps_primary_input_and_epoch_only_for_an_unchanged_pairing() {
    let directory = |digest, grant: &str| {
        let mut d = AgentDirectory::default();
        d.insert(psk_agent(), digest, vec![grant.into()]);
        d
    };
    let agents = directory(hash_psk(&psk()), "*");
    let config = McpConfig::with_agents(agents.clone().shared());
    let start = || server().0.with_config(config.clone());
    let old = start();
    let meta = json!({LABEL_META_KEY:"a", PROJECT_META_KEY:"project"});
    let a = open(&old, meta).await;
    let ns = scope_of(&old, &a).namespace.clone();
    let meta = json!({RESUME_META_KEY:a.session_id,ADAPTER_META_KEY:7});
    assert_eq!(open(&old, meta).await.session_id, a.session_id);
    let pending_meta = json!({
        RESUME_META_KEY: a.session_id,
        ADAPTER_META_KEY: 9,
        ADAPTER_CONFIRM_META_KEY: true,
    });
    assert_eq!(open(&old, pending_meta).await.session_id, a.session_id);
    let meta = json!({PARENT_META_KEY:a.session_id, ADAPTER_META_KEY:9});
    let hook = open(&old, meta).await;
    ok(&old, &a, "hud_publish", question("keep")).await;
    activate(&old, card_of(&old, &ns).await, Some(0)).await;
    let delivered = ok(&old, &a, "hud_input", json!({})).await;
    assert_eq!(delivered["items"][0]["action"], "yes");
    let (data, keep) = old.handoff(&agents);
    assert_eq!(keep, std::collections::HashSet::from([ns]));
    let new = start();
    {
        let mut scene = new.scene.lock().await;
        assert!(new.restore(&agents, &mut scene, Value::Null).is_none());
        for invalid in [
            directory(hash_psk("rotated"), "*"),
            directory(hash_psk(&psk()), "resident_mcp"),
            AgentDirectory::default(),
        ] {
            let restored = new.restore(&invalid, &mut scene, data.clone()).unwrap();
            assert!(restored.is_empty());
        }
        let restored = new.restore(&agents, &mut scene, data.clone()).unwrap();
        assert_eq!(restored, keep);
        assert!(new.restore(&agents, &mut scene, data).is_none());
    }
    assert!(!session_live(&new, &hook).await);
    new.dispatch(&adapter_dead(0), &a).await;
    // Staged pending nonce survived handoff; confirming promotes 9 and fences 7.
    new.dispatch(&adapter_ready(9), &a).await;
    new.dispatch(&adapter_dead(7), &a).await;
    assert_eq!(scope_of(&new, &a).project.as_deref(), Some("project"));
    assert_eq!(scope_of(&new, &a).label().as_deref(), Some("a"));
    assert_eq!(ok(&new, &a, "hud_input", json!({})).await, delivered);
    let acked = ack_all(&new, &a, &delivered).await;
    assert_eq!(acked, json!({"items":[], "remaining":0}));
    new.dispatch(&adapter_dead(9), &a).await;
    assert!(!session_live(&new, &a).await);
    let changed = directory(hash_psk(&psk()), "resident_mcp");
    config.agents.store(Arc::new(changed));
    old.dispatch(&adapter_dead(0), &a).await;
    config.agents.store(Arc::new(agents.clone()));
    assert!(old.handoff(&agents).1.is_empty());
}

/// R4.1: answers, ACKs and the backlog are per session; unscoped calls are
/// a session of their own.
#[tokio::test]
async fn input_reaches_only_the_session_that_asked() {
    let (server, _) = server();
    let (a, b) = (session(&server, "a").await, session(&server, "b").await);
    let unscoped = ctx();
    for (who, title) in [(&a, "A?"), (&b, "B?"), (&unscoped, "U?")] {
        ok(&server, who, "hud_publish", question(title)).await;
    }
    assert_eq!(card_count(&server).await, 3, "one build slot per session");
    let b_ns = scope_of(&server, &b).namespace.clone();
    activate(&server, card_of(&server, &b_ns).await, Some(0)).await;

    let empty = json!({"items": [], "remaining": 0});
    assert_eq!(ok(&server, &a, "hud_input", json!({})).await, empty);
    assert_eq!(ok(&server, &unscoped, "hud_input", json!({})).await, empty);
    let got = ok(&server, &b, "hud_input", json!({"max_items": 0})).await;
    assert_eq!(got["remaining"], 1, "only B's backlog: {got}");
    let got = ok(&server, &b, "hud_input", json!({})).await;
    assert_eq!(got["items"][0]["action"], "yes");
    let id = got["items"][0]["id"].clone();

    // A foreign ACK changes nothing for B.
    ok(&server, &a, "hud_input", json!({"ack": [id]})).await;
    let again = ok(&server, &b, "hud_input", json!({})).await;
    assert_eq!(again["items"][0]["id"], id);
    let acked = ok(&server, &b, "hud_input", json!({"ack": [id]})).await;
    assert_eq!(acked, empty);
}

#[tokio::test(start_paused = true)]
async fn typed_reply_reaches_only_its_exact_wait_or_publishing_session() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let (server, _) = server();
    let (a, b) = (session(&server, "a").await, session(&server, "b").await);
    let namespace = scope_of(&server, &a).namespace.clone();
    let args = json!({"surface":"zone:notification-area","key":"build","ttl_ms":60000,
        "content":{"title":"Which database?","actions":[{"label":"Other…","reply":"database"}]}});
    let empty = json!({"items":[],"remaining":0});
    let text = "use the staging DB — 東京";

    for wait in [false, true] {
        let mut args = args.clone();
        if wait {
            args["wait_ms"] = json!(30000);
        }
        let mut context = Context::from_waker(Waker::noop());
        let mut ask = Box::pin(ok(&server, &a, "hud_publish", args));
        if wait {
            assert!(ask.as_mut().poll(&mut context).is_pending());
        } else {
            assert!(ask.as_mut().poll(&mut context).is_ready());
        }
        let id = card_of(&server, &namespace).await;
        let (ready, waits) = {
            let mut scene = server.scene.lock().await;
            let region = render_card_control(&mut scene, id, Some(0));
            assert!(matches!(
                scene.activate_notification(&region, 0),
                Some(tze_hud_scene::graph::NotificationActivation::Reply(_))
            ));
            for rejected in [String::new(), "é".repeat(141), "two\nlines".into()] {
                assert!(
                    scene
                        .submit_notification_reply(&region, rejected, 0)
                        .is_none()
                );
            }
            let ready = scene
                .submit_notification_reply(&region, text.into(), 0)
                .expect("valid reply");
            assert!(
                scene
                    .submit_notification_reply(&region, text.into(), 0)
                    .is_none()
            );
            (ready, scene.take_notification_wait_notifiers())
        };
        ready.notify();
        for wake in waits {
            wake.notify();
        }
        assert_eq!(ok(&server, &b, "hud_input", json!({})).await, empty);
        if wait {
            assert_eq!(ok(&server, &a, "hud_input", json!({})).await, empty);
            let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
                panic!("typed answer must resolve the armed wait");
            };
            assert_eq!(answer["action"], "database");
            assert_eq!(answer["text"], text);
            assert_eq!(ok(&server, &a, "hud_input", json!({})).await, empty);
        } else {
            let got = ok(&server, &a, "hud_input", json!({})).await;
            let id = got["items"][0]["id"].clone();
            assert!(id.is_string());
            assert_eq!(
                got,
                json!({"items":[{"id":id,"s":"zone:notification-area",
                "action":"database","text":text,"key":"build"}],"remaining":0})
            );
            assert_eq!(
                ok(&server, &b, "hud_input", json!({"ack":[id]})).await,
                empty
            );
            assert_eq!(ok(&server, &a, "hud_input", json!({})).await, got);
            assert_eq!(
                ok(&server, &a, "hud_input", json!({"ack":[id]})).await,
                empty
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn typed_reply_wait_expires_on_time_and_later_send_uses_the_fifo() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
        time::Duration,
    };
    use tze_hud_scene::graph::overlay::NotificationReplyView;

    let (server, clock) = server();
    let publisher = session(&server, "publisher").await;
    let namespace = scope_of(&server, &publisher).namespace.clone();
    let mut ask = Box::pin(ok(
        &server,
        &publisher,
        "hud_publish",
        json!({
            "surface":"zone:notification-area", "key":"build", "ttl_ms":1500, "wait_ms":1000,
            "content":{"title":"Where to deploy?", "actions":[{"label":"Other…", "reply":"target"}]}
        }),
    ));
    let mut context = Context::from_waker(Waker::noop());
    assert!(ask.as_mut().poll(&mut context).is_pending());
    let id = card_of(&server, &namespace).await;
    let text = "staging — 東京";
    let region = {
        let mut scene = server.scene.lock().await;
        let region = render_card_control(&mut scene, id, Some(0));
        assert!(scene.activate_notification(&region, 0).is_some());
        assert!(
            scene.set_notification_reply_view(Some(NotificationReplyView {
                publication_id: id,
                action_index: 0,
                text: text.into(),
                cursor_byte: text.len(),
                selection_anchor: text.len(),
                at_capacity: false,
            }))
        );
        region
    };
    clock.advance(1000);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        ask.as_mut().poll(&mut context),
        Poll::Ready(json!({"ok":true,"expires_in_ms":500}))
    );
    clock.advance(1000);
    tokio::time::advance(Duration::from_secs(1)).await;
    let wake = {
        let mut scene = server.scene.lock().await;
        assert_eq!(scene.drain_expired_zone_publications(), 0);
        scene
            .submit_notification_reply(&region, text.into(), 0)
            .unwrap()
    };
    wake.notify();
    let got = ok(&server, &publisher, "hud_input", json!({})).await;
    let item_id = got["items"][0]["id"].clone();
    assert!(item_id.is_string());
    assert_eq!(
        got,
        json!({"items":[{"id":item_id,"s":"zone:notification-area",
        "action":"target", "text":text,"key":"build"}],"remaining":0})
    );
    assert_eq!(ok(&server, &publisher, "hud_input", json!({})).await, got);
}

/// R4.2: keyless clears, `held` and `busy` are per session; R4.5: a session
/// may name its cards, unscoped zone and widget publishes still may not.
#[tokio::test]
async fn sessions_clear_and_hold_only_their_own_content() {
    let (server, _) = server();
    let (a, b) = (session(&server, "a").await, session(&server, "b").await);
    let unscoped = ctx();
    for who in [&a, &b, &unscoped] {
        ok(&server, who, "hud_publish", question("q")).await;
    }
    let args = json!({"surface": "zone:notification-area"});
    ok(&server, &a, "hud_clear", args).await;
    let b_ns = scope_of(&server, &b).namespace.clone();
    let left: Vec<_> = cards(&*server.scene.lock().await)
        .iter()
        .map(|r| r.publisher_namespace.clone())
        .collect();
    let agent = owner_agent_of(&b_ns);
    assert_eq!(left, [b_ns.clone(), agent.to_owned()]);

    let args = json!({"surface": "zone:subtitle", "content": "b"});
    ok(&server, &b, "hud_publish", args).await;

    let seen_by_a = ok(&server, &a, "hud_surfaces", json!({})).await;
    let subtitle = entry(&seen_by_a, "zone:subtitle");
    assert_eq!(subtitle["busy"], true);
    assert!(subtitle.get("held").is_none());
    assert!(
        entry(&seen_by_a, "zone:notification-area")
            .get("held")
            .is_none()
    );
    let seen_by_b = ok(&server, &b, "hud_surfaces", json!({})).await;
    assert_eq!(entry(&seen_by_b, "zone:subtitle")["held"], true);
    assert!(entry(&seen_by_b, "zone:subtitle").get("busy").is_none());

    // A refused publish leaves the label alone.
    let mut refused =
        json!({"surface": "zone:no-such-zone", "content": "x", "display_name": "nope"});
    let (_, is_error) = call_as(&server, &a, "hud_publish", refused.clone()).await;
    assert!(is_error);
    refused["surface"] = json!("zone:notification-area");
    refused["delay_ms"] = json!(u64::MAX);
    assert!(call_as(&server, &a, "hud_publish", refused).await.1);
    assert_eq!(scope_of(&server, &a).label().as_deref(), Some("a"));

    // display_name relabels a session; elsewhere it is still refused.
    let mut named = question("named");
    named["display_name"] = json!("release bot");
    ok(&server, &a, "hud_publish", named.clone()).await;
    assert_eq!(
        scope_of(&server, &a).label().as_deref(),
        Some("release bot")
    );
    // Its cards carry the label as their caption from that publish on.
    let captions: Vec<_> = cards(&*server.scene.lock().await)
        .iter()
        .map(|r| (r.caption.clone(), r.window_token.clone()))
        .collect();
    assert!(captions.contains(&(Some("release bot".into()), Some("release bot".into()))));
    let (err, is_error) = call_as(&server, &unscoped, "hud_publish", named).await;
    assert!(is_error);
    assert_eq!(err["code"], "INVALID_ARGUMENT");
    let widget = json!({"surface": "widget:gauge", "params": {"level": 0.5}, "display_name": "x"});
    let (err, is_error) = call_as(&server, &a, "hud_publish", widget).await;
    assert!(is_error);
    assert_eq!(err["code"], "INVALID_ARGUMENT");

    // The owner's Clear still reaches every session of the agent.
    server.scene.lock().await.reclaim_agent(agent);
    assert_eq!(card_count(&server).await, 0);
}

#[tokio::test]
async fn portal_project_is_attachment_metadata_independent_of_topic_and_session_label() {
    let (s, hub) = hub_portal(server().0);
    for bad in [json!(" "), json!(3), json!("a\nb"), json!("x".repeat(129))] {
        let params = json!({"_meta":{PROJECT_META_KEY:bad}});
        let error = rpc(&s, &ctx(), "initialize", params).await;
        assert_eq!(error["error"]["code"], -32602);
    }
    assert!(s.scopes.list().is_empty());
    let meta = json!({LABEL_META_KEY:"editor", PROJECT_META_KEY:" tze-hud "});
    let who = open(&s, meta).await;
    let scope = scope_of(&s, &who);
    let sibling = open(&s, json!({PARENT_META_KEY:scope.id})).await;
    assert_eq!(scope_of(&s, &sibling).project, scope.project);
    let key = PortalKey::new(&scope.namespace, "layout");
    let mut args = json!({"surface":"portal:layout"});
    for title in ["layout", "Focus"] {
        ok(&s, &who, "hud_publish", args.clone()).await;
        let guard = hub.lock().unwrap();
        let portal = guard.get(&key).unwrap();
        assert_eq!(portal.project, "tze-hud");
        assert_eq!(portal.display_name, title);
        args["display_name"] = json!("Focus");
    }

    // A standalone CLI uses tools/call metadata only on the wire.
    let key = PortalKey::new(psk_agent(), "tests");
    for project in ["butlers", "syzygy"] {
        let params = json!({"name":"hud_publish", "_meta":{PROJECT_META_KEY:project},
            "arguments":{"surface":"portal:tests","content":"update"}});
        let response = rpc(&s, &ctx(), "tools/call", params).await;
        assert!(response["result"]["content"].is_array());
        assert_ne!(response["result"]["isError"], true);
        assert_eq!(hub.lock().unwrap().get(&key).unwrap().project, "butlers");
    }
}

/// R4.2 S3, R4.1 S3: a portal id belongs to the session that attached it;
/// replies reach only it; its header defaults to the session label.
#[tokio::test]
async fn a_portal_belongs_to_the_session_that_attached_it() {
    let (server, hub) = hub_portal(server().0);
    let a = session(&server, "tze-hud").await;
    let b = session(&server, "docs").await;
    let publish = json!({"surface": "portal:main", "content": "hello"});
    ok(&server, &a, "hud_publish", publish.clone()).await;
    let a_key = PortalKey::new(scope_of(&server, &a).namespace.as_str(), "main");
    assert_eq!(
        hub.lock().unwrap().get(&a_key).unwrap().display_name,
        "tze-hud"
    );
    let snapshot = || format!("{:?}", hub.lock().unwrap().get(&a_key).unwrap());
    let before = snapshot();

    let (err, is_error) = call_as(&server, &b, "hud_publish", publish.clone()).await;
    assert!(is_error);
    assert_eq!(err["code"], "NOT_ALLOWED");
    let hint = err["hint"].as_str().unwrap();
    assert_eq!(
        hint,
        "portal:main belongs to your session \"tze-hud\"; publish to another portal id"
    );
    assert!(
        hint.split_whitespace().count() <= 20,
        "well under 60 tokens"
    );
    assert_eq!(snapshot(), before);
    let listed = ok(&server, &b, "hud_surfaces", json!({})).await;
    assert!(!listed.to_string().contains("portal:main"));
    let (err, _) = call_as(&server, &ctx(), "hud_publish", publish.clone()).await;
    assert_eq!(
        err["code"], "NOT_ALLOWED",
        "unscoped is another session too"
    );

    portal_reply(&hub, &a_key.agent, &a_key.id);
    let empty = json!({"items": [], "remaining": 0});
    assert_eq!(ok(&server, &b, "hud_input", json!({})).await, empty);
    let got = ok(&server, &a, "hud_input", json!({})).await;
    assert_eq!(got["items"][0]["text"], "r");

    // Once the runtime reclaims it, any session may attach.
    hub.lock().unwrap().reclaim(&a_key);
    let reattached = ok(&server, &b, "hud_publish", publish).await;
    assert_eq!(
        reattached["reattached"], false,
        "B's own key was never reclaimed"
    );
}

/// R4.3 S1: ending a session clears its cards, widget, delayed publish,
/// portal and un-ACKed input, and leaves siblings alone.
#[tokio::test]
async fn ending_a_session_releases_everything_it_owns() {
    for crashed in [false, true] {
        let (server, hub) = hub_portal(server().0);
        let (a, b) = (session(&server, "a").await, session(&server, "b").await);
        let a_ns = scope_of(&server, &a).namespace.clone();
        let b_ns = scope_of(&server, &b).namespace.clone();
        for (who, portal) in [(&a, "portal:a"), (&b, "portal:b")] {
            ok(&server, who, "hud_publish", question("q")).await;
            let args = json!({"surface": portal, "content": "x"});
            ok(&server, who, "hud_publish", args).await;
        }
        let gauge = json!({"surface": "widget:gauge", "params": {"level": 0.5}});
        ok(&server, &a, "hud_publish", gauge).await;
        let later = json!({"surface": "zone:subtitle", "content": "later", "delay_ms": 60000});
        ok(&server, &a, "hud_publish", later).await;
        activate(&server, card_of(&server, &a_ns).await, Some(0)).await;
        portal_reply(&hub, &a_ns, "a");
        let delivered = ok(&server, &a, "hud_input", json!({"max_items": 1})).await;
        assert_eq!(
            delivered["remaining"], 1,
            "one delivered, one queued: {delivered}"
        );

        if crashed {
            let mut request: Value = serde_json::from_str(&adapter_dead(0)).unwrap();
            request["id"] = Value::Null;
            server.dispatch(&request.to_string(), &a).await;
            server.dispatch(&adapter_dead(0), &ctx()).await;
            assert!(session_live(&server, &a).await);
            assert!(server.dispatch(&adapter_dead(0), &a).await.is_empty());
        } else {
            assert_eq!(server.end_session(&a).await, SessionEnd::Released);
        }
        {
            let scene = server.scene.lock().await;
            assert!(scene.scope_holdings(&a_ns).is_empty());
            assert!(!scene.pending_actions.contains_key(&a_ns));
            assert_eq!(scene.scope_holdings(&b_ns).zones, 1, "B is untouched");
        }
        assert!(hub.lock().unwrap().list(&a_ns).is_empty());
        assert_eq!(hub.lock().unwrap().list(&b_ns).len(), 1);
        assert!(!server.state.knows(&a_ns));

        // The ended id is unknown now, for calls and for a second DELETE.
        assert!(!session_live(&server, &a).await);
        assert_eq!(server.end_session(&a).await, SessionEnd::Unknown);
        assert_eq!(
            server.end_session(&CallerContext::guest()).await,
            SessionEnd::Unauthenticated
        );
    }
}

/// R4.3 S5: a released session's armed waits return at once: `hud_input`
/// with its deadline reply, a question wait with `gone: cleared`.
#[tokio::test(start_paused = true)]
async fn ending_a_session_returns_its_armed_waits_at_once() {
    use std::task::Poll::Ready;
    let (server, _) = server();
    // A question can wake all waiters on its own. Also release a session
    // with only an input wait, which needs the explicit release wake.
    for (label, ask) in [("both", true), ("input", false)] {
        let caller = session(&server, label).await;
        let ns = scope_of(&server, &caller).namespace.clone();
        let arm = |tool, args| armed_call(&server, &caller, &ns, tool, args);
        let mut input = arm("hud_input", json!({"wait_ms": 30000}));
        let asked = ask.then(|| {
            let mut req = question("wait");
            req["wait_ms"] = json!(30000);
            arm("hud_publish", req)
        });
        assert_eq!(card_count(&server).await, usize::from(ask));
        assert!(input().is_pending(), "publishing alone supplies no input");
        assert_eq!(server.end_session(&caller).await, SessionEnd::Released);
        assert_eq!(input(), Ready(json!({"items": [], "remaining": 0})));
        if let Some(mut asked) = asked {
            assert_eq!(asked(), Ready(json!({"ok": true, "gone": "cleared"})));
        }
        assert!(!server.state.knows(&ns));
        assert_eq!(card_count(&server).await, 0);
        let registered = server.input_notifiers.agents.lock().unwrap();
        assert!(!registered.contains_key(&ns));
    }
}

/// R4.3 S6: the 65th session releases the least-recently-called idle one.
#[tokio::test]
async fn the_session_table_is_bounded_per_agent() {
    let (server, _) = server();
    let first = session(&server, "first").await;
    ok(&server, &first, "hud_publish", question("busy")).await;
    let mut rest = Vec::new();
    for i in 1..crate::scopes::MAX_SCOPES_PER_AGENT {
        rest.push(session(&server, &format!("s{i}")).await);
    }
    let newest = session(&server, "newest").await;
    assert_eq!(
        server.scopes.list().len(),
        crate::scopes::MAX_SCOPES_PER_AGENT
    );
    // The oldest holds a card, so the oldest idle session went instead.
    assert!(session_live(&server, &first).await);
    assert!(!session_live(&server, &rest[0]).await);
    assert!(session_live(&server, &newest).await);
    assert_eq!(card_count(&server).await, 1);
}

#[tokio::test]
async fn the_65th_session_reclaims_the_least_recently_called_dock_row_when_all_hold_content() {
    use crate::scopes::MAX_SCOPES_PER_AGENT;

    let (server, _) = server();
    configure_dock_fixture(&server, 240.0, 3).await;
    {
        let mut scene = server.scene.lock().await;
        let zone = notifications(&mut scene);
        zone.contention_policy = ContentionPolicy::Stack {
            max_depth: u8::try_from(MAX_SCOPES_PER_AGENT).unwrap(),
        };
        zone.max_publishers = u32::try_from(MAX_SCOPES_PER_AGENT).unwrap();
    }
    // B opened first. Publishing from A first makes A the least recently
    // called scope by the time the 65th initialize arrives.
    let b = session(&server, "dock-b").await;
    let a = session(&server, "dock-a").await;
    let a_ns = scope_of(&server, &a).namespace.clone();
    let b_ns = scope_of(&server, &b).namespace.clone();
    let publish = |level| json!({"surface": "dock:progress-bar", "params": {"level": level}});
    ok(&server, &a, "hud_publish", publish(0.25)).await;
    ok(&server, &b, "hud_publish", publish(0.75)).await;

    for index in 2..MAX_SCOPES_PER_AGENT {
        let filler = session(&server, &format!("filler-{index}")).await;
        ok(&server, &filler, "hud_publish", question("holding")).await;
    }
    let (a_name, b_id, b_name, b_record) = {
        let scene = server.scene.lock().await;
        let live = server.scopes.list();
        let held = scene.holding_namespaces();
        assert_eq!(live.len(), MAX_SCOPES_PER_AGENT);
        assert_eq!(held.len(), MAX_SCOPES_PER_AGENT);
        assert!(live.iter().all(|scope| held.contains(&scope.namespace)));
        assert_eq!(scene.dock_rows().len(), 2);
        assert_eq!(scene.dock_caption(&a_ns), Some("dock-a"));
        let a = scene.dock_instance(&a_ns, "progress-bar").unwrap();
        let b = scene.dock_instance(&b_ns, "progress-bar").unwrap();
        (
            a.instance_name.clone(),
            b.id,
            b.instance_name.clone(),
            scene.widget_registry.active_for_widget(&b.instance_name)[0].clone(),
        )
    };
    assert_eq!(card_count(&server).await, MAX_SCOPES_PER_AGENT - 2);

    let newest = session(&server, "newest").await;
    assert!(!session_live(&server, &a).await);
    for survivor in [&b, &newest] {
        assert!(session_live(&server, survivor).await);
    }
    assert_eq!(server.scopes.list().len(), MAX_SCOPES_PER_AGENT);
    assert_eq!(card_count(&server).await, MAX_SCOPES_PER_AGENT - 2);
    let scene = server.scene.lock().await;
    assert_eq!(scene.dock_rows().len(), 1);
    assert_eq!(scene.dock_rows()[0].namespace, b_ns);
    assert!(scene.dock_instance(&a_ns, "progress-bar").is_none());
    assert!(scene.dock_caption(&a_ns).is_none());
    assert!(!scene.widget_registry.instances.contains_key(&a_name));
    assert!(scene.widget_registry.active_for_widget(&a_name).is_empty());
    let b = scene.dock_instance(&b_ns, "progress-bar").unwrap();
    assert_eq!((b.id, &b.instance_name), (b_id, &b_name));
    assert_eq!(scene.widget_registry.active_for_widget(&b_name), [b_record]);
}

/// Native unread is per session: each session's discovery lists only its
/// own portals with their unread counts, and its publish replies report its
/// own portal's unread; another session's output never adds to them.
#[tokio::test]
async fn portal_unread_is_per_session() {
    let (server, _hub) = hub_portal(server().0);
    let a = session(&server, "tze-hud").await;
    let b = session(&server, "docs").await;
    let append = |id: &str, text: &str| json!({"surface":format!("portal:{id}"), "content":text});
    for text in ["one", "two", "three"] {
        ok(&server, &a, "hud_publish", append("main", text)).await;
    }
    ok(&server, &b, "hud_publish", append("side", "one")).await;
    let portals = |listed: &Value| -> Vec<(String, Value)> {
        listed["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["s"].as_str().unwrap().starts_with("portal:"))
            .map(|s| (s["s"].as_str().unwrap().to_owned(), s["unread"].clone()))
            .collect()
    };
    let seen_by_a = ok(&server, &a, "hud_surfaces", json!({})).await;
    assert_eq!(portals(&seen_by_a), [("portal:main".to_owned(), json!(3))]);
    let seen_by_b = ok(&server, &b, "hud_surfaces", json!({})).await;
    assert_eq!(portals(&seen_by_b), [("portal:side".to_owned(), json!(1))]);
    let unscoped = ok(&server, &ctx(), "hud_surfaces", json!({})).await;
    assert!(portals(&unscoped).is_empty());
    // B's publish reports only its own portal's unread.
    let next = ok(&server, &b, "hud_publish", append("side", "two")).await;
    assert_eq!(next["unread"], 1, "{next}");
}

/// A refused relabel leaves the session label alone. An accepted delayed
/// relabel changes the live dock caption without renaming earlier cards.
#[tokio::test]
async fn a_refused_relabel_leaves_the_caption_alone() {
    use std::sync::atomic::AtomicUsize;

    let (server, _) = server();
    let wakes = Arc::new(AtomicUsize::new(0));
    let server = server.with_render_wake_notifier(RenderWakeNotifier::new({
        let wakes = Arc::clone(&wakes);
        move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        }
    }));
    let _first = session(&server, "tze-hud").await;
    let a = session(&server, "tze-hud").await;
    let caption_of = |scene: &tze_hud_scene::graph::SceneGraph, ns: &str| {
        cards(scene)
            .iter()
            .rev()
            .find(|r| r.publisher_namespace == ns)
            .and_then(|r| r.caption.clone())
    };
    let ns = scope_of(&server, &a).namespace.clone();
    // The agent's one allowed card is already up.
    ok(&server, &a, "hud_publish", question("first")).await;
    let (instance, expiry) = {
        let mut scene = server.scene.lock().await;
        notifications(&mut scene).max_publishers = 1;
        scene.set_dock_projection(
            &["gauge".into()],
            Some(projection("main", 1080.0, 4, vec![("gauge".into(), 2.0)])),
            NonZeroU64::new(10_000).unwrap(),
        );
        scene
            .publish_to_dock("gauge", HashMap::new(), &ns, None, 0, 0)
            .unwrap();
        assert_eq!(scene.dock_caption(&ns), Some("tze-hud (2)"));
        let instance = scene
            .dock_instance(&ns, "gauge")
            .unwrap()
            .instance_name
            .clone();
        let expiry = scene.widget_registry.active_publishes[&instance][0].expires_at_wall_us;
        (instance, expiry)
    };
    let before_plain = server.scene.lock().await.version;
    let mut plain_refused = question("plain-refused");
    plain_refused["key"] = json!("another");
    let (_, is_error) = call_as(&server, &a, "hud_publish", plain_refused).await;
    assert!(is_error);
    let plain_refusal_delta = server.scene.lock().await.version - before_plain;

    let before_refusal = wakes.load(Ordering::Relaxed);
    let version_before_refusal = server.scene.lock().await.version;
    let mut named = question("named");
    named["display_name"] = json!("release bot");
    named["key"] = json!("another"); // a keyed replacement is never capped
    let (err, is_error) = call_as(&server, &a, "hud_publish", named.clone()).await;
    assert!(is_error, "{err}");
    assert_ne!(
        err["code"], "INVALID_ARGUMENT",
        "refused by the scene: {err}"
    );
    assert_eq!(
        scope_of(&server, &a).label().as_deref(),
        Some("tze-hud (2)")
    );
    assert_eq!(
        server.scene.lock().await.dock_caption(&ns),
        Some("tze-hud (2)")
    );
    assert_eq!(
        server.scene.lock().await.version - version_before_refusal,
        plain_refusal_delta,
        "refused publish carrying display_name must not add extra scene.version bumps"
    );
    assert_eq!(wakes.load(Ordering::Relaxed), before_refusal);

    // With room again, an ordinary card carries the previous label.
    {
        let mut scene = server.scene.lock().await;
        notifications(&mut scene).max_publishers = 8;
    }
    ok(&server, &a, "hud_publish", question("plain")).await;
    let (version, geometry) = {
        let scene = server.scene.lock().await;
        assert_eq!(caption_of(&scene, &ns).as_deref(), Some("tze-hud (2)"));
        (scene.version, scene.geometry_epoch)
    };
    let before_delay = wakes.load(Ordering::Relaxed);
    named["delay_ms"] = json!(5_000);
    ok(&server, &a, "hud_publish", named.clone()).await;
    {
        let scene = server.scene.lock().await;
        assert_eq!(scene.dock_caption(&ns), Some("release bot"));
        assert_eq!(caption_of(&scene, &ns).as_deref(), Some("tze-hud (2)"));
        assert!(
            scene.version > version,
            "existing lease touch invalidates rendering"
        );
        assert_eq!(scene.geometry_epoch, geometry);
    }
    assert_eq!(wakes.load(Ordering::Relaxed), before_delay + 1);
    ok(&server, &a, "hud_publish", named).await;
    let scene = server.scene.lock().await;
    assert_eq!(scene.dock_caption(&ns), Some("release bot"));
    assert_eq!(caption_of(&scene, &ns).as_deref(), Some("tze-hud (2)"));
    assert_eq!(
        scene.widget_registry.active_publishes[&instance][0].expires_at_wall_us,
        expiry
    );
    assert_eq!(scene.geometry_epoch, geometry);
}

fn projection(
    target: &str,
    height: f32,
    rows: usize,
    aspect_ratios: Vec<(String, f64)>,
) -> DockProjection {
    let display = tze_hud_scene::Rect::new(0.0, 0.0, 1920.0, height);
    let metrics = DockMetrics {
        row_height: 52.0,
        caption_width: 96.0,
        gap: 8.0,
    };
    let layout = DockLayout::new(
        display,
        rows,
        metrics,
        aspect_ratios.iter().map(|(_, r)| *r),
    );
    DockProjection {
        target: Some(target.into()),
        layout,
        pixels_per_dp: 1.0,
        aspect_ratios,
    }
}

async fn configure_dock_fixture(server: &McpServer, height: f32, max_rows: usize) {
    let mut scene = server.scene.lock().await;
    let mut definition = scene
        .widget_registry
        .get_definition("gauge")
        .unwrap()
        .clone();
    let ratios: [(String, f64); 2] = [
        ("progress-bar".into(), 360.0 / 52.0),
        ("countdown".into(), 160.0 / 52.0),
    ];
    for (kind, _) in &ratios {
        definition.id = kind.clone();
        scene
            .widget_registry
            .register_definition(definition.clone());
    }
    scene.set_dock_projection(
        &[
            "progress-bar".into(),
            "countdown".into(),
            "progress-bar".into(),
        ],
        Some(projection("DISPLAY", height, max_rows, ratios.into())),
        NonZeroU64::new(10_000).unwrap(),
    );
}

fn entry(result: &Value, name: &str) -> Value {
    result["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["s"] == name)
        .expect("listed surface")
        .clone()
}

fn dock_entry(result: &Value, kind: &str) -> Value {
    entry(result, &format!("dock:{kind}"))
}

async fn discovery(server: &McpServer, caller: &CallerContext) -> Value {
    ok(server, caller, "hud_surfaces", json!({})).await
}

async fn dock_tool_error(
    server: &McpServer,
    caller: &CallerContext,
    tool: &str,
    args: Value,
    code: &str,
) -> Value {
    let (reply, is_error) = call_as(server, caller, tool, args).await;
    assert!(is_error, "{tool} unexpectedly succeeded: {reply}");
    assert_eq!(reply["code"], code, "{tool}: {reply}");
    reply
}

#[tokio::test]
async fn dock_tools_isolate_scope_and_hold_only_live_publications() {
    let (server, clock) = server();
    let wakes = Arc::new(AtomicU64::new(0));
    let server = server.with_render_wake_notifier(RenderWakeNotifier::new({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        }
    }));
    let (a, b, bare) = (
        session(&server, "a").await,
        session(&server, "b").await,
        ctx(),
    );
    let a_ns = scope_of(&server, &a).namespace.clone();
    let b_ns = scope_of(&server, &b).namespace.clone();
    let original = discovery(&server, &a).await;
    let old_tools = rpc(&server, &a, "tools/list", json!({})).await;
    configure_dock_fixture(&server, 600.0, 4).await;
    let configured = discovery(&server, &a).await;
    let entries = configured["surfaces"].as_array().unwrap();
    let ordinary: Vec<_> = entries
        .iter()
        .filter(|entry| !entry["s"].as_str().unwrap().starts_with("dock:"))
        .cloned()
        .collect();
    assert_eq!(
        serde_json::to_string(&ordinary).unwrap(),
        original["surfaces"].to_string()
    );
    assert_eq!(
        entries
            .iter()
            .filter_map(|entry| entry["s"].as_str().unwrap().strip_prefix("dock:"))
            .collect::<Vec<_>>(),
        ["progress-bar", "countdown"]
    );
    assert_eq!(rpc(&server, &a, "tools/list", json!({})).await, old_tools);
    let requested = |level| json!({"surface":"dock:progress-bar","params":{"level":level}});
    let initial = dock_entry(&configured, "progress-bar");
    assert_eq!(initial["params"]["level"], "number 0..1");
    assert!(!entries.iter().any(|entry| entry["s"] == "zone:dock"));

    for (caller, level, ttl_ms) in [(&a, 0.25, 0), (&b, 0.50, 20_000), (&bare, 0.75, 0)] {
        let mut args = requested(level);
        args["ttl_ms"] = json!(ttl_ms);
        args["delay_ms"] = json!(0);
        assert_eq!(
            ok(&server, caller, "hud_publish", args).await["expires_in_ms"],
            10_000
        );
    }
    let (private, a_id) = {
        let scene = server.scene.lock().await;
        assert_eq!(scene.dock_rows().len(), 3);
        let own = scene.dock_instance(&a_ns, "progress-bar").unwrap();
        let peer = scene.dock_instance(&b_ns, "progress-bar").unwrap();
        let script = scene
            .dock_instance(owner_agent_of(&a_ns), "progress-bar")
            .unwrap();
        assert_ne!(own.id, peer.id);
        assert_ne!(script.id, own.id);
        assert_ne!(script.id, peer.id);
        assert!(scene.dock_caption(owner_agent_of(&a_ns)).is_none());
        (own.instance_name.clone(), own.id)
    };
    ok(&server, &a, "hud_publish", requested(0.9)).await;
    {
        let scene = server.scene.lock().await;
        assert_eq!(scene.dock_instance(&a_ns, "progress-bar").unwrap().id, a_id);
        assert_eq!(
            scene
                .dock_instance(&b_ns, "progress-bar")
                .unwrap()
                .current_params["level"],
            WidgetParameterValue::F32(0.5)
        );
    }
    let names = discovery(&server, &a).await;
    assert!(!names.to_string().contains(&private));
    assert_eq!(dock_entry(&names, "progress-bar")["held"], true);
    assert!(dock_entry(&names, "progress-bar").get("busy").is_none());
    let third = session(&server, "uninvolved").await;
    assert_eq!(
        dock_entry(&discovery(&server, &third).await, "progress-bar"),
        initial
    );

    let alias = format!("widget:{private}");
    for (tool, params, code) in [
        (
            "hud_publish",
            json!({"surface": alias, "params":{"undeclared":0}}),
            "WIDGET_NOT_FOUND",
        ),
        (
            "hud_hold",
            json!({"surface": alias, "ttl_ms": 50}),
            "NOT_HELD",
        ),
        ("hud_clear", json!({"surface": alias}), "WIDGET_NOT_FOUND"),
    ] {
        dock_tool_error(&server, &a, tool, params, code).await;
    }
    let hold = |ttl| json!({"surface":"dock:progress-bar","ttl_ms":ttl});
    clock.advance(1_500);
    assert_eq!(
        ok(&server, &a, "hud_hold", hold(0)).await["expires_in_ms"],
        8_500
    );
    assert_eq!(
        ok(&server, &a, "hud_hold", hold(20)).await["expires_in_ms"],
        20
    );
    let (lease, before_suspend) = {
        let mut scene = server.scene.lock().await;
        let record = scene.widget_registry.active_for_widget(&private)[0].clone();
        let lease = record.lease_id.unwrap();
        let now_ms = scene.now_wall_us() / 1000;
        scene.suspend_lease(&lease, now_ms).unwrap();
        scene.pause_widget_ttls();
        (lease, record)
    };
    let wakes_before_pause_refusal = wakes.load(Ordering::Relaxed);
    let paused_version = server.scene.lock().await.version;
    clock.advance(20);
    assert_eq!(
        dock_entry(&discovery(&server, &a).await, "progress-bar")["expires_in_ms"],
        20
    );
    dock_tool_error(&server, &a, "hud_hold", hold(0), "SAFE_MODE_ACTIVE").await;
    dock_tool_error(
        &server,
        &a,
        "hud_publish",
        requested(0.1),
        "SAFE_MODE_ACTIVE",
    )
    .await;
    {
        let mut scene = server.scene.lock().await;
        assert_eq!(scene.version, paused_version);
        assert_eq!(
            scene.widget_registry.active_for_widget(&private),
            [before_suspend]
        );
        assert_eq!(scene.leases[&lease].state, LeaseState::Suspended);
        assert_eq!(wakes.load(Ordering::Relaxed), wakes_before_pause_refusal);
        let now_ms = scene.now_wall_us() / 1000;
        scene.resume_lease(&lease, now_ms).unwrap();
        scene.resume_widget_ttls();
    }
    clock.advance(20);
    let (version, leases, expired) = {
        let scene = server.scene.lock().await;
        (
            scene.version,
            scene.leases.clone(),
            scene.widget_registry.active_for_widget(&private)[0].clone(),
        )
    };
    let wakes_before_expired_refusal = wakes.load(Ordering::Relaxed);
    assert_eq!(
        dock_entry(&discovery(&server, &a).await, "progress-bar"),
        initial
    );
    dock_tool_error(&server, &a, "hud_hold", hold(0), "NOT_HELD").await;
    {
        let scene = server.scene.lock().await;
        assert_eq!(scene.version, version);
        assert_eq!(scene.leases, leases);
        assert_eq!(scene.widget_registry.active_for_widget(&private), [expired]);
        assert_eq!(wakes.load(Ordering::Relaxed), wakes_before_expired_refusal);
    }
    let args = json!({"surface":"dock:progress-bar"});
    ok(&server, &a, "hud_clear", args).await;
    assert_eq!(
        dock_entry(&discovery(&server, &a).await, "progress-bar"),
        initial
    );
    assert_eq!(
        dock_entry(&discovery(&server, &b).await, "progress-bar")["held"],
        true
    );
    ok(&server, &a, "hud_publish", requested(0.1)).await;
    assert_eq!(server.end_session(&a).await, SessionEnd::Released);
    let scene = server.scene.lock().await;
    assert!(scene.dock_instance(&a_ns, "progress-bar").is_none());
    assert!(scene.dock_instance(&b_ns, "progress-bar").is_some());
    assert!(
        scene
            .dock_instance(owner_agent_of(&a_ns), "progress-bar")
            .is_some()
    );
}

#[tokio::test]
async fn dock_refusal_preserves_sparse_rows_and_mcp_leases() {
    use tze_hud_scene::dock::{DockPointer, DockWidgetSlot};

    let (server, clock) = server();
    let wakes = Arc::new(AtomicU64::new(0));
    let server = server.with_render_wake_notifier(RenderWakeNotifier::new({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        }
    }));
    configure_dock_fixture(&server, 240.0, 3).await;
    let (a, b, c, d) = (
        session(&server, "a").await,
        session(&server, "b").await,
        session(&server, "c").await,
        session(&server, "d").await,
    );
    let d_ns = scope_of(&server, &d).namespace.clone();
    let b_ns = scope_of(&server, &b).namespace.clone();
    let args = json!({"surface":"dock:progress-bar","params":{"level":0.25}});
    for caller in [&a, &b, &c] {
        ok(&server, caller, "hud_publish", args.clone()).await;
    }
    {
        let mut scene = server.scene.lock().await;
        let display = scene.dock_projection().unwrap().layout.display;
        assert_eq!(scene.dock_projection().unwrap().layout.capacity, 3);
        scene.certify_dock_passive_column("DISPLAY", display);
        scene
            .dock_passive_column()
            .unwrap()
            .observe(DockPointer::Inside);
    }
    let clear_args = json!({"surface":"dock:progress-bar"});
    ok(&server, &a, "hud_clear", clear_args).await;
    let pose = |scene: &SceneGraph| {
        let widget = scene.dock_instance(&b_ns, "progress-bar").unwrap();
        let DockWidgetSlot::Placed(bounds) = scene.dock_widget_slot(&widget.instance_name) else {
            panic!("B remains placed");
        };
        (scene.dock_caption_rect(0), bounds)
    };
    let held_pose = pose(&*server.scene.lock().await);
    for existing in [false, true] {
        if existing {
            let args = json!({"surface":"widget:gauge","params":{"level":0.8},"delay_ms":5_000});
            let ordinary = ok(&server, &d, "hud_publish", args).await;
            assert_eq!(ordinary, json!({"ok":true}));
        }
        assert_eq!(server.state.knows(&d_ns), existing);
        let (version, epoch, leases, snapshot) = {
            let scene = server.scene.lock().await;
            assert_eq!(scene.dock_rows().len(), 2);
            (
                scene.version,
                scene.geometry_epoch,
                scene.leases.clone(),
                scene.take_snapshot(scene.now_wall_us(), 0),
            )
        };
        let wakes_before = wakes.load(Ordering::Relaxed);
        // Advancing time makes an unintended renewal apparent.
        clock.advance(1);
        let reply =
            dock_tool_error(&server, &d, "hud_publish", args.clone(), "CONTENT_REJECTED").await;
        assert_eq!(reply["hint"], "dock full; show this in a card");
        assert_eq!(server.state.knows(&d_ns), existing);
        let scene = server.scene.lock().await;
        assert_eq!(scene.version, version);
        assert_eq!(scene.geometry_epoch, epoch);
        assert_eq!(scene.leases, leases);
        assert_eq!(scene.take_snapshot(snapshot.snapshot_wall_us, 0), snapshot);
        assert_eq!(pose(&scene), held_pose);
        assert_eq!(wakes.load(Ordering::Relaxed), wakes_before);
    }
    let version = server.scene.lock().await.version;
    let wakes_before = wakes.load(Ordering::Relaxed);
    for key in [json!(""), json!("known"), Value::Null] {
        let mut keyed = args.clone();
        keyed["key"] = key.clone();
        for (tool, arguments) in [
            ("hud_publish", keyed),
            (
                "hud_clear",
                json!({"surface":"dock:progress-bar","key":key}),
            ),
        ] {
            let reply = dock_tool_error(&server, &b, tool, arguments, "INVALID_ARGUMENT").await;
            assert_eq!(
                reply["hint"],
                "one dock widget per type per session; no key"
            );
        }
    }
    for (field, value) in [
        ("delay_ms", json!(1)),
        ("display_name", json!("display")),
        ("display_name", Value::Null),
    ] {
        let mut misplaced = args.clone();
        misplaced[field] = value;
        dock_tool_error(&server, &b, "hud_publish", misplaced, "INVALID_ARGUMENT").await;
    }
    let unknown = format!("dock:{}", "未知".repeat(200));
    let reply = dock_tool_error(
        &server,
        &d,
        "hud_publish",
        json!({"surface":unknown,"params":{}}),
        "WIDGET_NOT_FOUND",
    )
    .await;
    assert_eq!(reply["hint"], "dock accepts: progress-bar, countdown");
    let misplaced = dock_tool_error(
        &server,
        &d,
        "hud_publish",
        json!({"surface":unknown,"content":{"text":"not a widget param"}}),
        "INVALID_ARGUMENT",
    )
    .await;
    assert_eq!(misplaced["hint"], "content doesn't apply to dock widgets");
    dock_tool_error(
        &server,
        &d,
        "hud_publish",
        json!({"surface":"dock:progress-bar","params":{"level":2}}),
        "WIDGET_PARAMETER_INVALID",
    )
    .await;
    assert_eq!(server.scene.lock().await.version, version);
    assert_eq!(wakes.load(Ordering::Relaxed), wakes_before);

    let args = json!({"surface":"dock:progress-bar","params":{"level":0.75}});
    ok(&server, &b, "hud_publish", args).await;
    let args = json!({"surface":"dock:countdown","params":{"level":0.5}});
    ok(&server, &b, "hud_publish", args).await;
    let scene = server.scene.lock().await;
    assert_eq!(scene.dock_rows().len(), 2);
    assert_eq!(pose(&scene), held_pose);
    let [pending] = scene.scheduled_publications.as_slice() else {
        panic!("only the ordinary delay is queued");
    };
    assert_eq!(pending.publisher.namespace, d_ns);
}

#[tokio::test]
async fn dock_tools_require_the_widget_wildcard_and_keep_ordinary_names() {
    let clock = TestClock::new(1_000);
    let mut scene = scene(&clock);
    let mut ordinary = scene.widget_registry.instances["gauge"].clone();
    ordinary.id = SceneId::new();
    ordinary.instance_name = "dock:ordinary".into();
    scene.widget_registry.register_instance(ordinary);
    let mut agents = AgentDirectory::default();
    let grants = [
        "publish_widget:progress-bar",
        "publish_widget:dock:ordinary",
    ];
    agents.insert(
        "single",
        hash_psk("single-widget"),
        grants.map(str::to_owned).into(),
    );
    agents.insert(
        "wildcard",
        hash_psk("wildcard-widget"),
        vec!["publish_widget:*".into()],
    );
    let server = McpServer::new(scene).with_config(McpConfig::with_agents(agents.shared()));
    configure_dock_fixture(&server, 600.0, 2).await;
    let single = CallerContext::with_bearer("single-widget");
    let wildcard = CallerContext::with_bearer("wildcard-widget");
    let dock = "dock:progress-bar";
    let publish = json!({"surface":dock,"params":{}});
    for (tool, args) in [
        ("hud_publish", publish.clone()),
        ("hud_hold", json!({"surface":dock,"ttl_ms":0})),
        ("hud_clear", json!({"surface":dock})),
    ] {
        let reply = dock_tool_error(&server, &single, tool, args, "NOT_ALLOWED").await;
        assert!(reply["hint"].as_str().unwrap().contains("widget:*"));
    }
    let listing = discovery(&server, &single).await;
    let entries = listing["surfaces"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["s"], "widget:dock:ordinary");
    assert!(!server.state.knows("single"));
    let gauge = json!({"surface":"widget:dock:ordinary","params":{"level":0.5}});
    ok(&server, &single, "hud_publish", gauge).await;
    ok(&server, &wildcard, "hud_publish", publish).await;
    let own = discovery(&server, &wildcard).await;
    assert_eq!(dock_entry(&own, "progress-bar")["held"], true);
    let visible = discovery(&server, &single).await;
    assert_eq!(visible["surfaces"].as_array().unwrap().len(), 1);

    let long_type = "very-long-widget-".repeat(16) + "type";
    {
        let mut scene = server.scene.lock().await;
        let mut definition = scene
            .widget_registry
            .get_definition("gauge")
            .unwrap()
            .clone();
        definition.id = long_type.clone();
        scene.widget_registry.register_definition(definition);
        scene.set_dock_projection(
            std::slice::from_ref(&long_type),
            None,
            NonZeroU64::new(10_000).unwrap(),
        );
    }
    let unknown = dock_tool_error(
        &server,
        &wildcard,
        "hud_publish",
        json!({"surface":format!("dock:{}", "未知".repeat(200)), "params":{}}),
        "WIDGET_NOT_FOUND",
    )
    .await;
    assert_eq!(
        unknown["hint"],
        "dock type unavailable; see dock types in hud_surfaces"
    );
    let not_held = dock_tool_error(
        &server,
        &wildcard,
        "hud_hold",
        json!({"surface":format!("dock:{long_type}"), "ttl_ms":0}),
        "NOT_HELD",
    )
    .await;
    let bpe = tiktoken_rs::o200k_base().expect("bundled o200k_base vocabulary");
    for reply in [unknown, not_held] {
        let hint = reply["hint"].as_str().unwrap();
        assert!(!hint.contains(&long_type));
        assert!(bpe.encode_with_special_tokens(hint).len() <= 60, "{hint}");
    }
}

/// R10.6 S1, S4, S11, S12: initialized primary scopes appear in the roster
/// without publishing; display_name updates the caption; PR #N scope appears
/// marked waiting and leaves on DELETE; linked sibling has no row and its
/// unanswered card marks its parent waiting.
#[tokio::test]
async fn dock_roster_tracks_mcp_scopes_pr_scopes_and_sibling_waiting() {
    use tze_hud_scene::dock::DockRowSection;

    let (server, _) = server();
    {
        let mut scene = server.scene.lock().await;
        scene.set_dock_projection(
            &[],
            Some(projection("PRIMARY", 1080.0, 16, vec![])),
            NonZeroU64::new(60_000).unwrap(),
        );
        scene.set_dock_roster_enabled(true);
    }

    let primary = session(&server, "tze-hud").await;
    let sibling = open(&server, json!({PARENT_META_KEY: primary.session_id})).await;
    let pr = session(&server, "PR #42").await;

    {
        let scene = server.scene.lock().await;
        let view = scene.dock_roster_view().unwrap();
        let names: Vec<_> = view
            .rows
            .iter()
            .map(|r| (r.session.as_deref(), r.section, r.waiting))
            .collect();
        assert_eq!(
            names,
            vec![
                (Some("tze-hud"), DockRowSection::Roster, false),
                (Some("PR #42"), DockRowSection::Roster, false),
            ],
            "sibling must not get its own roster row"
        );
    }

    ok(&server, &sibling, "hud_publish", question("Sibling ask")).await;
    ok(&server, &pr, "hud_publish", question("PR review")).await;
    {
        let scene = server.scene.lock().await;
        let view = scene.dock_roster_view().unwrap();
        assert!(
            view.rows[0].waiting,
            "sibling question marks parent waiting"
        );
        assert!(view.rows[1].waiting, "PR #42 scope marked waiting");
    }

    assert_eq!(server.end_session(&pr).await, SessionEnd::Released);
    let args = json!({"surface":"zone:notification-area", "key":"note", "display_name":"release bot",
        "content":{"type":"notification","body":"info"}});
    ok(&server, &primary, "hud_publish", args).await;
    let args = json!({"surface": "zone:notification-area", "key": "build"});
    ok(&server, &sibling, "hud_clear", args).await;
    {
        let scene = server.scene.lock().await;
        let view = scene.dock_roster_view().unwrap();
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[0].session.as_deref(), Some("release bot"));
        assert!(!view.rows[0].waiting);
    }
}

async fn p_pub(s: &McpServer, w: &CallerContext, surface: &str) -> Value {
    let args = json!({"surface": surface, "key": "k", "content": "x"});
    ok(s, w, "hud_publish", args).await
}

async fn ack_all(s: &McpServer, w: &CallerContext, resp: &Value) -> Value {
    let ids: Vec<_> = resp["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["id"])
        .collect();
    ok(s, w, "hud_input", json!({"ack": ids})).await
}

async fn surf_pending(s: &McpServer, w: &CallerContext, name: &str) -> Option<u64> {
    let v = ok(s, w, "hud_surfaces", json!({})).await;
    let r = v["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["s"] == name)?;
    r.get("pending_input").and_then(Value::as_u64)
}

fn portal_reply(hub: &std::sync::Mutex<PortalHub>, ns: &str, id: &str) {
    let key = PortalKey::new(ns, id);
    hub.lock()
        .unwrap()
        .submit_reply(&key, "r".into(), 1)
        .unwrap();
}

/// REQ-pending-input-001..006, 009, 010: portal `hud_publish` sums target + sibling
/// portal replies and all zone kinds (callbacks, typed replies, dismisses, displaced
/// receipts; queued or delivered-unacked), adds no fields, preserves displaced cap/coalescing,
/// decrements on ACK, and keeps `hud_surfaces` portal-local.
#[tokio::test]
async fn portal_publish_pending_input_counts_scope_kinds_siblings_displaced_and_acks() {
    let (s, hub) = hub_portal(server().0);
    let (a, f) = (session(&s, "a").await, session(&s, "f").await);
    let ns = scope_of(&s, &a).namespace.clone();
    let p = "portal:main";
    let zero = json!({"ok": true, "reattached": false, "pending_input": 0});
    assert_eq!(p_pub(&s, &a, p).await, zero);
    portal_reply(&hub, &ns, "main");
    let r1 = p_pub(&s, &a, p).await;
    assert_eq!(r1["pending_input"], 1);
    let ok_k = |k: &String| matches!(k.as_str(), "ok" | "reattached" | "pending_input" | "unread");
    assert!(r1.as_object().unwrap().keys().all(ok_k));

    // Callback + sibling portal + delivered-unacked + hud_surfaces local (002, 006, 009, 010)
    p_pub(&s, &a, "portal:b").await;
    portal_reply(&hub, &ns, "b");
    ok(&s, &a, "hud_publish", question("cb")).await;
    activate(&s, card_of(&s, &ns).await, Some(0)).await;
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 3);
    let peek = ok(&s, &a, "hud_input", json!({"max_items": 0})).await;
    assert_eq!(peek["remaining"], 3);
    assert_eq!(surf_pending(&s, &a, p).await, Some(1));
    assert_eq!(surf_pending(&s, &a, "portal:b").await, Some(1));

    let del = ok(&s, &a, "hud_input", json!({"max_items": 1})).await;
    assert_eq!(del["items"][0]["action"], "yes");
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 3); // delivered-unacked stays counted
    let rem = ack_all(&s, &a, &del).await;
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 2);
    ack_all(&s, &a, &rem).await;
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 0);
    assert_eq!(surf_pending(&s, &a, p).await, None);

    // Typed reply (003) and human-X dismiss (004)
    let ask = json!({"surface": "zone:notification-area", "key": "ask",
        "content": {"title": "Why?", "actions": [{"label": "Reply", "reply": "reason"}]}});
    ok(&s, &a, "hud_publish", ask).await;
    let cid = card_of(&s, &ns).await;
    {
        let mut sc = s.scene.lock().await;
        let reg = render_card_control(&mut sc, cid, Some(0));
        sc.activate_notification(&reg, 0);
        sc.submit_notification_reply(&reg, "ship it".into(), 0)
            .unwrap();
    }
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 1);
    ok(&s, &a, "hud_publish", question("d")).await;
    activate(&s, card_of(&s, &ns).await, None).await;
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 2);
    let it = ok(&s, &a, "hud_input", json!({})).await;
    assert_eq!(it["items"][0]["action"], "reason");
    assert_eq!(it["items"][0]["text"], "ship it");
    assert_eq!(it["items"][1]["kind"], "dismiss");
    ack_all(&s, &a, &it).await;
    assert_eq!(p_pub(&s, &a, p).await["pending_input"], 0);

    // Displaced receipt coalescing + DISPLACED_RECEIPT_CAP = 5 preserved (005)
    let note = |k: Option<&str>, b: String| match k {
        Some(k) => json!({"surface": "zone:notification-area", "key": k, "content": {"body": b}}),
        None => json!({"surface": "zone:notification-area", "content": {"body": b}}),
    };
    for r in 0..2 {
        ok(&s, &a, "hud_publish", note(Some("k1"), format!("r{r}"))).await;
        for i in 0..5 {
            ok(&s, &f, "hud_publish", note(None, format!("f{r}-{i}"))).await;
        }
        assert_eq!(p_pub(&s, &a, p).await["pending_input"], 1);
    }
    let got = ok(&s, &a, "hud_input", json!({})).await;
    assert_eq!(got["items"].as_array().unwrap().len(), 1);
    assert_eq!(got["items"][0]["kind"], "displaced");
    assert_eq!(got["items"][0]["key"], "k1");
    ack_all(&s, &a, &got).await;
    for i in 0..12 {
        ok(&s, &a, "hud_publish", note(None, format!("u{i}"))).await;
        assert!(p_pub(&s, &a, p).await["pending_input"].as_u64().unwrap() <= 5);
    }
    let cap = ok(&s, &a, "hud_input", json!({})).await;
    let items = cap["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert!(items.iter().all(|i| i["kind"] == "displaced"));
}

/// REQ-pending-input-007: `wait_ms`-claimed answers are excluded while claimed or
/// consumed, and immediately counted if the armed wait is cancelled without consumption.
#[tokio::test(start_paused = true)]
async fn portal_publish_pending_input_excludes_wait_ms_claims_until_released() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let (s, _) = hub_portal(server().0);
    let a = session(&s, "a").await;
    let ns = scope_of(&s, &a).namespace.clone();
    let mut ask_args = question("wait-q");
    ask_args["wait_ms"] = json!(30000);
    for cancel in [false, true] {
        let mut cx = Context::from_waker(Waker::noop());
        let mut ask = Box::pin(ok(&s, &a, "hud_publish", ask_args.clone()));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        activate(&s, card_of(&s, &ns).await, Some(0)).await;
        assert_eq!(p_pub(&s, &a, "portal:main").await["pending_input"], 0);
        if cancel {
            drop(ask);
            assert_eq!(p_pub(&s, &a, "portal:main").await["pending_input"], 1);
            let got = ok(&s, &a, "hud_input", json!({})).await;
            assert_eq!(got["items"][0]["action"], "yes");
            ack_all(&s, &a, &got).await;
        } else {
            let Poll::Ready(ans) = ask.as_mut().poll(&mut cx) else {
                panic!("wait");
            };
            assert_eq!(ans["action"], "yes");
            assert_eq!(p_pub(&s, &a, "portal:main").await["pending_input"], 0);
        }
    }
    // Same guarantee for an armed portal wait: claimed reply stays excluded from pending_input
    // on sibling publishes until cancelled, then appears immediately.
    let portal_ask =
        json!({"surface":"portal:main","content":"Ship?","expects_reply":true,"wait_ms":30000});
    for cancel in [false, true] {
        let mut cx = Context::from_waker(Waker::noop());
        let mut ask = Box::pin(ok(&s, &a, "hud_publish", portal_ask.clone()));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        s.portals
            .as_ref()
            .unwrap()
            .submit_reply(&PortalKey::new(ns.clone(), "main"), "yes".into(), 0)
            .unwrap();
        assert_eq!(p_pub(&s, &a, "portal:other").await["pending_input"], 0);
        if cancel {
            drop(ask);
            assert_eq!(p_pub(&s, &a, "portal:other").await["pending_input"], 1);
            let got = ok(&s, &a, "hud_input", json!({})).await;
            assert_eq!(got["items"][0]["text"], "yes");
            ack_all(&s, &a, &got).await;
        } else {
            let Poll::Ready(ans) = ask.as_mut().poll(&mut cx) else {
                panic!("portal wait");
            };
            assert_eq!(ans["reply"], "yes");
            assert_eq!(p_pub(&s, &a, "portal:other").await["pending_input"], 0);
        }
    }
}

/// Portal wait reservations are keyed by (agent, scope, portal) and scope release
/// ends an armed portal wait at once with `gone: "cleared"`.
#[tokio::test]
async fn portal_publish_wait_is_scoped_and_ends_cleared_on_session_release() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let clock = TestClock::new(1_000);
    let mut agents = AgentDirectory::unrestricted(psk());
    agents.insert("foreign", hash_psk("f-key"), vec!["*".into()]);
    let s = McpServer::new(scene(&clock)).with_config(McpConfig::with_agents(agents.shared()));
    let (s, _) = hub_portal(s);
    let a = session(&s, "a").await;
    let b = session(&s, "b").await;
    let foreign = CallerContext::with_bearer("f-key");
    let a_ns = scope_of(&s, &a).namespace.clone();
    let b_ns = scope_of(&s, &b).namespace.clone();

    // Two scopes of the same agent and a foreign agent with the same portal id wait independently.
    let mut cx = Context::from_waker(Waker::noop());
    let mut wait_a = Box::pin(ok(
        &s,
        &a,
        "hud_publish",
        json!({"surface":"portal:shared","content":"A?","expects_reply":true,"wait_ms":30000}),
    ));
    let mut wait_b = Box::pin(ok(
        &s,
        &b,
        "hud_publish",
        json!({"surface":"portal:other","content":"B?","expects_reply":true,"wait_ms":30000}),
    ));
    let mut wait_f = Box::pin(ok(
        &s,
        &foreign,
        "hud_publish",
        json!({"surface":"portal:shared","content":"F?","expects_reply":true,"wait_ms":30000}),
    ));
    assert!(wait_a.as_mut().poll(&mut cx).is_pending());
    assert!(wait_b.as_mut().poll(&mut cx).is_pending());
    assert!(wait_f.as_mut().poll(&mut cx).is_pending());

    let portals = s.portals.as_ref().unwrap();
    portals
        .submit_reply(&PortalKey::new("foreign", "shared"), "from-f".into(), 0)
        .unwrap();
    assert!(wait_a.as_mut().poll(&mut cx).is_pending());
    assert!(wait_b.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(ans_f) = wait_f.as_mut().poll(&mut cx) else {
        panic!("foreign reply wakes only foreign wait");
    };
    assert_eq!(ans_f["reply"], "from-f");

    portals
        .submit_reply(&PortalKey::new(b_ns, "other"), "from-b".into(), 0)
        .unwrap();
    assert!(wait_a.as_mut().poll(&mut cx).is_pending());
    let Poll::Ready(ans_b) = wait_b.as_mut().poll(&mut cx) else {
        panic!("scope B reply wakes only scope B wait");
    };
    assert_eq!(ans_b["reply"], "from-b");
    drop(wait_a);

    // Scope release ends an armed portal wait at once with gone:"cleared".
    let mut probe = s.input_notifiers.observe_input_wait(&a_ns);
    let ask_req = json!({
        "jsonrpc": "2.0",
        "id": probe.request_id(),
        "method": "tools/call",
        "params": {
            "name": "hud_publish",
            "arguments": {"surface":"portal:shared","content":"End?","expects_reply":true,"wait_ms":30000}
        }
    })
    .to_string();
    let (raw, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(s.dispatch(&ask_req, &a), async {
            assert!(probe.wait_until_waiting().await);
            assert_eq!(s.end_session(&a).await, SessionEnd::Released);
        })
    })
    .await
    .expect("session release ends armed portal wait at once");
    let resp: Value = serde_json::from_str(&raw).unwrap();
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let body: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body, json!({"ok": true, "gone": "cleared"}));
}

/// REQ-pending-input-008: scoped sessions, unscoped caller (same PSK), and foreign
/// agents are isolated, and portal-only calls never allocate phantom `AgentState`.
#[tokio::test]
async fn portal_publish_pending_input_isolates_scopes_unscoped_and_foreign_agents() {
    let clock = TestClock::new(1_000);
    let mut agents = AgentDirectory::unrestricted(psk());
    agents.insert("foreign", hash_psk("f-key"), vec!["*".into()]);
    let s = McpServer::new(scene(&clock)).with_config(McpConfig::with_agents(agents.shared()));
    let (s, hub) = hub_portal(s);
    let (a, b) = (session(&s, "a").await, session(&s, "b").await);
    let (pu, fc) = (ctx(), CallerContext::with_bearer("f-key"));
    let a_ns = scope_of(&s, &a).namespace.clone();
    let b_ns = scope_of(&s, &b).namespace.clone();
    let p_ns = psk_agent();
    for (w, pid, ns, add) in [
        (&a, "pa", a_ns.as_str(), false),
        (&b, "pb", b_ns.as_str(), true),
        (&pu, "pu", p_ns.as_str(), true),
        (&fc, "pf", "foreign", true),
    ] {
        p_pub(&s, w, &format!("portal:{pid}")).await;
        if add {
            ok(&s, w, "hud_publish", question(pid)).await;
            activate(&s, card_of(&s, ns).await, Some(0)).await;
            portal_reply(&hub, ns, pid);
        }
    }
    assert_eq!(p_pub(&s, &a, "portal:pa").await["pending_input"], 0);
    assert!(!s.state.knows(&a_ns));
    for (w, p) in [(&b, "portal:pb"), (&pu, "portal:pu"), (&fc, "portal:pf")] {
        assert_eq!(p_pub(&s, w, p).await["pending_input"], 2);
    }
}
