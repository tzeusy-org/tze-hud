use super::*;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use tze_hud_portal::hub::{PortalHub, PortalKey, PortalStatus};
use tze_hud_scene::config::hash_psk;
use tze_hud_scene::graph::PendingActionKind;
use tze_hud_scene::{
    PendingAction, SceneId, TestClock,
    types::{
        ContentionPolicy, GeometryPolicy, LeaseState, RenderingPolicy, Rgba, WidgetDefinition,
        WidgetInstance, WidgetParamConstraints, WidgetParamType, WidgetParameterDeclaration,
        WidgetParameterValue, ZoneContent, ZoneRegistry,
    },
};

/// Every MCP safe-mode refusal's hint.
const PAUSED_HINT: &str =
    "the human paused agents; carry on in chat and retry at your next milestone";

const TEST_PSK: &str = "test-psk-do-not-use-in-production";

fn psk() -> String {
    std::env::var("MCP_TEST_PSK").unwrap_or_else(|_| TEST_PSK.to_string())
}

fn ctx() -> CallerContext {
    CallerContext::with_bearer(psk())
}

/// A scene with the default zones and a `gauge` widget, on a test clock.
fn scene(clock: &TestClock) -> SceneGraph {
    let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
    scene.zone_registry = ZoneRegistry::with_defaults();
    let tab_id = scene.create_tab("Main", 0).expect("create tab");
    let f32_range = WidgetParamConstraints {
        f32_min: Some(0.0),
        f32_max: Some(1.0),
        ..Default::default()
    };
    scene.widget_registry.register_definition(WidgetDefinition {
        id: "gauge".into(),
        name: "Gauge".into(),
        description: "gauge".into(),
        parameter_schema: vec![
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "level".into(),
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: Some(f32_range),
            },
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "label".into(),
                param_type: WidgetParamType::String,
                default_value: WidgetParameterValue::String(String::new()),
                constraints: None,
            },
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "color".into(),
                param_type: WidgetParamType::Color,
                default_value: WidgetParameterValue::Color(Rgba {
                    r: 0.0,
                    g: 0.0,
                    b: 1.0,
                    a: 1.0,
                }),
                constraints: None,
            },
        ],
        layers: vec![],
        gpu_layers: Vec::new(),
        view_box: None,
        default_geometry_policy: GeometryPolicy::Relative {
            x_pct: 0.0,
            y_pct: 0.0,
            width_pct: 0.2,
            height_pct: 0.5,
        },
        default_rendering_policy: RenderingPolicy::default(),
        default_contention_policy: ContentionPolicy::LatestWins,
        max_publishers: WidgetDefinition::default_max_publishers(),
        ephemeral: false,
        hover_behavior: None,
    });
    scene.widget_registry.register_instance(WidgetInstance {
        id: SceneId::new(),
        widget_type_name: "gauge".into(),
        tab_id,
        geometry_override: None,
        contention_override: None,
        instance_name: "gauge".into(),
        current_params: HashMap::from([
            ("level".into(), WidgetParameterValue::F32(0.0)),
            ("label".into(), WidgetParameterValue::String(String::new())),
        ]),
        auto_clear_ms: None,
    });
    scene
}

fn server() -> (McpServer, TestClock) {
    let clock = TestClock::new(1_000);
    let server = McpServer::new(scene(&clock)).with_config(McpConfig::with_psk(psk()));
    (server, clock)
}

/// A server whose only agent `bot` may use `zone:subtitle` and `widget:gauge`.
fn restricted_server() -> McpServer {
    let clock = TestClock::new(1_000);
    let mut agents = AgentDirectory::default();
    agents.insert(
        "bot",
        hash_psk("bot-key"),
        vec![
            "publish_zone:subtitle".to_string(),
            "publish_widget:gauge".to_string(),
        ],
    );
    McpServer::new(scene(&clock)).with_config(McpConfig::with_agents(agents.shared()))
}

async fn rpc(server: &McpServer, ctx: &CallerContext, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let raw = server.dispatch(&body.to_string(), ctx).await;
    serde_json::from_str(&raw).expect("JSON response")
}

/// Call a tool; returns (decoded text block, isError).
async fn call_as(
    server: &McpServer,
    ctx: &CallerContext,
    tool: &str,
    args: Value,
) -> (Value, bool) {
    let params = json!({"name": tool, "arguments": args});
    decoded_tool_reply(rpc(server, ctx, "tools/call", params).await)
}

fn decoded_tool_reply(resp: Value) -> (Value, bool) {
    assert!(resp["error"].is_null(), "protocol error: {resp}");
    let result = &resp["result"];
    let content = result["content"].as_array().expect("content blocks");
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    let text: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    (text, result["isError"] == true)
}

/// Poll a real dispatch once into its correlated wait. Subsequent checks
/// must either find it armed again or see a wake and a complete reply.
fn armed_call<'a>(
    server: &'a McpServer,
    caller: &'a CallerContext,
    namespace: &str,
    tool: &str,
    args: Value,
) -> impl FnMut() -> std::task::Poll<Value> + use<'a> {
    use std::task::{Context, Wake, Waker};
    struct Signal(AtomicBool);
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let signal = Arc::new(Signal(AtomicBool::new(false)));
    let waker = Waker::from(signal.clone());
    let probe = server.input_notifiers.observe_input_wait(namespace);
    let body = json!({"jsonrpc": "2.0", "id": probe.request_id(), "method": "tools/call",
        "params": {"name": tool, "arguments": args}})
    .to_string();
    let mut call = Box::pin(async move { server.dispatch(&body, caller).await });
    let armed_at = tokio::time::Instant::now();
    let mut check = move || {
        let woken = signal.0.swap(false, Ordering::Relaxed);
        let reply = call.as_mut().poll(&mut Context::from_waker(&waker));
        assert_eq!(tokio::time::Instant::now(), armed_at, "a timer advanced");
        assert_eq!(reply.is_pending(), probe.is_waiting());
        reply.map(|raw| {
            assert!(woken, "completion must wake the waiting task");
            let response: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(response["id"], probe.request_id());
            let (value, error) = decoded_tool_reply(response);
            assert!(!error, "{value}");
            value
        })
    };
    assert!(check().is_pending());
    check
}

async fn call(server: &McpServer, tool: &str, args: Value) -> Value {
    let (v, is_error) = call_as(server, &ctx(), tool, args).await;
    assert!(!is_error, "{tool} failed: {v}");
    v
}

async fn call_err(server: &McpServer, tool: &str, args: Value) -> Value {
    let (v, is_error) = call_as(server, &ctx(), tool, args).await;
    assert!(is_error, "{tool} should fail: {v}");
    v
}

// ── Transport ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn initialize_handshake_and_tools_list() {
    let (server, _) = server();
    let init = rpc(
        &server,
        &ctx(),
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
    )
    .await;
    assert_eq!(
        init["result"]["protocolVersion"],
        crate::schema::PROTOCOL_VERSION
    );
    assert_eq!(
        init["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(
        server.dispatch(&note.to_string(), &ctx()).await,
        "",
        "notifications get no response"
    );

    let list = rpc(&server, &ctx(), "tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
}

/// The paired stdio adapter consumes `notifications/initialized` and never
/// forwards it, so the runtime must answer without it.
#[tokio::test]
async fn tools_answer_without_the_initialized_notification() {
    let (server, _) = server();
    let init = rpc(&server, &ctx(), "initialize", json!({})).await;
    assert!(init["result"].is_object(), "{init}");
    let list = rpc(&server, &ctx(), "tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
    let ping = rpc(&server, &ctx(), "ping", json!({})).await;
    assert_eq!(ping["result"], json!({}));
}

#[tokio::test]
async fn bare_tool_methods_are_gone() {
    let (server, _) = server();
    for method in [
        "hud_publish",
        "publish_to_zone",
        "list_zones",
        "portal_projection_attach",
    ] {
        let resp = rpc(&server, &ctx(), method, json!({})).await;
        assert_eq!(resp["error"]["code"], -32601, "{method}");
    }
}

#[tokio::test]
async fn unknown_tool_is_a_protocol_error() {
    let (server, _) = server();
    let resp = rpc(
        &server,
        &ctx(),
        "tools/call",
        json!({"name": "create_tile", "arguments": {}}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn missing_or_unknown_psk_is_unauthenticated() {
    let (server, _) = server();
    for c in [CallerContext::guest(), CallerContext::with_bearer("nope")] {
        let resp = rpc(&server, &c, "tools/list", json!({})).await;
        assert_eq!(resp["error"]["code"], -32004);
    }
    let unconfigured = McpServer::new(SceneGraph::new(10.0, 10.0));
    let resp = rpc(&unconfigured, &ctx(), "tools/list", json!({})).await;
    assert_eq!(resp["error"]["code"], -32004);
}

/// Pairing swaps the shared directory; the next request sees the new agent
/// without a restart.
#[tokio::test]
async fn swapping_shared_agents_admits_a_new_psk_on_the_next_request() {
    let agents = AgentDirectory::default().shared();
    let clock = TestClock::new(1_000);
    let server = McpServer::new(scene(&clock)).with_config(McpConfig::with_agents(agents.clone()));
    let new_agent = CallerContext::with_bearer("new-key");
    let resp = rpc(&server, &new_agent, "tools/list", json!({})).await;
    assert_eq!(resp["error"]["code"], -32004);

    let mut paired = AgentDirectory::default();
    paired.insert("new", hash_psk("new-key"), vec!["*".to_string()]);
    agents.store(std::sync::Arc::new(paired));
    let resp = rpc(&server, &new_agent, "tools/list", json!({})).await;
    assert!(resp["result"]["tools"].is_array(), "{resp}");

    let (_, is_error) = call_as(
        &server,
        &new_agent,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "before reload"}),
    )
    .await;
    assert!(!is_error);

    let mut changed = AgentDirectory::default();
    changed.insert(
        "new",
        hash_psk("rotated-key"),
        vec!["publish_zone:subtitle".to_string()],
    );
    changed.insert("control", hash_psk("control-key"), vec!["*".to_string()]);
    agents.store(Arc::new(changed));
    let resp = rpc(&server, &new_agent, "tools/list", json!({})).await;
    assert_eq!(resp["error"]["code"], -32004, "old key after rekey");
    let rotated = CallerContext::with_bearer("rotated-key");
    let (_, is_error) = call_as(
        &server,
        &rotated,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "after reload"}),
    )
    .await;
    assert!(!is_error, "the current key retains the allowed zone");
    let (err, is_error) = call_as(
        &server,
        &rotated,
        "hud_publish",
        json!({"surface": "zone:pip", "content": "denied"}),
    )
    .await;
    assert!(is_error);
    assert_eq!(
        err["code"], "NOT_ALLOWED",
        "reduced allow applies next request"
    );

    let mut removed = AgentDirectory::default();
    removed.insert("control", hash_psk("control-key"), vec!["*".to_string()]);
    agents.store(Arc::new(removed));
    let resp = rpc(&server, &rotated, "tools/list", json!({})).await;
    assert_eq!(resp["error"]["code"], -32004, "removed agent");
    let control = CallerContext::with_bearer("control-key");
    let resp = rpc(&server, &control, "tools/list", json!({})).await;
    assert!(
        resp["result"]["tools"].is_array(),
        "unaffected agent: {resp}"
    );
}

#[tokio::test]
async fn malformed_json_is_parse_error() {
    let (server, _) = server();
    let raw = server.dispatch("{not json", &ctx()).await;
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap()["error"]["code"],
        -32700
    );
}

// ── Errors ───────────────────────────────────────────────────────────────────

// Spec: REQ-INV-008
#[tokio::test]
async fn test_structured_error_has_hint_field() {
    let (server, _) = server();
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "zone:nope", "content": "x"}),
    )
    .await;
    assert_eq!(err["code"], "ZONE_NOT_FOUND");
    assert!(err["hint"].as_str().unwrap().contains("subtitle"), "{err}");
    assert_eq!(err.as_object().unwrap().len(), 2, "one shape: {err}");
}

#[tokio::test]
async fn bad_arguments_are_invalid_argument_tool_errors() {
    let (server, _) = server();
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "x", "zone_name": "y"}),
    )
    .await;
    assert_eq!(err["code"], "INVALID_ARGUMENT");
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "tile:1", "content": "x"}),
    )
    .await;
    assert_eq!(err["code"], "INVALID_ARGUMENT");
    let err = call_err(&server, "hud_publish", json!({"surface": "zone:subtitle"})).await;
    assert_eq!(err["code"], "INVALID_ARGUMENT");
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "widget:gauge", "content": "x", "params": {}}),
    )
    .await;
    assert_eq!(err["code"], "INVALID_ARGUMENT");
    assert!(err["hint"].as_str().unwrap().contains("content"), "{err}");

    // Typed zone content: a wrong shape fails with a hint, never renders defaults.
    for (surface, content, hint) in [
        (
            "zone:notification-area",
            json!({"notification": {"title": "Hi", "body": "there"}}),
            "not nested",
        ),
        (
            "zone:status-bar",
            json!({"entries": {"a": "1"}, "label": "x"}),
            "allowed: type, entries",
        ),
        (
            "zone:pip",
            json!({"type": "solid_color", "r": 1, "g": 0, "b": 0, "alpha": 1}),
            "allowed: type, r, g, b, a",
        ),
        (
            "zone:subtitle",
            json!({"type": "stream_text", "body": "x"}),
            "allowed: type, text",
        ),
        (
            "zone:notification-area",
            json!({"urgency": 2}),
            "title or body",
        ),
    ] {
        let err = call_err(
            &server,
            "hud_publish",
            json!({"surface": surface, "content": content}),
        )
        .await;
        assert_eq!(err["code"], "INVALID_ARGUMENT", "{content}");
        assert!(err["hint"].as_str().unwrap().contains(hint), "{err}");
    }

    // Target exclusivity is checked before either admission or scheduling.
    for delay in [0, 1_000] {
        let err = call_err(
            &server,
            "hud_publish",
            json!({
                "surface":"zone:notification-area", "delay_ms":delay,
                "content":{"body":"Open", "actions":[
                    {"label":"Open", "callback_id":"open", "url":"https://example.com/"}
                ]}
            }),
        )
        .await;
        assert_eq!(err["code"], "INVALID_ARGUMENT");
        assert_eq!(
            err["hint"],
            "action needs one of callback_id, url, copy or reply"
        );
    }

    // The same cardinality rule applies before immediate admission and scheduling.
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tze_hud_scene::types::MAX_NOTIFICATION_ACTIONS;
    let snapshot = |scene: &SceneGraph| {
        assert!(
            scene.pending_actions.is_empty(),
            "publish must not enqueue input"
        );
        (
            serde_json::to_value(scene).unwrap(),
            scene
                .scheduled_publications
                .iter()
                .map(|s| (s.present_at_wall_us, s.id))
                .collect::<Vec<_>>(),
            scene.next_timed_content_wall_us(),
        )
    };
    for delay_ms in [0, 1000] {
        let (server, _, a, b) = two_agents_for_zones(&["subtitle", "notification-area"]);
        let wakes = Arc::new(AtomicUsize::new(0));
        let observed = wakes.clone();
        let server = server.with_render_wake_notifier(
            tze_hud_scene::render_wake::RenderWakeNotifier::new(move || {
                observed.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let foreign = call_as(
            &server,
            &b,
            "hud_publish",
            json!({"surface":"zone:subtitle", "content":"other holding", "ttl_ms":0}),
        )
        .await;
        assert!(!foreign.1, "{:?}", foreign.0);
        let args = |count| {
            json!({
                "surface":"zone:notification-area", "delay_ms":delay_ms, "ttl_ms":0,
                "content":{"body":"Choose", "actions":(0..count)
                    .map(|i| if i%2==0 {json!({"label":format!("Option {i}"),"callback_id":format!("answer-{i}")})}
                        else {json!({"label":format!("Option {i}"),"url":format!("https://example.com/{i}")})})
                    .collect::<Vec<_>>()}
            })
        };
        // Also reject before this caller has any lease or publication.
        for seeded in [false, true] {
            if seeded {
                for count in [MAX_NOTIFICATION_ACTIONS - 1, MAX_NOTIFICATION_ACTIONS] {
                    let (result, error) = call_as(&server, &a, "hud_publish", args(count)).await;
                    assert!(!error, "{result}");
                }
                let scene = server.scene.lock().await;
                let counts = if delay_ms == 0 {
                    scene.zone_registry.active_publishes["notification-area"]
                        .iter()
                        .map(|p| &p.content)
                        .collect::<Vec<_>>()
                } else {
                    scene
                        .scheduled_publications
                        .iter()
                        .filter_map(|s| match &s.publication {
                            tze_hud_scene::Publication::Zone { content, .. } => Some(content),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    counts
                        .iter()
                        .map(|c| match c {
                            ZoneContent::Notification(n) => n.actions.len(),
                            _ => panic!("expected notification"),
                        })
                        .collect::<Vec<_>>(),
                    [MAX_NOTIFICATION_ACTIONS - 1, MAX_NOTIFICATION_ACTIONS]
                );
            }
            let before = snapshot(&*server.scene.lock().await);
            let wake_count = wakes.load(Ordering::Relaxed);
            for _ in 0..2 {
                let (err, error) = call_as(
                    &server,
                    &a,
                    "hud_publish",
                    args(MAX_NOTIFICATION_ACTIONS + 1),
                )
                .await;
                assert!(error, "{err}");
                assert_eq!(err["code"], "INVALID_ARGUMENT");
                assert_eq!(
                    err["hint"],
                    format!("notification allows at most {MAX_NOTIFICATION_ACTIONS} actions")
                );
                assert_eq!(snapshot(&*server.scene.lock().await), before);
                assert_eq!(wakes.load(Ordering::Relaxed), wake_count);
            }
        }
        let (result, error) = call_as(&server, &a, "hud_publish", args(0)).await;
        assert!(!error, "valid publish after rejection: {result}");
        for who in [&a, &b] {
            let (input, error) = call_as(&server, who, "hud_input", json!({})).await;
            assert!(!error, "{input}");
            assert_eq!(
                input["items"],
                json!([]),
                "no action/FIFO items from rejection"
            );
        }
    }

    // HTTPS target validation uses the same authority for direct and delayed publish.
    let wakes = Arc::new(AtomicUsize::new(0));
    let observed = wakes.clone();
    let server = server.with_render_wake_notifier(
        tze_hud_scene::render_wake::RenderWakeNotifier::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
        }),
    );
    let target_hint = "action needs one of callback_id, url, copy or reply";
    let url_hint = "action url must be https";
    let prefix = "https://example.com/";
    let boundary = format!("{prefix}{}", "a".repeat(2048 - prefix.len()));
    let unicode_boundary = format!("{prefix}{}", "é".repeat((2048 - prefix.len()) / 2));
    let mut rejected = vec![
        (
            json!({"label":"Open","callback_id":"","url":"https://example.com/"}),
            target_hint,
        ),
        (
            json!({"label":"Open","callback_id":"go","url":""}),
            target_hint,
        ),
        (
            json!({"label":"Open","callback_id":"","url":""}),
            target_hint,
        ),
        (json!({"label":"Open","url":""}), url_hint),
        (
            json!({"label":"Open","callback_id":""}),
            "notification.actions[1].callback_id must be a non-empty string",
        ),
        (
            json!({"label":"Open","url":null}),
            "notification.actions[1].url must be a string",
        ),
        (
            json!({"label":"Open","callback_id":42}),
            "notification.actions[1].callback_id must be a string",
        ),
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
        rejected.push((json!({"label":"Open","url":url}), url_hint));
    }
    for delay_ms in [0, 1000] {
        for (action, hint) in &rejected {
            let before = snapshot(&*server.scene.lock().await);
            let wake_count = wakes.load(Ordering::Relaxed);
            let err = call_err(&server,"hud_publish",json!({"surface":"zone:notification-area","delay_ms":delay_ms,
                "content":{"body":"Target validation","actions":[{"label":"Legacy","callback_id":"legacy"},action]}})).await;
            assert_eq!(err["code"], "INVALID_ARGUMENT");
            assert_eq!(err["hint"], *hint, "{action}");
            assert_eq!(snapshot(&*server.scene.lock().await), before);
            assert_eq!(wakes.load(Ordering::Relaxed), wake_count);
        }
        for (action, encoded) in [
            (json!({"label":"Legacy","callback_id":"legacy"}), None),
            (
                json!({"label":"Open","url":boundary}),
                Some(boundary.clone()),
            ),
            (
                json!({"label":"Open","url":unicode_boundary}),
                Some(format!(
                    "{prefix}{}",
                    "%C3%A9".repeat((2048 - prefix.len()) / 2)
                )),
            ),
            (
                json!({"label":"Open","url":"https://éxample.com/a\"b"}),
                Some("https://xn--xample-9ua.com/a%22b".into()),
            ),
        ] {
            call(
                &server,
                "hud_publish",
                json!({"surface":"zone:notification-area","delay_ms":delay_ms,
                "content":{"body":"Valid target","actions":[action]}}),
            )
            .await;
            {
                let scene = server.scene.lock().await;
                let content = if delay_ms == 0 {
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
                let ZoneContent::Notification(n) = content else {
                    panic!("notification")
                };
                assert_eq!(n.actions[0].url.is_some(), encoded.is_some());
                if let Some(encoded) = encoded {
                    assert_eq!(n.actions[0].encoded_url().unwrap(), encoded);
                }
            }
            call(
                &server,
                "hud_clear",
                json!({"surface":"zone:notification-area"}),
            )
            .await;
        }
    }

    for key in ["x".repeat(257), format!("{}x", "é".repeat(128))] {
        let before = {
            let scene = server.scene.lock().await;
            (
                scene.zone_registry.active_publishes.clone(),
                scene.scheduled_publications.len(),
                scene.leases.len(),
            )
        };
        for delay in [0, 1000] {
            let error = call_err(&server, "hud_publish", json!({"surface":"zone:notification-area", "content":{"body":"bad"}, "key":key, "delay_ms":delay})).await;
            assert_eq!(error["code"], "INVALID_ARGUMENT");
        }
        let error = call_err(
            &server,
            "hud_clear",
            json!({"surface":"zone:notification-area", "key":key}),
        )
        .await;
        assert_eq!(error["code"], "INVALID_ARGUMENT");
        let scene = server.scene.lock().await;
        assert_eq!(
            (
                scene.zone_registry.active_publishes.clone(),
                scene.scheduled_publications.len(),
                scene.leases.len()
            ),
            before
        );
    }
    for surface in ["zone:subtitle", "widget:gauge", "portal:main"] {
        let error = call_err(
            &server,
            "hud_clear",
            json!({"surface":surface,"key":"slot"}),
        )
        .await;
        assert_eq!(error["code"], "INVALID_ARGUMENT");
    }
    for key in [
        "x".repeat(256),
        "é".repeat(128),
        " ".into(),
        "A".into(),
        "a".into(),
        "é".into(),
        "e\u{301}".into(),
        String::new(),
    ] {
        call(
            &server,
            "hud_clear",
            json!({"surface":"zone:notification-area"}),
        )
        .await;
        let value = call(&server, "hud_publish", json!({"surface":"zone:notification-area","content":{"body":"valid"},"key":key,"ttl_ms":0})).await;
        assert_eq!(value, json!({"ok":true}));
        let scene = server.scene.lock().await;
        assert_eq!(
            scene.zone_registry.active_for_zone("notification-area")[0]
                .merge_key
                .as_deref(),
            (!key.is_empty()).then_some(key.as_str())
        );
    }
}

#[tokio::test]
async fn every_returned_code_is_in_the_closed_set() {
    let (server, _) = server();
    let cases = [
        (
            "hud_publish",
            json!({"surface": "zone:nope", "content": "x"}),
        ),
        (
            "hud_publish",
            json!({"surface": "widget:nope", "params": {}}),
        ),
        (
            "hud_publish",
            json!({"surface": "widget:gauge", "params": {"level": "high"}}),
        ),
        (
            "hud_publish",
            json!({"surface": "portal:p", "content": "x"}),
        ),
        ("hud_hold", json!({"surface": "zone:subtitle", "ttl_ms": 1})),
        ("hud_clear", json!({"surface": "portal:p"})),
        ("hud_input", json!({"bogus": 1})),
    ];
    for (tool, args) in cases {
        let err = call_err(&server, tool, args.clone()).await;
        let code = err["code"].as_str().unwrap();
        assert!(
            crate::error::ERROR_CODES.contains(&code),
            "{tool} {args}: {code}"
        );
    }
}

// ── Allow list ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn surfaces_lists_only_allowed_surfaces() {
    let server = restricted_server();
    let bot = CallerContext::with_bearer("bot-key");
    let (v, _) = call_as(&server, &bot, "hud_surfaces", json!({})).await;
    assert_eq!(
        v["surfaces"][0],
        json!({"s": "zone:subtitle", "accepts": "text", "one": true}),
        "held only when true"
    );
    let names: Vec<_> = v["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["s"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["zone:subtitle", "widget:gauge"]);
}

#[tokio::test]
async fn disallowed_surface_returns_not_allowed_with_hint() {
    let server = restricted_server();
    let bot = CallerContext::with_bearer("bot-key");
    let (err, is_error) = call_as(
        &server,
        &bot,
        "hud_publish",
        json!({"surface": "zone:pip", "content": "x"}),
    )
    .await;
    assert!(is_error);
    assert_eq!(err["code"], "NOT_ALLOWED");
    let hint = err["hint"].as_str().unwrap();
    assert!(
        hint.contains("\"zone:pip\"") && hint.contains("[agents.bot]"),
        "{hint}"
    );
    let (err, _) = call_as(
        &server,
        &bot,
        "hud_publish",
        json!({"surface": "portal:p", "content": "x"}),
    )
    .await;
    assert_eq!(err["code"], "NOT_ALLOWED");
}

#[tokio::test]
async fn publish_uses_identity_namespace() {
    let server = restricted_server();
    let bot = CallerContext::with_bearer("bot-key");
    let (_, is_error) = call_as(
        &server,
        &bot,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "hi"}),
    )
    .await;
    assert!(!is_error);
    let scene = server.scene.lock().await;
    assert_eq!(
        scene.zone_registry.active_publishes["subtitle"][0].publisher_namespace,
        "bot"
    );
}

// ── Zones ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn zone_publish_returns_only_ok_and_expiry() {
    let (server, _) = server();
    let v = call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "hello"}),
    )
    .await;
    assert_eq!(v, json!({"ok": true, "expires_in_ms": 60000}));
    let v = call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "held", "ttl_ms": 0}),
    )
    .await;
    assert_eq!(v, json!({"ok": true}));
    let defaults = server.config.publication_defaults.clone();
    defaults.set_answer_window_ms(30_000);
    for (actions, ttl, expected) in [
        (false, None, Some(60_000)),
        (true, None, Some(30_000)),
        (true, Some(5_000), Some(5_000)),
        (true, Some(600_000), Some(600_000)),
        (true, Some(0), None),
    ] {
        call(
            &server,
            "hud_clear",
            json!({"surface":"zone:notification-area"}),
        )
        .await;
        let mut args =
            json!({"surface": "zone:notification-area", "content": {"body": "Continue?"}});
        if actions {
            args["content"]["actions"] = json!([{"label":"Yes","callback_id":"yes"}]);
        }
        if let Some(ttl) = ttl {
            args["ttl_ms"] = json!(ttl);
        }
        let result = call(&server, "hud_publish", args).await;
        assert_eq!(
            result.get("expires_in_ms").and_then(Value::as_u64),
            expected
        );
        let expiry = server.scene.lock().await.zone_registry.active_publishes["notification-area"]
            [0]
        .expires_at_wall_us;
        assert_eq!(expiry, expected.map(|ms| 1_000_000 + ms * 1_000));
        let surfaces = call(&server, "hud_surfaces", json!({})).await;
        let held = surfaces["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["s"] == "zone:notification-area")
            .unwrap();
        assert_eq!(held.get("expires_in_ms").and_then(Value::as_u64), expected);
    }
    // Concurrent updates may choose old or new; stored expiry and reply must agree.
    let writer = std::thread::spawn(move || {
        for _ in 0..4096 {
            defaults.set_answer_window_ms(15_000);
            defaults.set_answer_window_ms(120_000);
        }
    });
    for _ in 0..32 {
        call(
            &server,
            "hud_clear",
            json!({"surface":"zone:notification-area"}),
        )
        .await;
        let result = call(&server, "hud_publish", json!({"surface":"zone:notification-area", "content":{"body":"Choose", "actions":[{"label":"Yes","callback_id":"yes"}]}})).await;
        let ms = result["expires_in_ms"].as_u64().unwrap();
        assert!([15_000, 30_000, 120_000].contains(&ms));
        assert_eq!(
            server.scene.lock().await.zone_registry.active_publishes["notification-area"][0]
                .expires_at_wall_us,
            Some(1_000_000 + ms * 1_000)
        );
    }
    writer.join().unwrap();
}

#[tokio::test]
async fn test_hud_publish_zone_ttl_sets_content_expiry_and_is_swept() {
    let (server, clock) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "expiring", "ttl_ms": 20000}),
    )
    .await;
    let mut scene = server.scene.lock().await;
    let rec = &scene.zone_registry.active_publishes["subtitle"][0];
    assert_eq!(
        rec.expires_at_wall_us,
        Some(21_000_000),
        "ttl_ms becomes an absolute expiry in µs"
    );
    clock.advance(19_000);
    assert_eq!(scene.drain_expired_zone_publications(), 0);
    clock.advance(1_000);
    assert_eq!(scene.drain_expired_zone_publications(), 1);
    assert!(
        scene
            .zone_registry
            .active_publishes
            .get("subtitle")
            .is_none_or(Vec::is_empty)
    );
    drop(scene);
    server
        .config
        .publication_defaults
        .set_answer_window_ms(30_000);
    let result = call(&server, "hud_publish", json!({"surface":"zone:notification-area", "content":{"body":"Choose", "actions":[{"label":"Yes","callback_id":"yes"}]}})).await;
    assert_eq!(result["expires_in_ms"], 30_000);
    let mut scene = server.scene.lock().await;
    let expected = scene.now_wall_us() + 30_000_000;
    assert_eq!(
        scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
        Some(expected)
    );
    server
        .config
        .publication_defaults
        .set_answer_window_ms(300_000);
    clock.advance(30_000);
    assert_eq!(
        scene.drain_expired_zone_publications(),
        1,
        "active expiry remains fixed"
    );
}

#[tokio::test]
async fn test_hud_publish_zone_contention_policy_latest_wins() {
    let (server, _) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "first"}),
    )
    .await;
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "second"}),
    )
    .await;
    let scene = server.scene.lock().await;
    let publishes = &scene.zone_registry.active_publishes["subtitle"];
    assert_eq!(publishes.len(), 1);
    assert!(matches!(&publishes[0].content, ZoneContent::StreamText(s) if s == "second"));
    drop(scene);

    // Opt-in release comparison of the real JSON-RPC publish path. Unrelated
    // retained transcript size must not turn a tiny subtitle into scene-wide work.
    if std::env::var_os("TZE_HUD_ZONE_SCALING").is_some() {
        use std::time::Instant;
        use tze_hud_scene::types::{
            FontFamily, Node, NodeData, Rect, TextAlign, TextMarkdownNode, TextOverflow,
        };
        assert!(!cfg!(debug_assertions), "scaling proof requires --release");
        let mut servers = Vec::new();
        for tile_count in [1, 64] {
            let (candidate, _) = super::tests::server();
            {
                let mut scene = candidate.scene.lock().await;
                let tab = scene.active_tab.unwrap();
                let lease = scene.grant_lease("unrelated-transcript", 60_000);
                for index in 0..tile_count {
                    let tile = scene
                        .create_tile(
                            tab,
                            "unrelated-transcript",
                            lease,
                            Rect::new(0.0, 0.0, 100.0, 100.0),
                            index,
                        )
                        .unwrap();
                    scene
                        .set_tile_root(
                            tile,
                            Node {
                                id: SceneId::new(),
                                children: Vec::new(),
                                layout: Default::default(),
                                data: NodeData::TextMarkdown(TextMarkdownNode {
                                    content: "x".repeat(65_535),
                                    bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
                                    font_size_px: 16.0,
                                    font_family: FontFamily::SystemSansSerif,
                                    color: Rgba::WHITE,
                                    background: None,
                                    alignment: TextAlign::Start,
                                    overflow: TextOverflow::Clip,
                                    color_runs: Box::default(),
                                }),
                            },
                        )
                        .unwrap();
                }
            }
            servers.push(candidate);
        }
        let payload = json!({"surface":"zone:subtitle", "content":"tiny update", "ttl_ms":20000});
        for candidate in &servers {
            for _ in 0..10 {
                call(candidate, "hud_publish", payload.clone()).await;
            }
        }
        let mut samples = [Vec::new(), Vec::new()];
        // Alternate order each round to limit drift; setup and warmup are untimed.
        for round in 0..7 {
            for index in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                for _ in 0..100 {
                    let reply = call(&servers[index], "hud_publish", payload.clone()).await;
                    assert_eq!(reply, json!({"ok":true,"expires_in_ms":20000}));
                }
                samples[index].push(start.elapsed().as_nanos() / 100);
            }
        }
        println!(
            "ZONE_SCALING payload={payload} tiles=[1,64] text_bytes_per_tile=65535 samples_ns_per_publish={samples:?}"
        );
        for sample in &mut samples {
            sample.sort_unstable();
        }
        let ratio = samples[1][3] as f64 / samples[0][3] as f64;
        println!(
            "ZONE_SCALING median_ns=[{},{}] growth_ratio={ratio:.3}",
            samples[0][3], samples[1][3]
        );
        assert!(
            ratio < 4.0,
            "unrelated scene growth amplified publish cost by {ratio:.3}x"
        );
    }
}

#[tokio::test]
async fn structured_zone_content_infers_type_and_accepts_body() {
    let (server, _) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:notification-area", "content": {"title": "Build", "body": "green", "urgency": 1}}),
    )
    .await;
    let scene = server.scene.lock().await;
    let rec = &scene.zone_registry.active_publishes["notification-area"][0];
    assert!(
        matches!(&rec.content, ZoneContent::Notification(n) if n.text == "green"),
        "{:?}",
        rec.content
    );
}

#[tokio::test]
async fn delay_ms_holds_content_until_due() {
    let (server, clock) = server();
    let v = call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "later", "delay_ms": 5000, "ttl_ms": 1000}),
    )
    .await;
    assert_eq!(v["expires_in_ms"], 6000);
    let mut scene = server.scene.lock().await;
    scene.apply_due_publications();
    assert!(
        scene
            .zone_registry
            .active_publishes
            .get("subtitle")
            .is_none_or(Vec::is_empty),
        "not shown before present_at"
    );
    clock.advance(5_000);
    scene.apply_due_publications();
    let rec = &scene.zone_registry.active_publishes["subtitle"][0];
    assert_eq!(
        rec.expires_at_wall_us,
        Some(7_000_000),
        "expiry counts from presentation"
    );
}

/// A delayed notification takes the same expiry as an immediate one: held
/// for `ttl_ms:0` (and `hud_hold` then retimes it once it has materialized),
/// otherwise the explicit or omission-default expiry stamped at acceptance,
/// counted from presentation. A later owner change never retimes it.
#[tokio::test]
async fn delayed_notification_expiry_matches_immediate() {
    for actions in [false, true] {
        for ttl in [None, Some(0), Some(10_000), Some(600_000)] {
            let (server, clock) = server();
            server
                .config
                .publication_defaults
                .set_answer_window_ms(30_000);
            let lifetime = ttl.unwrap_or(if actions { 30_000 } else { 60_000 });
            let expected = (lifetime > 0).then_some(6_000_000 + lifetime * 1_000);
            let mut args = json!({"surface": "zone:notification-area",
                "content": {"title": "t", "body": "b"}, "delay_ms": 5000});
            if actions {
                args["content"]["actions"] = json!([{"label":"Yes","callback_id":"yes"}]);
            }
            if let Some(ttl) = ttl {
                args["ttl_ms"] = json!(ttl);
            }
            let response = call(&server, "hud_publish", args).await;
            assert_eq!(
                response.get("expires_in_ms").and_then(Value::as_u64),
                expected.map(|at| (at - 1_000_000) / 1_000)
            );
            server
                .config
                .publication_defaults
                .set_answer_window_ms(120_000);
            let surfaces = call(&server, "hud_surfaces", json!({})).await;
            let held = surfaces["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["s"] == "zone:notification-area")
                .unwrap();
            assert_eq!(
                held.get("expires_in_ms").and_then(Value::as_u64),
                response.get("expires_in_ms").and_then(Value::as_u64)
            );
            clock.advance(5_000);
            {
                let mut scene = server.scene.lock().await;
                scene.apply_due_publications();
                assert_eq!(
                    scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
                    expected
                );
                clock.advance(600_001);
                assert_eq!(
                    scene.drain_expired_zone_publications(),
                    usize::from(expected.is_some())
                );
            }
            if ttl == Some(0) {
                let response = call(
                    &server,
                    "hud_hold",
                    json!({"surface":"zone:notification-area", "ttl_ms":5000}),
                )
                .await;
                assert_eq!(response, json!({"ok":true,"expires_in_ms":5000}));
                let scene = server.scene.lock().await;
                assert_eq!(
                    scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
                    Some(scene.now_wall_us() + 5_000_000)
                );
            }
        }
    }
}

/// Two agents that may both use `zone:subtitle`, with their bearers.
fn two_agents() -> (McpServer, TestClock, CallerContext, CallerContext) {
    two_agents_for_zones(&["subtitle"])
}

fn two_agents_for_zones(zones: &[&str]) -> (McpServer, TestClock, CallerContext, CallerContext) {
    let clock = TestClock::new(1_000);
    let mut agents = AgentDirectory::default();
    for (id, key) in [("a", "a-key"), ("b", "b-key")] {
        agents.insert(
            id,
            hash_psk(key),
            zones
                .iter()
                .map(|zone| format!("publish_zone:{zone}"))
                .collect(),
        );
    }
    let server = McpServer::new(scene(&clock)).with_config(McpConfig::with_agents(agents.shared()));
    (
        server,
        clock,
        CallerContext::with_bearer("a-key"),
        CallerContext::with_bearer("b-key"),
    )
}

async fn delayed_subtitle(server: &McpServer, who: &CallerContext, delay_ms: u64, ttl_ms: u64) {
    let (v, is_error) = call_as(
        server,
        who,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "x", "delay_ms": delay_ms, "ttl_ms": ttl_ms}),
    )
    .await;
    assert!(!is_error, "{v}");
}

/// `hud_clear` before the due time cancels the caller's pending publish and
/// its wake deadline (idle costs nothing); only the caller's, never another
/// agent's.
#[tokio::test]
async fn clear_cancels_only_own_pending_delayed_publish() {
    let (server, clock, a, b) = two_agents_for_zones(&["subtitle", "notification-area"]);
    delayed_subtitle(&server, &a, 5000, 0).await;
    delayed_subtitle(&server, &b, 8000, 0).await;
    for who in [&a, &b] {
        let (v, _) = call_as(&server, who, "hud_surfaces", json!({})).await;
        let own = v["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["s"] == "zone:subtitle")
            .unwrap();
        assert_eq!(own["held"], true);
        assert!(own.get("expires_in_ms").is_none());
    }
    let (v, _) = call_as(
        &server,
        &a,
        "hud_clear",
        json!({"surface": "zone:subtitle"}),
    )
    .await;
    assert_eq!(v, json!({"ok": true}));
    for (who, held) in [(&a, false), (&b, true)] {
        let (v, _) = call_as(&server, who, "hud_surfaces", json!({})).await;
        let own = v["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["s"] == "zone:subtitle")
            .unwrap();
        assert_eq!(own.get("held").is_some(), held);
    }
    {
        let scene = server.scene.lock().await;
        assert_eq!(scene.scheduled_publications.len(), 1, "b's batch survives");
        assert_eq!(
            scene.next_timed_content_wall_us(),
            Some(1_000_000 + 8_000_000)
        );
    }
    clock.advance(8_000);
    let mut scene = server.scene.lock().await;
    scene.apply_due_publications();
    let pubs = &scene.zone_registry.active_publishes["subtitle"];
    assert_eq!(pubs.len(), 1);
    assert_eq!(pubs[0].publisher_namespace, "b");
    // Own cancellation leaves no stale deadline behind.
    assert_eq!(scene.next_timed_content_wall_us(), None);

    drop(scene);
    for (who, key, delay) in [
        (&a, "first", 0),
        (&a, "first", 5000),
        (&a, "second", 5000),
        (&b, "first", 5000),
    ] {
        let (value, error) = call_as(&server, who, "hud_publish", json!({"surface":"zone:notification-area","content":{"body":key},"key":key,"ttl_ms":0,"delay_ms":delay})).await;
        assert!(!error, "{value}");
    }
    {
        let mut scene = server.scene.lock().await;
        let pending = scene
            .scheduled_publications
            .iter()
            .find(|s| s.publisher.namespace == "a")
            .unwrap();
        let (present_at, publisher) = (pending.present_at_wall_us, pending.publisher.clone());
        let mut remainder = pending.publication.clone();
        if let tze_hud_scene::Publication::Zone {
            zone_name,
            content,
            merge_key,
            ..
        } = &mut remainder
        {
            *zone_name = "subtitle".into();
            *content = tze_hud_scene::types::ZoneContent::StreamText("mixed remainder".into());
            *merge_key = None;
        }
        scene.schedule_publication(present_at, publisher, remainder);
    }
    let (value, error) = call_as(
        &server,
        &a,
        "hud_clear",
        json!({"surface":"zone:notification-area","key":"first"}),
    )
    .await;
    assert!(!error, "{value}");
    assert!(
        server
            .scene
            .lock()
            .await
            .zone_registry
            .active_for_zone("notification-area")
            .is_empty()
    );
    clock.advance(5000);
    let mut scene = server.scene.lock().await;
    assert!(
        scene
            .apply_due_publications()
            .iter()
            .all(|r| r.result.is_ok())
    );
    let notifications = scene.zone_registry.active_for_zone("notification-area");
    assert_eq!(notifications.len(), 2);
    assert!(
        notifications
            .iter()
            .any(|r| r.publisher_namespace == "a" && r.merge_key.as_deref() == Some("second"))
    );
    assert!(
        notifications
            .iter()
            .any(|r| r.publisher_namespace == "b" && r.merge_key.as_deref() == Some("first"))
    );
    assert!(scene.zone_registry.active_for_zone("subtitle").iter().any(|r| matches!(&r.content, tze_hud_scene::types::ZoneContent::StreamText(s) if s == "mixed remainder")));
    assert_eq!(scene.next_timed_content_wall_us(), None);
}

/// With nothing else pending, cancelling leaves no wake deadline at all.
#[tokio::test]
async fn clear_of_last_pending_publish_drops_the_wake_deadline() {
    let (server, clock, a, _) = two_agents_for_zones(&["subtitle", "notification-area"]);
    delayed_subtitle(&server, &a, 5000, 0).await;
    call_as(
        &server,
        &a,
        "hud_clear",
        json!({"surface": "zone:subtitle"}),
    )
    .await;
    clock.advance(10_000);
    let mut scene = server.scene.lock().await;
    assert_eq!(scene.next_timed_content_wall_us(), None);
    scene.apply_due_publications();
    assert!(scene.zone_registry.active_publishes.is_empty());

    drop(scene);
    let (value, error) = call_as(&server, &a, "hud_publish", json!({"surface":"zone:notification-area","content":{"body":"later"},"key":"only","delay_ms":5000,"ttl_ms":0})).await;
    assert!(!error, "{value}");
    let (value, error) = call_as(
        &server,
        &a,
        "hud_clear",
        json!({"surface":"zone:notification-area","key":"only"}),
    )
    .await;
    assert!(!error, "{value}");
    clock.advance(5000);
    let mut scene = server.scene.lock().await;
    assert!(scene.scheduled_publications.is_empty());
    assert_eq!(scene.next_timed_content_wall_us(), None);
    assert!(scene.apply_due_publications().is_empty());
    assert!(
        scene
            .zone_registry
            .active_for_zone("notification-area")
            .is_empty()
    );
}

/// `hud_hold` reaches a pending publish: the new ttl counts from
/// presentation (`0` = until cleared), and another agent's hold finds nothing.
#[tokio::test]
async fn hold_retimes_own_pending_delayed_publish() {
    let (server, clock, a, b) = two_agents();
    delayed_subtitle(&server, &a, 5000, 1000).await;
    for (who, expiry) in [(&a, Some(6000)), (&b, None)] {
        let (v, _) = call_as(&server, who, "hud_surfaces", json!({})).await;
        let own = v["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["s"] == "zone:subtitle")
            .unwrap();
        assert_eq!(own.get("expires_in_ms").and_then(Value::as_u64), expiry);
        assert_eq!(own.get("held").is_some(), expiry.is_some());
    }
    let hold = json!({"surface": "zone:subtitle", "ttl_ms": 3000});
    let (err, is_error) = call_as(&server, &b, "hud_hold", hold.clone()).await;
    assert!(is_error);
    assert_eq!(err["code"], "NOT_HELD");
    let (v, _) = call_as(&server, &a, "hud_hold", hold).await;
    assert_eq!(v, json!({"ok": true, "expires_in_ms": 3000}));
    let (v, _) = call_as(&server, &a, "hud_surfaces", json!({})).await;
    let own = v["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "zone:subtitle")
        .unwrap();
    assert_eq!(own["expires_in_ms"], 8000);
    clock.advance(5_000);
    let mut scene = server.scene.lock().await;
    scene.apply_due_publications();
    let rec = &scene.zone_registry.active_publishes["subtitle"][0];
    assert_eq!(
        rec.expires_at_wall_us,
        Some(1_000_000 + 5_000_000 + 3_000_000)
    );
}

#[tokio::test]
async fn delay_beyond_horizon_is_timestamp_too_future() {
    let (server, _) = server();
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "x", "delay_ms": 300001}),
    )
    .await;
    assert_eq!(err["code"], "TIMESTAMP_TOO_FUTURE");
}

#[tokio::test]
async fn hold_extends_and_requires_a_holding() {
    let (server, _) = server();
    let err = call_err(
        &server,
        "hud_hold",
        json!({"surface": "zone:subtitle", "ttl_ms": 1000}),
    )
    .await;
    assert_eq!(err["code"], "NOT_HELD");
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "x", "ttl_ms": 1000}),
    )
    .await;
    let v = call(
        &server,
        "hud_hold",
        json!({"surface": "zone:subtitle", "ttl_ms": 90000}),
    )
    .await;
    assert_eq!(v, json!({"ok": true, "expires_in_ms": 90000}));
    let scene = server.scene.lock().await;
    assert_eq!(
        scene.zone_registry.active_publishes["subtitle"][0].expires_at_wall_us,
        Some(91_000_000)
    );
}

/// Notifications otherwise get an urgency-derived expiry, which would drop a
/// `ttl_ms:0` notification after 8 s. Held means held until cleared, and a
/// hold re-times (or releases) it.
#[tokio::test]
async fn notification_ttl_zero_is_held_and_hold_retimes_it() {
    let (server, clock) = server();
    server
        .config
        .publication_defaults
        .set_answer_window_ms(15_000);
    let notif = json!({"surface": "zone:notification-area",
        "content": {"title": "t", "body": "b", "actions":[{"label":"Yes","callback_id":"yes"}]}});
    let mut held = notif.clone();
    held["ttl_ms"] = json!(0);
    let v = call(&server, "hud_publish", held).await;
    assert_eq!(v, json!({"ok": true}));
    {
        let mut scene = server.scene.lock().await;
        let rec = &scene.zone_registry.active_publishes["notification-area"][0];
        assert_eq!(rec.expires_at_wall_us, None, "no urgency-derived expiry");
        clock.advance(120_000);
        assert_eq!(scene.drain_expired_zone_publications(), 0);
    }
    // Hold with a ttl counts from now; hold 0 releases it again.
    let v = call(
        &server,
        "hud_hold",
        json!({"surface": "zone:notification-area", "ttl_ms": 5000}),
    )
    .await;
    assert_eq!(v, json!({"ok": true, "expires_in_ms": 5000}));
    {
        let scene = server.scene.lock().await;
        assert_eq!(
            scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
            Some(scene.now_wall_us() + 5_000_000)
        );
    }
    // A shorter hold replaces the expiry (it is not the later of old and new).
    call(
        &server,
        "hud_hold",
        json!({"surface": "zone:notification-area", "ttl_ms": 1000}),
    )
    .await;
    {
        let scene = server.scene.lock().await;
        assert_eq!(
            scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
            Some(scene.now_wall_us() + 1_000_000)
        );
    }
    call(
        &server,
        "hud_hold",
        json!({"surface": "zone:notification-area", "ttl_ms": 0}),
    )
    .await;
    {
        let mut scene = server.scene.lock().await;
        clock.advance(120_000);
        assert_eq!(scene.drain_expired_zone_publications(), 0);
    }
    call(
        &server,
        "hud_clear",
        json!({"surface": "zone:notification-area"}),
    )
    .await;
    let scene = server.scene.lock().await;
    assert!(
        scene
            .zone_registry
            .active_publishes
            .get("notification-area")
            .is_none_or(Vec::is_empty)
    );

    drop(scene);
    for ttl in [1000, 2500] {
        let mut keyed = notif.clone();
        keyed["key"] = json!("slot");
        keyed["ttl_ms"] = json!(ttl);
        assert_eq!(
            call(&server, "hud_publish", keyed).await,
            json!({"ok":true,"expires_in_ms":ttl})
        );
        let scene = server.scene.lock().await;
        let records = scene.zone_registry.active_for_zone("notification-area");
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].expires_at_wall_us,
            Some(scene.now_wall_us() + ttl * 1000)
        );
    }
}

#[tokio::test]
async fn clear_removes_own_zone_content() {
    let (server, _) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "x"}),
    )
    .await;
    assert_eq!(
        call(&server, "hud_clear", json!({"surface": "zone:subtitle"})).await,
        json!({"ok": true})
    );
    let scene = server.scene.lock().await;
    assert!(
        scene
            .zone_registry
            .active_publishes
            .get("subtitle")
            .is_none_or(Vec::is_empty)
    );
}

#[tokio::test]
async fn surfaces_report_holdings_compactly() {
    let (server, clock) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "x", "ttl_ms": 8000}),
    )
    .await;
    let v = call(&server, "hud_surfaces", json!({})).await;
    let entries = v["surfaces"].as_array().unwrap();
    let sub = entries.iter().find(|e| e["s"] == "zone:subtitle").unwrap();
    assert_eq!(
        sub,
        &json!({"s": "zone:subtitle", "accepts": "text", "one": true, "held": true, "expires_in_ms": 8000})
    );
    let gauge = entries.iter().find(|e| e["s"] == "widget:gauge").unwrap();
    assert_eq!(
        gauge["params"],
        json!({"level": "number 0..1", "label": "string", "color": "color"})
    );
    let text = v.to_string();
    assert!(
        !text.contains("-4") && !text.contains("_us"),
        "no ids or timestamps: {text}"
    );
    let notice = entries
        .iter()
        .find(|e| e["s"] == "zone:notification-area")
        .unwrap();
    assert_eq!(notice["max"], 5);
    assert!(notice.get("one").is_none() && notice.get("busy").is_none());
    assert!(
        entries
            .iter()
            .find(|e| e["s"] == "zone:status-bar")
            .unwrap()
            .get("one")
            .is_none()
    );
    assert!(entries.iter().all(|e| {
        !e["accepts"]
            .as_str()
            .unwrap_or_default()
            .contains("static_image")
    }));
    assert!(sub.get("busy").is_none(), "own occupant is not foreign");
    server
        .scene
        .lock()
        .await
        .zone_registry
        .active_publishes
        .get_mut("subtitle")
        .unwrap()[0]
        .publisher_namespace = "foreign".into();
    let foreign = call(&server, "hud_surfaces", json!({})).await;
    let sub = foreign["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["s"] == "zone:subtitle")
        .unwrap();
    assert_eq!(sub["busy"], true);
    assert!(sub.get("held").is_none());
    clock.advance(8000);
    let expired = call(&server, "hud_surfaces", json!({})).await;
    let sub = expired["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["s"] == "zone:subtitle")
        .unwrap();
    assert!(sub.get("busy").is_none());
}

#[tokio::test]
async fn mcp_lease_is_reused_across_publishes() {
    let (server, _) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "a"}),
    )
    .await;
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:pip", "content": {"type": "solid_color", "r": 1, "g": 0, "b": 0}}),
    )
    .await;
    call(
        &server,
        "hud_publish",
        json!({"surface": "widget:gauge", "params": {"level": 0.5}}),
    )
    .await;
    let scene = server.scene.lock().await;
    assert_eq!(scene.leases.len(), 1, "one MCP lease per agent");
}

// ── Widgets ──────────────────────────────────────────────────────────────────

/// The owner's "Clears after" limit is what agents are told: a durable
/// publish, a hold until cleared and `hud_surfaces` all report it, since a
/// hold cannot outlast it.
#[tokio::test]
async fn widget_auto_clear_limit_is_reported_to_agents() {
    let (server, clock) = server();
    assert!(
        server
            .scene
            .lock()
            .await
            .set_widget_auto_clear("gauge", Some(30_000))
    );
    let v = call(
        &server,
        "hud_publish",
        json!({"surface": "widget:gauge", "params": {"level": 0.5}}),
    )
    .await;
    assert_eq!(v, json!({"ok": true, "expires_in_ms": 30_000}));
    clock.advance(10_000);
    let v = call(
        &server,
        "hud_hold",
        json!({"surface": "widget:gauge", "ttl_ms": 0}),
    )
    .await;
    assert_eq!(
        v,
        json!({"ok": true, "expires_in_ms": 20_000}),
        "a hold cannot outlast it"
    );
    let v = call(
        &server,
        "hud_hold",
        json!({"surface": "widget:gauge", "ttl_ms": 5_000}),
    )
    .await;
    assert_eq!(
        v,
        json!({"ok": true, "expires_in_ms": 5_000}),
        "a shorter one stands"
    );
    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let gauge = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "widget:gauge")
        .unwrap()
        .clone();
    assert_eq!(gauge["expires_in_ms"], 5_000);
}

/// A keyed publish reports its own expiry, not a sibling key's.
#[tokio::test]
async fn keyed_widget_publish_reports_its_own_expiry() {
    let (server, _clock) = server();
    {
        let mut scene = server.scene.lock().await;
        let gauge = scene
            .widget_registry
            .instances
            .values_mut()
            .find(|i| i.instance_name == "gauge")
            .unwrap();
        gauge.contention_override = Some(ContentionPolicy::MergeByKey { max_keys: 4 });
    }
    let publish = |key: &'static str, ttl: Option<u64>| {
        let mut args = json!({"surface": "widget:gauge", "params": {"level": 0.5}, "key": key});
        if let Some(ttl) = ttl {
            args["ttl_ms"] = json!(ttl);
        }
        call(&server, "hud_publish", args)
    };
    assert_eq!(
        publish("a", Some(60_000)).await,
        json!({"ok": true, "expires_in_ms": 60_000})
    );
    assert_eq!(
        publish("b", Some(5_000)).await,
        json!({"ok": true, "expires_in_ms": 5_000})
    );
    assert_eq!(publish("c", None).await, json!({"ok": true}), "durable");
}

/// hud-ljhku.13 (review N3): while the runtime records Windows "Show
/// animations" off, an MCP widget publish snaps its configured transition to
/// 0, as gRPC does; the flag follows config reloads.
#[tokio::test]
async fn widget_publish_transition_snaps_while_os_reduces_motion() {
    let (server, _clock) = server();
    let mut config = McpConfig::with_psk(psk());
    config.widget_transition_ms = 200;
    let server = server.with_config(config);
    let publish = |level: f64| {
        let server = &server;
        async move {
            call(
                server,
                "hud_publish",
                json!({"surface": "widget:gauge", "params": {"level": level}}),
            )
            .await
        }
    };
    server.scene.lock().await.widget_registry.reduce_motion = true;
    publish(0.25).await;
    let last = |scene: &SceneGraph| {
        scene.widget_registry.active_publishes["gauge"]
            .last()
            .unwrap()
            .transition_ms
    };
    assert_eq!(last(&*server.scene.lock().await), 0);
    server.scene.lock().await.widget_registry.reduce_motion = false;
    publish(0.5).await;
    assert_eq!(last(&*server.scene.lock().await), 200);
}

#[tokio::test]
async fn widget_publish_hold_clear() {
    let (server, clock) = server();
    let mut config = McpConfig::with_psk(psk());
    config.widget_transition_ms = 200;
    let server = server.with_config(config);
    {
        use tze_hud_scene::WidgetParamAudience::{Owner, Runtime};
        let mut scene = server.scene.lock().await;
        let schema = &mut scene
            .widget_registry
            .definitions
            .get_mut("gauge")
            .unwrap()
            .parameter_schema;
        for (name, audience) in [
            ("fill_color", Owner),
            ("theme", Owner),
            ("tooltip_visible", Runtime),
        ] {
            schema.push(WidgetParameterDeclaration {
                name: name.into(),
                audience,
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: None,
            });
        }
        schema.push(WidgetParameterDeclaration {
            name: "ends_in_ms".into(),
            audience: Default::default(),
            param_type: WidgetParamType::Deadline,
            default_value: WidgetParameterValue::Deadline(tze_hud_scene::WidgetDeadline::relative(
                0,
            )),
            constraints: None,
        });
        schema.push(WidgetParameterDeclaration {
            name: "severity".into(),
            audience: Default::default(),
            param_type: WidgetParamType::Enum,
            default_value: WidgetParameterValue::Enum("info".into()),
            constraints: Some(WidgetParamConstraints {
                enum_allowed_values: vec!["info".into(), "warning".into(), "error".into()],
                ..Default::default()
            }),
        });
    }
    let initial = {
        let scene = server.scene.lock().await;
        (
            scene.version,
            scene.widget_registry.instances["gauge"]
                .current_params
                .clone(),
        )
    };
    for (name, hint) in [
        ("fill_color", "severity"),
        ("theme", "owner-set"),
        ("tooltip_visible", "runtime-set"),
    ] {
        for value in [json!(0.5), json!("wrong-type")] {
            let error = call_err(
                &server,
                "hud_publish",
                json!({"surface":"widget:gauge", "params": {"level":0.8, name: value}}),
            )
            .await;
            assert_eq!(error["code"], "WIDGET_PARAMETER_INVALID");
            assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
            let scene = server.scene.lock().await;
            assert_eq!(scene.version, initial.0);
            assert_eq!(
                scene.widget_registry.instances["gauge"].current_params,
                initial.1
            );
            assert!(scene.leases.is_empty());
            assert!(scene.widget_registry.active_for_widget("gauge").is_empty());
        }
    }
    let discovery = call(&server, "hud_surfaces", json!({})).await;
    let gauge = discovery["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "widget:gauge")
        .unwrap();
    for name in ["fill_color", "theme", "tooltip_visible"] {
        assert!(gauge["params"].get(name).is_none());
    }
    let invalid = call_err(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge","params":{"level":2.0}}),
    )
    .await;
    assert_eq!(invalid["code"], "WIDGET_PARAMETER_INVALID");
    assert!(server.scene.lock().await.leases.is_empty());
    let v = call(
        &server,
        "hud_publish",
        json!({"surface": "widget:gauge", "params": {"level": 0.75, "label": "CPU",
            "color": {"r": 1.0, "g": 0.0, "b": 0.0, "a": 1.0}}}),
    )
    .await;
    assert_eq!(v, json!({"ok": true}), "widgets are durable by default");
    {
        let scene = server.scene.lock().await;
        let record = &scene.widget_registry.active_publishes["gauge"][0];
        assert_eq!(record.transition_ms, 200);
        assert_eq!(record.params["level"], WidgetParameterValue::F32(0.75));
        assert_eq!(
            record.params["label"],
            WidgetParameterValue::String("CPU".into())
        );
        assert_eq!(
            record.params["color"],
            WidgetParameterValue::Color(Rgba::new(1.0, 0.0, 0.0, 1.0))
        );
    }
    let before = {
        let scene = server.scene.lock().await;
        (
            scene.version,
            scene.widget_registry.instances["gauge"]
                .current_params
                .clone(),
            scene.widget_registry.active_publishes["gauge"][0]
                .params
                .clone(),
            scene.leases.clone(),
        )
    };
    clock.advance(1000);
    let mut bad = vec![
        (json!({"level": -0.1}), "0..1"),
        (json!({"level": 2.0}), "0..1"),
        (json!({"level": 1.0000000001}), "0..1"),
        (json!({"level": 1e100}), "finite"),
        (json!({"level": "high"}), "f32"),
        (json!({"severity": "critical"}), "info|warning|error"),
        (json!({"severity": 42}), "info|warning|error"),
        (json!({"ends_in_ms": -1}), "deadline<=24h"),
        (json!({"ends_in_ms": 1.5}), "deadline<=24h"),
        (json!({"ends_in_ms": 86400001}), "deadline<=24h"),
        (json!({"ends_in_ms": "300000"}), "deadline<=24h"),
        (json!({"ends_in_ms": 300000.0}), "deadline<=24h"),
    ];
    for value in [
        json!({}),
        json!({"r": 0, "g": 1}),
        json!({"r": "0", "g": 1, "b": 0}),
        json!({"r": 0, "g": 1, "b": 0, "a": null}),
        json!("#123"),
        json!("#12345678"),
        json!("#GG0000"),
        json!("red"),
        json!("#ééé"),
        json!([0, 1, 0]),
    ] {
        bad.push((json!({"color": value}), "0..1"));
    }
    for channel in ["r", "g", "b", "a"] {
        for value in [json!(true), json!("0.5"), json!(null)] {
            let mut color = json!({"r": 0.2, "g": 0.3, "b": 0.4, "a": 1});
            color[channel] = value;
            bad.push((json!({"color": color}), "numeric"));
        }
        if channel != "a" {
            let mut color = json!({"r": 0.2, "g": 0.3, "b": 0.4});
            color.as_object_mut().unwrap().remove(channel);
            bad.push((json!({"color": color}), "numeric"));
        }
        for value in [-0.1, 1.0000000001, 255.0, 1e100] {
            let mut color = json!({"r": 0.2, "g": 0.3, "b": 0.4, "a": 1});
            color[channel] = json!(value);
            bad.push((json!({"color": color}), "0..1"));
        }
    }
    for (mut params, hint) in bad {
        params["label"] = json!("changed");
        for _ in 0..2 {
            let error = call_err(
                &server,
                "hud_publish",
                json!({"surface": "widget:gauge", "params": params}),
            )
            .await;
            assert_eq!(error["code"], "WIDGET_PARAMETER_INVALID", "{error}");
            assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
            let scene = server.scene.lock().await;
            assert_eq!(scene.version, before.0);
            assert_eq!(scene.leases, before.3);
            assert_eq!(
                scene.widget_registry.instances["gauge"].current_params,
                before.1
            );
            let pubs = &scene.widget_registry.active_publishes["gauge"];
            assert_eq!(pubs.len(), 1);
            assert_eq!(pubs[0].params, before.2);
            assert_eq!(pubs[0].transition_ms, 200);
        }
    }
    for (level, color, expected) in [
        (
            0.0,
            json!("#4A9eFF"),
            Rgba::new(74.0 / 255.0, 158.0 / 255.0, 1.0, 1.0),
        ),
        (
            0.5,
            json!({"r": 0, "g": 1, "b": 0.5}),
            Rgba::new(0.0, 1.0, 0.5, 1.0),
        ),
        (
            1.0,
            json!({"r": 1, "g": 0, "b": 0, "a": 0}),
            Rgba::new(1.0, 0.0, 0.0, 0.0),
        ),
    ] {
        call(
            &server,
            "hud_publish",
            json!({"surface":"widget:gauge", "params":{"level":level, "color":color}}),
        )
        .await;
        assert_eq!(
            server.scene.lock().await.widget_registry.instances["gauge"].current_params["color"],
            WidgetParameterValue::Color(expected)
        );
    }
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "widget:gauge", "params": {"nope": 1}}),
    )
    .await;
    assert_eq!(err["code"], "WIDGET_PARAMETER_INVALID");
    let v = call(
        &server,
        "hud_hold",
        json!({"surface": "widget:gauge", "ttl_ms": 5000}),
    )
    .await;
    assert_eq!(v["expires_in_ms"], 5000);
    call(&server, "hud_clear", json!({"surface": "widget:gauge"})).await;
    let scene = server.scene.lock().await;
    assert!(
        scene
            .widget_registry
            .active_publishes
            .get("gauge")
            .is_none_or(Vec::is_empty)
    );
    drop(scene);
    let mut instant = McpConfig::with_psk(psk());
    instant.widget_transition_ms = 0;
    let server = server.with_config(instant);
    call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge", "params":{"level":0.75}}),
    )
    .await;
    assert_eq!(
        server.scene.lock().await.widget_registry.active_publishes["gauge"][0].transition_ms,
        0
    );

    // Full-range Hold TTLs use the same saturated expiry as Publish, for
    // visible content and content that has not reached presentation yet.
    for ttl_ms in [5_000, 0, 18_446_744_073_709_552, u64::MAX] {
        for delayed in [false, true] {
            call(&server, "hud_clear", json!({"surface":"widget:gauge"})).await;
            call(
                &server,
                "hud_publish",
                json!({"surface":"widget:gauge", "params":{"level":0.75},
                    "delay_ms":if delayed { 1_000 } else { 0 }}),
            )
            .await;
            let hold_now = clock.now_us();
            let result = call(
                &server,
                "hud_hold",
                json!({"surface":"widget:gauge", "ttl_ms":ttl_ms}),
            )
            .await;
            let expiry = match ttl_ms {
                0 => None,
                5_000 => Some(hold_now + if delayed { 6_000_000 } else { 5_000_000 }),
                _ => Some(u64::MAX),
            };
            assert_eq!(
                result.get("expires_in_ms").and_then(Value::as_u64),
                expiry.map(|at| (at - hold_now) / 1_000),
                "Hold response reflects effective expiry, ttl={ttl_ms}, delayed={delayed}"
            );
            let mut scene = server.scene.lock().await;
            if delayed {
                let tze_hud_scene::Publication::Widget {
                    ttl_us,
                    expires_at_wall_us,
                    ..
                } = &scene.scheduled_publications[0].publication
                else {
                    panic!("pending widget publish")
                };
                assert_eq!(*expires_at_wall_us, None);
                assert_eq!(
                    *ttl_us,
                    match ttl_ms {
                        0 => None,
                        5_000 => Some(5_000_000),
                        _ => Some(u64::MAX - hold_now),
                    }
                );
                clock.advance(2_000);
                assert!(scene.apply_due_publications()[0].result.is_ok());
            }
            let record = &scene.widget_registry.active_for_widget("gauge")[0];
            assert_eq!(
                record.expires_at_wall_us,
                if delayed && ttl_ms == 5_000 {
                    Some(clock.now_us() + 5_000_000)
                } else {
                    expiry
                }
            );
            clock.advance(1);
            assert_eq!(scene.drain_expired_widget_publications(), 0);
        }
    }
    {
        let mut scene = server.scene.lock().await;
        assert!(scene.set_widget_auto_clear("gauge", Some(30_000)));
    }
    call(&server, "hud_clear", json!({"surface":"widget:gauge"})).await;
    call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge", "params":{"level":0.75}}),
    )
    .await;
    clock.advance(1_000);
    let result = call(
        &server,
        "hud_hold",
        json!({"surface":"widget:gauge", "ttl_ms":18_446_744_073_709_552_u64}),
    )
    .await;
    assert_eq!(result["expires_in_ms"], 29_000);
}

// ── Input: notification actions ──────────────────────────────────────────────

// Spec: REQ-INV-002
#[tokio::test]
async fn action_presses_are_delivered_until_acked() {
    let (server, _) = server();
    server
        .scene
        .lock()
        .await
        .push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: AgentDirectory::unrestricted(psk())
                .resolve(&psk(), "")
                .unwrap()
                .agent_id,
            zone_name: "notification-area".into(),
            kind: PendingActionKind::Callback("approve".into()),
        });
    let v = call(&server, "hud_input", json!({})).await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["s"], "zone:notification-area");
    assert_eq!(items[0]["action"], "approve");
    let id = items[0]["id"].clone();
    let again = call(&server, "hud_input", json!({})).await;
    assert_eq!(again["items"][0]["id"], id, "unacked items are redelivered");
    let acked = call(&server, "hud_input", json!({"ack": [id]})).await;
    assert_eq!(acked, json!({"items": [], "remaining": 0}));

    // Each agent exceeds the former global cap before either polls. Collection
    // and acknowledgement by one publisher must not evict the other's actions.
    let (server, _, a, b) = two_agents_for_zones(&["subtitle", "notification-area"]);
    let actions_per_agent = 257;
    {
        let mut scene = server.scene.lock().await;
        for index in 0..actions_per_agent {
            for namespace in ["a", "b"] {
                scene.push_pending_action(PendingAction {
                    publication_id: None,
                    key: None,
                    publisher_namespace: namespace.into(),
                    zone_name: "subtitle".into(),
                    kind: PendingActionKind::Callback(format!("{namespace}-{index}")),
                });
            }
        }
    }
    let (zero, is_error) = call_as(&server, &a, "hud_input", json!({"max_items": 0})).await;
    assert!(!is_error, "{zero}");
    assert_eq!(zero, json!({"items": [], "remaining": actions_per_agent}));
    let (a_page, is_error) = call_as(&server, &a, "hud_input", json!({"max_items": 7})).await;
    assert!(!is_error, "{a_page}");
    assert_eq!(a_page["items"].as_array().unwrap().len(), 7);
    assert_eq!(a_page["remaining"], actions_per_agent - 7);
    let (b_page, is_error) = call_as(&server, &b, "hud_input", json!({"max_items": 11})).await;
    assert!(!is_error, "{b_page}");
    assert_eq!(b_page["items"].as_array().unwrap().len(), 11);
    assert_eq!(b_page["remaining"], actions_per_agent - 11);

    let (a_again, is_error) = call_as(
        &server,
        &a,
        "hud_input",
        json!({"max_items": 7, "ack": [b_page["items"][0]["id"], b_page["items"][0]["id"], "unknown-action"]}),
    )
    .await;
    assert!(!is_error, "{a_again}");
    assert_eq!(a_again, a_page, "foreign and unknown ACKs leave A intact");
    let (b_again, is_error) = call_as(
        &server,
        &b,
        "hud_input",
        json!({"max_items": 11, "ack": [a_page["items"][0]["id"], "unknown-action"]}),
    )
    .await;
    assert!(!is_error, "{b_again}");
    assert_eq!(b_again, b_page, "A's poll and ACKs leave B intact");

    let (a_all, is_error) = call_as(&server, &a, "hud_input", json!({})).await;
    assert!(!is_error, "{a_all}");
    let (b_all, is_error) = call_as(&server, &b, "hud_input", json!({})).await;
    assert!(!is_error, "{b_all}");
    for (namespace, all) in [("a", &a_all), ("b", &b_all)] {
        let items = all["items"].as_array().unwrap();
        assert_eq!(items.len(), actions_per_agent);
        assert_eq!(all["remaining"], 0);
        for (index, item) in items.iter().enumerate() {
            assert_eq!(item["s"], "zone:subtitle");
            assert_eq!(item["action"], format!("{namespace}-{index}"));
        }
    }
    let a_items = a_all["items"].as_array().unwrap();
    let b_items = b_all["items"].as_array().unwrap();
    assert_eq!(a_page["items"], json!(&a_items[..7]));
    assert_eq!(b_page["items"], json!(&b_items[..11]));
    let a_ids: std::collections::HashSet<_> = a_items
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    let b_ids: std::collections::HashSet<_> = b_items
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(a_ids.len(), actions_per_agent);
    assert_eq!(b_ids.len(), actions_per_agent);
    assert!(a_ids.is_disjoint(&b_ids));

    let mut a_ack: Vec<Value> = a_items[..7].iter().map(|item| item["id"].clone()).collect();
    a_ack.push(a_ack[0].clone());
    a_ack.push(b_items[0]["id"].clone());
    a_ack.push(json!("unknown-action"));
    let (a_limited, is_error) = call_as(
        &server,
        &a,
        "hud_input",
        json!({"ack": a_ack, "max_items": 13}),
    )
    .await;
    assert!(!is_error, "{a_limited}");
    assert_eq!(a_limited["items"], json!(&a_items[7..20]));
    assert_eq!(a_limited["remaining"], actions_per_agent - 20);
    let (b_after_a_ack, is_error) = call_as(&server, &b, "hud_input", json!({})).await;
    assert!(!is_error, "{b_after_a_ack}");
    assert_eq!(b_after_a_ack, b_all);

    let b_ack: Vec<Value> = b_items.iter().map(|item| item["id"].clone()).collect();
    let (b_empty, is_error) = call_as(&server, &b, "hud_input", json!({"ack": b_ack})).await;
    assert!(!is_error, "{b_empty}");
    assert_eq!(b_empty, json!({"items": [], "remaining": 0}));
    let (a_retained, is_error) = call_as(&server, &a, "hud_input", json!({})).await;
    assert!(!is_error, "{a_retained}");
    assert_eq!(a_retained, json!({"items": &a_items[7..], "remaining": 0}));
    let a_ack: Vec<Value> = a_items[7..].iter().map(|item| item["id"].clone()).collect();
    let (a_empty, is_error) = call_as(&server, &a, "hud_input", json!({"ack": a_ack})).await;
    assert!(!is_error, "{a_empty}");
    assert_eq!(a_empty, json!({"items": [], "remaining": 0}));
    // A callback literally named dismiss is distinct from the runtime's X.
    {
        let mut scene = server.scene.lock().await;
        scene.push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: "a".into(),
            zone_name: "subtitle".into(),
            kind: PendingActionKind::Callback("dismiss".into()),
        });
        scene.push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: "a".into(),
            zone_name: "subtitle".into(),
            kind: PendingActionKind::Dismiss,
        });
    }
    let (callback, error) = call_as(&server, &a, "hud_input", json!({"max_items":1})).await;
    assert!(!error);
    assert_eq!(callback["items"].as_array().unwrap().len(), 1);
    assert_eq!(callback["items"][0]["action"], "dismiss");
    assert!(
        callback["items"][0].get("kind").is_none(),
        "callback JSON stays unchanged"
    );
    assert_eq!(callback["remaining"], 1);
    let callback_id = callback["items"][0]["id"].clone();
    let (dismiss, error) = call_as(
        &server,
        &a,
        "hud_input",
        json!({"ack":[callback_id],"max_items":1}),
    )
    .await;
    assert!(!error);
    let dismiss_id = dismiss["items"][0]["id"].clone();
    assert_ne!(dismiss_id, callback_id);
    assert_eq!(
        dismiss,
        json!({"items":[{"id":dismiss_id,"s":"zone:subtitle","action":"dismiss","kind":"dismiss"}],"remaining":0})
    );
    let (again, error) = call_as(&server, &a, "hud_input", json!({})).await;
    assert!(!error);
    assert_eq!(
        again, dismiss,
        "typed dismiss retains its stable id until ack"
    );
    let (foreign, error) = call_as(&server, &b, "hud_input", json!({"ack":[dismiss_id]})).await;
    assert!(!error);
    assert_eq!(foreign, json!({"items":[],"remaining":0}));
    let (zero, error) = call_as(&server, &a, "hud_input", json!({"max_items":0})).await;
    assert!(!error);
    assert_eq!(zero, json!({"items":[],"remaining":1}));
    let (acked, error) = call_as(
        &server,
        &a,
        "hud_input",
        json!({"ack":[dismiss_id,dismiss_id,"unknown"]}),
    )
    .await;
    assert!(!error);
    assert_eq!(acked, json!({"items":[],"remaining":0}));

    // Accepted A is a value, not a lookup of the card currently occupying its key.
    for retained in [false, true] {
        for kind in [
            PendingActionKind::Callback("dismiss".into()),
            PendingActionKind::Dismiss,
        ] {
            server
                .scene
                .lock()
                .await
                .push_pending_action(PendingAction {
                    publication_id: None,
                    publisher_namespace: "a".into(),
                    zone_name: "notification-area".into(),
                    kind: kind.clone(),
                    key: Some("slot".into()),
                });
            let encoded = if retained {
                Some(call_as(&server, &a, "hud_input", json!({})).await.0)
            } else {
                None
            };
            let (value, error) = call_as(&server, &a, "hud_publish", json!({"surface":"zone:notification-area","content":{"body":"B"},"key":"slot","ttl_ms":0})).await;
            assert!(!error, "{value}");
            let (value, error) = call_as(
                &server,
                &a,
                "hud_clear",
                json!({"surface":"zone:notification-area","key":"slot"}),
            )
            .await;
            assert!(!error, "{value}");
            let (accepted, error) = call_as(&server, &a, "hud_input", json!({})).await;
            assert!(!error, "{accepted}");
            assert_eq!(accepted["items"].as_array().unwrap().len(), 1);
            assert_eq!(accepted["items"][0]["key"], "slot");
            assert_eq!(accepted["items"][0]["action"], "dismiss");
            assert_eq!(
                accepted["items"][0].get("kind").is_some(),
                kind == PendingActionKind::Dismiss
            );
            if let Some(encoded) = encoded {
                assert_eq!(accepted, encoded);
            }
            let (again, _) = call_as(&server, &a, "hud_input", json!({})).await;
            assert_eq!(again, accepted);
            let (foreign, _) = call_as(
                &server,
                &b,
                "hud_input",
                json!({"ack":[accepted["items"][0]["id"]]}),
            )
            .await;
            assert_eq!(foreign["items"], json!([]));
            let (done, _) = call_as(
                &server,
                &a,
                "hud_input",
                json!({"ack":[accepted["items"][0]["id"]]}),
            )
            .await;
            assert_eq!(done, json!({"items":[],"remaining":0}));
        }
    }
}

/// The shared pointer/keyboard producer, with the compositor's exact live card
/// identity. Tests inject hit geometry rather than inventing input queue items.
async fn activate_card(server: &McpServer, id: SceneId, dismiss: bool) {
    activate(server, id, (!dismiss).then_some(0)).await;
}

/// Press action `index` of card `id` (`None` presses the ×).
async fn activate(server: &McpServer, id: SceneId, index: Option<usize>) {
    let (activation, wakes) = {
        let mut scene = server.scene.lock().await;
        let region = render_card_control(&mut scene, id, index);
        let activation = scene
            .activate_notification(&region, 0)
            .expect("accepted local control");
        (activation, scene.take_notification_wait_notifiers())
    };
    for wake in wakes {
        wake.notify();
    }
    match activation {
        tze_hud_scene::graph::NotificationActivation::Callback(wake) => wake.notify(),
        _ => panic!("callback fixture"),
    }
}

fn render_card_control(
    scene: &mut SceneGraph,
    id: SceneId,
    index: Option<usize>,
) -> tze_hud_scene::types::ZoneHitRegion {
    use tze_hud_scene::types::{Rect, ZoneHitRegion, ZoneInteractionKind};
    let record = scene
        .zone_registry
        .active_for_zone("notification-area")
        .iter()
        .find(|record| record.publication_id == id)
        .unwrap();
    let region = ZoneHitRegion {
        publication_id: id,
        zone_name: record.zone_name.clone(),
        published_at_wall_us: record.published_at_wall_us,
        publisher_namespace: record.publisher_namespace.clone(),
        bounds: Rect::new(0.0, 0.0, 100.0, 30.0),
        kind: match index {
            None => ZoneInteractionKind::Dismiss,
            Some(index) => ZoneInteractionKind::Action { index },
        },
        interaction_id: format!("test:{id}:{index:?}"),
        tab_order: 0,
    };
    scene.overlay.zone_hit_regions.push(region.clone());
    region
}

/// A label-only action is a callback named by its label: an armed wait
/// returns the label, a late press reaches hud_input as the label with the
/// card's key, and explicit ids and links keep working on the same card.
#[tokio::test(start_paused = true)]
async fn label_only_actions_answer_with_their_label() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());

    // An armed wait returns the pressed label.
    {
        let (server, _) = self::server();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","wait_ms":30000,"ttl_ms":30000,
                "content":{"body":"Ship?","actions":[{"label":"Ship"},{"label":"Hold"}]}}),
        ));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        let id = latest_card(&server).await;
        {
            let scene = server.scene.lock().await;
            let record = &scene.zone_registry.active_for_zone("notification-area")[0];
            let ZoneContent::Notification(card) = &record.content else {
                panic!("notification card")
            };
            let ids: Vec<_> = card
                .actions
                .iter()
                .map(|a| a.callback_id.as_deref())
                .collect();
            assert_eq!(
                ids,
                [Some("Ship"), Some("Hold")],
                "the scene stores ordinary callbacks"
            );
        }
        activate(&server, id, Some(0)).await;
        let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
            panic!("pressed label answers the wait");
        };
        assert_eq!(answer["action"], "Ship", "{answer}");
    }

    // A press after the wait ended reaches hud_input with the label and key.
    {
        let (server, clock) = self::server();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","key":"deploy-7","wait_ms":1000,"ttl_ms":60000,
                "content":{"body":"Ship?","actions":[{"label":"Ship"},{"label":"Hold"}]}}),
        ));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(1000)).await;
        clock.advance(1000);
        let Poll::Ready(reply) = ask.as_mut().poll(&mut context) else {
            panic!("wait reaches its deadline");
        };
        assert!(reply.get("action").is_none(), "{reply}");
        activate(&server, latest_card(&server).await, Some(1)).await;
        let late = call(&server, "hud_input", json!({})).await;
        assert_eq!(late["items"][0]["action"], "Hold", "{late}");
        assert_eq!(late["items"][0]["key"], "deploy-7", "{late}");
    }

    // Mixed card: explicit id, label-only and link actions coexist.
    {
        let (server, _) = self::server();
        let actions = json!([
            {"label":"Ship","callback_id":"ship-7"},
            {"label":"Hold"},
            {"label":"Docs","url":"https://example.com/"}
        ]);
        for (index, expected) in [(0, "ship-7"), (1, "Hold")] {
            call(
                &server,
                "hud_publish",
                json!({"surface":"zone:notification-area","content":{"body":"Ship?","actions":actions}}),
            )
            .await;
            activate(&server, latest_card(&server).await, Some(index)).await;
            let input = call(&server, "hud_input", json!({})).await;
            assert_eq!(input["items"][0]["action"], expected, "{input}");
            call(
                &server,
                "hud_input",
                json!({"ack":[input["items"][0]["id"]]}),
            )
            .await;
        }
    }
}

/// Label-only refusals reject the whole publish before admission or
/// scheduling; the shapes they leave alone stay accepted.
#[tokio::test]
async fn label_only_duplicates_and_dismiss_are_refused() {
    let (server, _) = self::server();
    let state = |scene: &SceneGraph| {
        (
            scene
                .zone_registry
                .active_for_zone("notification-area")
                .len(),
            scene.scheduled_publications.len(),
            scene.pending_actions.len(),
        )
    };
    let rejected = [
        (
            json!([{"label":"Ship"},{"label":"Ship"}]),
            "notification.actions[1] label repeats actions[0]; add a callback_id",
        ),
        (
            json!([{"label":"Ship","callback_id":"Hold"},{"label":"Hold"}]),
            "notification.actions[1] label repeats actions[0]; add a callback_id",
        ),
        (
            json!([{"label":"Hold"},{"label":"Wait","callback_id":"Hold"}]),
            "notification.actions[0] label repeats actions[1]; add a callback_id",
        ),
        (
            json!([{"label":"Ship"},{"label":"dismiss"}]),
            "notification.actions[1] label dismiss needs a callback_id",
        ),
    ];
    for delay_ms in [0, 1000] {
        for (actions, hint) in &rejected {
            let before = state(&*server.scene.lock().await);
            let err = call_err(
                &server,
                "hud_publish",
                json!({"surface":"zone:notification-area","delay_ms":delay_ms,
                    "content":{"body":"Choose","actions":actions}}),
            )
            .await;
            assert_eq!(err["code"], "INVALID_ARGUMENT", "{actions}");
            assert_eq!(err["hint"], *hint, "{actions}");
            // Every BPE token is at least one byte; a third of the bytes is a
            // generous bound for this ASCII JSON.
            assert!(err.to_string().len() / 3 <= 60, "{err}");
            assert_eq!(state(&*server.scene.lock().await), before, "{actions}");
        }
    }
    for actions in [
        json!([{"label":"dismiss","callback_id":"dismiss"}]),
        json!([{"label":"Docs"},{"label":"Docs","url":"https://example.com/"}]),
        json!([{"label":"A","callback_id":"x"},{"label":"B","callback_id":"x"}]),
    ] {
        call(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","content":{"body":"Choose","actions":actions}}),
        )
        .await;
    }
}

/// One wait covers most of the default answer window: an answer at 40 s
/// returns in the publish call, a portal reply at 45 s returns from
/// hud_input, and hud_input clamps longer waits to 55 s.
#[tokio::test(start_paused = true)]
async fn waits_cover_the_55_second_answer_window() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());
    let advance = |clock: &tze_hud_scene::TestClock, ms: u64| {
        clock.advance(ms);
        tokio::time::advance(std::time::Duration::from_millis(ms))
    };

    // An answer 40 s into a 55 s wait is consumed by the publish reply.
    for cancel in [false, true] {
        let (server, clock) = self::server();
        let mut ask = Box::pin(call(&server, "hud_publish", question(55000)));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        advance(&clock, 40000).await;
        assert!(ask.as_mut().poll(&mut context).is_pending());
        activate_card(&server, latest_card(&server).await, false).await;
        if cancel {
            // A client that gave up keeps the accepted answer in hud_input.
            drop(ask);
            let queued = call(&server, "hud_input", json!({})).await;
            assert_eq!(queued["items"][0]["action"], "ship", "{queued}");
            continue;
        }
        let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
            panic!("answer at 40 s completes the wait");
        };
        assert_eq!(
            answer,
            json!({"action":"ship","expires_in_ms":20000,"ok":true})
        );
        assert_eq!(
            call(&server, "hud_input", json!({})).await,
            json!({"items":[],"remaining":0})
        );
    }

    // hud_input waits up to 55 s: a portal reply at 45 s returns then.
    {
        let (server, clock) = self::server();
        let (server, _) = hub_portal(server);
        call(&server, "hud_publish", json!({"surface":"portal:other"})).await;
        let mut input = Box::pin(call(&server, "hud_input", json!({"wait_ms":55000})));
        assert!(input.as_mut().poll(&mut context).is_pending());
        advance(&clock, 45000).await;
        assert!(input.as_mut().poll(&mut context).is_pending());
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&PortalKey::new(psk_agent(), "other"), "late".into(), 0)
            .unwrap();
        let Poll::Ready(reply) = input.as_mut().poll(&mut context) else {
            panic!("portal reply at 45 s wakes hud_input");
        };
        assert_eq!(reply["items"][0]["text"], "late", "{reply}");
    }

    // Longer hud_input waits clamp to 55 s.
    {
        let (server, clock) = self::server();
        let mut input = Box::pin(call(&server, "hud_input", json!({"wait_ms":300000})));
        assert!(input.as_mut().poll(&mut context).is_pending());
        advance(&clock, 54999).await;
        assert!(input.as_mut().poll(&mut context).is_pending());
        advance(&clock, 1).await;
        let Poll::Ready(reply) = input.as_mut().poll(&mut context) else {
            panic!("hud_input clamps to 55 s");
        };
        assert_eq!(reply, json!({"items":[],"remaining":0}));
    }
}

#[tokio::test]
async fn action_role_is_destructive_on_callback_actions_only() {
    use tze_hud_scene::{ActionRole, NotificationAction};
    let (server, _) = self::server();
    for (actions, hint) in [
        (
            json!([{"label":"Ship"},{"label":"Drop","role":"primary"}]),
            "notification.actions[1].role must be destructive",
        ),
        (
            json!([{"label":"Drop","role":true}]),
            "notification.actions[0].role must be destructive",
        ),
        (
            json!([{"label":"Docs","url":"https://example.com/","role":"destructive"}]),
            "notification.actions[0].role needs a callback action",
        ),
    ] {
        let err = call_err(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","content":{"body":"Choose","actions":actions}}),
        )
        .await;
        assert_eq!(err["code"], "INVALID_ARGUMENT", "{actions}");
        assert_eq!(err["hint"], hint, "{actions}");
        assert!(err.to_string().len() / 3 <= 60, "{err}");
        assert!(
            server
                .scene
                .lock()
                .await
                .zone_registry
                .active_for_zone("notification-area")
                .is_empty(),
            "{actions}"
        );
    }
    // Explicit and label-only actions both carry the role; the primary is
    // the first action that is not destructive.
    call(
        &server,
        "hud_publish",
        json!({"surface":"zone:notification-area","content":{"body":"Delete branch?","actions":[
            {"label":"Delete","callback_id":"delete","role":"destructive"},
            {"label":"Drop","role":"destructive"},
            {"label":"Keep"}]}}),
    )
    .await;
    let scene = server.scene.lock().await;
    let ZoneContent::Notification(payload) =
        &scene.zone_registry.active_for_zone("notification-area")[0].content
    else {
        unreachable!()
    };
    let action = |label: &str, callback: &str, role| NotificationAction {
        copy: None,
        reply: None,
        label: label.into(),
        callback_id: Some(callback.into()),
        url: None,
        role,
    };
    assert_eq!(
        payload.actions,
        [
            action("Delete", "delete", Some(ActionRole::Destructive)),
            action("Drop", "Drop", Some(ActionRole::Destructive)),
            action("Keep", "Keep", None),
        ]
    );
    assert_eq!(payload.primary_action(), Some(2));
}

fn question(wait_ms: u64) -> Value {
    json!({"surface":"zone:notification-area","key":"question","ttl_ms":60000,"wait_ms":wait_ms,
        "content":{"title":"Ship?","actions":[{"label":"Ship","callback_id":"ship"}]}})
}

async fn latest_card(server: &McpServer) -> SceneId {
    server
        .scene
        .lock()
        .await
        .zone_registry
        .active_for_zone("notification-area")
        .last()
        .unwrap()
        .publication_id
}

#[tokio::test(start_paused = true)]
async fn publish_wait_reserves_only_its_exact_answer() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());
    for dismiss in [false, true] {
        for cancel in [false, true] {
            let (server, _) = self::server();
            let (server, _) = hub_portal(server);
            let scene = server.scene_handle();
            let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed_wakes = Arc::clone(&wakes);
            let server = server.with_render_wake_notifier(RenderWakeNotifier::new(move || {
                assert!(scene.try_lock().is_ok(), "admission wake is post-unlock");
                observed_wakes.fetch_add(1, Ordering::SeqCst);
            }));
            call(&server, "hud_publish", json!({"surface":"portal:other"})).await;
            let mut ask = Box::pin(call(&server, "hud_publish", question(30000)));
            assert!(ask.as_mut().poll(&mut context).is_pending());
            assert_eq!(
                wakes.load(Ordering::SeqCst),
                1,
                "question wakes before waiting"
            );
            let id = latest_card(&server).await;
            let mut input = Box::pin(call(&server, "hud_input", json!({"wait_ms":30000})));
            assert!(input.as_mut().poll(&mut context).is_pending());
            activate_card(&server, id, dismiss).await;
            assert!(
                input.as_mut().poll(&mut context).is_pending(),
                "armed answer stays private"
            );

            // A portal reply and a different card both remain ordinary input.
            server
                .portals
                .as_ref()
                .unwrap()
                .submit_reply(&PortalKey::new(psk_agent(), "other"), "elsewhere".into(), 0)
                .unwrap();
            let Poll::Ready(portal) = input.as_mut().poll(&mut context) else {
                panic!("unrelated reply wakes input");
            };
            assert_eq!(portal["items"][0]["text"], "elsewhere");
            assert_eq!(portal["items"].as_array().unwrap().len(), 1);
            call(
                &server,
                "hud_input",
                json!({"ack":[portal["items"][0]["id"]]}),
            )
            .await;
            call(&server, "hud_publish", json!({"surface":"zone:notification-area","content":{"title":"Other","actions":[{"label":"Other","callback_id":"other"}]},"ttl_ms":0})).await;
            let other = latest_card(&server).await;
            assert_ne!(other, id);
            activate_card(&server, other, false).await;
            let unrelated = call(&server, "hud_input", json!({})).await;
            assert_eq!(unrelated["items"].as_array().unwrap().len(), 1);
            assert_eq!(unrelated["items"][0]["action"], "other");
            call(
                &server,
                "hud_input",
                json!({"ack":[unrelated["items"][0]["id"]]}),
            )
            .await;

            if cancel {
                drop(ask);
                let accepted = call(&server, "hud_input", json!({})).await;
                assert_eq!(
                    accepted["items"][0]["action"],
                    if dismiss { "dismiss" } else { "ship" }
                );
                assert_eq!(accepted["items"][0].get("kind").is_some(), dismiss);
                assert_eq!(
                    call(&server, "hud_input", json!({})).await,
                    accepted,
                    "cancellation preserves stable FIFO id"
                );
            } else {
                let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
                    panic!("answer completes publish");
                };
                assert_eq!(answer["action"], if dismiss { "dismiss" } else { "ship" });
                assert_eq!(answer.get("kind").is_some(), dismiss);
                assert_eq!(
                    call(&server, "hud_input", json!({})).await,
                    json!({"items":[],"remaining":0}),
                    "encoded answer consumed without ACK"
                );
            }
        }
    }
    // Cancellation after preparing the JSON value, before dispatch encodes it.
    // Reuse the production context factory and hold the real prepared reply.
    {
        let (server, _) = self::server();
        let identity = server.config.agents.load().resolve(&psk(), "").unwrap();
        let tool_ctx = server.tool_context(&identity, None, None);
        let mut ask = Box::pin(tools::hud_publish(&tool_ctx, question(30000), None));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        activate_card(&server, latest_card(&server).await, false).await;
        let Poll::Ready(Ok(prepared)) = ask.as_mut().poll(&mut context) else {
            panic!("prepared answer");
        };
        assert_eq!(prepared.value["action"], "ship");
        assert!(
            server.scene.try_lock().is_err(),
            "exact answer locked until encoding"
        );
        drop(prepared); // no encoded() commit
        let input = call(&server, "hud_input", json!({})).await;
        assert_eq!(input["items"][0]["action"], "ship");
        assert_eq!(call(&server, "hud_input", json!({})).await, input);
    }
}

/// A revoked or expired lease that holds only the materialized question card
/// ends its wait as cleared, not after the full `wait_ms`.
#[tokio::test(start_paused = true)]
async fn publish_wait_ends_cleared_when_its_lease_is_revoked_or_expires() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());
    for expire in [false, true] {
        let (server, clock) = self::server();
        let mut ask = Box::pin(call(&server, "hud_publish", question(30000)));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        let wakes = {
            let mut scene = server.scene.lock().await;
            let lease = scene
                .zone_registry
                .active_for_zone("notification-area")
                .last()
                .and_then(|record| record.lease_id)
                .expect("materialized question is leased");
            if expire {
                scene.leases.get_mut(&lease).unwrap().ttl_ms = 1;
                clock.advance(2);
                assert_eq!(scene.expire_leases().len(), 1);
            } else {
                scene.revoke_lease(lease).unwrap();
            }
            assert!(
                scene
                    .zone_registry
                    .active_for_zone("notification-area")
                    .is_empty()
            );
            scene.take_notification_wait_notifiers()
        };
        assert!(
            !wakes.is_empty(),
            "expire={expire}: lease end wakes the wait"
        );
        for wake in wakes {
            wake.notify();
        }
        let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
            panic!("expire={expire}: lease end completes the wait");
        };
        assert_eq!(answer, json!({"ok":true,"gone":"cleared"}));
    }
}

/// R10.1 S5: a later-then-earlier pair of keyed delayed pushes leaves only the
/// second publish pending: `hud_surfaces` reports the second `expires_in_ms`,
/// and one card presents at the second deadline (none at the first).
#[tokio::test]
async fn keyed_delayed_reschedule_updates_surfaces_expiry_and_presents_once() {
    let (server, clock) = self::server();
    let first = call(
        &server,
        "hud_publish",
        json!({
            "surface": "zone:notification-area",
            "key": "stall",
            "content": {"body": "first"},
            "delay_ms": 10_000,
            "ttl_ms": 5_000,
        }),
    )
    .await;
    assert_eq!(first, json!({"ok": true, "expires_in_ms": 15_000}));

    let second = call(
        &server,
        "hud_publish",
        json!({
            "surface": "zone:notification-area",
            "key": "stall",
            "content": {"body": "second"},
            "delay_ms": 2_000,
            "ttl_ms": 5_000,
        }),
    )
    .await;
    assert_eq!(second, json!({"ok": true, "expires_in_ms": 7_000}));

    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let notif = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "zone:notification-area")
        .expect("notification-area listed");
    assert_eq!(notif["held"], true);
    assert_eq!(notif["expires_in_ms"], 7_000, "second deadline owns expiry");

    clock.advance(2_000);
    {
        let mut scene = server.scene.lock().await;
        assert_eq!(scene.apply_due_publications().len(), 1);
        assert_eq!(scene.next_timed_content_wall_us(), None);
        let active = scene.zone_registry.active_for_zone("notification-area");
        assert_eq!(active.len(), 1);
        assert!(matches!(
            &active[0].content,
            tze_hud_scene::ZoneContent::Notification(n) if n.text == "second"
        ));
    }

    clock.advance(8_000);
    {
        let mut scene = server.scene.lock().await;
        assert!(
            scene.apply_due_publications().is_empty(),
            "first deadline was cancelled"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn publish_wait_endings_deadline_delay_and_validation() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());
    for (ending, delayed, delayed_replacement) in [
        ("expired", false, false),
        ("replaced", false, false),
        ("replaced", true, false),
        ("replaced", true, true),
        ("displaced", false, false),
        ("cleared", false, false),
        ("cleared", true, false),
    ] {
        let (server, clock) = self::server();
        let mut args = question(30000);
        if delayed {
            args["delay_ms"] = json!(20000);
        }
        if ending == "expired" {
            args["ttl_ms"] = json!(1000); // expires inside the 30s wait
        }
        let mut ask = Box::pin(call(&server, "hud_publish", args));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        match ending {
            "expired" => {
                clock.advance(1000);
                tokio::time::advance(std::time::Duration::from_millis(1000)).await;
                let wakes = {
                    let mut scene = server.scene.lock().await;
                    scene.drain_expired_zone_publications();
                    scene.take_notification_wait_notifiers()
                };
                for wake in wakes {
                    wake.notify();
                }
            }
            "replaced" => {
                let mut replacement = json!({"surface":"zone:notification-area","key":"question","content":{"title":"Replacement"}});
                if delayed_replacement {
                    replacement["delay_ms"] = json!(25000);
                }
                call(&server, "hud_publish", replacement).await;
            }
            "displaced" => {
                // Exercise the configured real stack's trim. Questions are
                // spared while any other card can leave, so the peers ask too.
                let depth = match server.scene.lock().await.zone_registry.zones["notification-area"]
                    .contention_policy
                {
                    ContentionPolicy::Stack { max_depth } => max_depth,
                    _ => panic!("production notification stack"),
                };
                for index in 0..depth {
                    call(&server, "hud_publish", json!({"surface":"zone:notification-area","key":format!("peer{index}"),"content":{"title":"Peer","actions":[{"label":"Ok","callback_id":format!("peer{index}")}]}})).await;
                }
            }
            _ => {
                call(
                    &server,
                    "hud_clear",
                    json!({"surface":"zone:notification-area","key":"question"}),
                )
                .await;
            }
        }
        let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
            panic!(
                "immediate {ending}, delayed={delayed}, delayed_replacement={delayed_replacement}"
            );
        };
        assert_eq!(answer, json!({"ok":true,"gone":ending}));
        assert_eq!(
            call(&server, "hud_input", json!({})).await,
            json!({"items":[],"remaining":0})
        );
    }

    // The event's acceptance time owns the outcome, even when the request is
    // not polled until later. Exercise early, exact-boundary and late events.
    let mut deadline_failures = Vec::new();
    for event in ["answer", "clear"] {
        for event_at in [500, 1000, 1500] {
            let (server, clock) = self::server();
            let mut ask = Box::pin(call(&server, "hud_publish", question(1000)));
            assert!(ask.as_mut().poll(&mut context).is_pending());
            let id = latest_card(&server).await;
            clock.advance(event_at);
            tokio::time::advance(std::time::Duration::from_millis(event_at)).await;
            if event == "answer" {
                activate_card(&server, id, false).await;
            } else {
                call(
                    &server,
                    "hud_clear",
                    json!({"surface":"zone:notification-area","key":"question"}),
                )
                .await;
            }
            clock.advance(1500 - event_at);
            tokio::time::advance(std::time::Duration::from_millis(1500 - event_at)).await;
            let early = event_at < 1000;
            let input = call(&server, "hud_input", json!({})).await;
            let count = usize::from(event == "answer" && !early);
            if input["items"].as_array().unwrap().len() != count {
                deadline_failures.push(format!(
                    "R1 {event}@{event_at}: incorrect input ownership {input}"
                ));
            }
            let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
                panic!("deadline or accepted event must finish");
            };
            let expected = if early && event == "clear" {
                json!({"ok":true,"gone":"cleared"})
            } else if early {
                json!({"ok":true,"expires_in_ms":58500,"action":"ship"})
            } else {
                json!({"ok":true,"expires_in_ms":58500})
            };
            if answer != expected {
                deadline_failures.push(format!(
                    "R1 {event}@{event_at}: got {answer}, expected {expected}"
                ));
            }
            if count == 1 && !input["items"].as_array().unwrap().is_empty() {
                assert_eq!(
                    call(&server, "hud_input", json!({})).await,
                    input,
                    "late accepted input keeps its stable id after publish ends"
                );
            }
        }
    }
    // Scene contention extends the original cap by at most the lock grace
    // (500 ms). Both an unanswered card and an already accepted answer
    // retain ordinary input on failure.
    for accepted_early in [false, true] {
        let (server, clock) = self::server();
        let mut ask = Box::pin(call_err(&server, "hud_publish", question(1000)));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        let id = latest_card(&server).await;
        let event_at = if accepted_early { 500 } else { 0 };
        if accepted_early {
            clock.advance(event_at);
            tokio::time::advance(std::time::Duration::from_millis(event_at)).await;
            activate_card(&server, id, false).await;
        }
        let held = server.scene.lock().await;
        clock.advance(1500 - event_at);
        tokio::time::advance(std::time::Duration::from_millis(1500 - event_at)).await;
        assert!(
            ask.as_mut().poll(&mut context).is_pending(),
            "a transient holder at the deadline is waited out"
        );
        tokio::time::advance(std::time::Duration::from_millis(500)).await;
        match ask.as_mut().poll(&mut context) {
            Poll::Ready(error) => assert_eq!(error["code"], "INTERNAL"),
            Poll::Pending => deadline_failures.push(format!(
                "R2 accepted_early={accepted_early}: held scene extends the cap"
            )),
        }
        drop(ask);
        drop(held);
        if !accepted_early {
            activate_card(&server, id, false).await;
        }
        let input = call(&server, "hud_input", json!({})).await;
        assert_eq!(input["items"][0]["action"], "ship");
        assert_eq!(call(&server, "hud_input", json!({})).await, input);
    }
    assert!(
        deadline_failures.is_empty(),
        "{}",
        deadline_failures.join("\n")
    );

    // Internal scheduled identity survives real materialization before the wait.
    {
        let (server, clock) = self::server();
        let mut args = question(30000);
        args["delay_ms"] = json!(5000);
        let mut ask = Box::pin(call(&server, "hud_publish", args));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        assert!(
            server
                .scene
                .lock()
                .await
                .zone_registry
                .active_for_zone("notification-area")
                .is_empty()
        );
        clock.advance(5000);
        tokio::time::advance(std::time::Duration::from_millis(5000)).await;
        assert!(
            server.scene.lock().await.apply_due_publications()[0]
                .result
                .is_ok()
        );
        assert!(ask.as_mut().poll(&mut context).is_pending());
        activate_card(&server, latest_card(&server).await, false).await;
        let Poll::Ready(answer) = ask.as_mut().poll(&mut context) else {
            panic!("delayed question answers in-band");
        };
        assert_eq!(answer["action"], "ship");
        assert_eq!(
            call(&server, "hud_input", json!({})).await,
            json!({"items":[],"remaining":0})
        );
    }

    // Delay counts from call; values above 55s clamp without a wall-clock wait.
    for delayed in [false, true] {
        let (server, clock) = self::server();
        let mut args = question(300000);
        if delayed {
            args["delay_ms"] = json!(40000);
        }
        let mut ask = Box::pin(call(&server, "hud_publish", args));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        if delayed {
            tokio::time::advance(std::time::Duration::from_millis(40000)).await;
            clock.advance(40000);
            assert!(
                server.scene.lock().await.apply_due_publications()[0]
                    .result
                    .is_ok()
            );
            assert!(ask.as_mut().poll(&mut context).is_pending());
        }
        let rest = if delayed { 14999 } else { 54999 };
        tokio::time::advance(std::time::Duration::from_millis(rest)).await;
        clock.advance(rest);
        assert!(ask.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        clock.advance(1);
        let Poll::Ready(reply) = ask.as_mut().poll(&mut context) else {
            panic!("clamped absolute deadline");
        };
        assert_eq!(
            reply,
            json!({"ok":true,"expires_in_ms":if delayed {45000} else {5000}})
        );
        activate_card(&server, latest_card(&server).await, false).await;
        let late = call(&server, "hud_input", json!({})).await;
        assert_eq!(late["items"][0]["action"], "ship");
        assert_eq!(call(&server, "hud_input", json!({})).await, late);
    }

    let (server, _) = self::server();
    for args in [
        json!({"surface":"widget:gauge","params":{"level":0.5},"wait_ms":1}),
        json!({"surface":"portal:new","wait_ms":1}),
        json!({"surface":"zone:notification-area","content":{"title":"No actions"},"wait_ms":0}),
        json!({"surface":"zone:subtitle","content":"Text","wait_ms":1}),
    ] {
        assert_eq!(
            call_err(&server, "hud_publish", args).await["code"],
            "INVALID_ARGUMENT"
        );
    }
    let scene = server.scene.lock().await;
    assert!(scene.zone_registry.active_publishes.is_empty());
    assert!(scene.widget_registry.active_publishes.is_empty());
    assert!(
        scene.leases.is_empty(),
        "invalid wait does not renew or create a lease"
    );
}

// ── Portal ───────────────────────────────────────────────────────────────────

/// Share the real portal hub directly, with the deterministic test wall clock.
fn hub_portal(server: McpServer) -> (McpServer, Arc<std::sync::Mutex<PortalHub>>) {
    let portals = PortalHandle::new(
        PortalHub::default(),
        Arc::new(tze_hud_scene::TestClock::new(0)),
    );
    let hub = Arc::clone(&portals.hub);
    (server.with_portals(portals), hub)
}

/// R2.3: each portal argument refusal names its field and limit under its
/// unchanged code, and attaches or publishes nothing.
#[tokio::test]
async fn portal_refusals_name_the_field_and_its_limit() {
    let long = "n".repeat(129);
    let named = |extra: Value| {
        let mut args = json!({"surface": "portal:main", "content": "hello"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };
    let cases = [
        (
            json!({"surface": format!("portal:{long}")}),
            long.as_str(),
            "INVALID_ARGUMENT",
            "portal id is 1..128 bytes",
        ),
        (
            named(json!({"display_name": ""})),
            "main",
            "INVALID_ARGUMENT",
            "display_name is 1..128 bytes",
        ),
        (
            named(json!({"display_name": long})),
            "main",
            "INVALID_ARGUMENT",
            "display_name is 1..128 bytes",
        ),
        (
            named(json!({"key": ""})),
            "main",
            "INVALID_ARGUMENT",
            "portal key is 1..128 bytes; omit key to append",
        ),
        (
            named(json!({"key": long})),
            "main",
            "INVALID_ARGUMENT",
            "portal key is 1..128 bytes; omit key to append",
        ),
        (
            named(json!({"content": "x".repeat(16 * 1024 + 1), "ttl_ms": 0})),
            "main",
            "CONTENT_REJECTED",
            "portal publish is at most 16384 bytes; split it",
        ),
        (
            named(json!({"wait_ms": 1000})),
            "main",
            "INVALID_ARGUMENT",
            "wait_ms on a portal needs expects_reply:true",
        ),
        (
            named(json!({"expects_reply": false, "wait_ms": 0})),
            "main",
            "INVALID_ARGUMENT",
            "wait_ms on a portal needs expects_reply:true",
        ),
    ];
    for (args, id, code, hint) in cases {
        let (server, _) = server();
        let (server, hub) = hub_portal(server);
        let e = call_err(&server, "hud_publish", args.clone()).await;
        assert_eq!(e, json!({"code": code, "hint": hint}), "{args}");
        assert!(
            hub.lock()
                .unwrap()
                .get(&PortalKey::new(psk_agent(), id))
                .is_none(),
            "nothing attached: {args}"
        );
    }
}

/// R7.1 S1–S4: reply in the call, deadline reply, pre-queued reply kept,
/// 50 s portal wait cap, and active-poll liveness during the wait.
#[tokio::test(start_paused = true)]
async fn portal_publish_wait_returns_reply_or_deadline_and_caps_at_50s() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut cx = Context::from_waker(Waker::noop());
    let make = || {
        let (server, clock) = self::server();
        let portals = PortalHandle::new(PortalHub::default(), Arc::new(clock.clone()));
        let hub = Arc::clone(&portals.hub);
        (server.with_portals(portals), clock, hub)
    };
    let advance = |clock: &TestClock, ms: u64| {
        clock.advance(ms);
        tokio::time::advance(std::time::Duration::from_millis(ms))
    };
    let key = PortalKey::new(psk_agent(), "s");

    // S1: reply typed after 4 s returns in the same call and is consumed without ACK.
    {
        let (server, clock, _) = make();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Ship it?","expects_reply":true,"wait_ms":20000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        advance(&clock, 4_000).await;
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&key, "yes".into(), clock.now_us())
            .unwrap();
        let Poll::Ready(reply) = ask.as_mut().poll(&mut cx) else {
            panic!("reply at 4 s completes portal wait");
        };
        assert_eq!(
            reply,
            json!({"ok":true,"reattached":false,"pending_input":0,"reply":"yes"})
        );
        assert_eq!(
            call(&server, "hud_input", json!({})).await,
            json!({"items":[],"remaining":0})
        );
    }

    // S2: deadline returns ordinary reply; later reply arrives through hud_input + ACK.
    {
        let (server, clock, _) = make();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Ship it?","expects_reply":true,"wait_ms":5000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        advance(&clock, 4_999).await;
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        advance(&clock, 1).await;
        let Poll::Ready(reply) = ask.as_mut().poll(&mut cx) else {
            panic!("deadline ends portal wait");
        };
        assert_eq!(
            reply,
            json!({"ok":true,"reattached":false,"pending_input":0})
        );
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&key, "later".into(), clock.now_us())
            .unwrap();
        let polled = call(&server, "hud_input", json!({})).await;
        assert_eq!(polled["items"][0]["text"], "later");
        let ack = call(
            &server,
            "hud_input",
            json!({"ack":[polled["items"][0]["id"]]}),
        )
        .await;
        assert_eq!(ack, json!({"items":[],"remaining":0}));
    }

    // S3: pre-queued reply (even at the same timestamp) is not claimed; pending_input counts it.
    {
        let (server, clock, _) = make();
        call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Older","expects_reply":true}),
        )
        .await;
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&key, "stale".into(), clock.now_us())
            .unwrap();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"New?","expects_reply":true,"wait_ms":5000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        advance(&clock, 5_000).await;
        let Poll::Ready(deadline_reply) = ask.as_mut().poll(&mut cx) else {
            panic!("pre-queued reply must not satisfy wait");
        };
        assert!(deadline_reply.get("reply").is_none());
        assert_eq!(deadline_reply["pending_input"], 1);
        // Same pre-queued reply stays counted when a fresh reply satisfies the next wait.
        let mut ask2 = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Again?","expects_reply":true,"wait_ms":5000}),
        ));
        assert!(ask2.as_mut().poll(&mut cx).is_pending());
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&key, "fresh".into(), clock.now_us())
            .unwrap();
        let Poll::Ready(answered) = ask2.as_mut().poll(&mut cx) else {
            panic!("fresh reply satisfies wait");
        };
        assert_eq!(answered["reply"], "fresh");
        assert_eq!(answered["pending_input"], 1);
        let polled = call(&server, "hud_input", json!({})).await;
        assert_eq!(polled["items"].as_array().unwrap().len(), 1);
        assert_eq!(polled["items"][0]["text"], "stale");
    }

    // S4: wait_ms > 50 s clamps to min(wait_ms, MAX_WAIT_MS, 50_000) and counts as agent activity.
    {
        let (server, clock, hub) = make();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Long?","expects_reply":true,"wait_ms":300000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        advance(&clock, 45_000).await;
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        hub.lock().unwrap().sweep(clock.now_us());
        assert_eq!(
            hub.lock().unwrap().get(&key).unwrap().status,
            tze_hud_portal::hub::PortalStatus::Active,
            "armed portal wait keeps the portal from degrading"
        );
        advance(&clock, 4_999).await;
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        advance(&clock, 1).await;
        let Poll::Ready(reply) = ask.as_mut().poll(&mut cx) else {
            panic!("portal wait caps at 50 s");
        };
        assert_eq!(
            reply,
            json!({"ok":true,"reattached":false,"pending_input":0})
        );
    }
}

/// R7.2 S1–S6: concurrent hud_input isolation, second wait immediate return,
/// cancel before encoding, pause before/during wait, and mid-wait portal close.
#[tokio::test(start_paused = true)]
async fn portal_publish_wait_isolation_cancellation_pause_and_close() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut cx = Context::from_waker(Waker::noop());
    let make = || {
        let (server, clock) = self::server();
        let portals = PortalHandle::new(PortalHub::default(), Arc::new(clock.clone()));
        let hub = Arc::clone(&portals.hub);
        (server.with_portals(portals), clock, hub)
    };
    let key = PortalKey::new(psk_agent(), "s");
    let other_key = PortalKey::new(psk_agent(), "other");

    // S1 + S2 + S3: concurrent hud_input never gets claimed reply; other portal & card go to
    // hud_input; second wait on armed portal returns at once; cancel leaves reply with stable id.
    for cancel in [false, true] {
        let (server, clock, _) = make();
        call(&server, "hud_publish", json!({"surface":"portal:other"})).await;
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Ship?","expects_reply":true,"wait_ms":20000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());

        // S2: a second wait on the same armed portal returns at once.
        let second = call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Still?","expects_reply":true,"wait_ms":20000}),
        )
        .await;
        assert!(second.get("reply").is_none());
        assert_eq!(second["ok"], true);

        let mut input = Box::pin(call(
            &server,
            "hud_input",
            json!({"wait_ms":20000,"max_items":1}),
        ));
        assert!(input.as_mut().poll(&mut cx).is_pending());

        // Claimed reply arrives on portal:s: concurrent hud_input stays pending.
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&key, "claimed".into(), clock.now_us())
            .unwrap();
        assert!(
            input.as_mut().poll(&mut cx).is_pending(),
            "concurrent hud_input never steals claimed reply"
        );
        // Another portal's reply and a card answer go to hud_input, with remaining excluding claimed.
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&other_key, "elsewhere".into(), clock.now_us())
            .unwrap();
        let Poll::Ready(other_reply) = input.as_mut().poll(&mut cx) else {
            panic!("unrelated portal reply wakes hud_input");
        };
        assert_eq!(other_reply["items"].as_array().unwrap().len(), 1);
        assert_eq!(other_reply["items"][0]["text"], "elsewhere");
        assert_eq!(other_reply["remaining"], 0);
        call(
            &server,
            "hud_input",
            json!({"ack":[other_reply["items"][0]["id"]]}),
        )
        .await;

        call(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","content":{"title":"Other","actions":[{"label":"Go","callback_id":"go"}]},"ttl_ms":0}),
        )
        .await;
        activate_card(&server, latest_card(&server).await, false).await;
        let card = call(&server, "hud_input", json!({})).await;
        assert_eq!(card["items"].as_array().unwrap().len(), 1);
        assert_eq!(card["items"][0]["action"], "go");
        assert_eq!(card["remaining"], 0);
        call(
            &server,
            "hud_input",
            json!({"ack":[card["items"][0]["id"]]}),
        )
        .await;

        if cancel {
            drop(ask);
            let queued = call(&server, "hud_input", json!({})).await;
            assert_eq!(queued["items"][0]["text"], "claimed");
            assert_eq!(
                call(&server, "hud_input", json!({})).await,
                queued,
                "cancel preserves stable id"
            );
        } else {
            let Poll::Ready(answer) = ask.as_mut().poll(&mut cx) else {
                panic!("claimed reply completes portal wait");
            };
            assert_eq!(answer["reply"], "claimed");
            assert_eq!(
                call(&server, "hud_input", json!({})).await,
                json!({"items":[],"remaining":0})
            );
        }
    }

    // S3 (post-prepare, pre-encode): dropping PublishReply before encoded() keeps stable id.
    {
        let (server, clock, _) = make();
        let identity = server.config.agents.load().resolve(&psk(), "").unwrap();
        let tool_ctx = server.tool_context(&identity, None, None);
        let mut ask = Box::pin(tools::hud_publish(
            &tool_ctx,
            json!({"surface":"portal:s","content":"Ship?","expects_reply":true,"wait_ms":20000}),
            None,
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        server
            .portals
            .as_ref()
            .unwrap()
            .submit_reply(&key, "buffered".into(), clock.now_us())
            .unwrap();
        let Poll::Ready(Ok(prepared)) = ask.as_mut().poll(&mut cx) else {
            panic!("prepared portal reply");
        };
        assert_eq!(prepared.value["reply"], "buffered");
        // Still reserved while prepared reply is held unencoded.
        assert_eq!(
            call(&server, "hud_input", json!({})).await,
            json!({"items":[],"remaining":0})
        );
        drop(prepared);
        let queued = call(&server, "hud_input", json!({})).await;
        assert_eq!(queued["items"][0]["text"], "buffered");
        assert_eq!(call(&server, "hud_input", json!({})).await, queued);
    }

    // S4: pause before call refuses SAFE_MODE_ACTIVE with the paused hint and arms nothing.
    {
        let (server, _, hub) = make();
        set_safe_mode(&server, true);
        let err = call_err(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Ship?","expects_reply":true,"wait_ms":20000}),
        )
        .await;
        assert_eq!(err, json!({"code":"SAFE_MODE_ACTIVE","hint":PAUSED_HINT}));
        assert!(hub.lock().unwrap().get(&key).is_none());
    }

    // S5: pause during armed wait keeps waiting; returns a reply typed meanwhile (or deadline).
    for reply_during_pause in [true, false] {
        let (server, clock, _) = make();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Ship?","expects_reply":true,"wait_ms":5000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        set_safe_mode(&server, true);
        clock.advance(2_000);
        tokio::time::advance(std::time::Duration::from_millis(2_000)).await;
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        if reply_during_pause {
            server
                .portals
                .as_ref()
                .unwrap()
                .submit_reply(&key, "while paused".into(), clock.now_us())
                .unwrap();
            let Poll::Ready(reply) = ask.as_mut().poll(&mut cx) else {
                panic!("reply during pause completes wait");
            };
            assert_eq!(reply["reply"], "while paused");
        } else {
            clock.advance(3_000);
            tokio::time::advance(std::time::Duration::from_millis(3_000)).await;
            let Poll::Ready(reply) = ask.as_mut().poll(&mut cx) else {
                panic!("deadline during pause ends wait");
            };
            assert!(reply.get("reply").is_none());
            assert_eq!(reply["ok"], true);
        }
    }

    // S6: portal closed mid-wait returns ordinary reply at deadline; next publish reattaches.
    {
        let (server, clock, hub) = make();
        let mut ask = Box::pin(call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Ship?","expects_reply":true,"wait_ms":5000}),
        ));
        assert!(ask.as_mut().poll(&mut cx).is_pending());
        hub.lock().unwrap().reclaim(&key);
        clock.advance(5_000);
        tokio::time::advance(std::time::Duration::from_millis(5_000)).await;
        let Poll::Ready(reply) = ask.as_mut().poll(&mut cx) else {
            panic!("closed portal wait finishes at deadline");
        };
        assert_eq!(
            reply,
            json!({"ok":true,"reattached":false,"pending_input":0})
        );
        let next = call(
            &server,
            "hud_publish",
            json!({"surface":"portal:s","content":"Back"}),
        )
        .await;
        assert_eq!(next["reattached"], true);
    }
}

#[tokio::test]
async fn portal_flow_attach_publish_poll_ack_clear() {
    let (server, _) = server();
    let (server, hub) = hub_portal(server);
    let key = PortalKey::new(psk_agent(), "main");
    let handle = server.portals.as_ref().unwrap().clone();
    assert!(Arc::ptr_eq(
        &server.input_notifiers.for_agent(&key.agent).unwrap(),
        &handle.input_notify(&key.agent).unwrap(),
    ));
    assert!(Arc::ptr_eq(&hub, &handle.hub));
    assert!(!Arc::ptr_eq(
        &handle.input_notify(&key.agent).unwrap(),
        &handle.input_notify("another-agent").unwrap(),
    ));

    let empty = call(&server, "hud_publish", json!({"surface": "portal:main"})).await;
    assert_eq!(
        empty,
        json!({"ok": true, "reattached": false, "pending_input": 0})
    );
    assert!(hub.lock().unwrap().get(&key).unwrap().transcript.is_empty());

    // The first publish attaches; identity is the caller's PSK, no token.
    let v = call(&server, "hud_publish", json!({"surface": "portal:main", "content": "Working on it", "status": "active", "expects_reply": true})).await;
    assert_eq!(
        v,
        json!({"ok": true, "reattached": false, "pending_input": 0})
    );
    call(
        &server,
        "hud_publish",
        json!({"surface": "portal:main", "content": "Done?"}),
    )
    .await;
    {
        let hub = hub.lock().unwrap();
        let portal = hub.get(&key).expect("attached under the caller's id");
        let units: Vec<_> = portal
            .transcript
            .iter()
            .map(|u| (u.text.as_str(), u.expects_reply))
            .collect();
        assert_eq!(units, [("Working on it", true), ("Done?", false)]);
        assert_eq!(portal.status, PortalStatus::Active);
    }

    let id = hub
        .lock()
        .unwrap()
        .submit_reply(&key, "ship it".into(), 0)
        .unwrap();
    let status = call(
        &server,
        "hud_publish",
        json!({"surface": "portal:main", "status": "degraded", "ttl_ms": 120000}),
    )
    .await;
    // Nothing rendered, so the viewer has not reached either output unit.
    assert_eq!(
        status,
        json!({"ok": true, "reattached": false, "pending_input": 1, "expires_in_ms": 120000, "unread": 2})
    );
    assert_eq!(
        hub.lock().unwrap().get(&key).unwrap().hold_until_us,
        Some(120_000_000)
    );
    for bad in [
        json!({"surface": "portal:main", "status": "attached", "ttl_ms": 0}),
        json!({"surface": "portal:main", "status": "detached", "ttl_ms": 0}),
        json!({"surface": "portal:main", "status": "hud_unavailable", "ttl_ms": 0}),
        json!({"surface": "portal:main", "content": {}, "ttl_ms": 0}),
    ] {
        let e = call_err(&server, "hud_publish", bad).await;
        assert_eq!(e["code"], "INVALID_ARGUMENT");
        let hub = hub.lock().unwrap();
        let p = hub.get(&key).unwrap();
        assert_eq!(p.transcript.len(), 2);
        assert_eq!(p.status, PortalStatus::Degraded);
        assert_eq!(p.hold_until_us, Some(120_000_000));
    }
    let e = call_err(
        &server,
        "hud_clear",
        json!({"surface": "portal:main", "reason": "done"}),
    )
    .await;
    assert_eq!(e["code"], "INVALID_ARGUMENT");
    call(
        &server,
        "hud_publish",
        json!({"surface": "portal:main", "status": "active"}),
    )
    .await;
    let v = call(&server, "hud_surfaces", json!({})).await;
    let portal = v["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["s"] == "portal:main")
        .unwrap()
        .clone();
    assert_eq!(
        portal,
        json!({"s": "portal:main", "state": "active", "pending_input": 1, "unread": 2})
    );

    let v = call(&server, "hud_input", json!({"wait_ms": 1000})).await;
    assert_eq!(
        v,
        json!({"items": [{"id": id, "s": "portal:main", "text": "ship it"}], "remaining": 0})
    );
    let v = call(&server, "hud_input", json!({})).await;
    assert_eq!(
        v["items"][0]["id"], id,
        "unacked portal input is redelivered"
    );
    let v = call(&server, "hud_input", json!({"ack": [id]})).await;
    assert_eq!(v, json!({"items": [], "remaining": 0}));

    for text in ["progress 1", "progress 2"] {
        call(
            &server,
            "hud_publish",
            json!({"surface": "portal:main", "content": text, "key": "progress", "ttl_ms": 0}),
        )
        .await;
    }
    {
        let hub = hub.lock().unwrap();
        let p = hub.get(&key).unwrap();
        assert_eq!(p.transcript.len(), 3);
        assert_eq!(p.transcript.back().unwrap().text, "progress 2");
        assert_eq!(p.hold_until_us, Some(u64::MAX));
    }

    let v = call(
        &server,
        "hud_hold",
        json!({"surface": "portal:main", "ttl_ms": 120000}),
    )
    .await;
    assert_eq!(v["ok"], true);
    assert_eq!(
        hub.lock().unwrap().get(&key).unwrap().hold_until_us,
        Some(120_000_000),
        "portal hold reaches the runtime"
    );

    call(&server, "hud_clear", json!({"surface": "portal:main"})).await;
    assert!(hub.lock().unwrap().get(&key).is_none());
    for (verb, args) in [
        ("hud_hold", json!({"surface": "portal:main", "ttl_ms": 1})),
        ("hud_clear", json!({"surface": "portal:main"})),
    ] {
        assert_eq!(call_err(&server, verb, args).await["code"], "NOT_HELD");
    }

    // The real zero-portal caller polls the shared Hub across several passes.
    // An unrelated pre-existing dirty portal must neither wake nor get touched.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ingress = Arc::new(AtomicUsize::new(0));
    let render = Arc::new(AtomicUsize::new(0));
    let locked_notification = Arc::new(AtomicUsize::new(0));
    let server = server
        .with_portal_ingress_wake_notifier(tze_hud_scene::render_wake::RenderWakeNotifier::new({
            let ingress = Arc::clone(&ingress);
            let hub = Arc::clone(&hub);
            let locked_notification = Arc::clone(&locked_notification);
            move || {
                ingress.fetch_add(1, Ordering::SeqCst);
                if hub.try_lock().is_err() {
                    locked_notification.fetch_add(1, Ordering::SeqCst);
                }
            }
        }))
        .with_render_wake_notifier(tze_hud_scene::render_wake::RenderWakeNotifier::new({
            let render = Arc::clone(&render);
            move || {
                render.fetch_add(1, Ordering::SeqCst);
            }
        }));
    let other = PortalKey::new("another-agent", "main");
    hub.lock()
        .unwrap()
        .publish(
            &other,
            tze_hud_portal::hub::Publish {
                text: Some("untouched other-agent output".into()),
                ..Default::default()
            },
            0,
        )
        .unwrap();
    let other_before = hub.lock().unwrap().get(&other).unwrap().clone();
    let deadline_probe = handle.observe_input_wait(&key.agent);
    let deadline_request = json!({
        "jsonrpc":"2.0", "id":deadline_probe.request_id(), "method":"tools/call",
        "params":{"name":"hud_input", "arguments":{"wait_ms":350}},
    })
    .to_string();
    let empty = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        server.dispatch(&deadline_request, &ctx()),
    )
    .await
    .unwrap();
    let empty: Value = serde_json::from_str(&empty).unwrap();
    assert_ne!(empty["result"]["isError"], true);
    let empty: Value =
        serde_json::from_str(empty["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(!deadline_probe.is_waiting());
    assert!(
        deadline_probe.waiting.has_changed().is_err(),
        "deadline closes the witness"
    );
    assert_eq!(empty, json!({"items": [], "remaining": 0}));
    assert_eq!(
        ingress.load(Ordering::SeqCst),
        0,
        "empty passes do not ring main work"
    );
    assert_eq!(
        render.load(Ordering::SeqCst),
        0,
        "empty passes do not ring rendering"
    );
    assert_eq!(
        format!("{:?}", hub.lock().unwrap().get(&other).unwrap()),
        format!("{other_before:?}")
    );

    // Arm the real zero-portal call, then attach and submit through the same
    // production handle. One poll after commit must finish, without a timer.
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let mut cx = Context::from_waker(Waker::noop());

    // A witness belongs to one authenticated request and only its armed wait.
    {
        let clock = TestClock::new(1_000);
        let mut agents = AgentDirectory::default();
        for (id, key) in [
            ("probe-a", "synthetic-probe-a"),
            ("probe-b", "synthetic-probe-b"),
        ] {
            agents.insert(
                id,
                hash_psk(key),
                vec!["resident_mcp".into(), "publish_zone:subtitle".into()],
            );
        }
        let portals = PortalHandle::new(PortalHub::default(), Arc::new(clock.clone()));
        let isolated = McpServer::new(scene(&clock))
            .with_config(McpConfig::with_agents(agents.shared()))
            .with_portals(portals.clone());
        let a = CallerContext::with_bearer("synthetic-probe-a");
        let b = CallerContext::with_bearer("synthetic-probe-b");
        let request = |id: &str, wait_ms| {
            json!({
                "jsonrpc":"2.0", "id":id, "method":"tools/call",
                "params":{"name":"hud_input", "arguments":{"wait_ms":wait_ms}},
            })
            .to_string()
        };
        let mut probe = portals.observe_input_wait("probe-a");
        // Neither another namespace nor another request id can fulfill it.
        for (caller, id) in [(&b, probe.request_id()), (&a, "unreserved-input-request")] {
            let body = request(id, 1_000);
            let mut unrelated = Box::pin(isolated.dispatch(&body, caller));
            assert!(unrelated.as_mut().poll(&mut cx).is_pending());
            assert!(!probe.is_waiting());
            drop(unrelated);
        }
        let other_tool = json!({
            "jsonrpc":"2.0", "id":probe.request_id(), "method":"tools/call",
            "params":{"name":"hud_surfaces", "arguments":{}},
        })
        .to_string();
        isolated.dispatch(&other_tool, &a).await;
        assert!(!probe.is_waiting());

        let body = request(probe.request_id(), 1_000);
        let held_scene = isolated.scene.lock().await;
        let mut waiting = Box::pin(isolated.dispatch(&body, &a));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(
            !probe.is_waiting(),
            "scene acquisition precedes queue checks"
        );
        drop(held_scene);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(
            probe.is_waiting(),
            "both empty predicates and Notify are armed"
        );
        let held_scene = isolated.scene.lock().await;
        portals.input_notify("probe-a").unwrap().notify_waiters();
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(
            !probe.is_waiting(),
            "wake clears readiness before rechecking"
        );
        drop(held_scene);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(probe.is_waiting(), "empty recheck arms the next wait");
        let wake = isolated
            .scene
            .lock()
            .await
            .push_pending_action(PendingAction {
                publication_id: None,
                key: None,
                publisher_namespace: "probe-a".into(),
                zone_name: "subtitle".into(),
                kind: PendingActionKind::Callback("probe-ready".into()),
            });
        wake.notify();
        let Poll::Ready(raw) = waiting.as_mut().poll(&mut cx) else {
            panic!("committed input completes the correlated request");
        };
        let response: Value = serde_json::from_str(&raw).unwrap();
        let input: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(input["items"][0]["action"], "probe-ready");
        assert!(!probe.is_waiting());
        assert_eq!(
            std::pin::pin!(probe.wait_until_waiting())
                .as_mut()
                .poll(&mut cx),
            Poll::Ready(false),
            "response closes the witness"
        );
        drop(waiting);
        let (acked, error) = call_as(
            &isolated,
            &a,
            "hud_input",
            json!({"ack":[input["items"][0]["id"]]}),
        )
        .await;
        assert!(!error);
        assert_eq!(acked, json!({"items":[],"remaining":0}));

        let mut cancelled = portals.observe_input_wait("probe-a");
        let body = request(cancelled.request_id(), 1_000);
        let mut waiting = Box::pin(isolated.dispatch(&body, &a));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(cancelled.is_waiting());
        drop(waiting); // Actual dispatch cancellation, not merely HTTP client abort.
        assert!(!cancelled.is_waiting());
        assert_eq!(
            std::pin::pin!(cancelled.wait_until_waiting())
                .as_mut()
                .poll(&mut cx),
            Poll::Ready(false)
        );

        let mut zero = portals.observe_input_wait("probe-a");
        let raw = isolated.dispatch(&request(zero.request_id(), 0), &a).await;
        assert!(!zero.is_waiting());
        assert_eq!(
            std::pin::pin!(zero.wait_until_waiting())
                .as_mut()
                .poll(&mut cx),
            Poll::Ready(false),
            "zero wait cannot arm: {raw}"
        );
        let response: Value = serde_json::from_str(&raw).unwrap();
        assert_ne!(response["result"]["isError"], true, "{raw}");

        let observer = portals.observe_input_wait("probe-a");
        let body = request(observer.request_id(), 1_000);
        let mut waiting = Box::pin(isolated.dispatch(&body, &a));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(observer.is_waiting());
        drop(observer);
        assert!(
            waiting.as_mut().poll(&mut cx).is_pending(),
            "observer drop does not cancel dispatch"
        );
        drop(waiting);
        let unclaimed = portals.observe_input_wait("probe-a");
        let unclaimed_id = unclaimed.request_id().to_owned();
        drop(unclaimed);
        assert!(
            !portals
                .input_notifiers
                .wait_probes
                .lock()
                .unwrap()
                .pending
                .contains_key(&("probe-a".into(), unclaimed_id))
        );
    }

    let mut waiting = Box::pin(call(&server, "hud_input", json!({"wait_ms": 1500})));
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        call(
            &server,
            "hud_publish",
            json!({"surface":"portal:main", "content":"first during wait"})
        )
        .await,
        json!({"ok":true, "reattached":false, "pending_input":0})
    );
    let first_id = handle
        .submit_reply(&key, "reply during wait".into(), 0)
        .unwrap()
        .result
        .unwrap();
    let found = match waiting.as_mut().poll(&mut cx) {
        Poll::Ready(found) => found,
        Poll::Pending => panic!("committed reply must finish input in one scheduler turn"),
    };
    drop(waiting);
    assert_eq!(
        found,
        json!({"items":[{"id":first_id,"s":"portal:main","text":"reply during wait"}],"remaining":0})
    );
    assert_eq!(
        ingress.load(Ordering::SeqCst),
        2,
        "publish and actual first delivery wake after unlock"
    );
    call(&server, "hud_surfaces", json!({})).await;
    assert_eq!(ingress.load(Ordering::SeqCst), 2, "discovery is read-only");
    assert_eq!(
        call(&server, "hud_input", json!({})).await["items"][0]["id"],
        first_id
    );
    assert_eq!(
        ingress.load(Ordering::SeqCst),
        2,
        "redelivery of already-dirty content changes nothing"
    );
    assert_eq!(
        call(&server, "hud_input", json!({"ack":[first_id]})).await,
        json!({"items":[],"remaining":0})
    );
    assert_eq!(
        ingress.load(Ordering::SeqCst),
        3,
        "ack changes rendered pending input"
    );
    server
        .scene
        .lock()
        .await
        .push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: psk_agent(),
            zone_name: "notification-area".into(),
            kind: PendingActionKind::Callback("approve".into()),
        });
    let action = call(&server, "hud_input", json!({})).await;
    assert_eq!(action["items"].as_array().unwrap().len(), 1);
    assert_eq!(action["items"][0]["action"], "approve");
    let action_id = action["items"][0]["id"].clone();
    assert_eq!(
        call(&server, "hud_input", json!({})).await["items"][0]["id"],
        action_id
    );
    assert_eq!(
        call(&server, "hud_input", json!({"ack":[action_id]})).await,
        json!({"items":[],"remaining":0})
    );
    assert_eq!(
        ingress.load(Ordering::SeqCst),
        3,
        "zone actions do not create portal work"
    );
    assert_eq!(render.load(Ordering::SeqCst), 0);
    assert_eq!(
        locked_notification.load(Ordering::SeqCst),
        0,
        "callbacks run outside the Hub guard"
    );
    assert_eq!(
        format!("{:?}", hub.lock().unwrap().get(&other).unwrap()),
        format!("{other_before:?}")
    );
    // Portal hold/clear ring main work after the Hub guard, never pre-driver rendering.
    assert_eq!(
        call(
            &server,
            "hud_hold",
            json!({"surface":"portal:main", "ttl_ms":1000})
        )
        .await,
        json!({"ok":true,"expires_in_ms":1000})
    );
    assert_eq!(ingress.load(Ordering::SeqCst), 4);
    assert_eq!(render.load(Ordering::SeqCst), 0);
    assert_eq!(locked_notification.load(Ordering::SeqCst), 0);
    assert_eq!(
        call(&server, "hud_clear", json!({"surface":"portal:main"})).await,
        json!({"ok":true})
    );
    assert!(hub.lock().unwrap().get(&key).is_none());
    assert_eq!(ingress.load(Ordering::SeqCst), 5);
    assert_eq!(render.load(Ordering::SeqCst), 0);
    assert_eq!(locked_notification.load(Ordering::SeqCst), 0);
    assert_eq!(
        format!("{:?}", hub.lock().unwrap().get(&other).unwrap()),
        format!("{other_before:?}")
    );
    // A producer before registration cannot lose the authoritative action.
    {
        let (isolated, _, a, _) = two_agents();
        let mut scene = isolated.scene.lock().await;
        let mut waiting = Box::pin(call_as(&isolated, &a, "hud_input", json!({"wait_ms":1000})));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        scene.push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: "a".into(),
            zone_name: "subtitle".into(),
            kind: PendingActionKind::Callback("before-check".into()),
        });
        drop(scene);
        let Poll::Ready((found, false)) = waiting.as_mut().poll(&mut cx) else {
            panic!("pre-check action must survive an unregistered notification");
        };
        assert_eq!(found["items"][0]["action"], "before-check");
    }

    // Two armed waits share retained ids; another agent stays asleep.
    {
        let (isolated, _, a, b) = two_agents();
        let mut first = Box::pin(call_as(&isolated, &a, "hud_input", json!({"wait_ms":1000})));
        let mut second = Box::pin(call_as(&isolated, &a, "hud_input", json!({"wait_ms":1000})));
        let mut other = Box::pin(call_as(&isolated, &b, "hud_input", json!({"wait_ms":1000})));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert!(other.as_mut().poll(&mut cx).is_pending());
        let wake = isolated
            .scene
            .lock()
            .await
            .push_pending_action(PendingAction {
                publication_id: None,
                key: None,
                publisher_namespace: "a".into(),
                zone_name: "subtitle".into(),
                kind: PendingActionKind::Callback("after-check".into()),
            });
        wake.notify();
        let Poll::Ready((one, false)) = first.as_mut().poll(&mut cx) else {
            panic!("first owner wait");
        };
        let Poll::Ready((two, false)) = second.as_mut().poll(&mut cx) else {
            panic!("second owner wait");
        };
        assert_eq!(
            one, two,
            "coalesced wakes use retained input, not notification counts"
        );
        assert_eq!(one["items"][0]["action"], "after-check");
        assert!(other.as_mut().poll(&mut cx).is_pending());
        drop(other);
        let (acked, error) = call_as(
            &isolated,
            &a,
            "hud_input",
            json!({"ack":[one["items"][0]["id"]]}),
        )
        .await;
        assert!(!error);
        assert_eq!(acked, json!({"items":[],"remaining":0}));
    }

    // Cancellation before transfer and an error after transfer both retain input.
    {
        let (isolated, _, a, _) = two_agents();
        let mut scene = isolated.scene.lock().await;
        let mut waiting = Box::pin(call_as(&isolated, &a, "hud_input", json!({"wait_ms":1000})));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        scene.push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: "a".into(),
            zone_name: "subtitle".into(),
            kind: PendingActionKind::Callback("cancelled".into()),
        });
        drop(waiting);
        drop(scene);
        let (found, error) = call_as(&isolated, &a, "hud_input", json!({})).await;
        assert!(!error);
        assert_eq!(found["items"][0]["action"], "cancelled");
    }
    {
        let (failed, _) = self::server();
        let (mut failed, failed_hub) = hub_portal(failed);
        failed
            .scene
            .lock()
            .await
            .push_pending_action(PendingAction {
                publication_id: None,
                key: None,
                publisher_namespace: psk_agent(),
                zone_name: "subtitle".into(),
                kind: PendingActionKind::Callback("after-error".into()),
            });
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = failed_hub.lock().unwrap();
            panic!("fixture poison after action admission");
        }));
        assert!(poisoned.is_err());
        assert_eq!(
            call_err(&failed, "hud_input", json!({})).await["code"],
            "INTERNAL"
        );
        failed.portals = None;
        let found = call(&failed, "hud_input", json!({})).await;
        assert_eq!(found["items"][0]["action"], "after-error");
        assert_eq!(
            call(&failed, "hud_input", json!({})).await["items"][0]["id"],
            found["items"][0]["id"]
        );
    }

    // Deterministic model time exercises a real pending call's finite lease.
    // Small fixture limits expose boundaries; production defaults are untouched.
    for publish_wait in [false, true] {
        let (live, clock) = self::server();
        let portals = PortalHandle::new(
            PortalHub::new(tze_hud_portal::hub::PortalLimits {
                degrade_after_us: 10_000,
                reclaim_after_us: 10_000,
                input_ttl_us: 5_000,
                ..Default::default()
            }),
            Arc::new(clock.clone()),
        );
        let live_hub = Arc::clone(&portals.hub);
        let producer = portals.clone();
        let live = live.with_portals(portals);
        let own = PortalKey::new(psk_agent(), "late");
        let outsider = PortalKey::new("other", "late");
        let start = 1_000_000;
        let mut waiting = Box::pin(call(
            &live,
            if publish_wait {
                "hud_publish"
            } else {
                "hud_input"
            },
            if publish_wait {
                question(1000)
            } else {
                json!({"wait_ms":1000})
            },
        ));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(
            live_hub.lock().unwrap().next_deadline().is_none(),
            "zero portals adds no periodic main wake"
        );
        call(
            &live,
            "hud_publish",
            json!({"surface":"portal:late", "content":"late attach"}),
        )
        .await;
        {
            let mut hub = live_hub.lock().unwrap();
            hub.publish(&outsider, Default::default(), start).unwrap();
            hub.take_due(start);
        }
        producer
            .submit_reply(&own, "expires normally".into(), start)
            .unwrap()
            .result
            .unwrap();
        clock.advance_us(20_000);
        {
            let mut hub = live_hub.lock().unwrap();
            hub.sweep(start + 20_000);
            assert_eq!(hub.get(&own).unwrap().degraded_since_us, None);
            assert_eq!(
                hub.get(&own).unwrap().last_seen_us,
                start,
                "lease never fakes a future touch"
            );
            assert!(
                hub.get(&own).unwrap().inputs.is_empty(),
                "input TTL ignores active polls"
            );
            assert_eq!(
                hub.get(&outsider).unwrap().degraded_since_us,
                Some(start + 20_000)
            );
            assert!(
                hub.degrade(&own, start + 20_000),
                "explicit upstream loss ignores active polls"
            );
            hub.take_due(start + 20_000);
            assert_eq!(hub.next_deadline().unwrap().at_us, start + 30_000);
        }
        clock.advance_us(20_000);
        {
            let mut hub = live_hub.lock().unwrap();
            hub.sweep(start + 40_000);
            assert!(
                hub.get(&own).is_none(),
                "explicit degradation still reclaims on time"
            );
            assert!(hub.get(&outsider).is_none());
        }
        call(
            &live,
            "hud_publish",
            json!({"surface":"portal:late", "content":"new incarnation"}),
        )
        .await;
        // Hold the Hub during cancellation: Drop cannot acquire it, but the
        // atomic marker must make the next sweep ignore the cancelled lease.
        {
            let mut cancellation_guard = live_hub.lock().unwrap();
            drop(waiting);
            clock.advance_us(20_000);
            {
                let hub = &mut cancellation_guard;
                hub.sweep(start + 60_000);
                assert_eq!(hub.get(&own).unwrap().last_seen_us, start + 40_000);
                assert_eq!(
                    hub.get(&own).unwrap().degraded_since_us,
                    Some(start + 60_000),
                    "cancel releases without heartbeat"
                );
            }
            drop(cancellation_guard);
        }
        // Normal return touches actual now and releases only that finite request.
        let mut waiting = Box::pin(call(&live, "hud_input", json!({"wait_ms":1000})));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        let id = producer
            .submit_reply(&own, "ready".into(), start + 60_000)
            .unwrap()
            .result
            .unwrap();
        let Poll::Ready(found) = waiting.as_mut().poll(&mut cx) else {
            panic!("live reply must finish");
        };
        assert_eq!(found["items"][0]["id"], id);
        drop(waiting);
        assert_eq!(
            live_hub.lock().unwrap().get(&own).unwrap().last_seen_us,
            start + 60_000
        );
        call(&live, "hud_input", json!({"ack":[id]})).await;
        let mut waiting = Box::pin(call(&live, "hud_input", json!({"wait_ms":1000})));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        clock.advance_us(2_000_000);
        {
            let mut hub = live_hub.lock().unwrap();
            hub.sweep(start + 2_060_000);
            assert_eq!(
                hub.get(&own).unwrap().degraded_since_us,
                Some(start + 2_060_000),
                "finite expiry defeats a stalled owner"
            );
        }
        drop(waiting);
        call(&live, "hud_clear", json!({"surface":"portal:late"})).await;
        let mut zero = Box::pin(call(&live, "hud_input", json!({"wait_ms":1000})));
        assert!(zero.as_mut().poll(&mut cx).is_pending());
        drop(zero);
        call(
            &live,
            "hud_publish",
            json!({"surface":"portal:late", "content":"after cancelled zero-portal wait"}),
        )
        .await;
        clock.advance_us(20_000);
        {
            let mut hub = live_hub.lock().unwrap();
            hub.sweep(start + 2_080_000);
            assert_eq!(
                hub.get(&own).unwrap().degraded_since_us,
                Some(start + 2_080_000),
                "zero-portal cancellation leaves no hold for first attachment"
            );
            drop(hub);
        }

        // These two actual portal-backed requests own distinct liveness tokens.
        // Ending one must not end the other; ending the final one is immediate.
        call(&live, "hud_clear", json!({"surface":"portal:late"})).await;
        call(
            &live,
            "hud_publish",
            json!({"surface":"portal:late", "content":"overlap"}),
        )
        .await;
        let overlap_at = start + 2_080_000;
        let mut first = Box::pin(call(&live, "hud_input", json!({"wait_ms":1000})));
        let mut last = Box::pin(call(&live, "hud_input", json!({"wait_ms":1000})));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(last.as_mut().poll(&mut cx).is_pending());
        {
            let mut hub = live_hub.lock().unwrap();
            hub.take_due(overlap_at);
            assert_eq!(hub.get(&own).unwrap().last_seen_us, overlap_at);
            let deadline = hub.next_deadline().unwrap();
            assert_eq!(deadline.kind, tze_hud_portal::hub::DeadlineKind::Liveness);
            assert!(deadline.at_us > overlap_at + 10_000);
            assert!(deadline.at_us <= overlap_at + 1_000_000);
        }
        drop(first);
        clock.advance_us(20_000);
        let mut hub = live_hub.lock().unwrap();
        hub.sweep(overlap_at + 20_000);
        assert_eq!(
            hub.get(&own).unwrap().degraded_since_us,
            None,
            "the remaining real request still protects its agent"
        );
        assert_eq!(
            hub.get(&own).unwrap().last_seen_us,
            overlap_at,
            "ending one request is not a heartbeat"
        );
        assert!(hub.next_deadline().unwrap().at_us > overlap_at + 20_000);
        // Contended final Drop still deactivates atomically before a Hub scan.
        drop(last);
        let deadline = hub.next_deadline().unwrap();
        assert_eq!(deadline.kind, tze_hud_portal::hub::DeadlineKind::Liveness);
        assert_eq!(
            deadline.at_us,
            overlap_at + 10_000,
            "final cancellation restores the original idle boundary immediately"
        );
        hub.sweep(overlap_at + 20_000);
        assert_eq!(
            hub.get(&own).unwrap().degraded_since_us,
            Some(overlap_at + 20_000)
        );
        assert_eq!(
            hub.get(&own).unwrap().last_seen_us,
            overlap_at,
            "final cancellation adds no heartbeat"
        );
    }

    // Both Hub acquisition sites must wait within this request's deadline.
    // Poll explicitly under the guard: no executor thread blocks on the Hub,
    // and no sleep is needed to establish that the dispatch encountered it.
    {
        let (isolated, _) = self::server();
        let (isolated, busy_hub) = hub_portal(isolated);
        let producer = isolated.portals.as_ref().unwrap();
        call(
            &isolated,
            "hud_publish",
            json!({"surface":"portal:main", "content":"contention"}),
        )
        .await;
        let first = producer
            .submit_reply(&key, "before lock".into(), 0)
            .unwrap()
            .result
            .unwrap();
        let mut waiting = Box::pin(call(&isolated, "hud_input", json!({"wait_ms":1000})));
        {
            let _guard = busy_hub.lock().unwrap();
            assert!(
                waiting.as_mut().poll(&mut cx).is_pending(),
                "initial lease acquisition waits for a momentarily busy Hub"
            );
        }
        let found = waiting.await;
        assert_eq!(found["items"][0]["id"], first);

        // Cancelling before Hub acquisition cannot apply the portal ACK later.
        let mut cancelled = Box::pin(call(
            &isolated,
            "hud_input",
            json!({"ack":[first], "wait_ms":1000}),
        ));
        {
            let _guard = busy_hub.lock().unwrap();
            assert!(cancelled.as_mut().poll(&mut cx).is_pending());
            drop(cancelled);
        }
        assert_eq!(
            call(&isolated, "hud_input", json!({})).await["items"][0]["id"],
            first,
            "cancelled lock waiter neither consumes nor acknowledges input"
        );
        call(&isolated, "hud_input", json!({"ack":[first]})).await;

        // The lease already exists here. A committed reply wakes the real
        // readiness wait while the producer still owns the predicate lock.
        let mut waiting = Box::pin(call(&isolated, "hud_input", json!({"wait_ms":1000})));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        let second = {
            let mut hub = busy_hub.lock().unwrap();
            let id = hub.submit_reply(&key, "during lock".into(), 0).unwrap();
            producer.input_notify(&key.agent).unwrap().notify_waiters();
            assert!(
                waiting.as_mut().poll(&mut cx).is_pending(),
                "a resumed input predicate also waits for the busy Hub"
            );
            id
        };
        let found = waiting.await;
        assert_eq!(found["items"][0]["id"], second);
        assert_eq!(found["items"][0]["text"], "during lock");

        // A permanently busy Hub must still obey the one absolute deadline.
        // Only this test's holder thread blocks, with channel-drop cleanup.
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = tokio::task::spawn_blocking(move || {
            let _guard = busy_hub.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.await.unwrap();
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            call_err(&isolated, "hud_input", json!({"wait_ms":20})),
        )
        .await
        .expect("Hub contention cannot outlive the input deadline indefinitely");
        assert_eq!(err["code"], "INTERNAL");
        assert_eq!(err["hint"], "input state busy; retry hud_input");
        release_tx.send(()).unwrap();
        holder.await.unwrap();
        assert_eq!(
            call(&isolated, "hud_input", json!({})).await["items"][0]["id"],
            second,
            "deadline exhaustion leaves the unacknowledged reply intact"
        );
    }
}

#[tokio::test]
async fn portal_without_authority_is_unavailable() {
    let (server, _) = server();
    let err = call_err(
        &server,
        "hud_publish",
        json!({"surface": "portal:main", "content": "x"}),
    )
    .await;
    assert_eq!(err["code"], "UNAVAILABLE");

    let portals = PortalHandle::default();
    let hub = Arc::clone(&portals.hub);
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = hub.lock().unwrap();
        panic!("fixture poison");
    }));
    assert!(poisoned.is_err() && hub.is_poisoned());
    let server = server.with_portals(portals);
    for (verb, args) in [
        (
            "hud_publish",
            json!({"surface":"portal:main","content":"x"}),
        ),
        ("hud_hold", json!({"surface":"portal:main","ttl_ms":0})),
        ("hud_clear", json!({"surface":"portal:main"})),
        ("hud_input", json!({})),
        ("hud_surfaces", json!({})),
    ] {
        let err = call_err(&server, verb, args).await;
        assert_eq!(err["code"], "INTERNAL", "present failed Hub refuses {verb}");
        assert!(!err["hint"].as_str().unwrap().is_empty());
    }
}

fn psk_agent() -> String {
    AgentDirectory::unrestricted(psk())
        .resolve(&psk(), "")
        .unwrap()
        .agent_id
}

#[tokio::test]
async fn status_bar_keys_merge_and_update() {
    let (server, _) = server();
    for (key, value) in [("weather", "72F"), ("build", "green"), ("weather", "75F")] {
        call(
            &server,
            "hud_publish",
            json!({"surface": "zone:status-bar", "content": {"entries": {key: value}}, "key": key}),
        )
        .await;
    }
    let scene = server.scene.lock().await;
    let publishes = &scene.zone_registry.active_publishes["status-bar"];
    assert_eq!(publishes.len(), 2, "same key replaces, new key adds");
    let weather = publishes
        .iter()
        .find(|r| r.merge_key.as_deref() == Some("weather"))
        .unwrap();
    assert!(matches!(&weather.content, ZoneContent::StatusBar(p) if p.entries["weather"] == "75F"));
}

#[tokio::test]
async fn notification_progress_and_copy_admission() {
    let (server, _) = server();
    let invalid_progress = "notification.progress must be a number in 0..1";
    let invalid_copy = "action copy must contain 1 to 2048 UTF-8 bytes";
    let nul_hint = "action copy cannot contain NUL";
    let exclusivity = "action needs one of callback_id, url, copy or reply";
    for delay in [0, 1000] {
        let args = |content| {
            json!({
                "surface": "zone:notification-area", "delay_ms": delay, "content": content,
            })
        };
        for (fields, hint) in [
            (json!({"progress": null}), invalid_progress),
            (json!({"progress": "0.4"}), invalid_progress),
            (json!({"progress": -0.01}), invalid_progress),
            (json!({"progress": 1.00000001}), invalid_progress),
            (
                json!({"actions": [{"label":"Copy", "copy":""}]}),
                invalid_copy,
            ),
            (
                json!({"actions": [{"label":"Copy", "copy":"é".repeat(1025)}]}),
                invalid_copy,
            ),
            (
                json!({"actions": [{"label":"Copy", "copy":"\0job"}]}),
                nul_hint,
            ),
            (
                json!({"actions": [{"label":"Copy", "copy":"job\0suffix"}]}),
                nul_hint,
            ),
            (
                json!({"actions": [{"label":"Copy", "copy":"job", "callback_id":""}]}),
                exclusivity,
            ),
            (
                json!({"actions": [{"label":"Copy", "copy":"job", "url":""}]}),
                exclusivity,
            ),
            (
                json!({"actions":[{"label":"Other…","reply":"other","callback_id":"go"}]}),
                exclusivity,
            ),
            (
                json!({"actions":[{"label":"Other…","reply":"first"},
                    {"label":"Other…","reply":"second"}]}),
                "notification allows at most one reply action",
            ),
            (
                json!({"actions":[{"label":"Other…","reply":""}]}),
                "action reply needs a non-empty callback ID",
            ),
            (
                json!({"actions":[{"label":"Other…","reply":42}]}),
                "notification.actions[0].reply must be a string",
            ),
            (
                json!({"actions":[{"label":"Other…","reply":"other","role":"destructive"}]}),
                "notification.actions[0].role needs a callback action",
            ),
        ] {
            let mut content = fields;
            content["body"] = json!("Deploy");
            let err = call_err(&server, "hud_publish", args(content)).await;
            assert_eq!(err["code"], "INVALID_ARGUMENT");
            assert_eq!(err["hint"], hint);
            let scene = server.scene.lock().await;
            assert!(
                scene
                    .zone_registry
                    .active_for_zone("notification-area")
                    .is_empty()
            );
            assert!(scene.scheduled_publications.is_empty());
        }
    }

    let publish = |key, progress, copy: &str| {
        json!({
            "surface": "zone:notification-area", "key": key,
            "content": {
                "body": "Deploy", "progress": progress,
                "actions": [{"label":"Stop", "copy":copy}, {"label":"Stop"}],
            },
        })
    };
    let max_copy = "é".repeat(1024);
    const MULTILINE_COPY: &str = "cargo test -p example\n会社 — café";
    call(
        &server,
        "hud_publish",
        publish("deployment", 0.0, &max_copy),
    )
    .await;
    call(&server, "hud_publish", publish("other", 1.0, &max_copy)).await;
    let original_ids = {
        let scene = server.scene.lock().await;
        let cards = scene.zone_registry.active_for_zone("notification-area");
        assert_eq!(cards.len(), 2);
        [cards[0].publication_id, cards[1].publication_id]
    };
    call(
        &server,
        "hud_publish",
        publish("deployment", 0.4, MULTILINE_COPY),
    )
    .await;
    call(
        &server,
        "hud_publish",
        publish("deployment", 0.7, MULTILINE_COPY),
    )
    .await;
    let scene = server.scene.lock().await;
    let cards = scene.zone_registry.active_for_zone("notification-area");
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].merge_key.as_deref(), Some("deployment"));
    assert_eq!(cards[1].merge_key.as_deref(), Some("other"));
    assert_ne!(cards[0].publication_id, original_ids[0]);
    assert_eq!(cards[1].publication_id, original_ids[1]);
    let ZoneContent::Notification(payload) = &cards[0].content else {
        panic!("expected the updated notification");
    };
    assert_eq!(payload.progress, Some(0.7));
    assert_eq!(payload.actions[0].copy.as_deref(), Some(MULTILINE_COPY));
    assert_eq!(payload.actions[0].callback_id, None);
    assert_eq!(payload.actions[1].callback_id.as_deref(), Some("Stop"));
}

// ── Safe mode ────────────────────────────────────────────────────────────────

fn set_safe_mode(server: &McpServer, on: bool) {
    server
        .safe_mode
        .store(on, std::sync::atomic::Ordering::Release);
}

#[tokio::test]
async fn hud_publish_in_safe_mode_returns_safe_mode_active() {
    let (server, _) = server();
    let (mut server, hub) = hub_portal(server);
    // Held before safe mode, so hud_hold has something to extend.
    for surface in ["zone:subtitle", "widget:gauge"] {
        let args = match surface {
            "widget:gauge" => json!({"surface": surface, "params": {"level": 0.5}}),
            _ => json!({"surface": surface, "content": "a"}),
        };
        call(&server, "hud_publish", args).await;
    }
    call(
        &server,
        "hud_publish",
        json!({"surface": "portal:main", "content": "before"}),
    )
    .await;
    server
        .scene
        .lock()
        .await
        .push_pending_action(PendingAction {
            publication_id: None,
            key: None,
            publisher_namespace: AgentDirectory::unrestricted(psk())
                .resolve(&psk(), "")
                .unwrap()
                .agent_id,
            zone_name: "notification-area".into(),
            kind: PendingActionKind::Callback("approve".into()),
        });

    set_safe_mode(&server, true);
    for surface in ["zone:subtitle", "widget:gauge", "portal:main"] {
        let publish = match surface {
            "widget:gauge" => json!({"surface": surface, "params": {"level": 0.9}}),
            _ => json!({"surface": surface, "content": "during"}),
        };
        let paused = json!({"code": "SAFE_MODE_ACTIVE", "hint": PAUSED_HINT});
        let err = call_err(&server, "hud_publish", publish).await;
        assert_eq!(err, paused, "publish {surface}");
        let err = call_err(
            &server,
            "hud_hold",
            json!({"surface": surface, "ttl_ms": 1000}),
        )
        .await;
        assert_eq!(err, paused, "hold {surface}");
    }
    let key = PortalKey::new(psk_agent(), "main");
    assert_eq!(
        hub.lock().unwrap().get(&key).unwrap().transcript.len(),
        1,
        "nothing reached the portal driver during safe mode"
    );

    // Reading stays open: already-queued input is still delivered.
    let v = call(&server, "hud_input", json!({})).await;
    assert_eq!(v["items"][0]["action"], "approve");
    // Clearing stays open too.
    let cleared = call(&server, "hud_clear", json!({"surface": "zone:subtitle"})).await;
    assert_eq!(cleared["ok"], true, "{cleared}");

    // An admission already holding the Hub commits before pause. The pause
    // transition takes that same lock, then refuses every later publication.
    #[derive(Debug)]
    struct AdmissionClock {
        entered: std::sync::Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl tze_hud_scene::Clock for AdmissionClock {
        fn now_us(&self) -> u64 {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                entered.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
            }
            1_000_000
        }
        fn monotonic_us(&self) -> u64 {
            9_000_000_000
        }
    }
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
    set_safe_mode(&server, false);
    server.portals.as_mut().unwrap().clock = Arc::new(AdmissionClock {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(release_rx),
    });
    let server = Arc::new(server);
    let publishing = Arc::clone(&server);
    let admission = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(call(
                &publishing,
                "hud_publish",
                json!({"surface":"portal:main", "content":"committed before pause"}),
            ))
    });
    entered_rx.recv().unwrap();
    let pausing = Arc::clone(&server);
    let (pause_started_tx, pause_started_rx) = std::sync::mpsc::sync_channel(0);
    let pause = std::thread::spawn(move || {
        pause_started_tx.send(()).unwrap();
        let mut hub = pausing.portals.as_ref().unwrap().hub.lock().unwrap();
        hub.suspend_liveness(1_000_000);
        pausing
            .safe_mode
            .store(true, std::sync::atomic::Ordering::Release);
    });
    pause_started_rx.recv().unwrap();
    release_tx.send(()).unwrap();
    admission.join().unwrap();
    pause.join().unwrap();
    assert_eq!(hub.lock().unwrap().get(&key).unwrap().transcript.len(), 2);
    let rejected = call_err(
        &server,
        "hud_publish",
        json!({"surface":"portal:main", "content":"after pause"}),
    )
    .await;
    assert_eq!(rejected["code"], "SAFE_MODE_ACTIVE");
    assert!(!rejected["hint"].as_str().unwrap().is_empty());
    assert_eq!(hub.lock().unwrap().get(&key).unwrap().transcript.len(), 2);

    // Observe the existing phase after the early flag check but before Hub
    // acquisition. The observer coordinates timing, not a log-text assertion.
    struct PortalLockWait {
        entered: std::sync::mpsc::SyncSender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl tracing::Subscriber for PortalLockWait {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target() == "tze_hud_mcp_phases"
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            #[derive(Default)]
            struct Phase(bool);
            impl tracing::field::Visit for Phase {
                fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0 |= field.name() == "phase" && value == "portal_lock_wait";
                }
            }
            let mut phase = Phase::default();
            event.record(&mut phase);
            if phase.0 {
                self.entered.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
            }
        }
    }
    for (name, args) in [
        (
            "hud_publish",
            json!({"surface":"portal:main", "content":"stale early pass"}),
        ),
        ("hud_hold", json!({"surface":"portal:main", "ttl_ms":9000})),
    ] {
        let mut guarded_hub = hub.lock().unwrap();
        guarded_hub.resume_liveness(1_000_000);
        server
            .safe_mode
            .store(false, std::sync::atomic::Ordering::Release);
        let before = guarded_hub.get(&key).unwrap().clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let requesting = Arc::clone(&server);
        let request = std::thread::spawn(move || {
            // With one registered dispatch, tracing can cache another test
            // thread's disabled interest while it registers this callsite.
            // Keep a second dispatch alive so interest remains thread-local.
            let _cache_anchor =
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            tracing::subscriber::with_default(
                PortalLockWait {
                    entered: entered_tx,
                    release: std::sync::Mutex::new(release_rx),
                },
                || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(call_err(&requesting, name, args))
                },
            )
        });
        // This receive can only complete after the request passed its early
        // safe-mode gate. Pause now linearizes while owning Hub admission.
        entered_rx.recv().unwrap();
        guarded_hub.suspend_liveness(1_000_000);
        server
            .safe_mode
            .store(true, std::sync::atomic::Ordering::Release);
        release_tx.send(()).unwrap();
        drop(guarded_hub);
        let refused = request.join().unwrap();
        assert_eq!(
            refused["code"], "SAFE_MODE_ACTIVE",
            "{name} queued behind pause"
        );
        let guarded_hub = hub.lock().unwrap();
        let after = guarded_hub.get(&key).unwrap();
        assert_eq!(after.transcript, before.transcript);
        assert_eq!(after.hold_until_us, before.hold_until_us);
        assert_eq!(after.last_seen_us, before.last_seen_us);
    }

    // Poll the actual MCP request under the scene guard: its early atomic
    // check has passed, but Hold cannot mutate until the pause commits here.
    use std::future::Future as _;
    let waker = std::task::Waker::noop();
    let mut poll_context = std::task::Context::from_waker(waker);
    let snapshot = |scene: &SceneGraph| {
        json!({
            "scene": scene,
            "pending": scene.scheduled_publications.iter().map(|scheduled|
                (scheduled.present_at_wall_us, format!("{:?}", (&scheduled.publisher, &scheduled.publication)))).collect::<Vec<_>>(),
        })
    };
    let mut failures = Vec::new();
    for surface in ["zone:notification-area", "widget:gauge"] {
        let (isolated, clock) = self::server();
        for delayed in [false, true] {
            let mut publish = if surface.starts_with("zone:") {
                json!({"surface":surface,"ttl_ms":5000,
                    "content":{"body":"Question","actions":[{"label":"Yes","callback_id":"yes"}]}})
            } else {
                json!({"surface":surface,"ttl_ms":5000,"params":{"level":0.5}})
            };
            if delayed {
                publish["delay_ms"] = json!(60000);
            }
            call(&isolated, "hud_publish", publish).await;
        }
        let mut scene = isolated.scene.lock().await;
        assert_eq!(scene.scheduled_publications.len(), 1);
        let lease_id = *scene.leases.keys().next().unwrap();
        let mut holding = Box::pin(call_err(
            &isolated,
            "hud_hold",
            json!({"surface":surface,"ttl_ms":0}),
        ));
        assert!(
            holding.as_mut().poll(&mut poll_context).is_pending(),
            "Hold reached the busy scene"
        );
        // Same admission commit as shell::safe_mode::enter_safe_mode, under
        // the same scene owner; no new sleep, tracing event or mock Hold path.
        set_safe_mode(&isolated, true);
        scene.pause_widget_ttls();
        scene.suspend_all_leases(clock.now_millis());
        let before = snapshot(&scene);
        drop(scene);
        let refused = holding.await;
        assert_eq!(refused["code"], "SAFE_MODE_ACTIVE");
        {
            let scene = isolated.scene.lock().await;
            assert_eq!(scene.leases[&lease_id].state, LeaseState::Suspended);
            if snapshot(&scene) != before {
                failures.push(format!("queued {surface} Hold mutated after pause"));
            }
        }
        // The lease guard is independently authoritative even when the early
        // atomic is false: rejection cannot follow an already applied Hold.
        set_safe_mode(&isolated, false);
        let before = snapshot(&*isolated.scene.lock().await);
        let refused = call_err(
            &isolated,
            "hud_hold",
            json!({"surface":surface,"ttl_ms":7000}),
        )
        .await;
        assert_eq!(refused["code"], "SAFE_MODE_ACTIVE");
        if snapshot(&*isolated.scene.lock().await) != before {
            failures.push(format!(
                "suspended {surface} Hold mutated before lease refusal"
            ));
        }
        {
            let mut scene = isolated.scene.lock().await;
            scene.resume_all_leases(clock.now_millis());
            scene.resume_widget_ttls();
        }
        for ttl_ms in [3_000, 0] {
            let held = call(
                &isolated,
                "hud_hold",
                json!({"surface":surface,"ttl_ms":ttl_ms}),
            )
            .await;
            let expected = if ttl_ms == 0 {
                json!({"ok":true})
            } else {
                // Widget replies cover the last holding, including the fixed
                // 60 s presentation delay; zones report the requested TTL.
                let expires_in_ms = ttl_ms
                    + if surface.starts_with("widget:") {
                        60_000
                    } else {
                        0
                    };
                json!({"ok":true,"expires_in_ms":expires_in_ms})
            };
            assert_eq!(
                held, expected,
                "resumed Hold keeps canonical response bytes"
            );
        }
        let scene = isolated.scene.lock().await;
        assert_eq!(scene.leases.len(), 1);
        assert_eq!(scene.leases[&lease_id].state, LeaseState::Active);
        let expiry = if surface.starts_with("zone:") {
            scene.zone_registry.active_for_zone("notification-area")[0].expires_at_wall_us
        } else {
            scene.widget_registry.active_for_widget("gauge")[0].expires_at_wall_us
        };
        assert!(expiry.is_none(), "resumed Hold0 clears active expiry");
        match &scene.scheduled_publications[0].publication {
            tze_hud_scene::Publication::Zone {
                expires_at_wall_us, ..
            }
            | tze_hud_scene::Publication::Widget {
                expires_at_wall_us, ..
            } => assert!(
                expires_at_wall_us.is_none(),
                "resumed Hold0 clears delayed expiry"
            ),
        }
    }
    assert!(failures.is_empty(), "paused Hold failures: {failures:?}");
}

#[tokio::test]
async fn safe_mode_does_not_regrant_suspended_mcp_lease() {
    let (server, _) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "a"}),
    )
    .await;
    // The runtime suspends leases on safe-mode entry.
    let lease = {
        let mut scene = server.scene.lock().await;
        let id = *scene.leases.keys().next().expect("one MCP lease");
        scene.suspend_lease(&id, 1).expect("suspend");
        id
    };
    for args in [
        json!({"surface": "zone:subtitle", "content": "b"}),
        json!({"surface": "widget:gauge", "params": {"level": 0.5}}),
    ] {
        let err = call_err(&server, "hud_publish", args).await;
        assert_eq!(
            err,
            json!({"code": "SAFE_MODE_ACTIVE", "hint": PAUSED_HINT})
        );
    }
    let scene = server.scene.lock().await;
    assert_eq!(
        scene.leases.len(),
        1,
        "no fresh lease around the Suspended one"
    );
    assert_eq!(scene.leases[&lease].state, LeaseState::Suspended);
}

#[tokio::test]
async fn resume_restores_mcp_publishing() {
    let (server, _) = server();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "a"}),
    )
    .await;
    set_safe_mode(&server, true);
    let lease = {
        let mut scene = server.scene.lock().await;
        let id = *scene.leases.keys().next().unwrap();
        scene.suspend_lease(&id, 1).unwrap();
        id
    };
    call_err(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "b"}),
    )
    .await;

    set_safe_mode(&server, false);
    server.scene.lock().await.resume_lease(&lease, 2).unwrap();
    call(
        &server,
        "hud_publish",
        json!({"surface": "zone:subtitle", "content": "c"}),
    )
    .await;
    call(
        &server,
        "hud_publish",
        json!({"surface": "widget:gauge", "params": {"level": 0.5}}),
    )
    .await;
    let scene = server.scene.lock().await;
    assert_eq!(scene.leases.len(), 1, "the original lease serves again");
}

#[tokio::test]
async fn user_test_zone_fixtures_and_documented_examples_match_production_parser() {
    fn zone_messages(value: Value, origin: &str) -> Vec<(String, Value)> {
        if let Some(surface) = value.get("surface").and_then(Value::as_str) {
            return value
                .get("content")
                .map(|content| vec![(surface.to_string(), content.clone())])
                .unwrap_or_default();
        }
        if value.is_object() {
            return Vec::new(); // Other API response examples have no publish content.
        }
        value
            .as_array()
            .unwrap_or_else(|| panic!("{origin}: expected a message array"))
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                assert!(message.is_object(), "{origin}[{index}]: expected a message");
                if message.get("zone").is_none() && message.get("content").is_none() {
                    return None; // Widget messages have no zone content.
                }
                let zone = message["zone"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{origin}[{index}]: missing zone"));
                let content = message
                    .get("content")
                    .unwrap_or_else(|| panic!("{origin}[{index}]: missing content"));
                Some((format!("zone:{zone}"), content.clone()))
            })
            .collect()
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let skill = root.join(".claude/skills/user-test");
    let mut fixtures: Vec<_> = std::fs::read_dir(skill.join("scripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    fixtures.sort();
    let mut messages = Vec::new();
    for path in fixtures {
        let value = serde_json::from_slice(&std::fs::read(&path).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        messages.extend(zone_messages(value, &path.display().to_string()));
    }
    assert!(
        !messages.is_empty(),
        "no user-test zone fixtures were checked"
    );
    let fixture_count = messages.len();

    for path in [
        skill.join("references/message-payloads.md"),
        root.join("docs/api.md"),
    ] {
        let reference = std::fs::read_to_string(&path).unwrap();
        let before = messages.len();
        let mut block = None::<String>;
        for line in reference.lines() {
            match line.trim() {
                "```json" => {
                    assert!(block.is_none(), "nested JSON fence in {}", path.display());
                    block = Some(String::new());
                }
                "```" => {
                    if let Some(text) = block.take() {
                        let value = serde_json::from_str(&text)
                            .expect("documented JSON examples must remain executable");
                        messages.extend(zone_messages(value, &path.display().to_string()));
                    }
                }
                _ => {
                    if let Some(text) = block.as_mut() {
                        text.push_str(line);
                        text.push('\n');
                    }
                }
            }
        }
        assert!(
            block.is_none(),
            "unterminated JSON example in {}",
            path.display()
        );
        assert!(
            messages.len() > before,
            "no publish example in {}",
            path.display()
        );
    }
    assert!(
        messages.len() > fixture_count,
        "no documented zone examples were checked"
    );

    // Exercise hud_publish's real type inference, strict parser and blank prefilter.
    // A fresh CPU scene keeps stack capacity and TTL separate from content validity.
    for (surface, content) in messages {
        let (server, _) = server();
        call(
            &server,
            "hud_publish",
            json!({"surface": surface, "content": content}),
        )
        .await;
    }

    for (surface, content) in [
        (
            "zone:notification-area",
            json!({"type": "notification", "body": "valid"}),
        ),
        (
            "zone:status-bar",
            json!({"type": "status_bar", "entries": {"build": "passing"}}),
        ),
        (
            "zone:pip",
            json!({"type": "solid_color", "r": 0.2, "g": 0.6, "b": 0.9}),
        ),
        (
            "zone:subtitle",
            json!({"type": "stream_text", "text": "valid"}),
        ),
    ] {
        let mut unknown = content.clone();
        unknown
            .as_object_mut()
            .unwrap()
            .insert("unexpected_fixture_key".into(), json!(true));
        let kind = content["type"].as_str().unwrap();
        let mut nested = serde_json::Map::new();
        nested.insert("type".into(), json!(kind));
        nested.insert(kind.into(), content);
        for (bad, hint) in [
            (unknown, "unknown field"),
            (Value::Object(nested), "not nested"),
        ] {
            let (server, _) = server();
            let error = call_err(
                &server,
                "hud_publish",
                json!({"surface": surface, "content": bad}),
            )
            .await;
            assert_eq!(error["code"], "INVALID_ARGUMENT", "{error}");
            assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
        }
    }
    for (surface, content, hint) in [
        ("zone:subtitle", json!(""), "needs content"),
        (
            "zone:subtitle",
            json!({"type": "stream_text", "text": ""}),
            "non-empty",
        ),
        (
            "zone:notification-area",
            json!({"urgency": 1}),
            "title or body",
        ),
        ("zone:pip", json!({"type": "solid_color"}), "numeric"),
    ] {
        let (server, _) = server();
        let error = call_err(
            &server,
            "hud_publish",
            json!({"surface": surface, "content": content}),
        )
        .await;
        assert_eq!(error["code"], "INVALID_ARGUMENT", "{error}");
        assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
    }
    let mut invalid = Vec::new();
    for urgency in [
        json!("high"),
        json!(-1),
        json!(0.5),
        json!(true),
        json!(null),
        json!(4),
        json!(4294967297_u64),
        json!(1e100),
    ] {
        invalid.push((
            "zone:notification-area",
            json!({"body":"valid", "urgency":urgency}),
            "urgency",
        ));
    }
    for ttl in [json!(1000), json!(0), json!(null), json!("1000"), json!({})] {
        invalid.push((
            "zone:notification-area",
            json!({"body":"valid", "ttl_ms":ttl}),
            "top-level",
        ));
    }
    for value in [json!(1), json!(true), json!(null), json!({}), json!([])] {
        invalid.push((
            "zone:status-bar",
            json!({"entries":{"good":"ok", "bad":value}}),
            "entries.bad",
        ));
    }
    for (surface, content, hint) in invalid {
        let (server, clock) = server();
        let before = server.scene.lock().await.version;
        for _ in 0..2 {
            let error = call_err(
                &server,
                "hud_publish",
                json!({"surface":surface,"content":content,"delay_ms":1000}),
            )
            .await;
            assert_eq!(error["code"], "INVALID_ARGUMENT", "{error}");
            assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
            clock.advance(2000);
            let mut scene = server.scene.lock().await;
            assert_eq!(scene.version, before);
            assert!(
                scene.leases.is_empty(),
                "bad content must not grant a lease"
            );
            assert!(
                scene.apply_due_publications().is_empty(),
                "bad content must not schedule"
            );
        }
        let seed = if surface == "zone:status-bar" {
            json!({"entries":{"existing":"kept"}})
        } else {
            json!({"body":"kept","urgency":1})
        };
        call(
            &server,
            "hud_publish",
            json!({"surface":surface,"content":seed,"ttl_ms":0}),
        )
        .await;
        let zone = surface.strip_prefix("zone:").unwrap();
        let before = {
            let scene = server.scene.lock().await;
            (
                scene.version,
                scene.leases.clone(),
                scene.zone_registry.active_publishes[zone][0]
                    .content
                    .clone(),
            )
        };
        let error = call_err(
            &server,
            "hud_publish",
            json!({"surface":surface,"content":content,"delay_ms":1000}),
        )
        .await;
        assert_eq!(error["code"], "INVALID_ARGUMENT", "{error}");
        assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
        clock.advance(2000);
        let mut scene = server.scene.lock().await;
        assert_eq!(scene.version, before.0);
        assert_eq!(scene.leases, before.1);
        assert!(scene.apply_due_publications().is_empty());
        let pubs = &scene.zone_registry.active_publishes[zone];
        assert_eq!(pubs.len(), 1);
        assert_eq!(pubs[0].content, before.2);
        assert_eq!(pubs[0].expires_at_wall_us, None);
    }
    for urgency in [None, Some(0), Some(1), Some(2), Some(3)] {
        let (server, _) = server();
        let mut content = json!({"body":"valid"});
        if let Some(urgency) = urgency {
            content["urgency"] = json!(urgency);
        }
        call(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","content":content,"ttl_ms":1000}),
        )
        .await;
        let scene = server.scene.lock().await;
        let record = &scene.zone_registry.active_publishes["notification-area"][0];
        let ZoneContent::Notification(payload) = &record.content else {
            panic!("notification")
        };
        assert_eq!(payload.urgency, urgency.unwrap_or(1));
        assert_eq!(record.expires_at_wall_us, Some(2_000_000));
    }
}

// ─── Outcome receipts (hud-ljhku.5) ─────────────────────────────────────────

/// R5.3: a card trimmed from a full stack reaches its own publisher once, as
/// a `displaced` input item carrying the card's key, ACKed like any item.
#[tokio::test]
async fn trimmed_card_reaches_only_its_publisher_as_a_displaced_item() {
    let (server, _, a, b) = two_agents_for_zones(&["notification-area"]);
    let (v, is_error) = call_as(
        &server,
        &a,
        "hud_publish",
        json!({"surface":"zone:notification-area","key":"build:7","content":{"body":"Building"}}),
    )
    .await;
    assert!(!is_error, "{v}");
    assert_eq!(
        v,
        json!({"ok":true,"expires_in_ms":60000}),
        "no receipt fields"
    );
    for index in 0..5 {
        call_as(
            &server,
            &b,
            "hud_publish",
            json!({"surface":"zone:notification-area","content":{"body":format!("status {index}")}}),
        )
        .await;
    }
    let (input, _) = call_as(&server, &a, "hud_input", json!({})).await;
    let items = input["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{input}");
    let id = items[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        items[0],
        json!({"id":id,"s":"zone:notification-area","kind":"displaced","key":"build:7"})
    );
    assert_eq!(
        call_as(&server, &b, "hud_input", json!({})).await.0,
        json!({"items":[],"remaining":0}),
        "the agent whose card caused the trim receives nothing"
    );
    let (redelivered, _) = call_as(&server, &a, "hud_input", json!({})).await;
    assert_eq!(
        redelivered["items"][0]["id"],
        json!(id),
        "unacked is redelivered"
    );
    assert_eq!(
        call_as(&server, &a, "hud_input", json!({"ack":[id]}))
            .await
            .0,
        json!({"items":[],"remaining":0})
    );
}

/// R5.3 S3: same-key replacement, clear and expiry leave no receipt.
#[tokio::test]
async fn replacement_clear_and_expiry_queue_no_displaced_item() {
    let (server, clock) = server();
    let notify = |body: &str, key: &str, ttl: u64| json!({"surface":"zone:notification-area","key":key,"ttl_ms":ttl,"content":{"body":body}});
    call(&server, "hud_publish", notify("v1", "k", 60000)).await;
    call(&server, "hud_publish", notify("v2", "k", 60000)).await;
    call(
        &server,
        "hud_clear",
        json!({"surface":"zone:notification-area"}),
    )
    .await;
    call(&server, "hud_publish", notify("brief", "e", 1000)).await;
    clock.advance(2000);
    server.scene.lock().await.drain_expired_zone_publications();
    assert_eq!(
        call(&server, "hud_input", json!({})).await,
        json!({"items":[],"remaining":0})
    );
}

/// R5.2 through MCP: a burst of status cards keeps a pending question.
#[tokio::test]
async fn status_burst_keeps_a_pending_question_on_screen() {
    let (server, _) = server();
    call(&server, "hud_publish", question(0)).await;
    let asked = latest_card(&server).await;
    for index in 0..5 {
        call(
            &server,
            "hud_publish",
            json!({"surface":"zone:notification-area","key":format!("s{index}"),"content":{"body":"status"}}),
        )
        .await;
    }
    let scene = server.scene.lock().await;
    let shown = scene.zone_registry.active_for_zone("notification-area");
    assert_eq!(shown.len(), 5);
    assert!(shown.iter().any(|r| r.publication_id == asked));
    assert!(!shown.iter().any(|r| r.merge_key.as_deref() == Some("s0")));
}

/// R5.4: the native unread badge count reaches hud_surfaces and the next
/// publish reply, and disappears once the viewer reaches the OUTPUT tail.
#[tokio::test]
async fn portal_unread_is_reported_until_the_viewer_reaches_the_tail() {
    let (server, _) = server();
    let (server, hub) = hub_portal(server);
    let key = PortalKey::new(psk_agent(), "main");
    let first = call(
        &server,
        "hud_publish",
        json!({"surface":"portal:main","content":"one"}),
    )
    .await;
    assert!(first.get("unread").is_none(), "{first}");
    for text in ["two", "three"] {
        call(
            &server,
            "hud_publish",
            json!({"surface":"portal:main","content":text}),
        )
        .await;
    }
    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let entry = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "portal:main")
        .unwrap()
        .clone();
    assert_eq!(entry["unread"], 3, "{entry}");
    let next = call(
        &server,
        "hud_publish",
        json!({"surface":"portal:main","content":"four"}),
    )
    .await;
    assert_eq!(
        next["unread"], 3,
        "units the viewer had not reached: {next}"
    );
    {
        let mut hub = hub.lock().unwrap();
        let incarnation = hub.incarnation(&key).unwrap();
        hub.mark_read_through(&key, incarnation, 4);
    }
    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let entry = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "portal:main")
        .unwrap()
        .clone();
    assert!(entry.get("unread").is_none(), "{entry}");
    let read = call(
        &server,
        "hud_publish",
        json!({"surface":"portal:main","status":"active"}),
    )
    .await;
    assert!(read.get("unread").is_none(), "{read}");
}

/// Reports text containing "LONG" as cut, drawn up to the marker; counts
/// every measurement.
#[derive(Debug, Default)]
struct MarkerFit {
    calls: std::sync::atomic::AtomicUsize,
    notification_displays: std::sync::Mutex<Vec<Option<String>>>,
    notification_clock: Option<TestClock>,
}

/// Characters before the "LONG" marker, when `text` carries one.
fn marker_count(text: &str) -> Option<usize> {
    text.find("LONG").map(|byte| text[..byte].chars().count())
}

impl tze_hud_scene::TextFit for MarkerFit {
    fn notification(
        &self,
        _: &SceneGraph,
        _: &str,
        payload: &tze_hud_scene::types::NotificationPayload,
        display: Option<&str>,
        _image_size: Option<(u32, u32)>,
    ) -> Vec<(String, usize)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.notification_displays
            .lock()
            .unwrap()
            .push(display.map(str::to_owned));
        if let Some(clock) = &self.notification_clock {
            clock.advance(20);
        }
        let actions = payload
            .actions
            .iter()
            .filter_map(|a| marker_count(&a.label))
            .min();
        let mut out: Vec<(String, usize)> = [
            ("title", marker_count(&payload.title)),
            ("body", marker_count(&payload.text)),
            ("actions", actions),
        ]
        .into_iter()
        .filter_map(|(name, count)| count.map(|c| (name.to_owned(), c)))
        .collect();
        for (i, block) in payload.blocks.iter().enumerate() {
            match block {
                tze_hud_scene::CardBlock::Text { text, .. } => {
                    if let Some(c) = marker_count(text) {
                        out.push((format!("blocks[{i}].text"), c));
                    }
                }
                tze_hud_scene::CardBlock::Image(img) => {
                    if let Some(cap) = img.caption.as_deref().and_then(marker_count) {
                        out.push((format!("blocks[{i}].caption"), cap));
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn block_card(
        &self,
        _: &SceneGraph,
        _: &str,
        payload: &tze_hud_scene::BlockCardPayload,
        _image_size: Option<(u32, u32)>,
    ) -> Vec<(String, usize)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out = Vec::new();
        if let Some(c) = payload.title.as_deref().and_then(marker_count) {
            out.push(("title".to_owned(), c));
        }
        for (i, block) in payload.blocks.iter().enumerate() {
            match block {
                tze_hud_scene::CardBlock::Text { text, .. } => {
                    if let Some(c) = marker_count(text) {
                        out.push((format!("blocks[{i}].text"), c));
                    }
                }
                tze_hud_scene::CardBlock::Image(img) => {
                    if let Some(cap) = img.caption.as_deref().and_then(marker_count) {
                        out.push((format!("blocks[{i}].caption"), cap));
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn widget(
        &self,
        _: &SceneGraph,
        _: &str,
        params: &HashMap<String, WidgetParameterValue>,
    ) -> Vec<(String, usize)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out: Vec<(String, usize)> = params
            .iter()
            .filter_map(|(k, v)| match v {
                WidgetParameterValue::String(s) => marker_count(s).map(|c| (k.clone(), c)),
                _ => None,
            })
            .collect();
        out.sort();
        out
    }

    fn status_bar(
        &self,
        _: &SceneGraph,
        _: &str,
        payload: &tze_hud_scene::types::StatusBarPayload,
        _: Option<&str>,
    ) -> Vec<(String, usize)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out: Vec<(String, usize)> = payload
            .entries
            .iter()
            .filter_map(|(k, v)| marker_count(v).map(|c| (k.clone(), c)))
            .collect();
        out.sort();
        out
    }
}

fn fit_server() -> (McpServer, Arc<MarkerFit>) {
    let (server, _) = server();
    let fit = Arc::new(MarkerFit::default());
    (server.with_text_fit(fit.clone()), fit)
}

#[derive(Debug, Default)]
struct ChangingDisplays(std::sync::atomic::AtomicUsize);

impl tze_hud_scene::QuestionPlacer for ChangingDisplays {
    fn place(&self) -> Option<String> {
        let index = self.0.fetch_add(1, Ordering::SeqCst);
        Some(format!("DISPLAY{}", index + 2))
    }
}

#[tokio::test(start_paused = true)]
async fn clipping_uses_the_admitted_question_display_without_placing_twice() {
    let (server, clock) = server();
    let fit = Arc::new(MarkerFit::default());
    let server = server.with_text_fit(fit.clone());
    let placer = Arc::new(ChangingDisplays::default());
    server.scene.lock().await.overlay.question_placer = Some(placer.clone());
    let question = |key, delay_ms| {
        json!({
            "surface":"zone:notification-area", "key":key, "delay_ms":delay_ms,
            "content":{"title":"Press LONG","actions":[{"label":"OK","callback_id":"ok"}]}
        })
    };
    for (key, delay, wait_ms) in [
        ("first", 0, None),
        ("new", 0, Some(20)),
        ("first", 0, None),
        ("delayed", 100, None),
    ] {
        let mut args = question(key, delay);
        if let Some(wait_ms) = wait_ms {
            args["wait_ms"] = json!(wait_ms);
        }
        let reply = call(&server, "hud_publish", args).await;
        assert_eq!(reply["clipped"]["title"], 6, "{reply}");
    }
    assert_eq!(
        *fit.notification_displays.lock().unwrap(),
        [
            Some("DISPLAY2".into()),
            Some("DISPLAY3".into()),
            Some("DISPLAY2".into()),
            None,
        ],
    );
    assert_eq!(placer.0.load(Ordering::SeqCst), 2);

    clock.advance(101);
    let mut scene = server.scene.lock().await;
    assert!(scene.apply_due_publications()[0].result.is_ok());
    assert_eq!(placer.0.load(Ordering::SeqCst), 3);
    let cards = scene.zone_registry.active_for_zone("notification-area");
    assert_eq!(cards[0].display.as_deref(), Some("DISPLAY2"));
    assert_eq!(cards[1].display.as_deref(), Some("DISPLAY3"));
    assert_eq!(cards[2].display.as_deref(), Some("DISPLAY4"));
}

#[tokio::test]
async fn notification_clipping_finishes_before_ttl_or_delay_starts() {
    for delay in [0, 5] {
        let (server, clock) = server();
        let server = server.with_text_fit(Arc::new(MarkerFit {
            notification_clock: Some(clock.clone()),
            ..Default::default()
        }));
        let reply = call(
            &server,
            "hud_publish",
            json!({
                "surface":"zone:notification-area", "ttl_ms":10, "delay_ms":delay,
                "content":{"title":"Press LONG","actions":[{"label":"OK","callback_id":"ok"}]}
            }),
        )
        .await;
        assert_eq!(reply["clipped"]["title"], 6, "{reply}");
        assert_eq!(reply["expires_in_ms"], 10 + delay, "{reply}");
        let mut scene = server.scene.lock().await;
        let admitted = scene.now_wall_us();
        if delay > 0 {
            assert!(scene.apply_due_publications().is_empty());
            clock.advance(delay);
            assert!(scene.apply_due_publications()[0].result.is_ok());
        }
        let cards = scene.zone_registry.active_for_zone("notification-area");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].published_at_wall_us, admitted + delay * 1_000);
        assert_eq!(
            cards[0].expires_at_wall_us,
            Some(admitted + (delay + 10) * 1_000)
        );
    }
}

/// R5.1 S1/S2/S4: each cut card field is
/// reported once with its drawn character count, `actions` with the smallest
/// cut label's; a card that fits has the same reply bytes as a server with
/// no measurement at all.
#[tokio::test]
async fn notification_reply_counts_cut_fields_and_is_unchanged_when_it_fits() {
    let (server, _) = fit_server();
    let cut = call(
        &server,
        "hud_publish",
        json!({"surface":"zone:notification-area","content":{"title":"Deploy LONG","body":"All good LONG","actions":[
            {"label":"Retry it LONG","callback_id":"x"},
            {"label":"Skip LONG","callback_id":"y"},
            {"label":"Fine","callback_id":"z"}]}}),
    )
    .await;
    assert_eq!(
        cut["clipped"],
        json!({"title": 7, "body": 9, "actions": 5}),
        "{cut}"
    );
    assert!(
        cut.to_string()
            .contains(r#""clipped":{"actions":5,"body":9,"title":7}"#),
        "{cut}"
    );

    let args = json!({"surface":"zone:notification-area","content":{"title":"Build","body":"All tests passed."}});
    let (plain, _) = self::server();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"hud_publish","arguments":args}})
    .to_string();
    assert_eq!(
        server.dispatch(&body, &ctx()).await,
        plain.dispatch(&body, &ctx()).await,
        "a card that fits answers with today's bytes"
    );
}

/// R5.1 S5: stream text and portals are never measured or reported.
#[tokio::test]
async fn stream_text_and_portal_publishes_never_carry_clipped() {
    let (server, fit) = fit_server();
    let (server, _) = hub_portal(server);
    let subtitle = call(
        &server,
        "hud_publish",
        json!({"surface":"zone:subtitle","content":"LONG LONG LONG"}),
    )
    .await;
    assert!(subtitle.get("clipped").is_none(), "{subtitle}");
    let portal = call(
        &server,
        "hud_publish",
        json!({"surface":"portal:main","content":"LONG LONG LONG"}),
    )
    .await;
    assert!(portal.get("clipped").is_none(), "{portal}");
    assert_eq!(fit.calls.load(Ordering::SeqCst), 0);
}

/// R5.1 S3: a cut widget string param is reported
/// with its count; params this call did not set are not re-reported.
#[tokio::test]
async fn widget_reply_counts_only_this_calls_cut_params() {
    let (server, _) = fit_server();
    let cut = call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge","params":{"label":"Gauge label LONG","level":0.5}}),
    )
    .await;
    assert_eq!(cut["clipped"], json!({"label": 12}), "{cut}");
    let other = call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge","params":{"level":0.7}}),
    )
    .await;
    assert!(other.get("clipped").is_none(), "{other}");
}

/// R2.2 S1/S3: a cut status value is reported under its entry key; a
/// publish whose values fit, or that removes an entry, answers with the
/// bytes a server without measurement gives.
#[tokio::test]
async fn status_reply_counts_cut_values_only() {
    let (server, fit) = fit_server();
    let cut = call(
        &server,
        "hud_publish",
        json!({"surface":"zone:status-bar","content":{"entries":{"build":"passing on main LONG","mem":"ok"}},"key":"build"}),
    )
    .await;
    assert_eq!(cut["clipped"], json!({"build": 16}), "{cut}");
    assert_eq!(fit.calls.load(Ordering::SeqCst), 1);
    let (plain, _) = self::server();
    for args in [
        json!({"surface":"zone:status-bar","content":{"entries":{"mem":"ok"}},"key":"mem"}),
        json!({"surface":"zone:status-bar","content":{"entries":{"build":""}},"key":"build"}),
    ] {
        let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"hud_publish","arguments":args}})
        .to_string();
        assert_eq!(
            server.dispatch(&body, &ctx()).await,
            plain.dispatch(&body, &ctx()).await,
            "{args}"
        );
    }
}

/// A question wait's final reply carries the admission-time report too.
#[tokio::test(start_paused = true)]
async fn question_wait_reply_keeps_the_clipped_report() {
    let (server, _) = fit_server();
    let mut args = question(1000);
    args["content"]["title"] = json!("Question LONG");
    let reply = call(&server, "hud_publish", args).await;
    assert_eq!(reply["clipped"], json!({"title": 9}), "{reply}");
}

/// R2.4: a scene refusal's hint is its fixed sentence per code (the
/// allowlisted `key` reasons verbatim), never carries an id, and stays within
/// 60 tokens; mapped variants keep their own hints under the same bounds.
#[test]
fn scene_refusal_hints_are_fixed_id_free_and_short() {
    use tze_hud_scene::types::ResourceId;
    use tze_hud_scene::validation::ValidationError as V;
    let id = SceneId::new();
    let s = String::from;
    let invalid = "request not accepted; call hud_surfaces and resend";
    let lease = "retry hud_publish";
    let held = "you hold nothing there; hud_publish first";
    let budget = "too much content; hud_clear older content, then retry";
    let key_reason = "notification key must be at most 256 UTF-8 bytes";
    let errors = [
        V::TabNotFound { id },
        V::TileNotFound { id },
        V::NodeNotFound { id },
        V::InvalidPortalSurface {
            tile_id: id,
            reason: format!("bad {id}"),
        },
        V::PortalSurfaceNotFound { tile_id: id },
        V::LeaseNotFound { id },
        V::LeaseExpired { id },
        V::DuplicateDisplayOrder { order: 3 },
        V::DuplicateId { id },
        V::InvalidField {
            field: s("key"),
            reason: s(key_reason),
        },
        V::InvalidField {
            field: s("key"),
            reason: s("keyed clear requires a notification zone"),
        },
        V::InvalidField {
            field: s("lease"),
            reason: format!("lease not found: {id}"),
        },
        V::InvalidField {
            field: s("key"),
            reason: format!("unknown key {id}"),
        },
        V::BoundsOutOfRange {
            reason: format!("tile {id} out of range"),
        },
        V::BudgetExceeded {
            resource: s("tiles"),
        },
        V::NodeCountExceeded {
            tile_id: id,
            current: 9,
            limit: 8,
        },
        V::ResourceNotFound {
            id: ResourceId::of(b"x"),
        },
        V::ZoneNotFound { name: s("z") },
        V::ZoneMediaTypeMismatch { zone: s("z") },
        V::ZoneMaxPublishersReached {
            zone: s("z"),
            max: 1,
        },
        V::ZoneMaxKeysReached {
            zone: s("z"),
            max: 1,
        },
        V::NamespaceMismatch {
            tile_id: id,
            tile_namespace: s("a"),
            agent_namespace: s("b"),
        },
        V::ZOrderConflict {
            tile_a: id,
            tile_b: id,
            z_order: 1,
        },
        V::ZonePublishLeaseNotFound { namespace: s("a") },
        V::ZonePublishLeaseNotActive {
            namespace: s("a"),
            state: s("Revoked"),
        },
        V::ZonePublishSafeModeActive { namespace: s("a") },
        V::ZonePublishLeaseOrphaned { namespace: s("a") },
        V::WidgetNotFound { name: s("w") },
        V::WidgetUnknownParameter {
            widget: s("w"),
            param: s("p"),
        },
        V::WidgetParameterTypeMismatch {
            widget: s("w"),
            param: s("p"),
            expected: s("f32"),
        },
        V::WidgetParameterInvalidValue {
            widget: s("w"),
            param: s("p"),
            reason: s("r"),
        },
        V::WidgetMaxPublishersReached {
            widget: s("w"),
            max: 1,
        },
    ];
    // Exhaustive: a new variant must state its hint here.
    let fixed = |e: &V| -> Option<String> {
        match e {
            V::ZoneNotFound { .. }
            | V::ZoneMediaTypeMismatch { .. }
            | V::ZoneMaxPublishersReached { .. }
            | V::ZoneMaxKeysReached { .. }
            | V::WidgetNotFound { .. }
            | V::WidgetUnknownParameter { .. }
            | V::WidgetParameterTypeMismatch { .. }
            | V::WidgetParameterInvalidValue { .. }
            | V::WidgetMaxPublishersReached { .. } => None,
            V::LeaseNotFound { .. }
            | V::LeaseExpired { .. }
            | V::ZonePublishLeaseNotFound { .. }
            | V::ZonePublishLeaseNotActive { .. }
            | V::ZonePublishLeaseOrphaned { .. } => Some(lease.to_owned()),
            V::TileNotFound { .. } | V::NamespaceMismatch { .. } => Some(held.to_owned()),
            V::ZonePublishSafeModeActive { .. } => Some(PAUSED_HINT.to_owned()),
            V::BudgetExceeded { .. } | V::NodeCountExceeded { .. } => Some(budget.to_owned()),
            V::InvalidField { field, reason }
                if field == "key"
                    && [key_reason, "keyed clear requires a notification zone"]
                        .contains(&reason.as_str()) =>
            {
                Some(reason.clone())
            }
            V::InvalidField { .. }
            | V::TabNotFound { .. }
            | V::NodeNotFound { .. }
            | V::InvalidPortalSurface { .. }
            | V::PortalSurfaceNotFound { .. }
            | V::DuplicateDisplayOrder { .. }
            | V::DuplicateId { .. }
            | V::BoundsOutOfRange { .. }
            | V::ResourceNotFound { .. }
            | V::ZOrderConflict { .. } => Some(invalid.to_owned()),
        }
    };
    let bpe = tiktoken_rs::o200k_base().expect("bundled o200k_base vocabulary");
    let hex_run = |hint: &str| {
        hint.split(|c: char| !c.is_ascii_hexdigit())
            .any(|run| run.len() >= 8)
    };
    for e in &errors {
        let json = crate::tools::scene_error(e).to_json();
        let hint = json["hint"].as_str().unwrap();
        assert_eq!(
            json["code"],
            tze_hud_scene::error_codes::validation_error_code(e),
            "{e:?}"
        );
        if let Some(fixed) = fixed(e) {
            assert_eq!(hint, fixed.as_str(), "{e:?}");
        }
        assert!(!hex_run(hint), "no id: {hint}");
        let tokens = bpe.encode_with_special_tokens(hint).len();
        assert!(tokens <= 60, "{tokens} tokens: {hint}");
    }
    assert_eq!(
        crate::tools::scene_error(&errors[9]).to_json()["hint"],
        "notification key must be at most 256 UTF-8 bytes"
    );
}

/// A whole-number f32 is discovered as `integer lo..hi`; `2` and `2.0` are
/// the same count, while a fraction, an out-of-range count and a string are
/// refused with the integer bound in a short hint, changing nothing.
#[tokio::test]
async fn integer_counts_are_discovered_and_fractions_refused() {
    let (server, _) = server();
    {
        let mut scene = server.scene.lock().await;
        let level = scene
            .widget_registry
            .definitions
            .get_mut("gauge")
            .unwrap()
            .parameter_schema
            .iter_mut()
            .find(|d| d.name == "level")
            .unwrap();
        level.constraints = Some(WidgetParamConstraints {
            f32_min: Some(0.0),
            f32_max: Some(12.0),
            f32_integer: true,
            ..Default::default()
        });
    }
    let discovery = call(&server, "hud_surfaces", json!({})).await;
    let gauge = discovery["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "widget:gauge")
        .unwrap();
    assert_eq!(gauge["params"]["level"], "integer 0..12");
    for value in [json!(2), json!(2.0), json!(12)] {
        call(
            &server,
            "hud_publish",
            json!({"surface":"widget:gauge","params":{"level":value}}),
        )
        .await;
    }
    let before = server.scene.lock().await.widget_registry.instances["gauge"]
        .current_params
        .clone();
    for value in [
        json!(2.5),
        json!(2.000_000_01),
        json!(-1),
        json!(13),
        json!("3"),
    ] {
        let error = call_err(
            &server,
            "hud_publish",
            json!({"surface":"widget:gauge","params":{"level":value}}),
        )
        .await;
        assert_eq!(error["code"], "WIDGET_PARAMETER_INVALID", "{value}");
        assert_eq!(
            error["hint"], "gauge.level must be an integer in 0..12",
            "{value}"
        );
        assert!(error.to_string().len() / 3 <= 60, "{error}");
        assert_eq!(
            server.scene.lock().await.widget_registry.instances["gauge"].current_params,
            before
        );
    }
}

/// One publish shows a running elapsed time with no further call: the start
/// is snapshotted when the widget appears (also after `delay_ms`), and the
/// value refuses anything but integer ms 0..86400000 with the
/// `elapsed<=24h` hint.
#[tokio::test]
async fn elapsed_timer_runs_from_one_publish() {
    let (server, clock) = server();
    {
        let mut scene = server.scene.lock().await;
        let gauge = scene.widget_registry.definitions.get_mut("gauge").unwrap();
        gauge.parameter_schema.push(WidgetParameterDeclaration {
            name: "started_ms_ago".into(),
            audience: Default::default(),
            param_type: WidgetParamType::Deadline,
            default_value: WidgetParameterValue::Deadline(tze_hud_scene::WidgetDeadline::relative(
                0,
            )),
            constraints: Some(WidgetParamConstraints {
                deadline_counts_up: true,
                ..Default::default()
            }),
        });
    }
    let discovery = call(&server, "hud_surfaces", json!({})).await;
    let gauge = discovery["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "widget:gauge")
        .unwrap();
    assert_eq!(gauge["params"]["started_ms_ago"], "elapsed<=24h");
    let shown = |scene: &SceneGraph| {
        let WidgetParameterValue::Deadline(d) =
            &scene.widget_registry.instances["gauge"].current_params["started_ms_ago"]
        else {
            panic!("deadline")
        };
        d.display_at(scene.now_wall_us())
    };
    let v = call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge","params":{"started_ms_ago":0,"label":"Tests"}}),
    )
    .await;
    assert_eq!(v, json!({"ok": true}));
    for (advance_ms, label) in [
        (0, "0:00"),
        (42_000, "0:42"),
        (708_000, "12 min"),
        (3_150_000, "1 h 05"),
        (89_700_000, "1 d 02 h"),
    ] {
        clock.advance(advance_ms);
        assert_eq!(shown(&*server.scene.lock().await), label);
    }
    call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge","params":{"started_ms_ago":600000}}),
    )
    .await;
    assert_eq!(shown(&*server.scene.lock().await), "10 min");
    for value in [json!(-1), json!(1.5), json!(86_400_001), json!("1000")] {
        let error = call_err(
            &server,
            "hud_publish",
            json!({"surface":"widget:gauge","params":{"started_ms_ago":value}}),
        )
        .await;
        assert_eq!(error["code"], "WIDGET_PARAMETER_INVALID", "{value}");
        assert!(
            error["hint"].as_str().unwrap().contains("elapsed<=24h"),
            "{error}"
        );
        assert!(error.to_string().len() / 3 <= 60, "{error}");
    }
    // A delayed publish counts from when it appears.
    call(
        &server,
        "hud_publish",
        json!({"surface":"widget:gauge","delay_ms":5000,"params":{"started_ms_ago":0}}),
    )
    .await;
    clock.advance(5_000);
    let mut scene = server.scene.lock().await;
    scene.apply_due_publications();
    assert_eq!(shown(&scene), "0:00");
}

/// A poll with no `wait_ms`, and an ack, outlast a transient holder of the
/// scene or the portal Hub (a frame turn, the runtime's scene-availability
/// waiter): under load such a holder is preempted for milliseconds, and the
/// call used to fail at once with "input state busy". A holder past the
/// bounded grace still fails the call.
#[tokio::test(start_paused = true)]
async fn a_poll_outlasts_a_transient_scene_or_hub_holder() {
    use std::{
        future::Future,
        task::{Context, Waker},
    };
    let mut cx = Context::from_waker(Waker::noop());
    let (server, _) = self::server();
    let (server, hub) = hub_portal(server);
    call(
        &server,
        "hud_publish",
        json!({"surface":"portal:main", "content":"contention"}),
    )
    .await;
    let key = PortalKey::new(psk_agent(), "main");
    let reply = server
        .portals
        .as_ref()
        .unwrap()
        .submit_reply(&key, "held".into(), 0)
        .unwrap()
        .result
        .unwrap();

    // The scene is busy when the poll starts; it frees a moment later.
    let mut poll = Box::pin(call(&server, "hud_input", json!({})));
    {
        let _scene = server.scene.lock().await;
        assert!(
            poll.as_mut().poll(&mut cx).is_pending(),
            "waits for the scene"
        );
    }
    let found = poll.await;
    assert_eq!(found["items"][0]["id"], reply);

    // The Hub is busy for the ack; it frees a moment later.
    let mut ack = Box::pin(call(&server, "hud_input", json!({"ack":[reply]})));
    {
        let _hub = hub.lock().unwrap();
        assert!(ack.as_mut().poll(&mut cx).is_pending(), "waits for the Hub");
    }
    assert_eq!(ack.await, json!({"items":[],"remaining":0}));

    // A scene held past the grace still fails the call, within a bound.
    let started = tokio::time::Instant::now();
    let held = server.scene.lock().await;
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        call_err(&server, "hud_input", json!({})),
    )
    .await
    .expect("a busy scene cannot hold a poll indefinitely");
    drop(held);
    assert_eq!(err["code"], "INTERNAL");
    assert_eq!(err["hint"], "input state busy; retry hud_input");
    assert_eq!(started.elapsed(), std::time::Duration::from_millis(500));
}

/// A question that takes the owner's 15 s answer window (no `ttl_ms`).
fn window_question(wait_ms: u64) -> Value {
    json!({"surface":"zone:notification-area","key":"question","wait_ms":wait_ms,
        "content":{"title":"Ship?","actions":[{"label":"Ship","callback_id":"ship"}]}})
}

/// Press action 0 of card `id` as the windowed runtime would on Down.
async fn press_ship(server: &McpServer, id: SceneId) -> tze_hud_scene::types::ZoneHitRegion {
    use tze_hud_scene::types::{Rect, ZoneHitRegion, ZoneInteractionKind};
    let mut scene = server.scene.lock().await;
    let record = scene
        .zone_registry
        .active_for_zone("notification-area")
        .iter()
        .find(|record| record.publication_id == id)
        .unwrap()
        .clone();
    let region = ZoneHitRegion {
        publication_id: id,
        zone_name: record.zone_name,
        published_at_wall_us: record.published_at_wall_us,
        publisher_namespace: record.publisher_namespace,
        bounds: Rect::new(0.0, 0.0, 100.0, 30.0),
        kind: ZoneInteractionKind::Action { index: 0 },
        interaction_id: format!("test:{id}:ship"),
        tab_order: 0,
    };
    scene.overlay.zone_hit_regions.push(region.clone());
    scene.begin_notification_press(&region);
    region
}

/// Release the press: on its button (`activate`) or elsewhere. Waits are
/// woken after unlock, as the runtime does.
async fn release(server: &McpServer, region: &tze_hud_scene::types::ZoneHitRegion, activate: bool) {
    let (activation, wakes) = {
        let mut scene = server.scene.lock().await;
        let activation = activate
            .then(|| scene.activate_pressed_notification(region, 0))
            .flatten();
        scene.end_notification_press();
        (activation, scene.take_notification_wait_notifiers())
    };
    for wake in wakes {
        wake.notify();
    }
    if let Some(tze_hud_scene::graph::NotificationActivation::Callback(wake)) = activation {
        wake.notify();
    }
}

#[tokio::test(start_paused = true)]
async fn armed_wait_returns_action_for_press_held_past_deadline() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());
    // R13.4 S1/S2: the wait is still armed at the deadline.
    for answered in [true, false] {
        let (server, clock) = self::server();
        server
            .config
            .publication_defaults
            .set_answer_window_ms(15_000);
        let mut ask = Box::pin(call(&server, "hud_publish", window_question(30_000)));
        assert!(ask.as_mut().poll(&mut context).is_pending());
        let id = latest_card(&server).await;
        clock.advance(14_900);
        let region = press_ship(&server, id).await;
        clock.advance(300);
        assert_eq!(
            server.scene.lock().await.drain_expired_zone_publications(),
            0,
            "the press holds the card"
        );
        assert!(
            ask.as_mut().poll(&mut context).is_pending(),
            "no gone while held"
        );
        release(&server, &region, answered).await;
        let Poll::Ready(reply) = ask.as_mut().poll(&mut context) else {
            panic!("answered={answered}: the release ends the wait");
        };
        if answered {
            assert_eq!(reply["action"], "ship");
        } else {
            assert_eq!(reply, json!({"ok":true,"gone":"expired"}));
            assert!(latest_card_gone(&server).await);
        }
        assert_eq!(
            call(&server, "hud_input", json!({})).await,
            json!({"items":[],"remaining":0}),
            "answered={answered}: nothing reaches hud_input"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn press_held_card_answers_through_hud_input_after_the_wait() {
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };
    let mut context = Context::from_waker(Waker::noop());
    // R13.4 S3: the wait ended before the deadline; the press answers after
    // it, within 5 s of the reported expiry.
    let (server, clock) = self::server();
    server
        .config
        .publication_defaults
        .set_answer_window_ms(15_000);
    let mut ask = Box::pin(call(&server, "hud_publish", window_question(1_000)));
    assert!(ask.as_mut().poll(&mut context).is_pending());
    let id = latest_card(&server).await;
    tokio::time::advance(std::time::Duration::from_millis(1_001)).await;
    let Poll::Ready(reply) = ask.as_mut().poll(&mut context) else {
        panic!("the wait ends at wait_ms");
    };
    assert_eq!(reply["expires_in_ms"], 15_000);
    clock.advance(14_900);
    let region = press_ship(&server, id).await;
    clock.advance(4_000);
    // R13.4 S4: discovery reports the reported expiry as passed.
    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let row = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["s"] == "zone:notification-area")
        .unwrap();
    assert_eq!(row["expires_in_ms"], 0);
    release(&server, &region, true).await;
    let input = call(&server, "hud_input", json!({})).await;
    assert_eq!(input["items"].as_array().unwrap().len(), 1);
    assert_eq!(input["items"][0]["action"], "ship");
}

async fn latest_card_gone(server: &McpServer) -> bool {
    server
        .scene
        .lock()
        .await
        .zone_registry
        .active_for_zone("notification-area")
        .is_empty()
}

/// The private answer-window marker: set when MCP admission applies the
/// owner default (also through `delay_ms`), never for `ttl_ms`, and absent
/// from every reply.
#[tokio::test]
async fn mcp_admission_marks_only_the_owner_answer_window() {
    for (extra, marked) in [
        (json!({}), true),
        (json!({"delay_ms": 500}), true),
        (json!({"ttl_ms": 15_000}), false),
    ] {
        let (server, clock) = self::server();
        let mut params = json!({"surface":"zone:notification-area",
            "content":{"title":"Ship?","actions":[{"label":"Ship","callback_id":"ship"}]}});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let reply = call(&server, "hud_publish", params).await;
        assert!(!reply.to_string().contains("answer_window"), "{reply}");
        let mut scene = server.scene.lock().await;
        clock.advance(500);
        scene.apply_due_publications();
        let record = &scene.zone_registry.active_for_zone("notification-area")[0];
        assert_eq!(record.answer_window, marked, "{extra}");
    }
}

/// R12.4 S1-S5, S7, S9: answer-window cards hold unpresented while locked or
/// disconnected (getting their full window at unlock) and freeze remaining time
/// when already visible; explicit-TTL and no-action cards stay on their own
/// schedule; move-3 waits, key replacement, clear, `hud_surfaces`, and wire
/// bytes follow the existing contracts with no new fields.
#[tokio::test(start_paused = true)]
async fn lock_aware_answer_windows_hold_freeze_and_resume() {
    use std::task::Poll::Ready;
    let (server, clock) = server();
    let ask = |body: &str, extra: Value| {
        let mut args = json!({
            "surface": "zone:notification-area",
            "content": {"body": body, "actions": [{"label": "Ship", "callback_id": "ship"}]}
        });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };
    let tools_unlocked = rpc(&server, &ctx(), "tools/list", json!({}))
        .await
        .to_string();

    // S2: visible answer-window card with 20 s remaining freezes across a 10 min away period.
    let vis_reply = call(&server, "hud_publish", ask("visible", json!({}))).await;
    assert_eq!(vis_reply, json!({"ok": true, "expires_in_ms": 60_000}));
    clock.advance(40_000);
    assert!(server.scene.lock().await.set_owner_away(true));
    assert_eq!(
        server.scene.lock().await.next_publication_expiry_wall_us(),
        None
    );

    // S9: tools/list and publish reply bytes are identical while locked.
    let tools_locked = rpc(&server, &ctx(), "tools/list", json!({}))
        .await
        .to_string();
    assert_eq!(tools_locked, tools_unlocked);

    // S1: immediate + delayed answer-window cards published while locked stay held.
    let held_now = call(&server, "hud_publish", ask("held-now", json!({}))).await;
    assert_eq!(held_now.to_string(), vis_reply.to_string());
    let held_delayed = call(
        &server,
        "hud_publish",
        ask("held-delayed", json!({"delay_ms": 5_000})),
    )
    .await;
    assert_eq!(held_delayed, json!({"ok": true, "expires_in_ms": 65_000}));
    assert_eq!(server.scene.lock().await.next_timed_content_wall_us(), None);

    // S3: explicit-TTL action card and no-action card present and expire while locked.
    let explicit = call(
        &server,
        "hud_publish",
        ask("explicit-ttl", json!({"ttl_ms": 8_000})),
    )
    .await;
    assert_eq!(explicit, json!({"ok": true, "expires_in_ms": 8_000}));
    let plain = call(
        &server,
        "hud_publish",
        json!({"surface": "zone:notification-area", "content": {"body": "info-only"}}),
    )
    .await;
    assert_eq!(plain, json!({"ok": true, "expires_in_ms": 60_000}));
    {
        let scene = server.scene.lock().await;
        assert_eq!(
            scene
                .zone_registry
                .active_for_zone("notification-area")
                .len(),
            3,
            "visible frozen + explicit-TTL + plain; held answer-window cards stay unpresented"
        );
    }

    // S5: held card replaced by key or cleared before unlock is never shown.
    let caller = ctx();
    let held = |body, key: &str| {
        let req = ask(body, json!({"key": key, "wait_ms": 5_000}));
        armed_call(&server, &caller, &psk_agent(), "hud_publish", req)
    };
    let mut rep_wait = held("rep-old", "rep");
    let mut clr_wait = held("clr-old", "clr");
    assert_eq!(server.scene.lock().await.scheduled_publications.len(), 4);
    assert!(rep_wait().is_pending(), "unrelated key");
    let rep_new = call(
        &server,
        "hud_publish",
        ask("rep-new", json!({"key": "rep"})),
    )
    .await;
    assert_eq!(rep_new, json!({"ok": true, "expires_in_ms": 60_000}));
    assert_eq!(rep_wait(), Ready(json!({"ok": true, "gone": "replaced"})));
    assert!(clr_wait().is_pending(), "unrelated key");
    call(
        &server,
        "hud_clear",
        json!({"surface": "zone:notification-area", "key": "clr"}),
    )
    .await;
    assert_eq!(clr_wait(), Ready(json!({"ok": true, "gone": "cleared"})));

    // S4: move-3 armed wait on a held card returns at wait_ms with today's deadline reply.
    let wait_reply = call(
        &server,
        "hud_publish",
        ask("wait-held", json!({"key": "w", "wait_ms": 25})),
    )
    .await;
    assert_eq!(wait_reply, json!({"ok": true, "expires_in_ms": 60_000}));

    // Advance 10 min while locked: explicit-TTL (8 s) and plain (60 s) expire,
    // while frozen visible card keeps 20 s remaining and held cards stay held.
    clock.advance(600_000);
    {
        let mut scene = server.scene.lock().await;
        assert!(scene.apply_due_publications().is_empty());
        assert_eq!(scene.drain_expired_zone_publications(), 2);
        let active = scene.zone_registry.active_for_zone("notification-area");
        assert_eq!(active.len(), 1);
        assert!(matches!(
            &active[0].content,
            ZoneContent::Notification(n) if n.text == "visible"
        ));
    }
    // hud_surfaces reports frozen card's remaining time (and held cards' full window).
    let surfaces_locked = call(&server, "hud_surfaces", json!({})).await;
    let zone_row = surfaces_locked["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "zone:notification-area")
        .unwrap();
    assert_eq!(zone_row["held"], true);
    assert_eq!(zone_row["expires_in_ms"], 60_000);

    // Unlock: frozen card resumes with 20 s; held cards present with full 60 s.
    let unlock_us = clock.now_us();
    {
        let mut scene = server.scene.lock().await;
        assert!(scene.set_owner_away(false));
        let due = scene.apply_due_publications();
        assert_eq!(due.len(), 4);
        assert!(due.iter().all(|d| d.result.is_ok()));
        let active = scene.zone_registry.active_for_zone("notification-area");
        let texts: Vec<_> = active
            .iter()
            .filter_map(|r| match &r.content {
                ZoneContent::Notification(n) => Some(n.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            [
                "visible",
                "held-now",
                "rep-new",
                "wait-held",
                "held-delayed"
            ]
        );
        assert_eq!(active[0].expires_at_wall_us, Some(unlock_us + 20_000_000));
        for card in &active[1..] {
            assert_eq!(card.expires_at_wall_us, Some(unlock_us + 60_000_000));
        }
        // S4 follow-up: answering the post-unlock wait card delivers through hud_input.
        let wait_card = &active[3];
        let region = tze_hud_scene::ZoneHitRegion {
            publication_id: wait_card.publication_id,
            zone_name: "notification-area".into(),
            published_at_wall_us: wait_card.published_at_wall_us,
            publisher_namespace: wait_card.publisher_namespace.clone(),
            bounds: tze_hud_scene::Rect::new(0.0, 0.0, 40.0, 20.0),
            kind: tze_hud_scene::ZoneInteractionKind::Action { index: 0 },
            interaction_id: "wait-held-action".into(),
            tab_order: 0,
        };
        scene.overlay.zone_hit_regions.push(region.clone());
        assert!(scene.activate_notification(&region, 0).is_some());
    }
    let input = call(&server, "hud_input", json!({})).await;
    assert_eq!(input["items"][0]["action"], "ship");
    assert_eq!(input["items"][0]["key"], "w");

    // Visible frozen card expires 20 s after unlock; held cards expire 60 s after unlock.
    let expire = async || server.scene.lock().await.drain_expired_zone_publications();
    clock.advance(19_999);
    assert_eq!(expire().await, 0);
    clock.advance(1);
    assert_eq!(expire().await, 1);
    // Only held cards remain; verify frozen hud_surfaces directly on a solo card
    // after re-locking (S2/S7 remaining time check without held cards masking it).
    clock.advance(39_999);
    assert_eq!(expire().await, 0);
    assert!(server.scene.lock().await.set_owner_away(true));
    clock.advance(600_000);
    let solo = call(&server, "hud_surfaces", json!({})).await;
    let solo_row = solo["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "zone:notification-area")
        .unwrap();
    assert_eq!(solo_row["expires_in_ms"], 1);
    assert!(server.scene.lock().await.set_owner_away(false));
    clock.advance(1);
    assert_eq!(expire().await, 3);

    // S1 (delayed before lock, coming due while locked): waits unpresented until unlock.
    let prelock = call(
        &server,
        "hud_publish",
        ask("prelock-delayed", json!({"delay_ms": 5_000})),
    )
    .await;
    assert_eq!(prelock, json!({"ok": true, "expires_in_ms": 65_000}));
    assert!(server.scene.lock().await.set_owner_away(true));
    clock.advance(600_000);
    assert!(
        server
            .scene
            .lock()
            .await
            .apply_due_publications()
            .is_empty()
    );
    let unlock2_us = clock.now_us();
    {
        let mut scene = server.scene.lock().await;
        assert!(scene.set_owner_away(false));
        let due = scene.apply_due_publications();
        assert_eq!(due.len(), 1);
        assert!(due[0].result.is_ok());
        let active = scene.zone_registry.active_for_zone("notification-area");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].expires_at_wall_us, Some(unlock2_us + 60_000_000));
    }
}

/// R12.4 S6: seven held answer-window cards flush at unlock in arrival order
/// through normal stack contention; questions sample placement at unlock time,
/// url/copy-only cards stay on the notification display, and move-5 trim with
/// displaced receipts applies.
#[tokio::test]
async fn lock_aware_unlock_flushes_in_arrival_order_with_placement_and_trim() {
    let (server, clock) = server();
    let placer = Arc::new(ChangingDisplays::default());
    {
        let mut scene = server.scene.lock().await;
        scene.overlay.question_placer = Some(placer.clone());
        assert!(scene.set_owner_away(true));
    }
    let items = [
        (
            "url-1",
            json!([{"label": "Docs", "url": "https://example.com/1"}]),
        ),
        ("q-1", json!([{"label": "Yes", "callback_id": "y1"}])),
        ("copy-1", json!([{"label": "Copy", "copy": "cmd-1"}])),
        ("q-2", json!([{"label": "Yes", "callback_id": "y2"}])),
        ("q-3", json!([{"label": "Other…", "reply": "r3"}])),
        (
            "url-2",
            json!([{"label": "Logs", "url": "https://example.com/2"}]),
        ),
        ("q-4", json!([{"label": "Yes", "callback_id": "y4"}])),
    ];
    for (key, actions) in &items {
        clock.advance(10);
        let reply = call(
            &server,
            "hud_publish",
            json!({
                "surface": "zone:notification-area",
                "key": key,
                "content": {"body": key, "actions": actions}
            }),
        )
        .await;
        assert_eq!(reply, json!({"ok": true, "expires_in_ms": 60_000}));
    }
    assert_eq!(
        placer.0.load(Ordering::SeqCst),
        0,
        "placement must not be sampled while locked"
    );
    assert!(
        server
            .scene
            .lock()
            .await
            .zone_registry
            .active_for_zone("notification-area")
            .is_empty()
    );

    clock.advance(300_000);
    let unlock_us = clock.now_us();
    {
        let mut scene = server.scene.lock().await;
        assert!(scene.set_owner_away(false));
        let due = scene.apply_due_publications();
        assert_eq!(due.len(), 7);
        assert!(due.iter().all(|d| d.result.is_ok()));
        assert_eq!(
            placer.0.load(Ordering::SeqCst),
            4,
            "only the four question cards sample placement at unlock"
        );
        let active = scene.zone_registry.active_for_zone("notification-area");
        let summary: Vec<_> = active
            .iter()
            .map(|r| (r.merge_key.as_deref(), r.display.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                (Some("q-1"), Some("DISPLAY2")),
                (Some("q-2"), Some("DISPLAY3")),
                (Some("q-3"), Some("DISPLAY4")),
                (Some("url-2"), None),
                (Some("q-4"), Some("DISPLAY5")),
            ],
            "arrival order preserved; questions placed at unlock; url-only on notification display"
        );
        for card in active {
            assert_eq!(card.expires_at_wall_us, Some(unlock_us + 60_000_000));
        }
    }
    // Move-5 displaced receipts queued for trimmed url-1 and copy-1 in trim order.
    let input = call(&server, "hud_input", json!({})).await;
    let displaced: Vec<_> = input["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["kind"].as_str(), item["key"].as_str()))
        .collect();
    assert_eq!(
        displaced,
        [
            (Some("displaced"), Some("url-1")),
            (Some("displaced"), Some("copy-1")),
        ]
    );
}

#[tokio::test]
async fn mcp_widget_v2_discovery_validation_and_dock_hint_cap() {
    use tze_hud_scene::{
        WidgetItem, WidgetParamAudience, WidgetParamConstraints, WidgetParamType,
        WidgetParameterDeclaration, WidgetParameterValue,
    };

    let (server, _clock) = server();
    {
        let mut s = server.scene.lock().await;
        let def = s.widget_registry.definitions.get_mut("gauge").unwrap();
        def.parameter_schema.push(WidgetParameterDeclaration {
            audience: WidgetParamAudience::Model,
            name: "series".into(),
            param_type: WidgetParamType::F32Series,
            default_value: WidgetParameterValue::F32Series(vec![]),
            constraints: Some(WidgetParamConstraints {
                f32_min: Some(0.0),
                f32_max: Some(100.0),
                series_max_len: Some(64),
                ..Default::default()
            }),
        });
        def.parameter_schema.push(WidgetParameterDeclaration {
            audience: WidgetParamAudience::Model,
            name: "items".into(),
            param_type: WidgetParamType::Items,
            default_value: WidgetParameterValue::Items(vec![]),
            constraints: Some(WidgetParamConstraints {
                items_max_len: Some(8),
                item_label_max_bytes: Some(16),
                item_value_min: Some(0.0),
                item_value_max: Some(100.0),
                item_allowed_states: vec!["ok".into(), "warn".into()],
                ..Default::default()
            }),
        });
        def.parameter_schema.push(WidgetParameterDeclaration {
            audience: WidgetParamAudience::Owner,
            name: "hidden_accent".into(),
            param_type: WidgetParamType::Color,
            default_value: WidgetParameterValue::Color(Rgba::WHITE),
            constraints: None,
        });
    }

    // 1. hud_surfaces emits compact notation and hides owner-audience params.
    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let gauge_row = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["s"] == "widget:gauge")
        .expect("widget:gauge row");
    let params = &gauge_row["params"];
    assert_eq!(params["series"], json!("series<=64 0..100"));
    assert_eq!(
        params["items"],
        json!("items<=8(label,value?,state:ok|warn)")
    );
    assert!(params.get("hidden_accent").is_none());

    // 2. Valid MCP publish of f32_series and items succeeds.
    let ok = call(
        &server,
        "hud_publish",
        json!({
            "surface": "widget:gauge",
            "params": {
                "series": [5, 12.5, 40.0],
                "items": [{"label": "api", "value": 25.0, "state": "ok"}]
            }
        }),
    )
    .await;
    assert_eq!(ok["ok"], json!(true), "valid v2 publish failed: {ok}");
    {
        let s = server.scene.lock().await;
        let inst = &s.widget_registry.instances["gauge"];
        assert_eq!(
            inst.current_params["series"],
            WidgetParameterValue::F32Series(vec![5.0, 12.5, 40.0])
        );
        assert_eq!(
            inst.current_params["items"],
            WidgetParameterValue::Items(vec![WidgetItem {
                label: "api".into(),
                value: Some(25.0),
                state: Some("ok".into()),
            }])
        );
    }

    // 3. Invalid payloads (unknown key, out-of-range, undeclared state) return
    //    WIDGET_PARAMETER_INVALID without clamping and keep prior state.
    for bad in [
        json!({"series": [150.0]}),
        json!({"items": [{"label": "api", "bogus": 1}]}),
        json!({"items": [{"label": "api", "state": "nope"}]}),
    ] {
        let err = call_err(
            &server,
            "hud_publish",
            json!({ "surface": "widget:gauge", "params": bad }),
        )
        .await;
        assert_eq!(err["code"], json!("WIDGET_PARAMETER_INVALID"), "got {err}");
    }
    {
        let s = server.scene.lock().await;
        assert_eq!(
            s.widget_registry.instances["gauge"].current_params["series"],
            WidgetParameterValue::F32Series(vec![5.0, 12.5, 40.0])
        );
    }

    // 4. Dock widget v2 parameter error enforces WIDGET_PARAMETER_INVALID + <= 60-byte hint cap.
    {
        let mut s = server.scene.lock().await;
        let display = tze_hud_scene::Rect::new(0.0, 0.0, 1920.0, 1080.0);
        s.set_dock_projection(
            &["gauge".into()],
            Some(tze_hud_scene::dock::DockProjection {
                target: Some("DISPLAY1".into()),
                layout: tze_hud_scene::dock::DockLayout::new(
                    display,
                    4,
                    tze_hud_scene::dock::DockMetrics {
                        row_height: 48.0,
                        caption_width: 40.0,
                        gap: 8.0,
                    },
                    [2.0],
                ),
                pixels_per_dp: 1.0,
                aspect_ratios: vec![("gauge".into(), 2.0)],
            }),
            std::num::NonZeroU64::new(60_000).unwrap(),
        );
    }
    let dock_err = call_err(
        &server,
        "hud_publish",
        json!({
            "surface": "dock:gauge",
            "params": {"items": [{"label": "a", "unexpected_extra_key": 123}]}
        }),
    )
    .await;
    assert_eq!(dock_err["code"], json!("WIDGET_PARAMETER_INVALID"));
    let hint = dock_err["hint"].as_str().unwrap();
    assert!(
        hint.len() <= 60,
        "dock_param_error hint exceeded 60 bytes ({}): {hint:?}",
        hint.len()
    );
}

#[derive(Debug)]
struct TestRasterLookup {
    id: tze_hud_scene::ResourceId,
    width: u32,
    height: u32,
    pixels: Arc<[u8]>,
}

impl tze_hud_scene::RasterLookup for TestRasterLookup {
    fn lookup_validated_raster(
        &self,
        id: &tze_hud_scene::ResourceId,
        auth: tze_hud_scene::config::agents::PairingAuthorization,
    ) -> Option<tze_hud_scene::ResidentRasterSource> {
        (*id == self.id).then(|| {
            tze_hud_scene::ResidentRasterSource::new(
                *id,
                self.width,
                self.height,
                Arc::clone(&self.pixels),
                auth,
            )
        })
    }
}

#[tokio::test]
async fn block_cards_mcp_discovery_admission_raster_lookup_and_errors() {
    let dir = AgentDirectory::unrestricted(TEST_PSK).shared();
    let img_id = tze_hud_scene::ResourceId::of(b"mcp-block-img");
    let auth = dir.load().resolve(TEST_PSK, "").unwrap().authorization;
    auth.with_live_grants(|g| g.insert(*img_id.as_bytes()));
    let lookup = Arc::new(TestRasterLookup {
        id: img_id,
        width: 16,
        height: 9,
        pixels: Arc::from(vec![200u8; 16 * 9 * 4]),
    });

    let mut scene = SceneGraph::new(1920.0, 1080.0);
    scene.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
    let fit = Arc::new(MarkerFit::default());
    let server = McpServer::new(scene)
        .with_config(McpConfig::with_agents(dir))
        .with_text_fit(Arc::clone(&fit) as Arc<dyn tze_hud_scene::TextFit>)
        .with_raster_lookup(lookup);

    // 1. hud_surfaces honestly advertises solid_color|block_card on zone:pip.
    let surfaces = call(&server, "hud_surfaces", json!({})).await;
    let pip = surfaces["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["s"] == "zone:pip")
        .expect("zone:pip advertised");
    assert_eq!(pip["accepts"], json!("solid_color|block_card"));

    // 2. zone:pip infers block_card when `blocks` is present, and supports all 5 kinds + annotations.
    let ok_pip = call(
        &server,
        "hud_publish",
        json!({
            "surface": "zone:pip",
            "content": {
                "title": "Monitor",
                "blocks": [
                    {"t": "text", "text": "Healthy", "tone": "ok"},
                    {"t": "kv", "rows": [{"k": "region", "v": "us-east", "tone": "primary"}]},
                    {"t": "sparkline", "values": [1.0, 2.5, 2.0], "label": "p99", "unit": "ms", "tone": "primary"},
                    {"t": "bar", "label": "pool", "segments": [{"value": 80, "tone": "ok", "label": "used"}, {"value": 20, "tone": "muted"}]},
                    {
                        "t": "image",
                        "resource_id": img_id.to_hex(),
                        "caption": "Frame",
                        "annotations": [
                            {"shape": "box", "rect": [0.1, 0.1, 0.4, 0.4], "label": "roi", "tone": "warn"},
                            {"shape": "ring", "point": [0.5, 0.5], "r": 0.1, "tone": "primary"},
                            {"shape": "spot", "point": [0.8, 0.2], "tone": "error"},
                            {"shape": "arrow", "from": [0.2, 0.8], "to": [0.7, 0.3], "label": "spike", "tone": "ok"}
                        ]
                    }
                ]
            }
        }),
    )
    .await;
    assert_eq!(ok_pip["ok"], json!(true));
    assert!(ok_pip.get("clipped").is_none());

    // 3. zone:notification-area accepts blocks-only notification + actions + clipped receipts.
    let clipped_notif = call(
        &server,
        "hud_publish",
        json!({
            "surface": "zone:notification-area",
            "content": {
                "blocks": [
                    {"t": "text", "text": "abcLONGtail"},
                    {"t": "image", "resource_id": img_id.to_hex(), "caption": "capLONGtail"}
                ],
                "actions": [{"label": "Ack", "callback_id": "cb1"}]
            },
            "key": "k-block-1"
        }),
    )
    .await;
    assert_eq!(clipped_notif["clipped"]["blocks[0].text"], json!(3));
    assert_eq!(clipped_notif["clipped"]["blocks[1].caption"], json!(3));

    // 4. Delayed notification with authorized image block schedules cleanly.
    let delayed_ok = call(
        &server,
        "hud_publish",
        json!({
            "surface": "zone:notification-area",
            "delay_ms": 5000,
            "content": {
                "blocks": [{"t": "image", "resource_id": img_id.to_hex()}]
            }
        }),
    )
    .await;
    assert_eq!(delayed_ok["ok"], json!(true));

    // 5. Cut types, unknown keys, wait_ms on pip, and unknown/unauthorized raster return INVALID_ARGUMENT.
    let unknown_hex = tze_hud_scene::ResourceId::of(b"unknown-raster").to_hex();
    for (surface, content, wait_ms) in [
        (
            "zone:pip",
            json!({"blocks": [{"t": "diff", "text": "x"}]}),
            None,
        ),
        (
            "zone:pip",
            json!({"blocks": [{"t": "checklist", "items": []}]}),
            None,
        ),
        (
            "zone:pip",
            json!({"blocks": [{"t": "h", "text": "x"}]}),
            None,
        ),
        (
            "zone:pip",
            json!({"blocks": [{"t": "text", "text": "ok"}], "controls": []}),
            None,
        ),
        (
            "zone:pip",
            json!({"blocks": [{"t": "text", "text": "ok"}]}),
            Some(1000),
        ),
        (
            "zone:pip",
            json!({"blocks": [{"t": "image", "resource_id": unknown_hex}]}),
            None,
        ),
    ] {
        let mut args = json!({"surface": surface, "content": content});
        if let Some(w) = wait_ms {
            args["wait_ms"] = json!(w);
        }
        let err = call_err(&server, "hud_publish", args).await;
        assert_eq!(err["code"], json!("INVALID_ARGUMENT"), "got {err}");
    }

    // 6. Cap overflows (> 8 blocks, > 1 image) and blocks on alert-banner return CONTENT_REJECTED.
    let nine_blocks: Vec<Value> = (0..9)
        .map(|i| json!({"t": "text", "text": format!("b{i}")}))
        .collect();
    for (surface, content, delay_ms) in [
        ("zone:pip", json!({"blocks": nine_blocks}), None),
        (
            "zone:pip",
            json!({"blocks": [
                {"t": "image", "resource_id": img_id.to_hex()},
                {"t": "image", "resource_id": img_id.to_hex()}
            ]}),
            None,
        ),
        (
            "zone:alert-banner",
            json!({"title": "Alert", "blocks": [{"t": "text", "text": "nope"}]}),
            None,
        ),
        (
            "zone:alert-banner",
            json!({"title": "Alert", "blocks": [{"t": "text", "text": "nope"}]}),
            Some(2000),
        ),
        (
            "zone:alert-banner",
            json!({"type": "block_card", "blocks": [{"t": "text", "text": "nope"}]}),
            None,
        ),
        (
            "zone:alert-banner",
            json!({"type": "block_card", "blocks": [{"t": "text", "text": "nope"}]}),
            Some(2000),
        ),
    ] {
        let mut args = json!({"surface": surface, "content": content});
        if let Some(d) = delay_ms {
            args["delay_ms"] = json!(d);
        }
        let err = call_err(&server, "hud_publish", args).await;
        assert_eq!(err["code"], json!("CONTENT_REJECTED"), "got {err}");
    }

    // 7. Revoking pairing raster grant fails closed on subsequent MCP image publish (immediate & delayed).
    auth.with_live_grants(|g| g.clear());
    for delay_ms in [None, Some(2000)] {
        let mut args = json!({
            "surface": "zone:pip",
            "content": {"blocks": [{"t": "image", "resource_id": img_id.to_hex()}]}
        });
        if let Some(d) = delay_ms {
            args["delay_ms"] = json!(d);
        }
        let err = call_err(&server, "hud_publish", args).await;
        assert_eq!(err["code"], json!("INVALID_ARGUMENT"), "got {err}");
    }
}

mod scopes;
