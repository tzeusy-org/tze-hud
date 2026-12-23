//! POC acceptance (`docs/scope.md`): the Portal and Zones bullets, end to end.
//!
//! The GPU-free event-loop harness runs the real MCP server over loopback
//! HTTP, drives windowed input and advances an injected `TestClock`. Most
//! tests use `app/tze_hud_app/config/production.toml` and check model-visible
//! costs against `docs/api.md` "Token budgets". The stdio dock lifecycle
//! witness uses a private dock config and measures actual adapter shutdown.
//!
//! This file is the MCP-level regression guard for the T7 portal rewrite, so
//! it observes only what an agent or a user can: MCP results, and what is on
//! screen (tiles, zone publications, the composer draft).

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_stream::StreamExt;
use tze_hud_protocol::proto;
use tze_hud_protocol::proto::session::client_message::Payload as ClientPayload;
use tze_hud_protocol::proto::session::hud_session_client::HudSessionClient;
use tze_hud_protocol::proto::session::server_message::Payload as ServerPayload;
use tze_hud_protocol::proto::session::{self as wire, ClientMessage, ServerMessage};
use tze_hud_runtime::windowed::{HeadlessEventLoopHarness, WindowedConfig};
use tze_hud_scene::{Clock, TestClock};

const PRODUCTION_CONFIG: &str = include_str!("../../app/tze_hud_app/config/production.toml");
const PORTAL: &str = "portal:claude-main";
const NOTIFICATION: &str = "zone:notification-area";
const SUBTITLE: &str = "zone:subtitle";

// docs/api.md "Token budgets" (model-visible tokens). Discover is the
// production.toml scene: 6 zones, 2 widget instances, 2 dock surfaces, 1 callout surface (<=270 tokens; owner-approved 2026-12-20T16:02:01Z).
const DISCOVER_BUDGET: usize = 270;
// Existing live-state allowance stays 40 tokens over the measured unheld
// scene (formerly 210+40=250, now 245+40=285). Only the new countdown
// row adds 35; no required holding/portal state is omitted to fit fresh discovery.
const DISCOVER_WITH_HOLDINGS_BUDGET: usize = 285;
const ZONE_PUBLISH_BUDGET: usize = 80;
const PORTAL_FLOW_BUDGET: usize = 250;

// Portal liveness window and lease grace (docs/api.md `hud_hold`).
const PORTAL_DEGRADE_MS: u64 = 30_000;
const PORTAL_RECLAIM_MS: u64 = 60_000;

/// Only a watchdog. The runtime reads the injected TestClock.
const WAIT: Duration = Duration::from_secs(45);

/// Keep the latency check in the performance lane. A shared-host run
/// instead verifies removal with the session clock still frozen.
fn record_release(started: Instant, what: &str) {
    let elapsed = started.elapsed();
    eprintln!("{what}: {elapsed:?}");
    if std::env::var("TZE_HUD_PERF_ASSERT").as_deref() == Ok("1") {
        assert!(elapsed < Duration::from_secs(1), "{what}: {elapsed:?}");
    }
}

/// Agent identity, in one place. The runtime is seeded with the directory an
/// `agents.toml` describes (agents paired by the SHA-256 of their PSK), and MCP
/// calls present the PSK as the bearer. `claude` (allow = ["*"]) is the
/// operator.
const CLAUDE_PSK: &str = "poc-acceptance-psk";

/// The resident zone agent: its own `agents.toml` entry, allowed the status-bar
/// and notification zones. It is a different identity (and namespace) from
/// `claude`, the MCP operator.
const RESIDENT_PSK: &str = "poc-acceptance-resident-psk";

fn runtime_config() -> WindowedConfig {
    WindowedConfig {
        agents: tze_hud_config::agents_file::AgentsFile::default()
            .with_agent("claude", CLAUDE_PSK, &["*"])
            .with_agent(
                "resident",
                RESIDENT_PSK,
                &["zone:status-bar", "zone:notification-area"],
            )
            .directory()
            .expect("valid agents.toml entries")
            .shared(),
        config_toml: Some(PRODUCTION_CONFIG.to_string()),
        config_file_path: Some(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../app/tze_hud_app/config/production.toml"
            )
            .to_string(),
        ),
        ..WindowedConfig::default()
    }
}

/// o200k tokens, as `token_footprint_calibration` counts them.
fn tokens(text: &str) -> usize {
    static BPE: OnceLock<tiktoken_rs::CoreBPE> = OnceLock::new();
    BPE.get_or_init(|| tiktoken_rs::o200k_base().expect("bundled o200k_base vocabulary"))
        .encode_with_special_tokens(text)
        .len()
}

/// One MCP tool result.
struct Reply {
    /// The parsed result text.
    body: Value,
    /// Tool name + arguments + result text: what enters the model's context.
    model_tokens: usize,
    model_bytes: usize,
    wire_tokens: usize,
    wire_bytes: usize,
}

struct Poc {
    hud: HeadlessEventLoopHarness,
    clock: TestClock,
    /// The scratch `agents.toml` the control panel edits, if any.
    agents_file: Option<(tempfile::TempDir, std::path::PathBuf)>,
}

/// `runtime_config`'s agents as an `agents.toml`.
fn agents_file() -> tze_hud_config::AgentsFile {
    tze_hud_config::agents_file::AgentsFile::default()
        .with_agent("claude", CLAUDE_PSK, &["*"])
        .with_agent(
            "resident",
            RESIDENT_PSK,
            &["zone:status-bar", "zone:notification-area"],
        )
}

impl Poc {
    async fn boot() -> Self {
        Self::boot_with(None).await
    }

    /// Boot with the agents also in a scratch `agents.toml`, so the control
    /// panel can unpair them and edit their allow lists.
    async fn boot_with_agents_file() -> Self {
        let dir = tempfile::tempdir().expect("scratch dir");
        let path = dir.path().join("agents.toml");
        for (agent, record) in agents_file().agents {
            tze_hud_config::agents_file::edit(
                &path,
                &tze_hud_config::AgentChange::Pair { agent, record },
            )
            .expect("agents.toml");
        }
        Self::boot_with(Some((dir, path))).await
    }

    async fn boot_with(agents_file: Option<(tempfile::TempDir, std::path::PathBuf)>) -> Self {
        Self::boot_from(runtime_config(), agents_file).await
    }

    async fn boot_from(
        cfg: WindowedConfig,
        agents_file: Option<(tempfile::TempDir, std::path::PathBuf)>,
    ) -> Self {
        let start_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_millis() as u64;
        let clock = TestClock::new(start_ms);
        let hud = HeadlessEventLoopHarness::with_network_and_agents_file(
            cfg,
            Arc::new(clock.clone()),
            agents_file.as_ref().map(|(_, path)| path.clone()),
        )
        .await
        .expect("boot the runtime from production.toml");
        let mut poc = Poc {
            hud,
            clock,
            agents_file,
        };
        poc.settle().await;
        poc
    }

    fn paired(&self) -> Vec<String> {
        let (_, path) = self
            .agents_file
            .as_ref()
            .expect("booted with an agents file");
        tze_hud_config::agents_file::load(path)
            .expect("agents.toml")
            .agents
            .into_keys()
            .collect()
    }

    /// Open the panel (agents keep running) if it is closed.
    async fn open_panel(&mut self) {
        if !self.hud.control_panel_open() {
            self.hud
                .press_chord(tze_hud_scene::config::ChordRole::Panel);
            self.wait_for("the panel opens", |hud| hud.control_panel_open())
                .await;
        }
    }

    /// Click panel row `row` once it is listed, then let the panel apply it.
    async fn click(&mut self, row: &str) {
        self.wait_for(&format!("row {row}"), |hud| {
            hud.control_panel_row(row).is_some()
        })
        .await;
        self.hud.control_panel_click(row);
    }

    /// Click a confirmed action or grant twice: the first click asks, the
    /// second does it.
    async fn click_confirmed(&mut self, row: &str, question: &str) {
        self.click(row).await;
        self.wait_for(&format!("{row} asks"), |hud| {
            hud.control_panel_row(row)
                .and_then(|item| item.detail)
                .is_some_and(|detail| detail.contains(question))
        })
        .await;
        self.hud.control_panel_click(row);
    }

    /// Call an MCP tool over loopback HTTP while the event loop keeps turning,
    /// as it does in production (portal verbs complete on the event loop).
    async fn call(&mut self, tool: &str, arguments: Value) -> Reply {
        self.call_as(CLAUDE_PSK, tool, arguments).await
    }

    /// [`Self::call`] presenting `psk` as the MCP bearer.
    async fn call_as(&mut self, psk: &'static str, tool: &str, arguments: Value) -> Reply {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        })
        .to_string();
        let request_bytes = request.len();
        let request_tokens = tokens(&request);
        let call = post(self.hud.mcp_addr(), psk, request);
        let response = if tool == "hud_input" && arguments["wait_ms"].as_u64().unwrap_or(0) == 0 {
            // A zero-wait input read must finish independently of a frame.
            tokio::time::timeout(WAIT, call)
                .await
                .expect("zero-wait input")
        } else {
            self.drive(tool, call, |_| {}).await
        };
        self.settle().await;

        let wire_bytes = request_bytes + response.len();
        let wire_tokens = request_tokens + tokens(&response);
        let response: Value = serde_json::from_str(&response).expect("JSON-RPC response");
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: no text result in {response}"));
        assert_ne!(result["isError"], json!(true), "{tool} failed: {text}");
        Reply {
            body: serde_json::from_str(text).expect("result text is JSON"),
            model_tokens: tokens(&format!("{tool}{arguments}{text}")),
            model_bytes: format!("{tool}{arguments}{text}").len(),
            wire_tokens,
            wire_bytes,
        }
    }

    /// Call an MCP tool that must fail; retain the actual model-visible bytes.
    async fn call_error_body(&mut self, tool: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        })
        .to_string();
        let call = post(self.hud.mcp_addr(), CLAUDE_PSK, request);
        let response = self.drive(tool, call, |_| {}).await;
        self.settle().await;
        let response: Value = serde_json::from_str(&response).expect("JSON-RPC response");
        let result = &response["result"];
        assert_eq!(
            result["isError"],
            json!(true),
            "{tool} should fail: {response}"
        );
        let text = result["content"][0]["text"].as_str().expect("error text");
        let body: Value = serde_json::from_str(text).expect("error text is JSON");
        body
    }

    async fn call_err(&mut self, tool: &str, arguments: Value) -> String {
        self.call_error_body(tool, arguments).await["code"]
            .as_str()
            .expect("error code")
            .to_string()
    }

    /// `hud_surfaces`, returning this agent's entry for `surface` (if listed)
    /// after checking the discover budget.
    async fn surface(&mut self, surface: &str) -> Option<Value> {
        let reply = self.call("hud_surfaces", json!({})).await;
        assert!(
            reply.model_tokens <= DISCOVER_WITH_HOLDINGS_BUDGET,
            "discover took {} model-visible tokens (budget {DISCOVER_WITH_HOLDINGS_BUDGET})",
            reply.model_tokens
        );
        reply.body["surfaces"]
            .as_array()
            .expect("surfaces array")
            .iter()
            .find(|entry| entry["s"] == surface)
            .cloned()
    }

    /// Advance the injected clock, then let the runtime catch up.
    async fn advance(&mut self, ms: u64) {
        self.clock.advance(ms);
        self.settle().await;
    }

    /// Turn the event loop until a full turn completes without deferral.
    async fn settle(&mut self) {
        tokio::time::timeout(WAIT, async {
            while !self.hud.tick() {
                self.hud.wait_for_wake().await;
            }
        })
        .await
        .expect("event loop never settled");
    }

    /// Drive the HTTP client and the headless HUD together. The client can
    /// finish without waking the HUD, including errors and empty reads.
    async fn drive<T>(
        &mut self,
        what: &str,
        call: impl Future<Output = T>,
        mut interact: impl FnMut(&mut HeadlessEventLoopHarness),
    ) -> T {
        tokio::pin!(call);
        tokio::time::timeout(WAIT, async {
            loop {
                self.hud.tick();
                interact(&mut self.hud);
                tokio::select! {
                    biased;
                    result = &mut call => return result,
                    () = self.hud.wait_for_wake() => {},
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} did not complete"))
    }

    fn shown(&self, zone_surface: &str) -> usize {
        let zone = zone_surface.strip_prefix("zone:").expect("zone surface");
        self.hud.zone_publication_count(zone)
    }
}

impl Poc {
    /// Inspect after every real wake, including one already pending at entry.
    async fn wait_for(&mut self, what: &str, ready: impl Fn(&HeadlessEventLoopHarness) -> bool) {
        tokio::time::timeout(WAIT, async {
            loop {
                self.hud.tick();
                if ready(&self.hud) {
                    return;
                }
                self.hud.wait_for_wake().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}: not reached within {WAIT:?}"));
    }

    /// Connect a gRPC agent and complete the handshake: one round trip.
    async fn resident(&self) -> Resident {
        Resident::connect(self.hud.grpc_addr(), "resident", RESIDENT_PSK)
            .await
            .expect("resident handshake")
    }
}

/// A resident gRPC agent: one `Session` stream, counting its round trips.
struct Resident {
    tx: tokio::sync::mpsc::Sender<ClientMessage>,
    stream: tonic::Streaming<ServerMessage>,
    sequence: u64,
    round_trips: usize,
}

fn now_wall_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_micros() as u64
}

/// Stream messages the test is waiting on arrive from runtime tasks, never a
/// timer; this only turns a lost message into a failure instead of a hang.
async fn next_message(stream: &mut tonic::Streaming<ServerMessage>) -> ServerMessage {
    tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("a server message")
        .expect("stream open")
        .expect("no stream error")
}

impl Resident {
    /// The handshake: `SessionInit` out, `SessionEstablished` and the current
    /// degradation level back. Errors with the `SessionError` code.
    async fn connect(
        addr: std::net::SocketAddr,
        agent_id: &str,
        psk: &str,
    ) -> Result<Self, String> {
        let mut client = HudSessionClient::connect(format!("http://{addr}"))
            .await
            .expect("connect to gRPC");
        let (tx, rx) = tokio::sync::mpsc::channel(4_096);
        tx.send(ClientMessage {
            sequence: 1,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ClientPayload::SessionInit(wire::SessionInit {
                agent_id: agent_id.to_string(),
                auth_credential: Some(tze_hud_protocol::auth::psk_credential(psk.to_string())),
            })),
        })
        .await
        .expect("send SessionInit");
        let mut stream = client
            .session(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .expect("open session")
            .into_inner();
        match next_message(&mut stream).await.payload {
            Some(ServerPayload::SessionEstablished(_)) => {}
            Some(ServerPayload::SessionError(e)) => return Err(e.code),
            other => panic!("expected SessionEstablished, got {other:?}"),
        };
        // The current degradation level follows in the same round trip.
        assert!(matches!(
            next_message(&mut stream).await.payload,
            Some(ServerPayload::DegradationNotice(_))
        ));
        Ok(Resident {
            tx,
            stream,
            sequence: 1,
            round_trips: 1,
        })
    }

    fn message(&mut self, payload: ClientPayload) -> ClientMessage {
        self.sequence += 1;
        ClientMessage {
            sequence: self.sequence,
            timestamp_wall_us: now_wall_us(),
            payload: Some(payload),
        }
    }

    /// One request and its `RequestResult`.
    async fn request(&mut self, payload: ClientPayload) -> wire::RequestResult {
        let message = self.message(payload);
        self.tx.send(message).await.expect("send request");
        self.round_trips += 1;
        match next_message(&mut self.stream).await.payload {
            Some(ServerPayload::RequestResult(result)) => result,
            other => panic!("expected RequestResult, got {other:?}"),
        }
    }

    /// Replace the resident's durable status publication.
    async fn publish(&mut self, text: &str) -> wire::RequestResult {
        self.request(resident_publish(text)).await
    }
}

fn resident_publish(text: &str) -> ClientPayload {
    ClientPayload::Publish(wire::Publish {
        surface: "zone:status-bar".into(),
        content: Some(proto::ZoneContent {
            payload: Some(proto::zone_content::Payload::StatusBar(
                proto::StatusBarPayload {
                    entries: std::collections::HashMap::from([("resident".into(), text.into())]),
                },
            )),
        }),
        ..Default::default()
    })
}

/// A resident agent whose process has stopped. A raw HTTP/2 client: it
/// handshakes and publishes durable status, and from then on never reads (or releases
/// flow-control capacity for) another reply, so the server's sends to it block
/// once the stream window and its send buffer fill.
struct HungAgent {
    send: h2::SendStream<bytes::Bytes>,
    /// Kept open and unread.
    replies: GrpcReplies,
    sequence: u64,
}

impl HungAgent {
    async fn connect(addr: std::net::SocketAddr) -> Self {
        let tcp = TcpStream::connect(addr).await.expect("connect to gRPC");
        let (requests, connection) = h2::client::Builder::new()
            .initial_window_size(16 * 1024)
            .initial_connection_window_size(16 * 1024)
            .handshake::<_, bytes::Bytes>(tcp)
            .await
            .expect("h2 handshake");
        tokio::spawn(connection);
        let request = http::Request::post(format!(
            "http://{addr}/tze_hud.protocol.v1.session.HudSession/Session"
        ))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())
        .expect("request");
        let (response, send) = requests
            .ready()
            .await
            .expect("h2 ready")
            .send_request(request, false)
            .expect("open stream");

        let mut agent = HungAgent {
            send,
            replies: GrpcReplies {
                body: None,
                buf: bytes::BytesMut::new(),
            },
            sequence: 0,
        };
        agent
            .send_all(vec![ClientPayload::SessionInit(wire::SessionInit {
                agent_id: "resident".to_string(),
                auth_credential: Some(tze_hud_protocol::auth::psk_credential(
                    RESIDENT_PSK.to_string(),
                )),
            })])
            .await;
        agent.replies.body = Some(response.await.expect("response headers").into_body());
        for _ in 0..2 {
            agent.replies.next().await; // established, current degradation level
        }
        agent.send_all(vec![resident_publish("working")]).await;
        match agent.replies.next().await.payload {
            Some(ServerPayload::RequestResult(result)) => assert!(result.ok, "{result:?}"),
            other => panic!("expected RequestResult, got {other:?}"),
        }
        agent
    }

    /// Send `requests`, packed into as few HTTP/2 DATA frames as flow control
    /// allows (a server drops a client that floods it with tiny frames), waiting
    /// for capacity. Never reads a reply.
    async fn send_all(&mut self, requests: Vec<ClientPayload>) -> bool {
        use bytes::BufMut;
        use prost::Message;
        let mut frames = bytes::BytesMut::new();
        for payload in requests {
            self.sequence += 1;
            let body = ClientMessage {
                sequence: self.sequence,
                timestamp_wall_us: now_wall_us(),
                payload: Some(payload),
            }
            .encode_to_vec();
            frames.put_u8(0);
            frames.put_u32(body.len() as u32);
            frames.extend_from_slice(&body);
        }
        let mut frames = frames.freeze();
        while !frames.is_empty() {
            self.send.reserve_capacity(frames.len());
            // The server may drop a connection that floods it; that ends the send.
            let Some(Ok(granted)) = std::future::poll_fn(|cx| self.send.poll_capacity(cx)).await
            else {
                return false;
            };
            let chunk = frames.split_to(granted.min(frames.len()));
            if self.send.send_data(chunk, false).is_err() {
                return false;
            }
        }
        true
    }

    /// Keep sending `request()`s in the background until aborted. Once the
    /// server stops reading (its handler is blocked on a full send buffer)
    /// flow control parks the sender, so this stops by itself.
    fn keep_sending(
        mut self,
        request: impl Fn() -> ClientPayload + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(
            async move { while self.send_all((0..250).map(|_| request()).collect()).await {} },
        )
    }
}

/// The reply side of a raw gRPC stream.
struct GrpcReplies {
    body: Option<h2::RecvStream>,
    buf: bytes::BytesMut,
}

impl GrpcReplies {
    async fn next(&mut self) -> ServerMessage {
        use prost::Message;
        loop {
            if self.buf.len() >= 5 {
                let len = u32::from_be_bytes(self.buf[1..5].try_into().expect("4 bytes")) as usize;
                if self.buf.len() >= 5 + len {
                    let frame = self.buf.split_to(5 + len);
                    return ServerMessage::decode(&frame[5..]).expect("a ServerMessage");
                }
            }
            let chunk = tokio::time::timeout(
                Duration::from_secs(10),
                self.body.as_mut().expect("response").data(),
            )
            .await
            .expect("a server message")
            .expect("stream open")
            .expect("no stream error");
            self.body
                .as_mut()
                .expect("response")
                .flow_control()
                .release_capacity(chunk.len())
                .expect("release capacity");
            self.buf.extend_from_slice(&chunk);
        }
    }
}

/// Minimal HTTP/1.0 POST: the MCP server answers and closes.
async fn post(addr: std::net::SocketAddr, psk: &str, body: String) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect to MCP");
    let request = format!(
        "POST /mcp HTTP/1.0\r\nAuthorization: Bearer {psk}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.expect("read");
    raw.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .expect("HTTP response body")
}

/// `POST /pair` as an agent following the Connect prompt sends it.
async fn post_pair(addr: std::net::SocketAddr, body: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect to MCP");
    let request = format!(
        "POST /pair HTTP/1.0\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.expect("read");
    raw.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .expect("HTTP response body")
}

fn input_items(reply: &Reply) -> &Vec<Value> {
    reply.body["items"].as_array().expect("items array")
}

/// Production model discovery and rejections must be useful within one call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_widget_discovery_and_errors_are_self_sufficient() {
    // Measure the prior 4-widget config (no [dock]) through the same public handler.
    let mut prior_config = runtime_config();
    let mut prior: toml::Value = PRODUCTION_CONFIG.parse().unwrap();
    prior.as_table_mut().unwrap().remove("dock");
    let prior_widgets = prior["tabs"][0]["widgets"].as_array_mut().unwrap();
    for entry in [
        "widget_type = 'progress-bar'\ninstance_id = 'main-progress'\ngeometry = { x_pct = 0.4375, y_pct = 0.83, width_pct = 0.125, height_pct = 0.0347222 }",
        "widget_type = 'countdown'\ninstance_id = 'main-countdown'\ngeometry = { x_pct = 0.26, y_pct = 0.78, width_pct = 0.140625, height_pct = 0.0861111 }",
    ] {
        prior_widgets.push(toml::from_str(entry).unwrap());
    }
    prior_config.config_toml = Some(toml::to_string(&prior).unwrap());
    let mut previous = Poc::boot_from(prior_config, None).await;
    let old_discovery = previous.call("hud_surfaces", json!({})).await;
    println!(
        "production_discovery_old={}",
        json!({"model_tokens":old_discovery.model_tokens,"model_bytes":old_discovery.model_bytes,"wire_tokens":old_discovery.wire_tokens,"wire_bytes":old_discovery.wire_bytes,"body":old_discovery.body})
    );
    assert_eq!(
        (old_discovery.model_tokens, old_discovery.model_bytes),
        (267, 944)
    );
    drop(previous);
    let mut poc = Poc::boot().await;
    poc.hud.apply_primary_display(1920, 1080).await;
    let discovery = poc.call("hud_surfaces", json!({})).await;
    let strip = |body: &Value, names: &[&str]| {
        let mut copy = body.clone();
        copy["surfaces"]
            .as_array_mut()
            .unwrap()
            .retain(|s| !names.contains(&s["s"].as_str().unwrap_or("")));
        copy
    };
    assert_eq!(
        strip(&discovery.body, &["dock:progress-bar", "dock:countdown"]),
        strip(
            &old_discovery.body,
            &["widget:main-progress", "widget:main-countdown"]
        ),
        "all retained zones and owner-placed widget params survive unchanged"
    );
    assert!(
        discovery.model_tokens <= DISCOVER_BUDGET,
        "{} tokens: {}",
        discovery.model_tokens,
        discovery.body
    );
    println!(
        "production_discovery={}",
        json!({"model_tokens":discovery.model_tokens,"model_bytes":discovery.model_bytes,"wire_tokens":discovery.wire_tokens,"wire_bytes":discovery.wire_bytes,"body":discovery.body})
    );
    let surfaces = discovery.body["surfaces"].as_array().unwrap();
    let surface = |name: &str| surfaces.iter().find(|s| s["s"] == name).unwrap();
    assert_eq!(
        surface("dock:countdown")["params"]["ends_in_ms"],
        "deadline<=24h"
    );
    let names_with = |prefix: &str| -> Vec<&str> {
        surfaces
            .iter()
            .filter_map(|s| s["s"].as_str())
            .filter(|n| n.starts_with(prefix))
            .collect()
    };
    assert_eq!(
        names_with("widget:"),
        ["widget:main-gauge", "widget:main-status"]
    );
    assert_eq!(names_with("dock:"), ["dock:progress-bar", "dock:countdown"]);
    assert!(surfaces.iter().all(|s| s["s"] != "zone:dock"));
    for surface in surfaces {
        if let Some(params) = surface["params"].as_object() {
            for hidden in ["fill_color", "theme", "tooltip_visible"] {
                assert!(!params.contains_key(hidden), "{surface}");
            }
        }
        if let Some(accepts) = surface["accepts"].as_str() {
            assert!(!accepts.contains("static_image"));
        }
    }
    assert_eq!(
        surface("dock:progress-bar")["params"]["severity"],
        "enum info|warning|error"
    );
    assert_eq!(
        surface("dock:progress-bar")["params"]["label"],
        "string<=32"
    );
    assert_eq!(
        surface("widget:main-status")["params"]["reason"],
        "string<=160"
    );
    for (surface, params, hint) in [
        (
            "widget:main-gauge",
            json!({"level":0.8,"fill_color":"wrong-type"}),
            "owner-set",
        ),
        (
            "widget:main-status",
            json!({"status":"online","theme":"friendly"}),
            "owner-set",
        ),
        (
            "dock:progress-bar",
            json!({"progress":0.8,"tooltip_visible":1}),
            "runtime-set",
        ),
        ("widget:main-gauge", json!({"level":-0.1}), "0..1"),
        ("widget:main-gauge", json!({"level":"high"}), "f32"),
        (
            "widget:main-gauge",
            json!({"severity":"critical"}),
            "info|warning|error",
        ),
        (
            "dock:progress-bar",
            json!({"severity":3}),
            "info|warning|error",
        ),
        ("widget:main-status", json!({"reason":false}), "160"),
        ("dock:countdown", json!({"ends_in_ms":-1}), "hud_surfaces"),
        ("dock:countdown", json!({"ends_in_ms":1.5}), "hud_surfaces"),
        (
            "dock:countdown",
            json!({"ends_in_ms":86400001}),
            "hud_surfaces",
        ),
    ] {
        let error = poc
            .call_error_body("hud_publish", json!({"surface":surface,"params":params}))
            .await;
        assert_eq!(error["code"], "WIDGET_PARAMETER_INVALID");
        assert!(error["hint"].as_str().unwrap().contains(hint), "{error}");
        assert!(
            tokens(&error.to_string()) <= 60,
            "error over budget: {error}"
        );
    }
    println!(
        "production discovery: {} model-visible tokens; {}",
        discovery.model_tokens, discovery.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_portal_attach_stream_reply_detach() {
    let mut poc = Poc::boot().await;
    let mut flow_tokens = 0;

    // The first publish attaches the portal; later ones stream output.
    for line in ["Running the test suite.", "All green. Ship it?"] {
        let reply = poc
            .call(
                "hud_publish",
                json!({"surface": PORTAL, "content": line, "expects_reply": true}),
            )
            .await;
        // This POC draws no frames, so the viewer never reaches the OUTPUT
        // tail: the first publish appends the only unit (nothing unread
        // before it), and the second reports that first line as unread.
        let unread = u64::from(line != "Running the test suite.");
        let mut expected = json!({"ok": true, "reattached": false, "pending_input": 0});
        if unread > 0 {
            expected["unread"] = json!(unread);
        }
        assert_eq!(reply.body, expected);
        flow_tokens += reply.model_tokens;
    }
    assert_eq!(poc.hud.tile_count(), 1, "the portal is on screen");

    // Settle local input before checking the draft, without another MCP call.
    let (x, y) = poc
        .hud
        .composer_center()
        .expect("expects_reply arms a composer");
    poc.hud.click(x, y);
    poc.hud.type_text("yes ship it");
    poc.settle().await;
    assert_eq!(poc.hud.composer_draft().as_deref(), Some("yes ship it"));
    poc.hud.press_named_key("Enter");
    poc.settle().await;

    // The reply reaches hud_input, and the ack removes it.
    let poll = poc.call("hud_input", json!({})).await;
    flow_tokens += poll.model_tokens;
    let items = input_items(&poll);
    assert_eq!(items.len(), 1, "one typed reply: {}", poll.body);
    assert_eq!(items[0]["s"], PORTAL);
    assert_eq!(items[0]["text"], "yes ship it");
    let id = items[0]["id"].clone();
    let ack = poc.call("hud_input", json!({"ack": [id]})).await;
    flow_tokens += ack.model_tokens;
    assert_eq!(ack.body, json!({"items": [], "remaining": 0}));

    let clear = poc.call("hud_clear", json!({"surface": PORTAL})).await;
    flow_tokens += clear.model_tokens;
    assert_eq!(clear.body, json!({"ok": true}));
    assert_eq!(poc.hud.tile_count(), 0, "detach removes the portal");
    assert_eq!(poc.surface(PORTAL).await, None);

    assert!(
        flow_tokens <= PORTAL_FLOW_BUDGET,
        "portal flow took {flow_tokens} model-visible tokens (budget {PORTAL_FLOW_BUDGET})"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_portal_ask_and_wait_returns_reply_in_one_call() {
    let mut poc = Poc::boot().await;
    let args = json!({
        "surface": PORTAL,
        "content": "Tests pass. Ship it?",
        "status": "active",
        "expects_reply": true,
        "ttl_ms": 120_000,
        "wait_ms": 30_000,
    });
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "hud_publish", "arguments": args},
    })
    .to_string();
    let waiting = post(poc.hud.mcp_addr(), CLAUDE_PSK, request);
    let mut typed = false;
    let raw = poc
        .drive("one-call portal", waiting, |hud| {
            if !typed && let Some((x, y)) = hud.composer_center() {
                hud.click(x, y);
                hud.type_text("yes ship it");
                hud.tick();
                hud.press_named_key("Enter");
                hud.tick();
                typed = true;
            }
        })
        .await;
    assert!(typed, "response required an actual typed composer reply");
    let response: Value = serde_json::from_str(&raw).unwrap();
    assert_ne!(response["result"]["isError"], true, "{raw}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    let answer: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        answer,
        json!({
            "ok": true,
            "expires_in_ms": 120_000,
            "reattached": false,
            "pending_input": 0,
            "reply": "yes ship it",
        })
    );
    assert!(
        tokens(&format!("hud_publish{args}{text}")) <= 90,
        "portal ask-and-wait exceeded 90 model-visible tokens"
    );
    assert!(
        input_items(&poc.call("hud_input", json!({})).await).is_empty(),
        "reply consumed on encode without ACK"
    );
}

/// R5.1: Hide blurs the composer so hidden input cannot reach it.
/// Hiding and showing while paused must preserve the pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_hide_chord_blurs_the_composer_and_works_while_paused() {
    use tze_hud_scene::config::ChordRole;

    let mut poc = Poc::boot().await;
    poc.call(
        "hud_publish",
        json!({"surface": PORTAL, "content": "Ship it?", "expects_reply": true}),
    )
    .await;
    let (x, y) = poc.hud.composer_center().expect("a composer");
    poc.hud.click(x, y);
    poc.hud.type_text("draft");
    poc.settle().await;
    assert_eq!(poc.hud.composer_draft().as_deref(), Some("draft"));

    poc.hud.press_chord(ChordRole::Hide);
    poc.wait_for("everything hides", |hud| hud.all_hidden())
        .await;
    poc.wait_for("the composer blurs", |hud| hud.composer_draft().is_none())
        .await;
    poc.hud.type_text("lost");
    poc.settle().await;
    poc.hud.press_chord(ChordRole::Hide);
    poc.wait_for("everything shows", |hud| !hud.all_hidden())
        .await;
    // Refocused, the draft is exactly what was typed before hiding: keys
    // typed while hidden reached no composer.
    let (x, y) = poc.hud.composer_center().expect("the composer is back");
    poc.hud.click(x, y);
    poc.settle().await;
    assert_eq!(
        poc.hud.composer_draft().as_deref(),
        Some("draft"),
        "no keys reach a hidden composer"
    );

    poc.hud.press_safe_mode_hotkey();
    poc.wait_for("paused", |hud| hud.safe_mode_active()).await;
    poc.hud.press_chord(ChordRole::Hide);
    poc.wait_for("hidden while paused", |hud| hud.all_hidden())
        .await;
    assert!(poc.hud.safe_mode_active(), "hiding never resumes");
    poc.hud.press_chord(ChordRole::Hide);
    poc.wait_for("shown while paused", |hud| !hud.all_hidden())
        .await;
    assert!(poc.hud.safe_mode_active(), "showing never resumes");
    assert_eq!(poc.hud.tile_count(), 1, "hiding keeps the portal");
}

/// docs/api.md "Viewer dismiss": after the viewer closes a portal, the agent's
/// cached holding is dead. `hud_hold` is NOT_HELD, `hud_clear` is an ok no-op,
/// and the next `hud_publish` attaches a fresh portal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_portal_viewer_dismiss_then_mcp_verbs() {
    let publish = json!({"surface": PORTAL, "content": "Working."});
    let mut poc = Poc::boot().await;
    let first = poc.call("hud_publish", publish.clone()).await;
    assert_eq!(
        first.body,
        json!({"ok": true, "reattached": false, "pending_input": 0})
    );
    assert_eq!(poc.hud.tile_count(), 1);

    poc.hud.viewer_dismiss_all_tiles();
    poc.settle().await;
    assert_eq!(poc.hud.tile_count(), 0, "the viewer's dismiss is immediate");

    let hold = poc
        .call_err("hud_hold", json!({"surface": PORTAL, "ttl_ms": 1_000}))
        .await;
    assert_eq!(hold, "NOT_HELD");

    // hud_hold dropped the stale holding; re-attach, dismiss again, and prove
    // hud_clear is a no-op success on a stale (still cached) token.
    let reattached = poc.call("hud_publish", publish.clone()).await;
    assert_eq!(
        reattached.body,
        json!({"ok": true, "reattached": true, "pending_input": 0})
    );
    assert_eq!(
        poc.hud.tile_count(),
        1,
        "publish re-attaches a fresh portal"
    );
    poc.hud.viewer_dismiss_all_tiles();
    poc.settle().await;
    let clear = poc.call("hud_clear", json!({"surface": PORTAL})).await;
    assert_eq!(clear.body, json!({"ok": true}));

    let again = poc.call("hud_publish", publish).await;
    assert_eq!(
        again.body,
        json!({"ok": true, "reattached": false, "pending_input": 0})
    );
    assert_eq!(
        poc.hud.tile_count(),
        1,
        "publish after clear attaches fresh"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_portal_abandoned_is_reclaimed() {
    let mut poc = Poc::boot().await;
    let attach = poc
        .call(
            "hud_publish",
            json!({"surface": PORTAL, "content": "Thinking."}),
        )
        .await;
    assert!(attach.model_tokens <= PORTAL_FLOW_BUDGET);
    assert_eq!(poc.hud.tile_count(), 1);

    // The agent goes silent: no publish, poll, or hold.
    poc.advance(PORTAL_DEGRADE_MS - 1).await;
    let live = poc.surface(PORTAL).await.expect("portal listed");
    assert_ne!(live["state"], "degraded", "{live}");

    poc.advance(1).await;
    let degraded = poc.surface(PORTAL).await.expect("portal listed");
    assert_eq!(degraded["state"], "degraded", "{degraded}");
    assert_eq!(poc.hud.tile_count(), 1, "degraded is still shown");

    poc.advance(PORTAL_RECLAIM_MS - PORTAL_DEGRADE_MS).await;
    assert_eq!(poc.hud.tile_count(), 0, "the runtime reclaimed the portal");
    assert_eq!(poc.surface(PORTAL).await, None);
}

// Spec: REQ-INV-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_zone_notification_ttl_disappears_unattended() {
    let mut poc = Poc::boot().await;
    let publish = poc
        .call(
            "hud_publish",
            json!({
                "surface": NOTIFICATION,
                "content": {"title": "Build", "body": "main is green"},
                "ttl_ms": 8_000,
            }),
        )
        .await;
    assert_eq!(publish.body, json!({"ok": true, "expires_in_ms": 8_000}));
    assert!(
        publish.model_tokens <= ZONE_PUBLISH_BUDGET,
        "zone publish took {} model-visible tokens (budget {ZONE_PUBLISH_BUDGET})",
        publish.model_tokens
    );
    let held = poc.surface(NOTIFICATION).await.expect("zone listed");
    assert_eq!(held["held"], true);
    assert_eq!(poc.shown(NOTIFICATION), 1);

    // Nobody calls again: the runtime alone takes it down at the TTL.
    poc.advance(7_999).await;
    assert_eq!(poc.shown(NOTIFICATION), 1);
    poc.advance(1).await;
    assert_eq!(poc.shown(NOTIFICATION), 0);
    let released = poc.surface(NOTIFICATION).await.expect("zone listed");
    assert_eq!(released.get("held"), None, "{released}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_zone_delay_ms_appears_on_schedule() {
    let mut poc = Poc::boot().await;
    let publish = poc
        .call(
            "hud_publish",
            json!({"surface": SUBTITLE, "content": "Standup in 2 minutes", "delay_ms": 2_000, "ttl_ms": 5_000}),
        )
        .await;
    // The expiry counts from presentation.
    assert_eq!(publish.body, json!({"ok": true, "expires_in_ms": 7_000}));
    assert!(publish.model_tokens <= ZONE_PUBLISH_BUDGET);

    // Arrival is not presentation (invariant 1).
    assert_eq!(poc.shown(SUBTITLE), 0);
    poc.advance(1_999).await;
    assert_eq!(poc.shown(SUBTITLE), 0);
    poc.advance(1).await;
    assert_eq!(poc.shown(SUBTITLE), 1);
    poc.advance(4_999).await;
    assert_eq!(poc.shown(SUBTITLE), 1);
    poc.advance(1).await;
    assert_eq!(poc.shown(SUBTITLE), 0);
}

/// R10.1 dead-man sequence against production.toml: push, push (rescheduling
/// past the first deadline), then keyed clear — no card ever presents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_dead_man_notification_push_push_clear_never_presents() {
    let mut poc = Poc::boot().await;
    let first = poc
        .call(
            "hud_publish",
            json!({
                "surface": NOTIFICATION,
                "key": "sess:stall",
                "content": {"body": "Stalled", "urgency": 2},
                "delay_ms": 5_000,
                "ttl_ms": 10_000,
            }),
        )
        .await;
    assert_eq!(first.body, json!({"ok": true, "expires_in_ms": 15_000}));
    assert_eq!(poc.shown(NOTIFICATION), 0);

    poc.advance(3_000).await;
    assert_eq!(poc.shown(NOTIFICATION), 0);

    let second = poc
        .call(
            "hud_publish",
            json!({
                "surface": NOTIFICATION,
                "key": "sess:stall",
                "content": {"body": "Stalled", "urgency": 2},
                "delay_ms": 5_000,
                "ttl_ms": 10_000,
            }),
        )
        .await;
    assert_eq!(second.body, json!({"ok": true, "expires_in_ms": 15_000}));

    // Past the first publish's 5s deadline, before the second's 8s deadline.
    poc.advance(3_000).await;
    assert_eq!(poc.shown(NOTIFICATION), 0);

    let cleared = poc
        .call(
            "hud_clear",
            json!({"surface": NOTIFICATION, "key": "sess:stall"}),
        )
        .await;
    assert_eq!(cleared.body, json!({"ok": true}));

    // Well past the second deadline: nothing presents and nothing stays held.
    poc.advance(10_000).await;
    assert_eq!(poc.shown(NOTIFICATION), 0);
    let surface = poc.surface(NOTIFICATION).await.expect("zone listed");
    assert_eq!(surface.get("held"), None, "{surface}");
}

/// hud-ljhku.5 R5.1: publish replies count the characters
/// the production renderer draws of each cut field, measured with the real
/// shaper at production tokens; that many characters, republished, are drawn
/// whole, and a reply where everything fits keeps today's bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_publish_reports_clipped_text_only_when_cut() {
    /// The single count in `clipped`, under `name`, below `len`.
    fn count(reply: &Value, name: &str, len: usize) -> usize {
        let clipped = reply["clipped"].as_object().expect("clipped object");
        assert_eq!(clipped.len(), 1, "{reply}");
        let n = clipped[name].as_u64().expect("count") as usize;
        assert!(n > 0 && n < len, "{reply}");
        n
    }
    fn prefix(text: &str, n: usize) -> String {
        text.chars().take(n).collect()
    }
    let mut poc = Poc::boot().await;
    let long = "The nightly migration finished but three shards reported \
        checksum drift that needs a manual look before tomorrow's deploy window";
    let body = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"key":"migration","content":{"title":"Migration","body":long}}),
        )
        .await;
    let n = count(&body.body, "body", long.chars().count());
    let again = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"key":"migration","content":{"title":"Migration","body":prefix(long, n)}}),
        )
        .await;
    assert!(again.body.get("clipped").is_none(), "{n}: {}", again.body);

    let go = "Deploy the release to every production region and every staging region right now, then page on-call";
    let label = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"content":{"body":"Deploy?","actions":[
                {"label":go,"callback_id":"go"},
                {"label":"Hold","callback_id":"hold"}]}}),
        )
        .await;
    let n = count(&label.body, "actions", go.chars().count());
    let again = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"content":{"body":"Deploy?","actions":[
                {"label":prefix(go, n),"callback_id":"go"},
                {"label":"Hold","callback_id":"hold"}]}}),
        )
        .await;
    assert!(again.body.get("clipped").is_none(), "{n}: {}", again.body);

    let fits = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"content":{"title":"Build","body":"All tests passed.","urgency":1}}),
        )
        .await;
    assert_eq!(fits.body, json!({"ok":true,"expires_in_ms":60000}));

    let stream = poc
        .call("hud_publish", json!({"surface":SUBTITLE,"content":long}))
        .await;
    assert!(stream.body.get("clipped").is_none(), "{}", stream.body);

    let reason = "x".repeat(150);
    let widget = poc
        .call(
            "hud_publish",
            json!({"surface":"widget:main-status","params":{"status":"online","label":"API","reason":reason}}),
        )
        .await;
    let n = count(&widget.body, "reason", 150);
    let again = poc
        .call(
            "hud_publish",
            json!({"surface":"widget:main-status","params":{"reason":prefix(&reason, n)}}),
        )
        .await;
    assert!(again.body.get("clipped").is_none(), "{n}: {}", again.body);
    let short = poc
        .call(
            "hud_publish",
            json!({"surface":"widget:main-status","params":{"label":"API","reason":"ok"}}),
        )
        .await;
    assert!(short.body.get("clipped").is_none(), "{}", short.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resident_notification_reply_uses_only_the_authenticated_unscoped_caller() {
    let mut poc = Poc::boot().await;
    let scope = poc.open_session_as(RESIDENT_PSK, "resident-scope").await;
    let mut resident = Resident::connect(poc.hud.grpc_addr(), "resident", RESIDENT_PSK)
        .await
        .expect("resident handshake");
    let published = resident
        .request(ClientPayload::Publish(wire::Publish {
            surface: NOTIFICATION.into(),
            key: "database".into(),
            content: Some(proto::ZoneContent {
                payload: Some(proto::zone_content::Payload::Notification(
                    proto::NotificationPayload {
                        text: "Which database?".into(),
                        actions: vec![proto::NotificationActionProto {
                            label: "Other…".into(),
                            reply: Some("answer-db".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                )),
            }),
            ..Default::default()
        }))
        .await;
    assert!(published.ok, "{published:?}");
    poc.settle().await;
    let (x, y) = poc
        .hud
        .notification_action_center("answer-db")
        .expect("resident reply action");
    poc.hud.click(x, y);
    poc.settle().await;
    poc.hud.type_text("use the staging DB");
    poc.hud.press_named_key("Enter");
    poc.settle().await;

    let empty = json!({"items":[],"remaining":0});
    let result = poc.call_as(RESIDENT_PSK, "hud_input", json!({})).await.body;
    let id = result["items"][0]["id"].clone();
    assert!(id.is_string(), "{result}");
    assert_eq!(
        result,
        json!({"items":[{"id":id,"s":NOTIFICATION,
        "action":"answer-db","text":"use the staging DB","key":"database"}],"remaining":0})
    );
    assert_eq!(poc.call("hud_input", json!({"ack":[id]})).await.body, empty);
    let (status, _, response) = poc
        .exchange_as(
            RESIDENT_PSK,
            "POST",
            Some(&scope),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"hud_input","arguments":{"ack":[id]}}}),
        )
        .await;
    assert_eq!(status, 200);
    let response: Value = serde_json::from_str(&response).unwrap();
    let scoped: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(scoped, empty);
    assert_eq!(
        poc.call_as(RESIDENT_PSK, "hud_input", json!({})).await.body,
        result
    );
    assert_eq!(
        poc.call_as(RESIDENT_PSK, "hud_input", json!({"ack":[id]}))
            .await
            .body,
        empty
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_notification_action_reaches_hud_input() {
    let mut poc = Poc::boot().await;
    let publish = poc
        .call(
            "hud_publish",
            json!({
                "surface": NOTIFICATION,
                "content": {
                    "title": "Deploy",
                    "body": "Ship v2?",
                    "actions": [
                        {"label": "Ship", "callback_id": "ship"},
                        {"label": "Hold", "callback_id": "hold"},
                    ],
                },
            }),
        )
        .await;
    assert!(publish.model_tokens <= ZONE_PUBLISH_BUDGET);

    let (x, y) = poc
        .hud
        .notification_action_center("ship")
        .expect("the Ship button is on screen");
    poc.hud.click(x, y);
    poc.settle().await;

    assert!(
        poc.hud.notification_action_center("ship").is_none(),
        "chosen exit is immediately noninteractive"
    );
    poc.hud.click(x, y);
    poc.settle().await;

    let poll = poc.call("hud_input", json!({})).await;
    let items = input_items(&poll);
    assert_eq!(items.len(), 1, "one action press: {}", poll.body);
    assert_eq!(items[0]["s"], NOTIFICATION);
    assert_eq!(items[0]["action"], "ship");
    let id = items[0]["id"].clone();
    let ack = poc.call("hud_input", json!({"ack": [id]})).await;
    assert_eq!(ack.body, json!({"items": [], "remaining": 0}));
    // Publish, poll, and ack fit the same per-stage budgets as the portal loop.
    assert!(publish.model_tokens + poll.model_tokens + ack.model_tokens <= PORTAL_FLOW_BUDGET);

    // Each callback is independently republished and clicked through the real
    // runtime, then polled/ACKed through authenticated MCP. The original Ship
    // transaction and its budget above remain intact.
    for callback in ["approve", "reject"] {
        let foreign = poc
            .call_as(
                RESIDENT_PSK,
                "hud_publish",
                json!({
                    "surface": NOTIFICATION,
                    "content": {"title": "Other", "body": "Unclicked",
                        "actions": [{"label": "Other", "callback_id": "foreign"}]},
                }),
            )
            .await;
        assert!(foreign.model_tokens <= ZONE_PUBLISH_BUDGET);
        let replaced = poc
            .call(
                "hud_publish",
                json!({
                    "surface": NOTIFICATION,
                    "content": {"title": "Old", "body": "Unclicked",
                        "actions": [{"label": "Old", "callback_id": "replaced"}]},
                }),
            )
            .await;
        assert!(replaced.model_tokens <= ZONE_PUBLISH_BUDGET);
        // Clear-and-republish is an actual holding replacement, not an edit to
        // a scene fixture. Clear affects this publisher only, leaving Other.
        poc.call("hud_clear", json!({"surface": NOTIFICATION}))
            .await;
        poc.advance(1).await;
        let publish = poc
            .call(
                "hud_publish",
                json!({
                    "surface": NOTIFICATION,
                    "content": {"title": "Deploy", "body": "Ship v2?",
                        "actions": [{"label": "Approve", "callback_id": "approve"},
                                    {"label": "Reject", "callback_id": "reject"},
                                    {"label": "Docs", "url": "https://example.com/poc"}]},
                }),
            )
            .await;
        assert!(publish.model_tokens <= ZONE_PUBLISH_BUDGET);
        // The card can arrive where the last click rested; a person waits out
        // the fresh-card press guard before pressing again.
        poc.advance(400).await;
        assert_eq!(
            poc.shown(NOTIFICATION),
            2,
            "foreign holding survives own replacement"
        );
        assert!(input_items(&poc.call("hud_input", json!({})).await).is_empty());
        assert!(input_items(&poc.call_as(RESIDENT_PSK, "hud_input", json!({})).await).is_empty());
        let (lx, ly) = poc
            .hud
            .notification_link_center("https://example.com/poc")
            .unwrap();
        poc.hud.click(lx, ly);
        poc.settle().await;
        assert!(
            poc.hud
                .notification_link_center("https://example.com/poc")
                .is_some()
        );
        assert!(input_items(&poc.call("hud_input", json!({})).await).is_empty());
        assert!(input_items(&poc.call_as(RESIDENT_PSK, "hud_input", json!({})).await).is_empty());
        let (x, y) = poc.hud.notification_action_center(callback).unwrap();
        poc.hud.click(x, y);
        poc.settle().await;
        let poll = poc.call("hud_input", json!({})).await;
        let items = input_items(&poll);
        assert_eq!(
            items.len(),
            1,
            "only the intentional {callback}: {}",
            poll.body
        );
        assert_eq!(items[0]["s"], NOTIFICATION);
        assert_eq!(items[0]["action"], callback);
        let id = items[0]["id"].clone();
        let foreign_poll = poc
            .call_as(RESIDENT_PSK, "hud_input", json!({"ack": [id.clone()]}))
            .await;
        assert!(
            input_items(&foreign_poll).is_empty(),
            "no foreign action or cross-owner ACK"
        );
        let repeated = poc.call("hud_input", json!({})).await;
        assert_eq!(
            input_items(&repeated),
            items,
            "same retained event and id until ACK"
        );
        let ack = poc.call("hud_input", json!({"ack": [id]})).await;
        assert_eq!(ack.body, json!({"items": [], "remaining": 0}));
        assert!(input_items(&poc.call("hud_input", json!({})).await).is_empty());
        assert!(publish.model_tokens + poll.model_tokens + ack.model_tokens <= PORTAL_FLOW_BUDGET);
        poc.call_as(RESIDENT_PSK, "hud_clear", json!({"surface": NOTIFICATION}))
            .await;
        let tokens = std::collections::HashMap::from([(
            "motion.exit.ms".to_string(),
            poc.hud
                .design_token("motion.exit.ms")
                .expect("resolved exit token"),
        )]);
        let exit_ms = tze_hud_config::tokens::resolve_motion_duration_ms(&tokens, "motion.exit.ms");
        poc.advance(u64::from(exit_ms) + 1).await;
        assert!(
            input_items(&poc.call("hud_input", json!({})).await).is_empty(),
            "chosen completion emits no human X"
        );
        assert_eq!(poc.shown(NOTIFICATION), 0);
    }

    // Additive keyed path leaves the original unkeyed budget fixture above intact.
    poc.call("hud_publish", json!({"surface":NOTIFICATION,"key":"question:session","ttl_ms":0,"content":{"body":"Keyed?","actions":[{"label":"Approve","callback_id":"keyed-approve"}]}})).await;
    let (x, y) = poc.hud.notification_action_center("keyed-approve").unwrap();
    poc.hud.click(x, y);
    poc.settle().await;
    poc.call("hud_publish", json!({"surface":NOTIFICATION,"key":"question:session","ttl_ms":0,"content":{"body":"Replacement"}})).await;
    poc.call(
        "hud_clear",
        json!({"surface":NOTIFICATION,"key":"question:session"}),
    )
    .await;
    let accepted = poc.call("hud_input", json!({})).await;
    let items = input_items(&accepted);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["key"], "question:session");
    assert_eq!(items[0]["action"], "keyed-approve");
    let repeated = poc.call("hud_input", json!({})).await;
    assert_eq!(input_items(&repeated), items);
    let ack = poc.call("hud_input", json!({"ack":[items[0]["id"]]})).await;
    assert!(input_items(&ack).is_empty());
    // A one-call ask crosses the same real HTTP/runtime click path without ACK.
    let args = json!({"surface":NOTIFICATION,"wait_ms":30000,"content":{"body":"Next?","actions":[
        {"label":"Ship","callback_id":"wa"},{"label":"Hold","callback_id":"wb"},
        {"label":"Skip","callback_id":"wc"},{"label":"Open","callback_id":"wd"}]}});
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"hud_publish","arguments":args}})
    .to_string();
    let waiting = post(poc.hud.mcp_addr(), CLAUDE_PSK, request);
    let mut clicked = false;
    let raw = poc
        .drive("one-call notification", waiting, |hud| {
            if !clicked && let Some((x, y)) = hud.notification_action_center("wc") {
                hud.click(x, y);
                hud.tick();
                clicked = true;
            }
        })
        .await;
    assert!(clicked, "response required an actual owner click");
    let response: Value = serde_json::from_str(&raw).unwrap();
    assert_ne!(response["result"]["isError"], true, "{raw}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    let answer: Value = serde_json::from_str(text).unwrap();
    assert_eq!(answer["action"], "wc");
    assert!(tokens(&format!("hud_publish{args}{text}")) <= 90);
    assert!(
        input_items(&poc.call("hud_input", json!({})).await).is_empty(),
        "consumed in the encoded reply"
    );
}

impl Poc {
    /// Turn the event loop until the server's send buffer to `agent` is full:
    /// the agent has stopped reading and its next reply blocks its handler.
    async fn wait_until_hung(&mut self, agent: &str) {
        // The notification only prompts inspection. A different session may
        // have filled its queue, or the transport may have made room since.
        tokio::time::timeout(WAIT, async {
            while !self.hud.session_backed_up(agent).await {
                self.hud.tick();
                self.hud.wait_for_wake().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{agent} never backed up within {WAIT:?}"));
    }

    /// Wait for this real HTTP request's authoritative, armed empty-queue wait
    /// before the owner starts ticking or sending hotkeys. The returned closure
    /// owns the observer without borrowing this fixture.
    async fn park_long_poll(&self) -> (tokio::task::JoinHandle<String>, impl Fn() -> bool + use<>) {
        let mut probe = self.hud.observe_input_wait("claude");
        let mut poll = tokio::spawn(post(
            self.hud.mcp_addr(),
            CLAUDE_PSK,
            json!({
                "jsonrpc": "2.0", "id": probe.request_id(), "method": "tools/call",
                "params": {"name": "hud_input", "arguments": {"wait_ms": 30_000}},
            })
            .to_string(),
        ));
        let armed = tokio::time::timeout(WAIT, async {
            tokio::select! {
                biased;
                joined = &mut poll => panic!("hud_input returned before its armed wait: {joined:?}"),
                waiting = probe.wait_until_waiting() => {
                    if !waiting {
                        let joined = (&mut poll).await;
                        panic!("hud_input closed before its armed wait: {joined:?}");
                    }
                }
            }
        }).await;
        if armed.is_err() {
            poll.abort();
            panic!("hud_input did not reach its armed wait within {WAIT:?}");
        }
        (poll, move || probe.is_waiting())
    }
}

/// docs/scope.md "Override": the human wins while an agent is hung. The agent
/// publishes to the status-bar zone, then sends requests it never reads replies
/// to until the server's send path is full (a few hundred ~2 KB replies). Safe
/// mode (the hotkey bridge) refuses MCP writes while preserving the unleased
/// publication, even with a `hud_input` long-poll parked. The owner's Clear
/// removes the publication without waiting on the agent.
// Spec: REQ-INV-003
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_override_safe_mode_wins_with_hung_grpc_agent() {
    let mut poc = Poc::boot().await;
    // A completed zero-wait HTTP request must never certify an armed long-poll.
    let mut zero = poc.hud.observe_input_wait("claude");
    let zero_request = json!({
        "jsonrpc":"2.0", "id":zero.request_id(), "method":"tools/call",
        "params":{"name":"hud_input", "arguments":{"wait_ms":0}},
    })
    .to_string();
    let raw = tokio::time::timeout(WAIT, async {
        let raw = post(poc.hud.mcp_addr(), CLAUDE_PSK, zero_request).await;
        assert!(!zero.is_waiting(), "zero-wait response: {raw}");
        assert!(
            !zero.wait_until_waiting().await,
            "zero-wait response: {raw}"
        );
        raw
    })
    .await
    .expect("zero-wait HTTP response and closed observer");
    let response: Value = serde_json::from_str(&raw).expect("zero-wait JSON-RPC response");
    assert_ne!(response["result"]["isError"], true, "{raw}");
    let input: Value = serde_json::from_str(
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("zero-wait tool result"),
    )
    .expect("zero-wait input");
    assert_eq!(input, json!({"items":[],"remaining":0}), "{raw}");

    let hung = HungAgent::connect(poc.hud.grpc_addr()).await;
    assert_eq!(poc.shown("zone:status-bar"), 1);
    let big_clear = || {
        ClientPayload::Clear(wire::Clear {
            key: String::new(),
            surface: format!("zone:{}", "z".repeat(2_000)),
        })
    };
    let flood = hung.keep_sending(big_clear);
    poc.wait_until_hung("resident").await;
    let (mut poll, poll_is_waiting) = poc.park_long_poll().await;
    if !poll_is_waiting() || poll.is_finished() {
        let joined = tokio::time::timeout(WAIT, &mut poll).await;
        panic!("hud_input left its armed wait before owner action: {joined:?}");
    }

    poc.hud.tray_command("pause");
    poc.wait_for("safe mode", |hud| hud.safe_mode_active())
        .await;
    assert_eq!(
        poc.shown("zone:status-bar"),
        1,
        "safe mode preserves the held publication"
    );
    let code = poc
        .call_err("hud_publish", json!({"surface": SUBTITLE, "content": "hi"}))
        .await;
    assert_eq!(code, "SAFE_MODE_ACTIVE");
    if !poll_is_waiting() || poll.is_finished() {
        let joined = tokio::time::timeout(WAIT, &mut poll).await;
        panic!("hud_input left its armed wait during owner action: {joined:?}");
    }
    assert!(poll_is_waiting(), "the server's input wait is still armed");
    assert!(!poll.is_finished(), "the long-poll is still parked");

    poc.hud.press_safe_mode_hotkey();
    poc.wait_for("safe mode off and panel closed", |hud| {
        !hud.safe_mode_active() && !hud.control_panel_open()
    })
    .await;
    assert_eq!(
        poc.hud.suspended_lease_count(),
        0,
        "safe-mode exit leaves no leases suspended"
    );

    // Both independent entry points work while winit is not being stepped.
    // The menu's explicit Resume also closes a panel opened by the pause chord.
    poc.hud.press_safe_mode_hotkey();
    poc.wait_for("chord pause with the same hung agent", |hud| {
        hud.safe_mode_active()
    })
    .await;
    poc.hud.tray_command("resume");
    poc.wait_for("tray resume and panel close", |hud| {
        !hud.safe_mode_active() && !hud.control_panel_open()
    })
    .await;

    // The owner's Clear does not depend on the hung response stream.
    poc.open_panel().await;
    poc.click("agents.manage:resident").await;
    poc.click_confirmed("agents.clear:resident", "Clear resident?")
        .await;
    poc.wait_for("the held publication clears", |hud| {
        hud.zone_publication_count("status-bar") == 0
    })
    .await;
    // Client abort closes its socket; it does not prove server dispatch cancellation.
    poll.abort();
    flood.abort();
}

/// The other order: the agent hangs while safe mode is on, by flooding writes
/// the runtime refuses with `SAFE_MODE_ACTIVE`. Refusing them must not hold
/// the shared state while it waits on the agent, or the human could never
/// leave safe mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_override_exit_safe_mode_with_agent_hung_during_it() {
    let mut poc = Poc::boot().await;
    let hung = HungAgent::connect(poc.hud.grpc_addr()).await;
    poc.hud.press_safe_mode_hotkey();
    poc.wait_for("safe mode", |hud| hud.safe_mode_active())
        .await;

    let write = || resident_publish("ignored");
    let flood = hung.keep_sending(write);
    poc.wait_until_hung("resident").await;

    poc.hud.press_safe_mode_hotkey();
    poc.wait_for("safe mode off and panel closed", |hud| {
        !hud.safe_mode_active() && !hud.control_panel_open()
    })
    .await;
    assert_eq!(
        poc.hud.suspended_lease_count(),
        0,
        "safe-mode exit leaves no leases suspended"
    );
    flood.abort();
}

/// CP-8 with a hung agent: the owner clears, then unpairs, a resident agent
/// that has stopped reading, from the control panel. Neither waits on it: its
/// zone publication clears at once, its session ends, its key stops working,
/// and the other agent's content and key are untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_override_clear_and_unpair_with_hung_grpc_agent() {
    let mut poc = Poc::boot_with_agents_file().await;
    poc.call(
        "hud_publish",
        json!({"surface": SUBTITLE, "content": "bystander"}),
    )
    .await;
    let hung = HungAgent::connect(poc.hud.grpc_addr()).await;
    assert_eq!(poc.shown("zone:status-bar"), 1);
    let flood = hung.keep_sending(|| {
        ClientPayload::Clear(wire::Clear {
            key: String::new(),
            surface: format!("zone:{}", "z".repeat(2_000)),
        })
    });
    poc.wait_until_hung("resident").await;

    poc.open_panel().await;
    poc.click("agents.manage:resident").await;
    poc.click_confirmed("agents.clear:resident", "Clear resident?")
        .await;
    poc.wait_for("the hung agent's publication goes", |hud| {
        hud.zone_publication_count("status-bar") == 0
    })
    .await;
    assert_eq!(poc.shown(SUBTITLE), 1, "the other agent's content stays");

    poc.click_confirmed("agents.unpair:resident", "Unpair resident?")
        .await;
    poc.wait_for("resident leaves the roster", |hud| {
        hud.control_panel_row("agents.manage:resident").is_none()
    })
    .await;
    assert_eq!(
        poc.hud.agent_sessions("resident").await,
        0,
        "its session ended"
    );
    assert_eq!(poc.paired(), ["claude"]);
    let refused = Resident::connect(poc.hud.grpc_addr(), "resident", RESIDENT_PSK).await;
    assert_eq!(
        refused.err().as_deref(),
        Some("AUTH_FAILED"),
        "its key stops working"
    );
    poc.call(
        "hud_publish",
        json!({"surface": SUBTITLE, "content": "still here"}),
    )
    .await;
    flood.abort();

    // Unpairing the last agent reopens pairing, so the HUD is never left
    // with no way in.
    assert!(!poc.hud.pairing_open());
    poc.click("agents.manage:claude").await;
    poc.click_confirmed("agents.unpair:claude", "Unpair claude?")
        .await;
    poc.wait_for("pairing reopens", |hud| hud.pairing_open())
        .await;
    assert!(poc.paired().is_empty());
}

/// CP-8 with responsive agents: Clear takes an MCP agent's portal and zone
/// content and the next publish reattaches; a connected gRPC agent is told
/// without waiting for a reply. Withdrawing a grant applies at once; adding one
/// asks first; the agent's next request honours both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_panel_clear_reattaches_and_grants_apply_to_the_next_request() {
    let mut poc = Poc::boot_with_agents_file().await;
    poc.call(
        "hud_publish",
        json!({"surface": PORTAL, "content": "Working."}),
    )
    .await;
    poc.call(
        "hud_publish",
        json!({"surface": SUBTITLE, "content": "hello"}),
    )
    .await;
    let mut agent = poc.resident().await;
    assert!(agent.publish("working").await.ok);
    assert_eq!(poc.hud.tile_count(), 1);
    assert_eq!(poc.shown("zone:status-bar"), 1);

    poc.open_panel().await;
    poc.click("agents.manage:claude").await;
    poc.click_confirmed("agents.clear:claude", "Clear claude?")
        .await;
    poc.wait_for("claude's portal goes", |hud| hud.tile_count() == 0)
        .await;
    assert_eq!(poc.shown(SUBTITLE), 0);
    let again = poc
        .call(
            "hud_publish",
            json!({"surface": PORTAL, "content": "Back."}),
        )
        .await;
    assert_eq!(again.body["reattached"], json!(true));

    poc.click("agents.manage:resident").await;
    poc.click_confirmed("agents.clear:resident", "Clear resident?")
        .await;
    poc.wait_for("resident content clears", |hud| {
        hud.zone_publication_count("status-bar") == 0
    })
    .await;

    let zones = "agents.grant.zones:claude";
    let toggle = |on: bool| {
        move |hud: &HeadlessEventLoopHarness| {
            hud.control_panel_row(zones)
                .is_some_and(|item| item.control == tze_hud_compositor::PanelControl::Toggle(on))
        }
    };
    let subtitle = json!({"surface": SUBTITLE, "content": "hi"});
    poc.click("agents.manage:claude").await;
    poc.click(zones).await;
    poc.wait_for("zones withdrawn at once", toggle(false)).await;
    assert_eq!(
        poc.call_err("hud_publish", subtitle.clone()).await,
        "NOT_ALLOWED"
    );

    poc.click_confirmed(zones, "Let claude use zones?").await;
    poc.wait_for("zones granted after the confirm", toggle(true))
        .await;
    poc.call("hud_publish", subtitle).await;
}

// External changes reach an open panel through its one-second refresh.
// Advance only that interval. Network I/O and hang guards use live time.
async fn refresh_panel() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
}

/// CP-8/CP-3: the roster follows agents as they connect, while the panel is
/// open, without moving keyboard focus.
#[tokio::test]
async fn poc_panel_roster_updates_live_without_moving_focus() {
    let mut poc = Poc::boot_with_agents_file().await;
    poc.open_panel().await;
    poc.click("agents.manage:claude").await;
    let row = "agents.manage:resident";
    let detail = move |hud: &HeadlessEventLoopHarness| {
        hud.control_panel_row(row).and_then(|item| item.detail)
    };
    poc.wait_for("resident listed idle", move |hud| {
        detail(hud).as_deref() == Some("Idle · holds nothing")
    })
    .await;
    let focus = Some(tze_hud_compositor::PanelFocus::Row(
        "agents.manage:claude".into(),
    ));
    let focused = focus.clone();
    poc.wait_for("the click focuses claude's row", move |hud| {
        hud.control_panel_focus() == focused
    })
    .await;

    let mut agent = poc.resident().await;
    assert!(agent.publish("working").await.ok);
    refresh_panel().await;
    poc.wait_for("resident shows as connected", move |hud| {
        detail(hud).as_deref() == Some("Connected · 1 zone")
    })
    .await;
    poc.wait_for("the header counts it", |hud| {
        hud.control_panel_state_line().as_deref()
            == Some("1 agent · 0 portals · 1 zone · 0 widgets")
    })
    .await;
    assert_eq!(poc.hud.control_panel_focus(), focus, "focus did not move");

    // A hand edit to agents.toml adds a row above the focused one, then
    // takes it away; the focus stays on claude's row throughout.
    let path = poc.agents_file.as_ref().expect("agents file").1.clone();
    let hand_edit = |change| tze_hud_config::agents_file::edit(&path, &change).expect("edit");
    hand_edit(tze_hud_config::AgentChange::Pair {
        agent: "aardvark".into(),
        record: tze_hud_config::AgentRecord {
            psk_sha256: tze_hud_config::agents_file::hash_psk_hex("aardvark-psk"),
            allow: vec!["zone:status-bar".into()],
            paired_at: None,
        },
    });
    let listed =
        |hud: &HeadlessEventLoopHarness| hud.control_panel_row("agents.manage:aardvark").is_some();
    refresh_panel().await;
    poc.wait_for("a hand-paired agent appears", listed).await;
    assert_eq!(poc.hud.control_panel_focus(), focus, "focus did not move");
    hand_edit(tze_hud_config::AgentChange::Unpair("aardvark".into()));
    refresh_panel().await;
    poc.wait_for("a hand-unpaired agent leaves", move |hud| !listed(hud))
        .await;
    assert_eq!(poc.hud.control_panel_focus(), focus, "focus did not move");
}

/// CP-13 end to end: Connect an agent shows a prompt with a fresh one-time
/// code; the owner names the agent and copies; an agent following the prompt
/// pairs with that code (and gets a key the prompt never held); the card says
/// so and the agent joins the roster. The pairing chord opens the card too.
#[tokio::test]
async fn poc_panel_connect_prompt_pairs_an_agent() {
    let mut poc = Poc::boot_with_agents_file().await;
    poc.open_panel().await;
    poc.click("agents.connect").await;
    poc.wait_for("Connect shows", |hud| hud.control_panel_connect().is_some())
        .await;
    assert!(poc.hud.pairing_open(), "a fresh code is open");
    let card = poc.hud.control_panel_connect().unwrap();
    let prompt = card.block.join("\n");
    let mcp = poc.hud.mcp_addr();
    assert!(
        prompt.contains(&format!("reachable ONLY from that PC itself, at {mcp}")),
        "{prompt}"
    );
    assert!(
        prompt.contains(r#""agent":"agent","code":"#),
        "a free default name: {prompt}"
    );

    poc.hud.panel_type("Laptop 2");
    poc.wait_for("the name is typed", |hud| {
        hud.control_panel_row("connect.name").is_some_and(|item| {
            item.control
                == tze_hud_compositor::PanelControl::Field {
                    text: "laptop-2".into(),
                    caret: Some(tze_hud_compositor::PanelCaret {
                        cursor: 8,
                        anchor: 8,
                    }),
                }
        })
    })
    .await;
    poc.hud.panel_press("Enter");
    poc.wait_for("the prompt is copied", |hud| hud.clipboard().len() == 1)
        .await;
    let copied = poc.hud.clipboard().remove(0);
    let code = copied
        .split(r#""code":""#)
        .nth(1)
        .and_then(|rest| rest.get(..6))
        .expect("the prompt carries the code")
        .to_owned();
    assert!(
        copied.contains(r#"{"agent":"laptop-2","code":""#),
        "{copied}"
    );
    let status = |hud: &HeadlessEventLoopHarness| {
        hud.control_panel_connect()
            .and_then(|card| card.status)
            .map(|(text, _)| text)
    };
    poc.wait_for("the card waits for the agent", move |hud| {
        status(hud).as_deref() == Some("Copied. Waiting for laptop-2 to pair…")
    })
    .await;

    // The agent follows the prompt.
    let reply = post_pair(mcp, &format!(r#"{{"agent":"laptop-2","code":"{code}"}}"#)).await;
    let reply: Value = serde_json::from_str(&reply).expect("pair reply");
    let psk = reply["psk"].as_str().expect("a key").to_owned();
    assert!(!copied.contains(&psk), "the prompt never holds a key");
    assert_eq!(reply["mcp"], json!(format!("http://{mcp}/mcp")));
    refresh_panel().await;
    poc.wait_for("the card says it paired", move |hud| {
        status(hud).as_deref() == Some("laptop-2 paired. It shows in Agents.")
    })
    .await;
    assert!(poc.paired().contains(&"laptop-2".to_owned()));
    assert!(!poc.hud.pairing_open(), "the code worked once");
    assert_eq!(
        poc.hud.control_panel_focus(),
        Some(tze_hud_compositor::PanelFocus::Row("connect.name".into())),
        "pairing does not move focus"
    );

    // Copying again, with the code spent, copies a fresh one.
    poc.hud.panel_press("Enter");
    poc.wait_for("the prompt is copied again", |hud| {
        hud.clipboard().len() == 2
    })
    .await;
    let again = poc.hud.clipboard().remove(1);
    assert!(!again.contains(&format!(r#""code":"{code}""#)), "{again}");
    assert!(poc.hud.pairing_open(), "the fresh code is live");
    // A Connect code cannot ask for admin.
    let refused = post_pair(mcp, r#"{"agent":"boss","code":"000000","admin":true}"#).await;
    assert!(refused.contains("NOT_ADMIN"), "{refused}");

    // Esc goes back to the sections, where the new agent is listed.
    poc.hud.panel_press("Escape");
    poc.wait_for("laptop-2 is in the roster", |hud| {
        hud.control_panel_row("agents.manage:laptop-2").is_some()
    })
    .await;
    poc.hud.panel_press("Escape");
    poc.wait_for("the panel closes", |hud| !hud.control_panel_open())
        .await;

    // The pairing chord opens the panel, agents running, at Connect.
    poc.hud
        .press_chord(tze_hud_scene::config::ChordRole::Pairing);
    poc.wait_for("the chord opens Connect", |hud| {
        hud.control_panel_connect().is_some()
    })
    .await;
    assert!(poc.hud.pairing_open());
    assert!(!poc.hud.safe_mode_active());

    // A fresh Connect card discards the previous local name draft, even
    // though the new card focuses the same row again.
    poc.hud.panel_type("discard-me");
    poc.wait_for("a local name draft exists", |hud| {
        hud.control_panel_row("connect.name").is_some_and(|item| {
            matches!(item.control, tze_hud_compositor::PanelControl::Field { ref text, .. } if text == "discard-me")
        })
    }).await;
    poc.hud
        .press_chord(tze_hud_scene::config::ChordRole::Pairing);
    poc.wait_for("fresh Connect drops its previous draft", |hud| {
        hud.control_panel_row("connect.name").is_some_and(|item| {
            matches!(item.control, tze_hud_compositor::PanelControl::Field { ref text, caret: Some(_) } if text == "agent")
        })
    }).await;
}

/// Layout (T11): a widget is moved by typing its box and its
/// content limit is chosen, both live in the scene and saved into its own
/// `[[tabs.widgets]]` entry with the owner's comments kept; a box off the
/// display is refused and changes nothing. Zone monitor choices
/// move the compositor's live target and save exact keys/comments, survive a
/// restart, refuse stale topology and report session-only save failures.
#[tokio::test]
async fn poc_panel_layout_moves_widgets_and_saves_their_entry() {
    use tze_hud_compositor::PanelControl;
    use tze_hud_scene::types::GeometryPolicy;
    let dir = tempfile::tempdir().expect("scratch dir");
    let config = dir.path().join("tze_hud.toml");
    let production = format!(
        "{PRODUCTION_CONFIG}\n# Zone routes kept by Layout edits\n[displays.\"DEL0002-LEFT\"]\nzones = [\"subtitle\", \"alert-banner\"] # Keep the other route\n"
    );
    std::fs::write(&config, &production).expect("config copy");
    let mut cfg = runtime_config();
    cfg.config_toml = Some(production.clone());
    cfg.config_file_path = Some(config.display().to_string());
    let mut poc = Poc::boot_from(cfg.clone(), None).await;
    let monitor = |name: &str, key: &str, x: f32, primary: bool| {
        (
            tze_hud_compositor::DisplayRect {
                name: name.into(),
                rect: tze_hud_scene::Rect::new(x, 0.0, 1920.0, 1080.0),
                primary,
            },
            key.to_owned(),
        )
    };
    let monitors = [
        monitor("MONITOR1", "DEL0001-PRIMARY", 0.0, true),
        monitor("MONITOR2", "DEL0002-LEFT", -1920.0, false),
        monitor("MONITOR3", "DEL0003-RIGHT", 1920.0, false),
    ];
    poc.hud.set_display_topology(monitors.to_vec());
    poc.open_panel().await;
    let saved = || std::fs::read_to_string(&config).expect("config");
    let row = "layout.main-gauge.geometry";

    poc.wait_for("the gauge's box shows", |hud| {
        hud.control_panel_row(row).is_some_and(|item| {
            matches!(item.control, PanelControl::Field { ref text, .. } if text == "1.25%, 40.83% · 10×18.33%")
        })
    })
    .await;
    poc.click(row).await;
    poc.hud.panel_type("95 10 10 10");
    poc.hud.panel_press("Enter");
    poc.wait_for("a box off the display is refused", |hud| {
        hud.control_panel_row(row)
            .and_then(|item| item.detail)
            .is_some_and(|d| d.contains("fit on the display"))
    })
    .await;
    assert_eq!(saved(), production, "nothing written");

    poc.hud.panel_type("4 8 18 12");
    poc.hud.panel_press("Enter");
    poc.wait_for("the gauge moves", |hud| {
        hud.widget_layout("main-gauge").is_some_and(|(g, _)| {
            g == Some(GeometryPolicy::Relative {
                x_pct: 0.04,
                y_pct: 0.08,
                width_pct: 0.18,
                height_pct: 0.12,
            })
        })
    })
    .await;
    poc.wait_for("and is saved", |_| saved().contains("x_pct      = 0.04"))
        .await;
    let out = saved();
    assert!(
        out.contains("# MCP widget_name: \"main-gauge\""),
        "comments kept"
    );
    let before: toml::Value = production.parse().unwrap();
    let after: toml::Value = out.parse().unwrap();
    let other_widgets = |config: &toml::Value| {
        config["tabs"][0]["widgets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|widget| widget["instance_id"].as_str() != Some("main-gauge"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        other_widgets(&before),
        other_widgets(&after),
        "other widgets untouched"
    );

    poc.click("layout.main-gauge.clear").await;
    poc.wait_for("clears after 5 s, live and saved", |hud| {
        hud.widget_layout("main-gauge")
            .is_some_and(|(_, ms)| ms == Some(5_000))
            && saved().contains("auto_clear_ms = 5000")
    })
    .await;

    // The actual panel event/task, main-thread pending drain and compositor
    // DisplayLayout move the zone without a restart or a fabricated renderer.
    let left = monitors[1].0.rect;
    let right = monitors[2].0.rect;
    assert_eq!(poc.hud.zone_display_placement("subtitle").0, Some(left));
    let assignment = |text: &str, zone: &str| {
        let raw = toml::from_str(text).expect("saved config parses");
        tze_hud_config::displays::zone_display_assignments(&raw)
            .get(zone)
            .cloned()
    };
    let zone_choice = |hud: &HeadlessEventLoopHarness, key: Option<&str>| {
        hud.control_panel_zone_row("subtitle").is_some_and(|item| {
            matches!(item.control, PanelControl::Choice(ref value) if match key {
                Some(key) => value.contains(key) && !value.contains("Unavailable"),
                None => value == "Primary (default)",
            })
        })
    };
    poc.hud.panel_type("subtitle");
    poc.wait_for("the zone's current monitor shows in search", |hud| {
        hud.control_panel_zone_row("subtitle").is_some_and(|item| {
            matches!(item.control, PanelControl::Choice(ref value) if value.contains("DEL0002-LEFT"))
        }) && hud.control_panel_row("layout.main-gauge.geometry").is_none()
    }).await;
    let zone_row = poc.hud.control_panel_zone_row("subtitle").unwrap().id;
    poc.click(&zone_row).await; // left → right
    poc.wait_for(
        "zone moves live and saves the exact right-hand key",
        |hud| {
            hud.zone_display_placement("subtitle").0 == Some(right)
                && assignment(&saved(), "subtitle").as_deref() == Some("DEL0003-RIGHT")
                && zone_choice(hud, Some("DEL0003-RIGHT"))
        },
    )
    .await;
    assert_eq!(
        assignment(&saved(), "alert-banner").as_deref(),
        Some("DEL0002-LEFT")
    );
    assert!(saved().contains("# Zone routes kept by Layout edits"));
    assert!(saved().contains("# Keep the other route"));
    let generation = poc.hud.zone_display_placement("subtitle").1;
    for _ in 0..10 {
        poc.hud.tick();
    }
    assert_eq!(
        poc.hud.zone_display_placement("subtitle").1,
        generation,
        "one edit is consumed once"
    );

    poc.hud.panel_press("ArrowRight"); // right → default primary, keyboard path
    poc.wait_for(
        "primary default removes the binding live and on disk",
        |hud| {
            hud.zone_display_placement("subtitle").0.is_none()
                && assignment(&saved(), "subtitle").is_none()
                && zone_choice(hud, None)
        },
    )
    .await;
    poc.click(&zone_row).await; // default → named physical primary
    poc.wait_for("physical primary is distinct from the default", |hud| {
        hud.zone_display_placement("subtitle").0.is_none()
            && assignment(&saved(), "subtitle").as_deref() == Some("DEL0001-PRIMARY")
            && zone_choice(hud, Some("DEL0001-PRIMARY"))
    })
    .await;
    poc.click(&zone_row).await; // primary → left
    poc.wait_for("left is selected again", |hud| {
        hud.zone_display_placement("subtitle").0 == Some(left)
            && assignment(&saved(), "subtitle").as_deref() == Some("DEL0002-LEFT")
            && zone_choice(hud, Some("DEL0002-LEFT"))
    })
    .await;

    // An edit sent from the old topology cannot redirect its option index
    // after unplug; an unavailable saved binding remains visible and unchanged.
    let before_unplug = saved();
    poc.hud
        .set_display_topology(vec![monitors[0].clone(), monitors[2].clone()]);
    poc.hud.control_panel_click(&zone_row);
    poc.wait_for("unplugged assignment stays visible as unavailable", |hud| {
        hud.control_panel_zone_row("subtitle").is_some_and(|item| {
            item.id != zone_row && matches!(item.control, PanelControl::Choice(ref value) if value == "Unavailable · DEL0002-LEFT")
        })
    }).await;
    assert_eq!(
        saved(),
        before_unplug,
        "stale row never writes a different monitor"
    );
    assert!(poc.hud.zone_display_placement("subtitle").0.is_none());
    poc.hud.set_display_topology(monitors.to_vec());
    refresh_panel().await;
    poc.wait_for("replug restores the saved physical target", |hud| {
        hud.zone_display_placement("subtitle").0 == Some(left)
            && hud.control_panel_zone_row("subtitle").is_some_and(|item| {
                matches!(item.control, PanelControl::Choice(ref value) if value.contains("DEL0002-LEFT") && !value.contains("Unavailable"))
            })
    }).await;

    // Save failure does not undo live placement, and is explicit in the row.
    let original_permissions = std::fs::metadata(&config).unwrap().permissions();
    let mut readonly = original_permissions.clone();
    readonly.set_readonly(true);
    std::fs::set_permissions(&config, readonly).unwrap();
    let zone_row = poc.hud.control_panel_zone_row("subtitle").unwrap().id;
    poc.click(&zone_row).await;
    poc.wait_for(
        "read-only save leaves the zone live with an honest error",
        |hud| {
            hud.zone_display_placement("subtitle").0 == Some(right)
                && hud
                    .control_panel_zone_row("subtitle")
                    .and_then(|item| item.detail)
                    .is_some_and(|detail| {
                        detail.contains("not saved")
                            && detail.contains(&config.display().to_string())
                    })
        },
    )
    .await;
    assert_eq!(saved(), before_unplug, "read-only file untouched");
    std::fs::set_permissions(&config, original_permissions).unwrap();
    poc.click(&zone_row).await; // right → default, then named primary → left → right
    poc.wait_for("default saved after permissions restored", |hud| {
        assignment(&saved(), "subtitle").is_none() && zone_choice(hud, None)
    })
    .await;
    for key in ["DEL0001-PRIMARY", "DEL0002-LEFT", "DEL0003-RIGHT"] {
        poc.click(&zone_row).await;
        poc.wait_for("new choice saves after a failure", |hud| {
            assignment(&saved(), "subtitle").as_deref() == Some(key) && zone_choice(hud, Some(key))
        })
        .await;
    }
    drop(poc);
    cfg.config_toml = Some(saved());
    let mut restarted = Poc::boot_from(cfg, None).await;
    restarted.hud.set_display_topology(monitors.to_vec());
    assert_eq!(
        restarted.hud.zone_display_placement("subtitle").0,
        Some(right),
        "restart keeps saved placement"
    );
    assert_eq!(
        restarted.hud.zone_display_placement("alert-banner").0,
        Some(left)
    );
    drop(restarted);

    // Overlay availability must never change a base alias's hardware
    // ambiguity. Drive the real adoption/resolver/publisher before reading
    // actual panel rows and compositor placement (review P2 ).
    let alias = "DEL41A2-SAME";
    let a = "DEL41A2-SAME@PORT-A";
    let b = "DEL41A2-SAME@PORT-B";
    let primary = "DEL0001-PRIMARY";
    for (case, hardware, secondary_overlays, expected) in [
        (
            "duplicate hardware with only primary overlaid",
            vec![
                monitor("MONITOR1", a, 0.0, true),
                monitor("MONITOR2", b, 1920.0, false),
            ],
            vec![],
            None,
        ),
        (
            "duplicate hardware with one missing secondary overlay",
            vec![
                monitor("MONITOR1", primary, 0.0, true),
                monitor("MONITOR2", a, -1920.0, false),
                monitor("MONITOR3", b, 1920.0, false),
            ],
            vec!["MONITOR2"],
            None,
        ),
        (
            "unique base alias resolves to its available secondary",
            vec![
                monitor("MONITOR1", primary, 0.0, true),
                monitor("MONITOR2", a, -1920.0, false),
            ],
            vec!["MONITOR2"],
            Some(left),
        ),
    ] {
        let production = format!(
            "{PRODUCTION_CONFIG}\n[displays.\"{alias}\"]\nzones = [\"subtitle\"] # Keep raw alias\n"
        );
        std::fs::write(&config, &production).unwrap();
        let mut cfg = runtime_config();
        cfg.config_toml = Some(production.clone());
        cfg.config_file_path = Some(config.display().to_string());
        let mut poc = Poc::boot_from(cfg, None).await;
        poc.hud.set_display_topology(hardware);
        poc.hud.retain_display_overlays(&secondary_overlays);
        poc.open_panel().await;
        poc.wait_for(case, |hud| hud.control_panel_zone_row("subtitle").is_some())
            .await;
        assert_eq!(
            poc.hud.zone_display_placement("subtitle").0,
            expected,
            "{case}: authoritative rendering"
        );
        let row = poc.hud.control_panel_zone_row("subtitle").unwrap();
        let PanelControl::Choice(label) = row.control else {
            panic!("zone choice")
        };
        if expected.is_none() {
            assert_eq!(
                label,
                format!("Unavailable · {alias}"),
                "{case}: row agrees with all-connected resolution"
            );
        } else {
            assert!(
                label.contains(a) && !label.contains("Unavailable"),
                "{case}: {label}"
            );
        }
        assert_eq!(
            saved(),
            production,
            "discovery never rewrites a saved alias"
        );
        if secondary_overlays.is_empty() || expected.is_some() {
            continue;
        }
        // Only live overlays are selectable. The exact qualified A key is
        // saved and placed; absent-overlay B never appears in the cycle.
        for (key, placement) in [
            (None, None),
            (Some(primary), None),
            (Some(a), Some(left)),
            (None, None),
        ] {
            poc.click(&row.id).await;
            poc.wait_for("only available overlays are chosen and saved", |hud| {
                zone_choice(hud, key)
                    && assignment(&saved(), "subtitle").as_deref() == key
                    && hud.zone_display_placement("subtitle").0 == placement
            })
            .await;
            assert_ne!(assignment(&saved(), "subtitle").as_deref(), Some(b));
        }
    }
}

/// Appearance (T11 CP-5): the theme and any token change the
/// tokens the HUD draws with on its next turn and are saved to
/// `[design_tokens]` with the owner's comments kept; a token takes only a
/// value of its kind; Reset all overrides removes every override, even one
/// that hides text; a read-only config keeps the change for the session and
/// says why; a restart keeps what was saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_panel_appearance_restyles_live_and_saves() {
    use tze_hud_config::themes::resolve_config_tokens;
    let dir = tempfile::tempdir().expect("scratch dir");
    let config = dir.path().join("tze_hud.toml");
    // A portal color override (not a canonical token): Reset all removes it
    // too.
    let production = PRODUCTION_CONFIG.replace(
        "theme = \"tonal-glass\"\n",
        "theme = \"tonal-glass\"\n\"portal.header.text_color\" = \"#00000000\"\n",
    );
    assert_ne!(production, PRODUCTION_CONFIG);
    std::fs::write(&config, &production).expect("config copy");
    let mut cfg = runtime_config();
    cfg.config_toml = Some(production.clone());
    cfg.config_file_path = Some(config.display().to_string());
    let mut poc = Poc::boot_from(cfg.clone(), None).await;
    poc.open_panel().await;
    let saved = || std::fs::read_to_string(&config).expect("config");
    poc.wait_for("the portal override is listed", |hud| {
        hud.control_panel_row("tokens.portal.header.text_color")
            .is_some()
    })
    .await;
    let theme = |name: &str| resolve_config_tokens(&[("theme".to_owned(), name.to_owned())].into());
    let key = "color.alert.container";
    assert_ne!(theme("tonal-glass")[key], theme("classic")[key]);

    // A key previews the next theme (tonal-glass → classic) without
    // saving it; Enter keeps it.
    poc.hud.panel_type("theme");
    poc.wait_for("the theme row has focus", |hud| {
        hud.control_panel_focus()
            == Some(tze_hud_compositor::PanelFocus::Row(
                "appearance.theme".into(),
            ))
    })
    .await;
    poc.hud.panel_press("ArrowRight");
    poc.wait_for("the HUD previews classic", |hud| {
        hud.design_token(key).as_deref() == Some(theme("classic")[key].as_str())
    })
    .await;
    assert!(
        !saved().contains("theme = \"classic\""),
        "a preview saves nothing"
    );
    poc.hud.panel_press("Enter");
    poc.wait_for("classic is kept and saved", |_| {
        saved().contains("theme = \"classic\"")
    })
    .await;
    // Leaving a preview (Esc clears the search, which moves focus) puts
    // the kept theme back.
    poc.hud.panel_press("ArrowRight");
    poc.wait_for("the next theme previews", |hud| {
        hud.design_token(key).as_deref() != Some(theme("classic")[key].as_str())
    })
    .await;
    poc.hud.panel_press("Escape");
    poc.wait_for("back to classic, still saved", |hud| {
        hud.design_token(key).as_deref() == Some(theme("classic")[key].as_str())
            && saved().contains("theme = \"classic\"")
    })
    .await;
    assert!(
        saved().contains("# Keep overrides for deployment-specific"),
        "comments kept"
    );

    // Non-overridden tokens sit under the closed "Other tokens" disclosure.
    poc.click("tokens.all").await;
    let token = "tokens.color.on_surface";
    poc.click(token).await;
    poc.hud.panel_type("blue");
    poc.hud.panel_press("Enter");
    poc.wait_for("a word is not a color", |hud| {
        hud.control_panel_row(token)
            .and_then(|item| item.detail)
            .is_some_and(|d| d.contains("#RRGGBB"))
    })
    .await;
    // Transparent text: the panel keeps its own text legible.
    poc.hud.panel_type("#00000000");
    poc.hud.panel_press("Enter");
    poc.wait_for("the override applies and is saved", |hud| {
        hud.design_token("color.on_surface").as_deref() == Some("#00000000")
            && saved().contains("\"color.on_surface\" = \"#00000000\"")
    })
    .await;

    poc.click_confirmed("tokens.reset_all", "Reset ").await;
    poc.wait_for("every override is gone, the theme stays", |hud| {
        hud.design_token("color.on_surface") == theme("classic").get("color.on_surface").cloned()
            && !saved().contains("\"color.on_surface\"")
            && !saved().contains("portal.header.text_color")
            && saved().contains("theme = \"classic\"")
    })
    .await;

    // A read-only config: the change applies for the session and says why.
    let mut perms = std::fs::metadata(&config).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&config, perms).unwrap();
    poc.click("appearance.font.mono").await;
    poc.hud.panel_type("Consolas");
    poc.hud.panel_press("Enter");
    poc.wait_for("live, not saved, with the reason and path", |hud| {
        hud.design_token("font.mono").as_deref() == Some("Consolas")
            && hud
                .control_panel_row("appearance.font.mono")
                .and_then(|item| item.detail)
                .is_some_and(|d| {
                    d.contains("not saved") && d.contains(&config.display().to_string())
                })
    })
    .await;
    assert!(!saved().contains("Consolas"));
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = std::fs::metadata(&config).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&config, perms).unwrap();
    }
    drop(poc);

    // A restart reads what was saved.
    let mut cfg = cfg;
    cfg.config_toml = Some(saved());
    let poc = Poc::boot_from(cfg, None).await;
    assert_eq!(
        poc.hud.design_token(key).as_deref(),
        Some(theme("classic")[key].as_str())
    );
}

/// Chords (T11 CP-10): a chord is typed in place, registered at once (the
/// harness records Windows' registrar) and saved to `[runtime]`; a chord
/// another role has is refused before Windows is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_panel_chords_rebind_live_and_save() {
    use tze_hud_compositor::PanelControl;
    let dir = tempfile::tempdir().expect("scratch dir");
    let config = dir.path().join("tze_hud.toml");
    std::fs::write(&config, PRODUCTION_CONFIG).expect("config copy");
    let mut cfg = runtime_config();
    cfg.config_file_path = Some(config.display().to_string());
    let mut poc = Poc::boot_from(cfg, None).await;
    poc.open_panel().await;
    let saved = || std::fs::read_to_string(&config).expect("config");
    let row = "input.panel_chord";

    poc.click(row).await;
    poc.hud.panel_type("Ctrl+Shift+F12");
    poc.hud.panel_press("Enter");
    poc.wait_for("a chord in use is refused", |hud| {
        hud.control_panel_row(row)
            .and_then(|item| item.detail)
            .is_some_and(|d| d == "Ctrl+Shift+F12 is already the pause chord")
    })
    .await;
    assert!(poc.hud.panel_effects().is_empty(), "Windows was not asked");

    poc.hud.panel_type("ctrl+alt+f9");
    poc.hud.panel_press("Enter");
    poc.wait_for("the new chord is in and saved", |hud| {
        hud.control_panel_row(row).is_some_and(|item| {
            matches!(item.control, PanelControl::Field { ref text, .. } if text == "Ctrl+Alt+F9")
        }) && saved().contains("panel_hotkey = \"Ctrl+Alt+F9\"")
    })
    .await;
    assert_eq!(poc.hud.panel_effects(), ["rebind Panel Ctrl+Alt+F9"]);
    assert!(saved().contains("# Open the control panel with agents running."));
}

/// CP-7 and CP-10 verify live saves preserve comments, read-only rows name
/// their flag, staged ports count toward restart, and a failed restart leaves
/// the HUD running with a reason. The harness records System's OS effects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_panel_runtime_rows_apply_save_and_stage_a_restart() {
    use tze_hud_compositor::PanelControl;
    use tze_hud_runtime::launch::Source;
    let dir = tempfile::tempdir().expect("scratch dir");
    // Exercise the shortened label even with a short host temp path.
    let app = dir.path().join("long-hud-test-profile").join("panel");
    std::fs::create_dir_all(&app).expect("in-place app directory");
    let config = app.join("tze_hud.toml");
    std::fs::write(&config, PRODUCTION_CONFIG).expect("config copy");
    let mut cfg = runtime_config();
    cfg.config_file_path = Some(config.display().to_string());
    cfg.debug_zones = true;
    cfg.sources.debug_zones = Source::Flag("--debug-zones");
    let mut poc = Poc::boot_from(cfg, None).await;
    poc.open_panel().await;
    let saved = || std::fs::read_to_string(&config).expect("config");
    // A key the config sets (not a commented example).
    let sets = |key: &str| saved().lines().any(|l| l.trim_start().starts_with(key));

    // Both production server bridges share the panel's live omission default.
    let accepted_at = poc.clock.now_us();
    let question = json!({"body":"Continue?", "actions":[{"label":"Yes", "callback_id":"yes"}]});
    for (key, delay) in [("active-old", 0), ("scheduled-old", 5000)] {
        let result = poc
            .call(
                "hud_publish",
                json!({"surface":NOTIFICATION,"content":question,"key":key,"delay_ms":delay}),
            )
            .await;
        assert_eq!(result.body["expires_in_ms"], 60_000 + delay);
    }
    let mut resident = poc.resident().await;
    let grpc_question = |key: &str, present_at_us| wire::Publish {
        surface: NOTIFICATION.into(),
        key: key.into(),
        present_at_us,
        content: Some(proto::ZoneContent {
            payload: Some(proto::zone_content::Payload::Notification(
                proto::NotificationPayload {
                    text: "Continue?".into(),
                    actions: vec![proto::NotificationActionProto {
                        copy: None,
                        reply: None,
                        label: "Yes".into(),
                        callback_id: "yes".into(),
                        url: String::new(),
                    }],
                    ..Default::default()
                },
            )),
        }),
        ..Default::default()
    };
    let shown_at = poc.clock.now_us() + 5_000_000;
    for (key, present_at) in [("grpc-active-old", 0), ("grpc-scheduled-old", shown_at)] {
        assert!(
            resident
                .request(ClientPayload::Publish(grpc_question(key, present_at)))
                .await
                .ok
        );
    }
    poc.hud.panel_type("question");
    poc.wait_for("search finds and focuses the question window", |hud| {
        hud.control_panel_focus()
            == Some(tze_hud_compositor::PanelFocus::Row(
                "agents.answer_window".into(),
            ))
    })
    .await;
    poc.hud.panel_press("ArrowRight");
    poc.wait_for("the answer window saves and shows its source", |hud| {
        saved().contains("answer_window_ms = 120000")
            && hud
                .control_panel_row("agents.answer_window")
                .is_some_and(|item| {
                    item.detail
                        .as_deref()
                        .is_some_and(|text| text.ends_with(" · Saved to config"))
                })
    })
    .await;
    for psk in [CLAUDE_PSK, RESIDENT_PSK] {
        let surfaces = poc.call_as(psk, "hud_surfaces", json!({})).await;
        let held = surfaces.body["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["s"] == NOTIFICATION)
            .unwrap();
        assert_eq!(
            held["expires_in_ms"], 65_000,
            "accepted active and scheduled deadlines remain frozen"
        );
    }
    // Check each stored deadline, rather than only the maximum exposed by
    // discovery: one retimed active card must not hide behind a scheduled one.
    for namespace in ["claude", "resident"] {
        assert_eq!(
            poc.hud
                .zone_publication_deadlines("notification-area", namespace),
            [
                Some(accepted_at + 60_000_000),
                Some(accepted_at + 65_000_000)
            ],
            "{namespace}'s active and scheduled deadlines remain unchanged"
        );
    }
    let result = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"content":question,"key":"new"}),
        )
        .await;
    assert_eq!(result.body["expires_in_ms"], 120_000);
    assert!(
        resident
            .request(ClientPayload::Publish(grpc_question("grpc-new", 0)))
            .await
            .ok
    );
    let surfaces = poc.call_as(RESIDENT_PSK, "hud_surfaces", json!({})).await;
    let held = surfaces.body["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["s"] == NOTIFICATION)
        .unwrap();
    assert_eq!(
        held["expires_in_ms"], 120_000,
        "gRPC sees the same panel change"
    );
    for namespace in ["claude", "resident"] {
        assert_eq!(
            poc.hud
                .zone_publication_deadlines("notification-area", namespace),
            [
                Some(accepted_at + 60_000_000),
                Some(accepted_at + 65_000_000),
                Some(accepted_at + 120_000_000),
            ]
        );
    }
    // Race the next save with admission. Either complete value is coherent.
    poc.hud.panel_press("ArrowRight");
    let result = poc
        .call(
            "hud_publish",
            json!({"surface":NOTIFICATION,"content":question,"key":"racing"}),
        )
        .await;
    let lifetime = result.body["expires_in_ms"].as_u64().unwrap();
    assert!([120_000, 300_000].contains(&lifetime));
    let surfaces = poc.call("hud_surfaces", json!({})).await;
    let held = surfaces.body["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["s"] == NOTIFICATION)
        .unwrap();
    assert_eq!(
        held["expires_in_ms"], lifetime,
        "the admitted expiry and reply use one snapshot"
    );
    poc.wait_for("the last answer window save completes", |_| {
        saved().contains("answer_window_ms = 300000")
    })
    .await;
    // Delete deliberately does not reset search results. Leave search, then
    // pick the row with the pointer before using its keyboard Reset.
    poc.hud.panel_press("Escape");
    poc.wait_for("search is cleared", |hud| {
        hud.control_panel_row("diagnostics.fps").is_some()
    })
    .await;
    poc.click("agents.answer_window").await;
    poc.wait_for(
        "the pointer choice saves and focuses the answer window",
        |hud| {
            saved().contains("answer_window_ms = 15000")
                && hud.control_panel_focus()
                    == Some(tze_hud_compositor::PanelFocus::Row(
                        "agents.answer_window".into(),
                    ))
                && hud.control_panel_row("agents.answer_window").is_some_and(
                    |item| matches!(item.control, PanelControl::Choice(ref text) if text == "15 s"),
                )
        },
    )
    .await;
    poc.hud.panel_press("Delete");
    poc.wait_for(
        "Reset removes the override and restores the default",
        |hud| {
            !sets("answer_window_ms")
                && hud
                    .control_panel_row("agents.answer_window")
                    .is_some_and(|item| {
                        !item.reset
                            && item
                                .detail
                                .as_deref()
                                .is_some_and(|text| text.ends_with(" · Default"))
                            && matches!(item.control, PanelControl::Choice(ref text) if text == "1 min")
                    })
        },
    )
    .await;

    // Pinned by a flag: read-only, naming it.
    poc.wait_for("zone outlines row", |hud| {
        hud.control_panel_row("diagnostics.zone_outlines")
            .is_some_and(|item| {
                item.detail.as_deref() == Some("Set by --debug-zones")
                    && matches!(item.control, PanelControl::ReadOnly { ref text, .. } if text == "On")
            })
    })
    .await;

    // Live: the cap moves to the next choice now and is saved.
    poc.click("diagnostics.fps").await;
    // Applied live first, then saved.
    poc.wait_for("fps 90 applies and is saved", |hud| {
        hud.live_settings().0 == 90 && saved().contains("\nfps = 90")
    })
    .await;
    assert!(
        saved().starts_with(&PRODUCTION_CONFIG[..PRODUCTION_CONFIG.find("[runtime]").unwrap()]),
        "the owner's header survives"
    );
    assert!(saved().contains("# Global chords (work while the overlay is unfocused"));

    // A port: typed, refused when invalid, then saved and staged.
    poc.click("network.grpc_port").await;
    poc.hud.panel_type("99999");
    poc.hud.panel_press("Enter");
    poc.wait_for("the bad port is refused", |hud| {
        hud.control_panel_row("network.grpc_port")
            .and_then(|item| item.detail)
            .is_some_and(|d| d.starts_with("Type a port"))
    })
    .await;
    assert!(!sets("grpc_port"));
    poc.hud.panel_type("50061");
    poc.hud.panel_press("Enter");
    poc.wait_for("the port is staged", |hud| {
        hud.control_panel_row("network.grpc_port").is_some_and(|item| {
            item.badge.as_ref().is_some_and(|b| b.text == "Restart to apply")
                && matches!(item.control, PanelControl::Field { ref text, .. } if text == "50061")
        })
    })
    .await;
    assert!(saved().contains("grpc_port = 50061"), "{}", saved());
    poc.wait_for("restart counts it", |hud| {
        hud.control_panel_row("system.restart").is_some_and(|item| {
            item.detail.as_deref() == Some("Applies 1 change · agent content clears")
                && item.badge.as_ref().is_some_and(|b| b.text == "gRPC port")
        })
    })
    .await;
    poc.wait_for("the header says a restart is pending", |hud| {
        hud.control_panel_state_line()
            .is_some_and(|line| line.contains("restart pending"))
    })
    .await;

    // Restart: confirmed; the new instance never starts, so this one stays
    // up and the row says why.
    poc.click_confirmed("system.restart", "Restart the HUD now?")
        .await;
    poc.wait_for("the failed restart shows", |hud| {
        hud.control_panel_row("system.restart")
            .and_then(|item| item.detail)
            .is_some_and(|d| d.starts_with("Last restart failed:"))
    })
    .await;
    assert!(poc.hud.control_panel_open(), "this instance stays up");

    // System's OS effects.
    poc.wait_for("autostart is read", |hud| {
        hud.control_panel_row("system.autostart")
            .is_some_and(|item| item.control == PanelControl::Toggle(false))
    })
    .await;
    poc.click("system.autostart").await;
    poc.wait_for("autostart turns on", |hud| {
        hud.control_panel_row("system.autostart")
            .is_some_and(|item| item.control == PanelControl::Toggle(true))
    })
    .await;
    poc.click("system.open_config").await;
    poc.click("system.open_logs").await;
    poc.wait_for("the openers ran", |hud| hud.panel_effects().len() == 3)
        .await;
    let effects = poc.hud.panel_effects();
    assert_eq!(effects[0], "autostart true");
    assert_eq!(effects[1], format!("open {}", config.display()));
    let logs = app.join("logs");
    assert_eq!(effects[2], format!("open {}", logs.display()));
    assert!(logs.is_dir());
    let row = poc.hud.control_panel_row("system.open_logs").unwrap();
    let sep = std::path::MAIN_SEPARATOR;
    assert_eq!(row.detail.unwrap(), format!("…{sep}panel{sep}logs"));
}

/// A responsive agent is told what the human did (docs/api.md): safe mode
/// arrives as `SessionSuspended` and writes are refused with `SAFE_MODE_ACTIVE`
/// until `SessionResumed`; the owner can Clear without waiting for the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_override_notifies_the_agent() {
    let mut poc = Poc::boot().await;
    let mut agent = poc.resident().await;
    assert!(agent.publish("working").await.ok);

    poc.hud.press_safe_mode_hotkey();
    match next_message(&mut agent.stream).await.payload {
        Some(ServerPayload::SessionSuspended(_)) => {}
        other => panic!("expected SessionSuspended, got {other:?}"),
    }
    let refused = agent.publish("ignored").await;
    assert_eq!(refused.code, "SAFE_MODE_ACTIVE");

    poc.hud.press_safe_mode_hotkey();
    match next_message(&mut agent.stream).await.payload {
        Some(ServerPayload::SessionResumed(_)) => {}
        other => panic!("expected SessionResumed, got {other:?}"),
    }
    assert!(agent.publish("back").await.ok);

    poc.open_panel().await;
    poc.click("agents.manage:resident").await;
    poc.click_confirmed("agents.clear:resident", "Clear resident?")
        .await;
    poc.wait_for("resident content clears", |hud| {
        hud.zone_publication_count("status-bar") == 0
    })
    .await;
    assert!(
        agent.publish("again").await.ok,
        "Clear leaves the session usable"
    );
}

///: agents never learn the panel is open or what the owner hid. Every
/// agent-visible answer (discovery, zone, widget and portal publishes, a
/// resident tile claim's reply, and no unsolicited stream message before
/// it) reads the same with the panel closed, open, with each surface class
/// hidden, and with Hide all. The one owner-approved exception is the
/// portal's native `unread` count (owner decision 2026-11-22, see
/// docs/invariants.md §3): output the viewer frame never reached stays
/// unread, so the comparison leaves that one field out.
// Spec: REQ-INV-010
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_agents_see_the_same_with_the_panel_open_or_content_hidden() {
    use tze_hud_compositor::PanelControl;

    let mut poc = Poc::boot_with_agents_file().await;
    let publishes = [
        json!({"surface": PORTAL, "content": "Working."}),
        json!({"surface": SUBTITLE, "content": "hello"}),
        json!({"surface": "widget:main-gauge", "params": {"level": 0.5}}),
    ];
    let mut agent = poc.resident().await;
    let answers = async |poc: &mut Poc, agent: &mut Resident| {
        let mut bodies = vec![poc.call("hud_surfaces", json!({})).await.body];
        for publish in &publishes {
            bodies.push(poc.call("hud_publish", publish.clone()).await.body);
        }
        let mut published = agent.request(resident_publish("working")).await;
        // Fresh each claim: the echoed sequence, the new ids and lease.
        // Everything else (granted, code, hint, TTL) must not move.
        published.seq = 0;
        // The approved exception: the native unread count may differ.
        for body in &mut bodies {
            if let Some(o) = body.as_object_mut() {
                o.remove("unread");
            }
            for entry in body["surfaces"].as_array_mut().into_iter().flatten() {
                entry.as_object_mut().map(|o| o.remove("unread"));
            }
        }
        (bodies, published)
    };
    // The first publishes attach and create; compare from the second round.
    answers(&mut poc, &mut agent).await;
    let baseline = answers(&mut poc, &mut agent).await;

    poc.open_panel().await;
    assert_eq!(
        answers(&mut poc, &mut agent).await,
        baseline,
        "panel open, nothing hidden"
    );
    let toggle = |row: &'static str, on: bool| {
        move |hud: &HeadlessEventLoopHarness| {
            hud.control_panel_row(row)
                .is_some_and(|item| item.control == PanelControl::Toggle(on))
        }
    };
    for row in [
        "visibility.portals",
        "visibility.zones",
        "visibility.widgets",
    ] {
        // A class row is on while its class shows.
        poc.click(row).await;
        poc.wait_for("the class hides", toggle(row, false)).await;
        assert_eq!(
            answers(&mut poc, &mut agent).await,
            baseline,
            "{row} hidden"
        );
        poc.click(row).await;
        poc.wait_for("the class shows again", toggle(row, true))
            .await;
    }
    poc.click("visibility.hide_all").await;
    poc.wait_for("everything hides", toggle("visibility.hide_all", true))
        .await;
    assert_eq!(answers(&mut poc, &mut agent).await, baseline, "Hide all");
}

/// One raw MCP HTTP exchange as a session-keeping client makes it: returns
/// the status code, the `Mcp-Session-Id` response header and the body.
async fn exchange(
    addr: std::net::SocketAddr,
    psk: &'static str,
    method: &'static str,
    session: Option<String>,
    body: String,
) -> (u16, Option<String>, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect to MCP");
    let header = session.map_or(String::new(), |id| format!("Mcp-Session-Id: {id}\r\n"));
    let request = format!(
        "{method} /mcp HTTP/1.0\r\nAuthorization: Bearer {psk}\r\n{header}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.expect("read");
    let (head, body) = raw.split_once("\r\n\r\n").expect("HTTP response");
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("status");
    let session = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("mcp-session-id")
            .then(|| value.trim().to_owned())
    });
    (status, session, body.to_owned())
}

impl Poc {
    /// [`exchange`] while the event loop keeps turning.
    async fn exchange(
        &mut self,
        method: &'static str,
        session: Option<&str>,
        body: Value,
    ) -> (u16, Option<String>, String) {
        self.exchange_as(CLAUDE_PSK, method, session, body).await
    }

    async fn exchange_as(
        &mut self,
        psk: &'static str,
        method: &'static str,
        session: Option<&str>,
        body: Value,
    ) -> (u16, Option<String>, String) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let call = exchange(
            self.hud.mcp_addr(),
            psk,
            method,
            session.map(str::to_owned),
            body,
        );
        let reply = self.drive(method, call, |_| {}).await;
        self.settle().await;
        reply
    }

    /// Open a labeled MCP session as the stdio adapter does.
    async fn open_session(&mut self, label: &str) -> String {
        self.open_session_as(CLAUDE_PSK, label).await
    }

    async fn open_session_as(&mut self, psk: &'static str, label: &str) -> String {
        let (status, session, _) = self
            .exchange_as(
                psk,
                "POST",
                None,
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                    "protocolVersion": "2025-06-18", "_meta": {"tze-hud/label": label}}}),
            )
            .await;
        assert_eq!(status, 200);
        session.expect("initialize issues Mcp-Session-Id")
    }
}

/// Two Claude sessions share one pairing: a clean exit (DELETE) takes only
/// that session's card down at once; a killed one sends nothing, so its card
/// follows the ordinary TTL like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_sessions_on_one_pairing_end_independently() {
    let mut poc = Poc::boot().await;
    let mut sessions = Vec::new();
    for label in ["repo-a", "repo-b", "repo-c"] {
        let session = poc.open_session(label).await;
        let publish = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "hud_publish", "arguments": {
                "surface": NOTIFICATION, "ttl_ms": 8_000,
                "content": {"title": label, "body": "working"}}}});
        let (status, _, body) = poc.exchange("POST", Some(&session), publish).await;
        assert_eq!(status, 200);
        assert!(!body.contains("\"isError\":true"), "{body}");
        sessions.push(session);
    }
    assert_eq!(poc.shown(NOTIFICATION), 3);

    // repo-a exits cleanly: its card is gone before the next frame; the
    // others stay, and its id is now unknown.
    let issued_at = poc.clock.now_us();
    let started = Instant::now();
    let (status, _, _) = poc
        .exchange("DELETE", Some(&sessions[0]), Value::Null)
        .await;
    assert_eq!(status, 202);
    assert_eq!(poc.shown(NOTIFICATION), 2);
    assert_eq!(
        poc.clock.now_us(),
        issued_at,
        "DELETE must not need a TTL tick"
    );
    record_release(started, "session DELETE");
    let ping = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let (status, _, _) = poc.exchange("POST", Some(&sessions[0]), ping.clone()).await;
    assert_eq!(status, 404);
    let (status, _, _) = poc.exchange("POST", Some(&sessions[1]), ping).await;
    assert_eq!(status, 200);

    // repo-c is killed: nothing arrives, so its card (and repo-b's) leaves
    // only at its TTL.
    poc.advance(7_999).await;
    assert_eq!(poc.shown(NOTIFICATION), 2);
    poc.advance(1).await;
    assert_eq!(poc.shown(NOTIFICATION), 0);
}

// The shipped stdio adapter requires Linux pidfds and parent-death signals.
#[cfg(target_os = "linux")]
mod dock_adapter {
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::{self, Write as _};
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, symlink};
    use std::path::Path;
    use std::process::{ExitStatus, Stdio};

    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::process::{Child, ChildStdout, Command};
    use tokio::time::timeout;

    use super::*;

    const CAP_MS: u64 = 5_000;
    const IO_WAIT: Duration = Duration::from_secs(5);

    struct Adapter {
        child: Child,
        output: BufReader<ChildStdout>,
        _home: tempfile::TempDir,
    }

    impl Adapter {
        fn spawn(addr: std::net::SocketAddr, label: &str) -> Self {
            assert!(addr.ip().is_loopback());
            let home = tempfile::tempdir().expect("private adapter home");
            let project = home.path().join(label);
            let config = home.path().join(".config/tze-hud");
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&config)
                .unwrap();
            std::fs::create_dir(&project).unwrap();
            let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            symlink(repo.join(".claude"), project.join(".claude")).unwrap();
            writeln!(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(config.join(format!("{}.psk", addr.ip())))
                    .unwrap(),
                "{CLAUDE_PSK}"
            )
            .unwrap();
            let registry: Value = serde_json::from_str(include_str!("../../.mcp.json")).unwrap();
            let entry = &registry["mcpServers"]["tze-hud"];
            let mut child = Command::new(entry["command"].as_str().unwrap())
                .args(
                    entry["args"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap()),
                )
                .env_clear()
                .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                .env("HOME", home.path())
                .env("CLAUDE_PROJECT_DIR", &project)
                .env("HUD_HOST", addr.to_string())
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .current_dir(&project)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("start the shipped stdio adapter");
            let output = BufReader::new(child.stdout.take().expect("adapter stdout"));
            Self {
                child,
                output,
                _home: home,
            }
        }

        async fn send(&mut self, request: Value) {
            let mut frame = serde_json::to_vec(&request).unwrap();
            frame.push(b'\n');
            timeout(
                IO_WAIT,
                self.child
                    .stdin
                    .as_mut()
                    .expect("adapter stdin")
                    .write_all(&frame),
            )
            .await
            .expect("adapter stdin deadline")
            .expect("write adapter request");
        }

        async fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
            self.send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
                .await;
            let mut line = String::new();
            timeout(IO_WAIT, self.output.read_line(&mut line))
                .await
                .expect("adapter response deadline")
                .expect("read adapter response");
            let reply: Value = serde_json::from_str(&line).expect("adapter JSON-RPC response");
            assert_eq!(reply["id"], id);
            assert!(reply["error"].is_null(), "{reply}");
            reply["result"].clone()
        }

        async fn initialize(&mut self) {
            let result = self
                .rpc(
                    1,
                    "initialize",
                    json!({
                        "protocolVersion":"2025-06-18", "capabilities":{},
                        "clientInfo":{"name":"dock-lifecycle-fixture", "version":"1"},
                    }),
                )
                .await;
            assert_eq!(result["protocolVersion"], "2025-06-18");
            self.send(json!({"jsonrpc":"2.0", "method":"notifications/initialized"}))
                .await;
        }

        async fn publish(&mut self, id: u64, kind: &str, params: Value) {
            let result = self
                .rpc(
                    id,
                    "tools/call",
                    json!({
                        "name":"hud_publish",
                        "arguments":{"surface":format!("dock:{kind}"), "ttl_ms":0, "params":params},
                    }),
                )
                .await;
            let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
                .expect("dock publish result");
            assert_ne!(
                result["isError"], true,
                "adapter publish {kind} (request {id}) refused with {}",
                body["code"]
            );
            assert_eq!(body["ok"], true);
            assert_eq!(body["expires_in_ms"], CAP_MS);
        }

        async fn wait(&mut self) -> io::Result<ExitStatus> {
            timeout(IO_WAIT, self.child.wait())
                .await
                .map_err(|_| io::Error::other("stdio adapter did not exit before deadline"))?
        }

        async fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
            if self.child.try_wait()?.is_none() {
                self.child.start_kill()?;
            }
            self.wait().await
        }
    }

    async fn status(poc: &Poc) -> Value {
        timeout(IO_WAIT, async {
            let mut tcp = TcpStream::connect(poc.hud.mcp_addr()).await.unwrap();
            tcp.write_all(
                format!(
                    "GET /admin/status?cpu=0 HTTP/1.0\r\nAuthorization: Bearer {CLAUDE_PSK}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let mut response = String::new();
            tcp.read_to_string(&mut response).await.unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert_eq!(headers.split_whitespace().nth(1), Some("200"));
            serde_json::from_str(body).expect("admin status JSON")
        })
        .await
        .expect("admin status deadline")
    }

    fn session_status<'a>(status: &'a Value, label: &str) -> Option<&'a Value> {
        status["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["label"] == label)
    }

    async fn wait_status(poc: &mut Poc, ready: impl Fn(&Value) -> bool) -> Value {
        loop {
            poc.hud.tick();
            let snapshot = status(poc).await;
            if ready(&snapshot) {
                return snapshot;
            }
            poc.hud.wait_for_wake().await;
        }
    }

    async fn dock(display: &str, config: &str) -> Poc {
        let config = WindowedConfig {
            config_toml: Some(format!(
                "[dock]\naccepts = ['progress-bar', 'countdown']\n{config}\n[[tabs]]\nname = 'Main'\n"
            )),
            agents: tze_hud_config::AgentsFile::default()
                .with_agent("claude", CLAUDE_PSK, &["*", "admin"])
                .directory()
                .unwrap()
                .shared(),
            ..WindowedConfig::default()
        };
        let mut poc = Poc::boot_from(config, None).await;
        poc.hud.set_display_topology(vec![(
            tze_hud_compositor::DisplayRect {
                name: display.into(),
                rect: tze_hud_scene::Rect::new(0.0, 0.0, 1920.0, 1080.0),
                primary: true,
            },
            display.into(),
        )]);
        timeout(IO_WAIT, async {
            // A real Appearance edit commits the pending display report.
            poc.open_panel().await;
            poc.click("appearance.subtitle_backdrop").await;
            wait_status(&mut poc, |st| {
                st["dock"]["capacity"].as_u64().is_some_and(|n| n >= 2)
            })
            .await;
            poc.hud.press_chord(tze_hud_scene::config::ChordRole::Panel);
            poc.wait_for("panel closes", |hud| !hud.control_panel_open())
                .await;
        })
        .await
        .expect("commit dock capacity and close panel");
        poc
    }

    async fn released(
        poc: &mut Poc,
        started: Instant,
        label: &str,
        gone: impl Fn(&Value) -> bool,
    ) -> Value {
        let issued_at = poc.clock.now_us();
        let after = timeout(IO_WAIT, wait_status(poc, gone))
            .await
            .unwrap_or_else(|_| panic!("{label} row never left"));
        assert_eq!(
            poc.clock.now_us(),
            issued_at,
            "{label} cleanup required a TTL tick"
        );
        record_release(started, label);
        after
    }

    fn absent(snapshot: &Value, session: &str) -> bool {
        snapshot["dock"]["roster"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["session"] != session)
    }

    async fn exercise(a: &mut Option<Adapter>, b: &mut Option<Adapter>) {
        use std::os::unix::process::ExitStatusExt as _;
        let mut poc = dock("DOCK-FIXTURE", &format!("auto_clear_ms = {CAP_MS}\n")).await;
        let addr = poc.hud.mcp_addr();
        *a = Some(Adapter::spawn(addr, "dock-a"));
        *b = Some(Adapter::spawn(addr, "dock-b"));
        let adapter_a = a.as_mut().unwrap();
        let adapter_b = b.as_mut().unwrap();
        adapter_a.initialize().await;
        adapter_b.initialize().await;
        let progress = |value| json!({"progress":value});
        adapter_a.publish(2, "progress-bar", progress(0.25)).await;
        adapter_b.publish(2, "progress-bar", progress(0.75)).await;
        let before = status(&poc).await;
        assert_eq!(before["dock"]["rows"], 2);
        assert_eq!(session_status(&before, "dock-a").unwrap()["holdings"], 1);
        let b_before = session_status(&before, "dock-b").unwrap();
        assert_eq!(b_before["holdings"], 1);

        let eof = Instant::now();
        drop(
            adapter_a
                .child
                .stdin
                .take()
                .expect("close A's stdin to send EOF"),
        );
        let after = released(&mut poc, eof, "dock-a EOF", |snapshot| {
            snapshot["dock"]["rows"] == 1 && session_status(snapshot, "dock-a").is_none()
        })
        .await;
        assert_eq!(session_status(&after, "dock-b"), Some(b_before));
        assert!(adapter_a.wait().await.unwrap().success());

        *a = Some(Adapter::spawn(addr, "dock-a"));
        let adapter_a = a.as_mut().unwrap();
        adapter_a.initialize().await;
        adapter_a.publish(2, "progress-bar", progress(0.25)).await;
        poc.advance(100).await;
        adapter_a
            .publish(
                3,
                "countdown",
                json!({"label":"crash fixture", "ends_in_ms":30_000}),
            )
            .await;
        poc.advance(100).await;
        adapter_a.publish(4, "progress-bar", progress(0.5)).await;
        poc.advance(100).await;
        adapter_b.publish(3, "progress-bar", progress(0.75)).await;
        let before_crash = status(&poc).await;
        assert_eq!(before_crash["dock"]["rows"], 2);
        assert_eq!(
            session_status(&before_crash, "dock-a").unwrap()["holdings"],
            2
        );
        let b_before = session_status(&before_crash, "dock-b").unwrap();
        assert_eq!(b_before["holdings"], 1);
        assert_eq!(adapter_a.kill_and_reap().await.unwrap().signal(), Some(9));

        // Initial progress expiry changes nothing because A refreshed it.
        // Countdown goes first at its cap, then progress at its new cap.
        for (advance, a_holdings) in [(0, 2), (CAP_MS - 300, 2), (99, 2), (1, 1), (99, 1), (1, 0)] {
            poc.advance(advance).await;
            let snapshot = status(&poc).await;
            let rows = if a_holdings == 0 { 1 } else { 2 };
            assert_eq!(snapshot["dock"]["rows"], rows, "clock step {advance}");
            assert_eq!(
                session_status(&snapshot, "dock-a").unwrap()["holdings"],
                a_holdings
            );
            assert_eq!(session_status(&snapshot, "dock-b"), Some(b_before));
        }
        drop(adapter_b.child.stdin.take().expect("close B's stdin"));
        assert!(adapter_b.wait().await.unwrap().success());
    }

    #[test]
    fn poc_dock_rows_follow_stdio_adapter_exit_and_crash_expiry() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut a = None;
        let mut b = None;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(exercise(&mut a, &mut b));
        }));
        // Keep the runtime and private homes live until both children are reaped,
        // including if a witness assertion panics.
        let cleanup = runtime.block_on(async {
            let mut first_error = None;
            for adapter in [&mut a, &mut b].into_iter().flatten() {
                if let Err(error) = adapter.kill_and_reap().await {
                    first_error.get_or_insert(error);
                }
            }
            first_error
        });
        if let Err(payload) = outcome {
            if let Some(error) = cleanup {
                eprintln!("adapter cleanup failed after witness failure: {error}");
            }
            std::panic::resume_unwind(payload);
        }
        assert!(cleanup.is_none(), "adapter cleanup failed: {cleanup:?}");
    }

    /// R10.6 S9/S10 & G6 poc_acceptance: two sessions (one waiting) and a background
    /// ask scope in `tze-hud` -> `"tze-hud (2)"` appears marked waiting and leaves
    /// within 1 s of the ask scope ending; idle_since_ms grows while nothing changes.
    #[test]
    fn poc_dock_roster_marks_waiting_and_tracks_background_ask_scope() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut primary = None;
        let mut ask = None;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(async {
                let mut poc = dock("DOCK-ROSTER", "roster = 'expanded'\n").await;
                let addr = poc.hud.mcp_addr();
                primary = Some(Adapter::spawn(addr, "tze-hud"));
                ask = Some(Adapter::spawn(addr, "tze-hud"));
                primary.as_mut().unwrap().initialize().await;
                ask.as_mut().unwrap().initialize().await;
                // Background ask scope publishes a callback question card.
                let reply = ask
                    .as_mut()
                    .unwrap()
                    .rpc(
                        2,
                        "tools/call",
                        json!({
                            "name": "hud_publish",
                            "arguments": {
                                "surface": "zone:notification-area",
                                "key": "bg-ask",
                                "content": {
                                    "body": "Deploy?",
                                    "actions": [{"label": "Yes", "callback_id": "yes"}]
                                }
                            }
                        }),
                    )
                    .await;
                assert_ne!(reply["isError"], true, "{reply}");
                poc.hud.tick();

                let before = status(&poc).await;
                let rows = before["dock"]["roster"]["rows"].as_array().unwrap();
                let find = |rows: &[serde_json::Value], name: &str| {
                    rows.iter().find(|r| r["session"] == name).cloned()
                };
                let r1 = find(rows, "tze-hud").expect("primary tze-hud row");
                let r2 = find(rows, "tze-hud (2)").expect("background ask tze-hud (2) row");
                assert_eq!(r1["section"], "roster");
                assert_eq!(r1["marks"], json!([]));
                assert_eq!(r2["section"], "roster");
                assert_eq!(r2["marks"], json!(["waiting"]));

                // R10.6 S9: steady roster causes no frame while nothing changes.
                let frames0 = before["frames_presented"].clone();
                poc.hud.tick();
                let steady = status(&poc).await;
                assert_eq!(steady["frames_presented"], frames0);

                let eof = Instant::now();
                drop(ask.as_mut().unwrap().child.stdin.take());
                let after = released(&mut poc, eof, "background ask EOF", |st| {
                    absent(st, "tze-hud (2)")
                })
                .await;
                assert!(
                    find(
                        after["dock"]["roster"]["rows"].as_array().unwrap(),
                        "tze-hud"
                    )
                    .is_some()
                );
                assert!(ask.as_mut().unwrap().wait().await.unwrap().success());
                drop(primary.as_mut().unwrap().child.stdin.take());
                assert!(primary.as_mut().unwrap().wait().await.unwrap().success());
            });
        }));
        let cleanup = runtime.block_on(async {
            let mut first = None;
            for adapter in [&mut primary, &mut ask].into_iter().flatten() {
                if let Err(err) = adapter.kill_and_reap().await {
                    first.get_or_insert(err);
                }
            }
            first
        });
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
        assert!(cleanup.is_none(), "adapter cleanup failed: {cleanup:?}");
    }

    /// R10.9 S1/S2 & R10.10 S1/S2 (Roster 2b PoC): under default `roster = "collapsed"`,
    /// two stdio sessions start folded; one publishes a waiting question -> roster expands
    /// with that row amber; hovering and pressing `×` removes its card and row while leaving
    /// the other session untouched; the closed adapter's next call transparently re-inits
    /// after 404 and appends at the end.
    #[test]
    fn poc_dock_roster_close_reinit_and_collapsed_expand() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut sess_a: Option<Adapter> = None;
        let mut sess_b: Option<Adapter> = None;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(async {
                let mut poc = dock("DOCK-ROSTER", "").await;
                let addr = poc.hud.mcp_addr();
                sess_a = Some(Adapter::spawn(addr, "alpha-repo"));
                sess_b = Some(Adapter::spawn(addr, "beta-repo"));
                sess_a.as_mut().unwrap().initialize().await;
                sess_b.as_mut().unwrap().initialize().await;
                poc.hud.tick();

                let collapsed = status(&poc).await;
                assert_eq!(collapsed["dock"]["roster"]["expanded"], false);
                assert_eq!(collapsed["dock"]["roster"]["summary"], "2 sessions");

                let publish_q = |id| {
                    json!({
                        "name": "hud_publish",
                        "arguments": {
                            "surface": "zone:notification-area",
                            "key": format!("q-{id}"),
                            "content": {
                                "body": "Approve?",
                                "actions": [{"label": "Yes", "callback_id": "yes"}]
                            }
                        }
                    })
                };
                let r = sess_a
                    .as_mut()
                    .unwrap()
                    .rpc(2, "tools/call", publish_q(1))
                    .await;
                assert_ne!(r["isError"], true, "{r}");
                let r_b = sess_b
                    .as_mut()
                    .unwrap()
                    .rpc(
                        2,
                        "tools/call",
                        json!({
                            "name": "hud_publish",
                            "arguments": {
                                "surface": "zone:notification-area",
                                "key": "b-info",
                                "content": {"body": "B alive"}
                            }
                        }),
                    )
                    .await;
                assert_ne!(r_b["isError"], true, "{r_b}");
                poc.hud.tick();

                let expanded = status(&poc).await;
                assert_eq!(expanded["dock"]["roster"]["expanded"], true);
                let rows = expanded["dock"]["roster"]["rows"].as_array().unwrap();
                let row_a = rows.iter().find(|r| r["session"] == "alpha-repo").unwrap();
                assert_eq!(row_a["marks"], json!(["waiting"]));
                let a_rect = &row_a["rect"];
                let hover_x = a_rect["x"].as_f64().unwrap() as f32 + 10.0;
                let hover_y = a_rect["y"].as_f64().unwrap() as f32
                    + a_rect["h"].as_f64().unwrap() as f32 * 0.5;
                poc.hud.move_pointer(hover_x, hover_y);
                poc.hud.tick();

                let hovered = status(&poc).await;
                let close_rect = &hovered["dock"]["roster"]["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["session"] == "alpha-repo")
                    .unwrap()["close_rect"];
                assert!(
                    close_rect.is_object(),
                    "hover must reveal close_rect: {hovered}"
                );
                let cx = close_rect["x"].as_f64().unwrap() as f32
                    + close_rect["w"].as_f64().unwrap() as f32 * 0.5;
                let cy = close_rect["y"].as_f64().unwrap() as f32
                    + close_rect["h"].as_f64().unwrap() as f32 * 0.5;
                poc.hud.move_pointer(cx, cy);
                poc.hud.tick();
                let closing = Instant::now();
                poc.hud.click(cx, cy);
                let after_close = released(&mut poc, closing, "alpha-repo close", |st| {
                    absent(st, "alpha-repo")
                })
                .await;
                assert!(
                    after_close["dock"]["roster"]["rows"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| r["session"] == "beta-repo")
                );
                assert!(
                    after_close["notifications"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|n| n["key"] != "q-1")
                );
                assert!(
                    after_close["notifications"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|n| n["key"] == "b-info")
                );

                // R10.9 S2: closed adapter calls again -> 404 -> transparent re-init -> served
                // and new row appends at the end (after beta-repo).
                let reinit = sess_a
                    .as_mut()
                    .unwrap()
                    .rpc(3, "tools/call", publish_q(2))
                    .await;
                assert_ne!(
                    reinit["isError"], true,
                    "re-init call must succeed: {reinit}"
                );
                poc.hud.tick();
                let after_reinit = status(&poc).await;
                let names: Vec<_> = after_reinit["dock"]["roster"]["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|r| r["session"].as_str())
                    .collect();
                assert_eq!(names, vec!["beta-repo", "alpha-repo"]);

                drop(sess_a.as_mut().unwrap().child.stdin.take());
                drop(sess_b.as_mut().unwrap().child.stdin.take());
                assert!(sess_a.as_mut().unwrap().wait().await.unwrap().success());
                assert!(sess_b.as_mut().unwrap().wait().await.unwrap().success());
            });
        }));
        let cleanup = runtime.block_on(async {
            let mut first = None;
            for adapter in [&mut sess_a, &mut sess_b].into_iter().flatten() {
                if let Err(err) = adapter.kill_and_reap().await {
                    first.get_or_insert(err);
                }
            }
            first
        });
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
        assert!(cleanup.is_none(), "adapter cleanup failed: {cleanup:?}");
    }
}

/// A fresh scoped session following `th-hud-publish` asks one question on
/// `zone:notification-area` with exactly 1 HUD call (no `hud_surfaces`),
/// label-only actions, and a short key, dropping measured model-visible o200k
/// tokens by at least 250 vs discover + explicit-callback ask on
/// `production.toml`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poc_cheaper_ask_one_call_saves_250_tokens_on_production() {
    let mut poc = Poc::boot().await;
    let addr = poc.hud.mcp_addr();

    let extract_text = |raw: &str, tool: &str| -> (Value, String) {
        let resp: Value = serde_json::from_str(raw).expect("JSON-RPC response");
        let res = &resp["result"];
        let text = res["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: missing result text in {resp}"))
            .to_owned();
        assert_ne!(res["isError"], json!(true), "{tool} failed: {text}");
        let body: Value = serde_json::from_str(&text).expect("result text is JSON");
        (body, text)
    };

    // Baseline (discover-first): fresh scoped session calls `hud_surfaces {}`
    // then `hud_publish` with session-prefixed key & explicit callback_ids.
    let old_session = poc.open_session("repo-old").await;
    let discover_args = json!({});
    let (status, _, discover_raw) = poc
        .exchange(
            "POST",
            Some(&old_session),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "hud_surfaces", "arguments": discover_args}}),
        )
        .await;
    assert_eq!(status, 200);
    let (_, discover_text) = extract_text(&discover_raw, "hud_surfaces");
    let discover_tokens = tokens(&format!("hud_surfaces{discover_args}{discover_text}"));

    let old_ask_args = json!({
        "surface": NOTIFICATION,
        "content": {
            "title": "Tests",
            "body": "Run suite now?",
            "actions": [
                {"label": "Run", "callback_id": "repo-old:q1:run"},
                {"label": "Skip", "callback_id": "repo-old:q1:skip"},
            ],
        },
        "key": "repo-old:q1",
        "ttl_ms": 30_000,
        "wait_ms": 30_000,
    });
    let old_call = exchange(
        addr,
        CLAUDE_PSK,
        "POST",
        Some(old_session.clone()),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": "hud_publish", "arguments": old_ask_args}})
        .to_string(),
    );
    let mut clicked_old = false;
    let (status, _, old_ask_raw) = poc
        .drive("hud_publish(old)", old_call, |hud| {
            if !clicked_old && let Some((x, y)) = hud.notification_action_center("repo-old:q1:run")
            {
                hud.click(x, y);
                clicked_old = true;
            }
        })
        .await;
    poc.settle().await;
    assert_eq!(status, 200);
    assert!(clicked_old, "old explicit-callback button must be clicked");
    let (old_body, old_ask_text) = extract_text(&old_ask_raw, "hud_publish(old)");
    assert_eq!(old_body["action"], "repo-old:q1:run");
    let old_total_tokens =
        discover_tokens + tokens(&format!("hud_publish{old_ask_args}{old_ask_text}"));

    // Move the pointer off the notification stack before the second session's
    // card arrives so the resting-pointer fresh-card press guard does not arm.
    poc.hud.move_pointer(0.0, 0.0);
    poc.advance(400).await;

    // Cheaper ask: fresh scoped session skips `hud_surfaces` and asks in
    // 1 call with label-only actions, short key, and `ttl_ms <= wait_ms`.
    let new_session = poc.open_session("repo-new").await;
    let new_ask_args = json!({
        "surface": NOTIFICATION,
        "content": {
            "title": "Tests",
            "body": "Run suite now?",
            "actions": [{"label": "Run"}, {"label": "Skip"}],
        },
        "key": "q1",
        "ttl_ms": 30_000,
        "wait_ms": 30_000,
    });
    let new_call = exchange(
        addr,
        CLAUDE_PSK,
        "POST",
        Some(new_session.clone()),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "hud_publish", "arguments": new_ask_args}})
        .to_string(),
    );
    let mut clicked_new = false;
    let (status, _, new_ask_raw) = poc
        .drive("hud_publish(new)", new_call, |hud| {
            if !clicked_new && let Some((x, y)) = hud.notification_action_center("Run") {
                hud.click(x, y);
                clicked_new = true;
            }
        })
        .await;
    poc.settle().await;
    assert_eq!(status, 200);
    assert!(clicked_new, "label-only Run button must be clicked");
    let (new_body, new_ask_text) = extract_text(&new_ask_raw, "hud_publish(new)");
    assert_eq!(new_body["action"], "Run");
    let new_total_tokens = tokens(&format!("hud_publish{new_ask_args}{new_ask_text}"));

    assert!(
        old_total_tokens >= new_total_tokens + 250,
        "cheaper 1-call ask must save >= 250 model-visible o200k tokens on production.toml: \
         old={old_total_tokens} (discover={discover_tokens}), new={new_total_tokens}, \
         saved={}",
        old_total_tokens.saturating_sub(new_total_tokens),
    );
}
