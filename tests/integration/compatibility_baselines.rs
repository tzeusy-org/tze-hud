//! Real Rust replay of immutable semantic compatibility baselines (`compatibility/v0.1.0/`).
//!
//! `tools/check-compatibility` checks SHA-256 immutability of baseline manifests in Phase 2,
//! while this suite exercises the actual `tze_hud_config` parsers, `HeadlessEventLoopHarness`,
//! and live loopback `tze_hud_mcp` server against the verbatim committed baseline bytes so a
//! breaking Rust schema or protocol change cannot slip past the gate.
//!
// Spec: REQ-COMPAT-001

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tze_hud_config::TzeHudConfig;
use tze_hud_config::agents_file::{AgentsFile, hash_psk_hex};
use tze_hud_config::themes::{check_design_tokens, resolve_config_tokens};
use tze_hud_config::tokens::{
    canonical_default, parse_color_hex, parse_numeric, resolve_motion_duration_ms,
};
use tze_hud_runtime::windowed::{HeadlessEventLoopHarness, WindowedConfig};
use tze_hud_scene::TestClock;
use tze_hud_scene::config::ConfigErrorCode;

const V010_MANIFEST: &str = include_str!("../../compatibility/v0.1.0/manifest.json");
const V010_CONFIG: &str = include_str!("../../compatibility/v0.1.0/config.toml");
const V010_AGENTS: &str = include_str!("../../compatibility/v0.1.0/agents.toml");
const V010_THEME: &str = include_str!("../../compatibility/v0.1.0/theme.toml");
const V010_MCP_PUBLISH: &str = include_str!("../../compatibility/v0.1.0/mcp_publish_request.json");

const WAIT: Duration = Duration::from_secs(30);

async fn post_mcp(addr: SocketAddr, psk: &str, body: &str) -> String {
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

async fn settle(hud: &mut HeadlessEventLoopHarness) {
    tokio::time::timeout(WAIT, async {
        while !hud.tick() {
            hud.wait_for_wake().await;
        }
    })
    .await
    .expect("event loop never settled");
}

async fn drive<T>(hud: &mut HeadlessEventLoopHarness, call: impl Future<Output = T>) -> T {
    tokio::pin!(call);
    tokio::time::timeout(WAIT, async {
        loop {
            while !hud.tick() {
                tokio::select! {
                    biased;
                    result = &mut call => return result,
                    () = hud.wait_for_wake() => {}
                }
            }
            tokio::select! {
                biased;
                result = &mut call => return result,
                () = hud.wait_for_wake() => {}
            }
        }
    })
    .await
    .expect("MCP call timed out")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v010_immutable_baseline_replays_through_real_parsers_and_runtime() {
    // 1. Pin every included fixture against its immutable manifest SHA-256 digest.
    let manifest: Value = serde_json::from_str(V010_MANIFEST).expect("valid v0.1.0 manifest.json");
    assert_eq!(manifest["schema"], json!(1));
    assert_eq!(manifest["minor_version"], json!("v0.1.0"));
    assert_eq!(manifest["immutable"], json!(true));
    let fixtures = manifest["fixtures"]
        .as_object()
        .expect("manifest fixtures object");
    assert_eq!(
        fixtures.len(),
        4,
        "manifest.json fixture set changed; update Rust replay coverage"
    );
    for (name, content) in [
        ("config.toml", V010_CONFIG),
        ("agents.toml", V010_AGENTS),
        ("theme.toml", V010_THEME),
        ("mcp_publish_request.json", V010_MCP_PUBLISH),
    ] {
        let expected = fixtures
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("manifest missing fixture {name}"));
        assert_eq!(
            hash_psk_hex(content),
            expected,
            "v0.1.0/{name} SHA-256 disagrees with manifest.json"
        );
    }

    // 2. Real config parser & freezer: v0.1.0/config.toml must freeze cleanly.
    let parsed_cfg = TzeHudConfig::parse(V010_CONFIG).expect("v0.1.0 config.toml must parse");
    let resolved = parsed_cfg
        .freeze()
        .expect("v0.1.0 config.toml must validate and freeze");
    assert!(
        resolved.tab_names.iter().any(|name| name == "Main"),
        "v0.1.0 config.toml must resolve Main tab, got {:?}",
        resolved.tab_names
    );

    // Unsupported future schema_version must fail closed with CONFIG_SCHEMA_VERSION_UNSUPPORTED.
    let future_cfg = format!("schema_version = 99\n{V010_CONFIG}");
    let future_errs = TzeHudConfig::parse(&future_cfg)
        .expect("future schema_version parses syntactically")
        .freeze()
        .expect_err("future schema_version must fail closed");
    assert!(
        future_errs.iter().any(|e| matches!(
            &e.code,
            ConfigErrorCode::Other(code) if code == "CONFIG_SCHEMA_VERSION_UNSUPPORTED"
        )),
        "expected CONFIG_SCHEMA_VERSION_UNSUPPORTED, got {future_errs:?}"
    );

    // 3. Real agents.toml parser & directory resolution.
    let parsed_agents = AgentsFile::parse(V010_AGENTS).expect("v0.1.0 agents.toml must parse");
    let record = parsed_agents
        .agents
        .get("synthetic-agent-v01")
        .expect("synthetic-agent-v01 entry must exist");
    assert_eq!(
        record.allow,
        vec![
            "zone:notification-area".to_string(),
            "zone:status-bar".to_string()
        ]
    );
    parsed_agents
        .directory()
        .expect("v0.1.0 agents.toml must build a valid AgentDirectory");

    // 4. Real theme token validation, canonical key membership, and value parsers.
    let theme_tokens: HashMap<String, String> =
        toml::from_str(V010_THEME).expect("v0.1.0 theme.toml must parse as flat token map");
    assert_eq!(theme_tokens.len(), 5);
    check_design_tokens(&theme_tokens).expect("v0.1.0 theme.toml must pass design-token checks");
    for (key, value) in &theme_tokens {
        assert!(
            canonical_default(key).is_some(),
            "v0.1.0 theme key {key:?} is no longer in CANONICAL_TOKENS"
        );
        if key.starts_with("color.") {
            assert!(
                parse_color_hex(value).is_some(),
                "v0.1.0 color token {key}={value:?} failed parse_color_hex"
            );
        } else {
            assert!(
                parse_numeric(value).is_some(),
                "v0.1.0 numeric token {key}={value:?} failed parse_numeric"
            );
        }
    }
    let resolved_tokens = resolve_config_tokens(&theme_tokens);
    assert_eq!(
        resolved_tokens.get("color.primary").map(String::as_str),
        Some("#8AB4FF")
    );
    assert_eq!(
        resolve_motion_duration_ms(&resolved_tokens, "motion.enter.ms"),
        180
    );

    // 5. Boot real HeadlessEventLoopHarness with v0.1.0/config.toml and replay verbatim
    //    v0.1.0/mcp_publish_request.json over loopback HTTP using the same allow-list as agents.toml.
    let allow_refs: Vec<&str> = record.allow.iter().map(String::as_str).collect();
    let replay_psk = "compat-v01-replay-psk";
    let agents = AgentsFile::default()
        .with_agent("synthetic-agent-v01", replay_psk, &allow_refs)
        .directory()
        .expect("valid replay directory")
        .shared();

    let cfg = WindowedConfig {
        agents,
        config_toml: Some(V010_CONFIG.to_string()),
        ..WindowedConfig::default()
    };
    let clock = Arc::new(TestClock::new(1_700_000_000_000));
    let mut hud = HeadlessEventLoopHarness::with_network(cfg, clock)
        .await
        .expect("HeadlessEventLoopHarness must boot from v0.1.0/config.toml");
    settle(&mut hud).await;

    let addr = hud.mcp_addr();
    let publish_raw = drive(&mut hud, post_mcp(addr, replay_psk, V010_MCP_PUBLISH)).await;
    settle(&mut hud).await;

    let publish_json: Value =
        serde_json::from_str(&publish_raw).expect("valid JSON-RPC publish response");
    assert_eq!(publish_json["jsonrpc"], json!("2.0"));
    assert_eq!(publish_json["id"], json!(1));
    assert_ne!(
        publish_json["result"]["isError"],
        json!(true),
        "verbatim v0.1.0/mcp_publish_request.json failed: {publish_json}"
    );
    let publish_body: Value = serde_json::from_str(
        publish_json["result"]["content"][0]["text"]
            .as_str()
            .expect("publish result text"),
    )
    .expect("publish result JSON");
    assert_eq!(
        publish_body["ok"],
        json!(true),
        "publish reply: {publish_body}"
    );
    assert_eq!(
        publish_body["expires_in_ms"],
        json!(5000),
        "top-level ttl_ms=5000 must govern admitted expiry: {publish_body}"
    );

    // Confirm the admitted notification is actually held with its 5000ms TTL under TestClock.
    let surfaces_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "hud_surfaces", "arguments": {}},
    })
    .to_string();
    let surfaces_raw = drive(&mut hud, post_mcp(addr, replay_psk, &surfaces_req)).await;
    let surfaces_json: Value =
        serde_json::from_str(&surfaces_raw).expect("valid JSON-RPC surfaces response");
    assert_ne!(surfaces_json["result"]["isError"], json!(true));
    let surfaces_body: Value = serde_json::from_str(
        surfaces_json["result"]["content"][0]["text"]
            .as_str()
            .expect("surfaces result text"),
    )
    .expect("surfaces result JSON");
    let notif_entry = surfaces_body["surfaces"]
        .as_array()
        .expect("surfaces array")
        .iter()
        .find(|entry| entry["s"] == json!("zone:notification-area"))
        .unwrap_or_else(|| panic!("missing zone:notification-area in {surfaces_body}"));
    assert_eq!(
        notif_entry["held"],
        json!(true),
        "zone:notification-area must report held=true after publish: {notif_entry}"
    );
    assert_eq!(
        notif_entry["expires_in_ms"],
        json!(5000),
        "zone:notification-area must retain exact 5000ms TTL: {notif_entry}"
    );
}
