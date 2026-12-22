//! GPU-free headless staging runner for `tools/stage`.
//!
//! Boots the production `tze_hud_config` + `tze_hud_scene` + `tze_hud_portal` +
//! `tze_hud_mcp` + `tze_hud_runtime` stack against an explicit isolated config
//! and agents file (no ambient config lookup, no display server, no GPU,
//! ephemeral loopback port) and exposes a line-delimited stdin/stdout control
//! channel for owner actions (`safe_mode`, `token`, `portal_reply`, `quit`).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;
use tze_hud_config::dock::{
    CAPTION_WIDTH_TOKEN, DEFAULT_CAPTION_WIDTH_DP, DEFAULT_MARK_SIZE_DP,
    DEFAULT_ROSTER_ROW_HEIGHT_DP, DEFAULT_ROW_HEIGHT_DP, MARK_SIZE_TOKEN, ROSTER_ROW_HEIGHT_TOKEN,
    ROW_HEIGHT_TOKEN,
};
use tze_hud_config::raw::RawConfig;
use tze_hud_config::tokens::{DesignTokenMap, OsPreferences, effective_scale, parse_numeric};
use tze_hud_config::{AgentsFile, validate_config};
use tze_hud_mcp::PortalHandle;
use tze_hud_portal::hub::{PortalHub, PortalKey};
use tze_hud_runtime::operator::diagnostics::StartupDiagnostics;
use tze_hud_runtime::operator::status::{BuildInfo, set_build_info};
use tze_hud_runtime::threads::{ShutdownReason, ShutdownToken};
use tze_hud_runtime::{
    McpServerConfig, ScopeCloseHandle, run_scene_startup, start_mcp_http_server_with_scope_closer,
};
use tze_hud_scene::dock::{DockLayout, DockMetrics, DockProjection};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::render_wake::RenderWakeNotifier;
use tze_hud_scene::{Clock, PublicationDefaults, Rect, SystemClock};

const USAGE: &str = "\
headless_stage: ephemeral GPU-free staging runner for tze_hud

USAGE:
  headless_stage --config <path> --agents <path> [OPTIONS]

OPTIONS:
  --config <path>             Explicit TOML config path (required)
  --agents <path>             Explicit agents.toml path (required)
  --contract-version <ver>    Contract version reported on startup [v0.1.0]
  --build-revision <rev>      Build revision reported on startup [package version]
  --width <px>                Virtual display width in pixels [1920]
  --height <px>               Virtual display height in pixels [1080]
  -h, --help                  Print this help and exit
  --version                   Print version and exit";

struct StageArgs {
    config_path: PathBuf,
    agents_path: PathBuf,
    contract_version: String,
    build_revision: String,
    width: u32,
    height: u32,
}

fn parse_args() -> Result<Option<StageArgs>, String> {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut agents_path: Option<PathBuf> = None;
    let mut contract_version = "v0.1.0".to_string();
    let mut build_revision = env!("CARGO_PKG_VERSION").to_string();
    let mut width: u32 = 1920;
    let mut height: u32 = 1080;

    while let Some(arg) = args.next() {
        let mut next_val = |flag: &str| {
            args.next()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "--version" => {
                println!("headless_stage {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--config" => config_path = Some(PathBuf::from(next_val("--config")?)),
            "--agents" => agents_path = Some(PathBuf::from(next_val("--agents")?)),
            "--contract-version" => contract_version = next_val("--contract-version")?,
            "--build-revision" => build_revision = next_val("--build-revision")?,
            "--width" => {
                width = next_val("--width")?
                    .parse()
                    .map_err(|e| format!("invalid --width: {e}"))?;
            }
            "--height" => {
                height = next_val("--height")?
                    .parse()
                    .map_err(|e| format!("invalid --height: {e}"))?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let config_path = config_path.ok_or_else(|| "--config is required".to_string())?;
    let agents_path = agents_path.ok_or_else(|| "--agents is required".to_string())?;
    if width == 0 || height == 0 {
        return Err("--width and --height must be positive".to_string());
    }
    Ok(Some(StageArgs {
        config_path,
        agents_path,
        contract_version,
        build_revision,
        width,
        height,
    }))
}

fn project_headless_dock(
    scene: &mut SceneGraph,
    raw: &RawConfig,
    tokens: &DesignTokenMap,
    width: u32,
    height: u32,
) {
    let Some(auto_clear) = scene.dock_auto_clear_ms() else {
        return;
    };
    let accepts: Vec<String> = scene
        .dock_types()
        .map(|(name, _)| name.to_string())
        .collect();
    if accepts.is_empty() {
        return;
    }
    let max_rows = raw
        .dock
        .as_ref()
        .map(|d| d.max_rows)
        .unwrap_or(16)
        .clamp(1, 32);
    let px = effective_scale(tokens);
    let number = |name: &str| tokens.get(name).and_then(|v| parse_numeric(v));
    let row_height = number(ROW_HEIGHT_TOKEN)
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_ROW_HEIGHT_DP)
        * px;
    let caption_width = number(CAPTION_WIDTH_TOKEN)
        .filter(|v| *v >= 0.0)
        .unwrap_or(DEFAULT_CAPTION_WIDTH_DP)
        * px;
    let gap = number("space.s").filter(|v| *v >= 0.0).unwrap_or(8.0) * px;
    let roster_height = number(ROSTER_ROW_HEIGHT_TOKEN)
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_ROSTER_ROW_HEIGHT_DP)
        * px;
    let mark_size = number(MARK_SIZE_TOKEN)
        .filter(|v| *v > 0.0)
        .unwrap_or(DEFAULT_MARK_SIZE_DP)
        * px;
    let metrics = DockMetrics {
        row_height,
        caption_width,
        gap,
    };
    let aspect_ratios: Vec<(String, f64)> = scene
        .dock_types()
        .map(|(name, def)| {
            let (w, h) = def.view_box.unwrap_or((320.0, 52.0));
            let ratio = if h > 0.0 {
                f64::from(w) / f64::from(h)
            } else {
                1.0
            };
            (name.to_string(), ratio)
        })
        .collect();
    let layout = DockLayout::new(
        Rect::new(0.0, 0.0, width as f32, height as f32),
        max_rows,
        metrics,
        aspect_ratios.iter().map(|(_, r)| *r),
    )
    .with_roster_metrics(roster_height, mark_size);
    let projection = DockProjection {
        target: Some("headless-primary".to_string()),
        layout,
        pixels_per_dp: px,
        aspect_ratios,
    };
    scene.set_dock_projection(&accepts, Some(projection), auto_clear);
}

fn emit_json(value: &Value) -> Result<(), std::io::Error> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn sample_tokens(tokens: &DesignTokenMap) -> BTreeMap<String, String> {
    const KEYS: &[&str] = &[
        "color.surface",
        "color.on_surface",
        "color.primary",
        "shape.m",
        "motion.enter.ms",
        "motion.state.ms",
    ];
    let mut map = BTreeMap::new();
    for key in KEYS {
        if let Some(val) = tokens.get(*key) {
            map.insert((*key).to_string(), val.clone());
        }
    }
    map
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(args) =
        parse_args().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
    else {
        return Ok(());
    };

    let config_text = std::fs::read_to_string(&args.config_path)
        .map_err(|e| format!("failed to read config {}: {e}", args.config_path.display()))?;
    validate_config(&config_text).map_err(|e| format!("invalid config: {e:?}"))?;
    let raw: RawConfig =
        toml::from_str(&config_text).map_err(|e| format!("failed to parse RawConfig: {e}"))?;

    let agents_text = std::fs::read_to_string(&args.agents_path)
        .map_err(|e| format!("failed to read agents {}: {e}", args.agents_path.display()))?;
    let agents_file =
        AgentsFile::parse(&agents_text).map_err(|e| format!("invalid agents.toml: {e}"))?;
    let agents = agents_file
        .directory()
        .map_err(|e| format!("failed to build agent directory: {e}"))?
        .shared();

    set_build_info(BuildInfo {
        sha: args.build_revision.clone(),
        channel: "staging".to_string(),
    });

    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut scene =
        SceneGraph::new_with_clock(args.width as f32, args.height as f32, Arc::clone(&clock));
    let startup = run_scene_startup(
        &raw,
        args.config_path.parent(),
        &mut scene,
        OsPreferences::default(),
    )
    .map_err(|e| format!("scene startup failed: {e}"))?;
    project_headless_dock(
        &mut scene,
        &raw,
        &startup.global_tokens,
        args.width,
        args.height,
    );

    let mut zones: Vec<String> = scene.zone_registry.zones.keys().cloned().collect();
    zones.sort();
    let dock_accepts: Vec<String> = scene
        .dock_types()
        .map(|(name, _)| name.to_string())
        .collect();

    let scene = Arc::new(Mutex::new(scene));
    let portals = PortalHandle::new(PortalHub::default(), Arc::clone(&clock));
    let safe_mode = Arc::new(AtomicBool::new(false));
    let shutdown = ShutdownToken::new();
    let scope_closer = ScopeCloseHandle::new();

    let mcp_config = McpServerConfig {
        startup: Some(StartupDiagnostics::new(startup.startup_warnings)),
        text_fit: None,
        foreground_resolver: None,
        raster_lookup: None,
        widget_transition_ms: tze_hud_config::tokens::resolve_motion_duration_ms(
            &startup.global_tokens,
            "motion.state.ms",
        ),
        publication_defaults: PublicationDefaults::default(),
        bind_addrs: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
        late_tailnet_port: None,
        agents,
        presents: None,
        surfaces: None,
        capture: None,
        restart: None,
        update: None,
        bind_gate: None,
        pairing: None,
        appearance: None,
    };

    let (mcp_task, addrs) = start_mcp_http_server_with_scope_closer(
        Arc::clone(&scene),
        mcp_config,
        shutdown.clone(),
        Some(portals.clone()),
        RenderWakeNotifier::default(),
        RenderWakeNotifier::default(),
        Arc::clone(&safe_mode),
        Some(scope_closer),
    )
    .await?;
    let mcp_addr = addrs[0];

    let theme_name = raw
        .design_tokens
        .as_ref()
        .and_then(|dt| dt.0.get("theme"))
        .cloned()
        .unwrap_or_else(|| "tonal-glass".to_string());

    emit_json(&json!({
        "event": "ready",
        "pid": std::process::id(),
        "mcp_addr": mcp_addr.to_string(),
        "mcp_url": format!("http://{mcp_addr}/mcp"),
        "status_url": format!("http://{mcp_addr}/admin/status?cpu=0"),
        "contract_version": args.contract_version,
        "build_revision": args.build_revision,
        "theme": theme_name,
        "token_count": startup.global_tokens.len(),
        "sample_tokens": sample_tokens(&startup.global_tokens),
        "zones": zones,
        "dock_accepts": dock_accepts,
    }))?;

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut explicit_quit = false;
    while let Some(raw_line) = lines.next_line().await? {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "quit" {
            explicit_quit = true;
            break;
        }
        if line == "safe_mode on" {
            let mut sc = scene.lock().await;
            if !safe_mode.load(Ordering::Acquire) {
                let now_us = sc.now_wall_us();
                let now_ms = now_us / 1_000;
                if let Ok(mut hub) = portals.hub.lock() {
                    hub.suspend_liveness(now_us);
                }
                safe_mode.store(true, Ordering::Release);
                sc.pause_widget_ttls();
                sc.suspend_all_leases(now_ms);
            }
            drop(sc);
            emit_json(&json!({"event": "safe_mode", "active": true}))?;
            continue;
        }
        if line == "safe_mode off" {
            let mut sc = scene.lock().await;
            if safe_mode.load(Ordering::Acquire) {
                let now_us = sc.now_wall_us();
                let now_ms = now_us / 1_000;
                if let Ok(mut hub) = portals.hub.lock() {
                    hub.resume_liveness(now_us);
                }
                sc.resume_all_leases(now_ms);
                sc.resume_widget_ttls();
                safe_mode.store(false, Ordering::Release);
            }
            drop(sc);
            emit_json(&json!({"event": "safe_mode", "active": false}))?;
            continue;
        }
        if let Some(key) = line.strip_prefix("token ") {
            let key = key.trim();
            emit_json(&json!({
                "event": "token",
                "key": key,
                "value": startup.global_tokens.get(key),
            }))?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("portal_reply ") {
            let mut parts = rest.splitn(4, ' ');
            match (parts.next(), parts.next(), parts.next(), parts.next()) {
                (Some(agent), Some(session), Some(portal_id), Some(text)) => {
                    let ns = if session == "-" {
                        agent.to_string()
                    } else {
                        tze_hud_scene::scope::scoped_namespace(agent, session)
                    };
                    let key = PortalKey::new(ns, portal_id.to_string());
                    let now_us = clock.now_us();
                    match portals.submit_reply(&key, text.to_string(), now_us) {
                        Some(sub) => match sub.result {
                            Ok(input_id) => emit_json(&json!({
                                "event": "portal_reply",
                                "ok": true,
                                "id": input_id,
                                "pending_input_count": sub.pending_input_count,
                            }))?,
                            Err(err) => emit_json(&json!({
                                "event": "portal_reply",
                                "ok": false,
                                "error": format!("{err:?}"),
                            }))?,
                        },
                        None => emit_json(&json!({
                            "event": "portal_reply",
                            "ok": false,
                            "error": "portal_hub_unavailable",
                        }))?,
                    }
                }
                _ => {
                    emit_json(&json!({
                        "event": "error",
                        "message": "usage: portal_reply <agent> <session|-> <portal_id> <text>",
                    }))?;
                }
            }
            continue;
        }
        emit_json(&json!({
            "event": "error",
            "message": format!("unknown command: {line}"),
        }))?;
    }

    shutdown.trigger(ShutdownReason::Clean);
    let _ = mcp_task.await;
    if explicit_quit {
        emit_json(&json!({"event": "shutdown", "ok": true}))?;
    }
    Ok(())
}
