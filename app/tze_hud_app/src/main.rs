#![windows_subsystem = "windows"]

//! # tze_hud — canonical runtime application binary
//!
//! This is the **production entrypoint** for the tze_hud windowed display runtime.
//! It is *not* a demo or example binary. Use this binary in deployment tooling and
//! operational automation.
//!
//! ## Startup options
//!
//! All options are available as CLI flags and, where applicable, as environment
//! variable overrides. Flags take priority over environment variables.
//!
//! | Flag                | Env var                | Default      | Description                              |
//! |---------------------|------------------------|--------------|------------------------------------------|
//! | `--config <path>`   | `TZE_HUD_CONFIG`       | (auto-resolved) | Path to TOML config file (`[runtime]` + `[[tabs]]` schema). |
//! | `--window-mode <m>` | `TZE_HUD_WINDOW_MODE`  | `fullscreen` | Window mode: `fullscreen` or `overlay`.  |
//! | `--width <px>`      | `TZE_HUD_WINDOW_WIDTH` | auto¹        | Window width in pixels.                  |
//! | `--height <px>`     | `TZE_HUD_WINDOW_HEIGHT`| auto¹        | Window height in pixels.                 |
//! | `--grpc-port <port>`| `TZE_HUD_GRPC_PORT`    | `50051`      | gRPC listen port (0 to disable).         |
//! | `--mcp-port <port>` | `TZE_HUD_MCP_PORT`     | `9090`       | MCP HTTP listen port (0 to disable).     |
//! | `--fps <n>`         | `TZE_HUD_FPS`          | `60`         | Target frames per second.                |
//! | `--debug-zones`     | `TZE_HUD_DEBUG_ZONES=1` | off          | Draw debug outlines around zones.        |
//! | `--quiescent-efficiency-emit <path>` | `TZE_HUD_QUIESCENT_EFFICIENCY_EMIT` | — | Emit a real event-driven efficiency artifact after settle + 60s observation. |
//! | `--quiescent-efficiency-scenario <name>` | `TZE_HUD_QUIESCENT_EFFICIENCY_SCENARIO` | `static` | Scenario for `--quiescent-efficiency-emit`: `static` (5s settle) or `dormant-with-content` (6s settle). |
//! | `--print-attach-info` | —                    | —            | Print the MCP attach-info block (endpoint URL, bearer-PSK auth rule, paste-ready MCP client config) and exit 0 without starting the runtime. Never prints the PSK. |
//! | `--help`            | —                      | —            | Print this help and exit.                |
//! | `--version`         | —                      | —            | Print version and exit.                  |
//!
//! ¹ In overlay mode the HUD opens one overlay per connected monitor, each at
//!   its native resolution; the primary keeps the zone layout (see
//!   `[displays.<NAME>]` in the config). Falls back to `1920` (width) / `1080`
//!   (height) if no monitor is detected (headless environment, no display
//!   server). Explicit `--width`/`--height` flags or
//!   `TZE_HUD_WINDOW_WIDTH`/`TZE_HUD_WINDOW_HEIGHT` env vars give a single
//!   window of that size on the primary. In fullscreen mode, `1920×1080` is the default (the compositor
//!   uses `Fullscreen::Borderless`, which always uses the monitor's native resolution).
//!
//! ## Config file resolution order
//!
//! 1. `--config <path>` CLI flag
//! 2. `$TZE_HUD_CONFIG` environment variable
//! 3. `./tze_hud.toml` in the current working directory
//! 4. `$XDG_CONFIG_HOME/tze_hud/config.toml` (Linux/macOS)
//! 5. `%APPDATA%\tze_hud\config.toml` (Windows)
//!
//! The loader schema is driven by `[runtime]` and `[[tabs]]` (plus optional
//! sections such as `[widget_bundles]` and `[design_tokens]`).
//! Legacy `[display]`/`[network]` config tables are not part of the current schema.
//!
//! ## Agents
//!
//! Agents authenticate with per-agent PSKs. Only each PSK's SHA-256 is stored,
//! in `agents.toml` next to the resolved config file (or in the platform
//! config dir, `tze_hud/agents.toml`, when there is none). A missing file means
//! nothing is paired yet; an unreadable or invalid one fails strict startup.
//!
//! In the canonical operator path, startup is fail-closed: a readable, valid
//! config file is required. Debug/dev
//! runs may explicitly opt into insecure fallback behavior by setting
//! `TZE_HUD_DEV_ALLOW_INSECURE_STARTUP=1`.
//! Passing `--config` with a path that does not exist or cannot be read is a
//! hard error.
//!
//! ## Examples
//!
//! ```sh
//! # Explicit fullscreen (any argument runs in place)
//! tze_hud --window-mode fullscreen
//!
//! # Overlay mode at 1280×720 with gRPC enabled
//! tze_hud --window-mode overlay --width 1280 --height 720 --grpc-port 50051
//!
//! # Load explicit config file
//! tze_hud --config /etc/tze_hud/config.toml
//!
//! # Disable gRPC (standalone compositor only)
//! tze_hud --grpc-port 0
//! ```
//!
//! On Windows a downloaded bare exe self-installs. A bare launch of the
//! installed exe uses the installed config and overlay mode, like autostart.

use std::path::{Path, PathBuf};

use tze_hud_config::{agents_file, agents_path_for, resolve_config_path, validate_config};
use tze_hud_runtime::launch::Source;
use tze_hud_runtime::operator::handoff::{self, HandoffChild};
use tze_hud_runtime::operator::install::{self, Acquire, Action, InstallPaths};
use tze_hud_runtime::operator::logs::{self, LogPaths};
use tze_hud_runtime::window::{WindowConfig, WindowMode};
use tze_hud_runtime::windowed::{
    QuiescentScenario, Relaunch, WindowedConfig, WindowedQuiescentEfficiencyConfig, WindowedRuntime,
};
use tze_hud_scene::config::AgentDirectory;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GIT_SHA: &str = env!("TZE_HUD_GIT_SHA");
const BIN_NAME: &str = "tze_hud";
const DEV_ALLOW_INSECURE_STARTUP_ENV: &str = "TZE_HUD_DEV_ALLOW_INSECURE_STARTUP";
/// Written to `%APPDATA%\tze_hud\config.toml` on first install. Carries no
/// `[agents]`: agents are paired into `agents.toml` beside it.
const DEFAULT_CONFIG: &str = include_str!("../config/production.toml");

fn print_help() {
    println!(
        r#"{BIN_NAME} {VERSION} ({GIT_SHA})
Canonical tze_hud windowed display runtime.

USAGE:
    {BIN_NAME} [OPTIONS]

OPTIONS:
    --config <path>        Path to TOML config file
                           (env: TZE_HUD_CONFIG; auto-resolved if omitted)
    --window-mode <mode>   Window mode: fullscreen | overlay  [default: fullscreen;
                           installed Windows bare launch: overlay]
                           (env: TZE_HUD_WINDOW_MODE)
    --width <px>           Window width in pixels  [default: auto-detect in overlay mode, 1920 otherwise]
                           (env: TZE_HUD_WINDOW_WIDTH)
    --height <px>          Window height in pixels  [default: auto-detect in overlay mode, 1080 otherwise]
                           (env: TZE_HUD_WINDOW_HEIGHT)
    --grpc-port <port>     gRPC listen port; 0 to disable  [default: 50051]
                           (env: TZE_HUD_GRPC_PORT)
    --mcp-port <port>      MCP HTTP listen port; 0 to disable  [default: 9090]
                           (env: TZE_HUD_MCP_PORT)
    --fps <n>              Target frames per second  [default: 60]
                           (env: TZE_HUD_FPS)
    --debug-zones          Draw debug outlines around zones
                           (env: TZE_HUD_DEBUG_ZONES=1)
    --quiescent-efficiency-emit <path>
                           Measure an event-driven windowed runtime for its
                           mandatory settle plus 60s interval, emit JSON, and exit.
                           Requires a constrained software-renderer CI invocation.
                           (env: TZE_HUD_QUIESCENT_EFFICIENCY_EMIT)
    --quiescent-efficiency-scenario <name>
                           Scenario for --quiescent-efficiency-emit:
                           static | dormant-with-content  [default: static]
                           (env: TZE_HUD_QUIESCENT_EFFICIENCY_SCENARIO)
    --print-attach-info    Print the MCP attach-info block (endpoint URL, the
                           bearer-PSK auth rule, and a paste-ready MCP
                           client config snippet) and exit 0 WITHOUT starting the
                           runtime. Honours --config / --mcp-port / --grpc-port
                           so the printed info matches the runtime it describes. Never prints the PSK value.
    --allow-remote         Explicit Windows-only UAC helper: allow this executable
                           on its TCP listen ports from the tailnet; retain full undo.
    --disallow-remote      Restore the saved allow/BLOCK state for this executable.
    --install              Install per user (%LOCALAPPDATA%\Programs\tze_hud), register
                           autostart, and relaunch. A bare launch with no arguments
                           from outside the install dir does this automatically;
                           the installed bare exe uses the installed config and
                           overlay mode, like autostart. Any argument runs in place.
    --uninstall            Remove autostart and the install dir and stop the running
                           instance. Keeps %APPDATA%\tze_hud (config, paired agents).
    --purge                With --uninstall: also delete %APPDATA%\tze_hud and
                           %LOCALAPPDATA%\tze_hud (config, agents, logs)
    --pair                 Ask the running instance to show a pairing code on the
                           HUD, then exit. An agent trades the code for its key
                           with POST /pair (the HUD's pairing chord, default Ctrl+Shift+F10, does the same).
    --handoff              Wait up to 35 s for a previous instance to exit instead
                           of exiting 0 because one is already running
    --handoff <ip:port:nonce>
                           Internal (POST /admin/restart): started by a running
                           instance, which this one replaces once its first frame
                           is up. Not for manual use.
    --updated-from <sha>   Internal (POST /admin/update): the previous build's sha;
                           shows the "Updated to ..." toast. Not for manual use.
    --help                 Print this help and exit
    --version              Print version and exit

NOTES:
    This binary is the canonical production entrypoint for tze_hud. It starts
    the windowed display runtime with a real wgpu swapchain and winit event loop.
    For headless/CI usage, use the tze_hud_runtime crate directly with
    HeadlessRuntime.

    Canonical startup is fail-closed: a readable, valid config file is required.
    Agents authenticate with per-agent PSKs whose SHA-256 hashes live in
    agents.toml next to the config file; an invalid agents.toml fails startup.
    For debug/dev runs only, set TZE_HUD_DEV_ALLOW_INSECURE_STARTUP=1 to permit
    fallback startup behavior without a config file. In canonical startup, the
    required config file uses the loader schema rooted at [runtime] and [[tabs]]
    (plus optional sections such as [widget_bundles] and [design_tokens]). In insecure dev mode, the same schema applies when a
    config file is provided. Legacy [display]/[network] tables are unsupported.
    CLI flags override individual settings from the config file.
    Passing --config with a path that does not exist or cannot be read is an error.
"#,
    );
}

fn finish_remote(result: Result<String, String>) -> ! {
    use std::io::Write;
    let code = match result {
        Ok(message) => {
            println!("{message}");
            0
        }
        Err(message) => {
            eprintln!("firewall: {message}");
            1
        }
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code)
}

fn print_version() {
    println!("{BIN_NAME} {VERSION} ({GIT_SHA})");
}

/// Parsed startup options.
#[derive(Debug)]
struct StartupOptions {
    config_path: Option<String>,
    window_mode: WindowMode,
    width: u32,
    height: u32,
    /// Whether `width` was explicitly set via `--width` or `TZE_HUD_WINDOW_WIDTH`.
    ///
    /// When `false` (the default), overlay mode auto-detects the primary monitor
    /// resolution at startup and ignores the default `width` value.
    explicit_width: bool,
    /// Whether `height` was explicitly set via `--height` or `TZE_HUD_WINDOW_HEIGHT`.
    ///
    /// When `false` (the default), overlay mode auto-detects the primary monitor
    /// resolution at startup and ignores the default `height` value.
    explicit_height: bool,
    grpc_port: u16,
    mcp_port: u16,
    fps: u32,
    answer_window_ms: u32,
    /// When true, render zone boundaries with colored debug tints.
    debug_zones: bool,
    /// Which of the panel-visible settings a flag or variable set.
    sources: tze_hud_runtime::launch::LaunchSources,
    /// Path for a bounded real-runtime quiescent-efficiency artifact.
    quiescent_efficiency_emit: Option<String>,
    /// Scenario name for `--quiescent-efficiency-emit` (`static` or `dormant-with-content`).
    quiescent_efficiency_scenario: QuiescentScenario,
    /// When true, print the MCP attach-info block (endpoint URL, the
    /// bearer-PSK auth rule, and a paste-ready MCP client config
    /// snippet) and exit 0 *without* starting the runtime.
    print_attach_info: bool,
    /// `--install`: install per user even when args are present.
    install: bool,
    /// Explicit one-shot firewall command; never part of installation.
    remote_action: Option<tze_hud_runtime::remote_firewall::RemoteAction>,
    /// `--uninstall`: reverse the install and exit.
    uninstall: bool,
    /// `--purge` (with `--uninstall`): also delete config and data dirs.
    purge: bool,
    /// `--pair`: ask the running instance to open pairing, then exit.
    pair: bool,
    /// `--handoff`: wait for a previous instance to exit before starting.
    handoff: bool,
    /// `--handoff <spec>`: started by a running instance's restart; report
    /// ready after the first frame and take over from it.
    handoff_child: Option<handoff::ChildSpec>,
    /// `--updated-from <sha>`: started by `POST /admin/update`; show the
    /// "Updated to..." toast. The value is the previous build's sha.
    updated_from: Option<String>,
}

impl Default for StartupOptions {
    fn default() -> Self {
        Self {
            config_path: None,
            window_mode: WindowMode::Fullscreen,
            width: 1920,
            height: 1080,
            explicit_width: false,
            explicit_height: false,
            grpc_port: tze_hud_config::DEFAULT_GRPC_PORT,
            mcp_port: tze_hud_config::DEFAULT_MCP_PORT,
            fps: tze_hud_config::DEFAULT_FPS,
            answer_window_ms: tze_hud_config::DEFAULT_ANSWER_WINDOW_MS,
            debug_zones: false,
            sources: Default::default(),
            quiescent_efficiency_emit: None,
            quiescent_efficiency_scenario: QuiescentScenario::StaticScene,
            print_attach_info: false,
            install: false,
            remote_action: None,
            uninstall: false,
            purge: false,
            pair: false,
            handoff: false,
            handoff_child: None,
            updated_from: None,
        }
    }
}

#[derive(Debug)]
enum StartupAction<T> {
    Normal(StartupOptions, T),
    Remote(
        tze_hud_runtime::remote_firewall::RemoteAction,
        StartupOptions,
    ),
    Child(tze_hud_runtime::remote_firewall::ChildRequest),
}

/// An installed Windows bare launch uses the same explicit arguments as
/// autostart. Keep these effective arguments for restart/update as well.
fn runtime_launch_args(
    raw_args: &[String],
    current_exe: &std::path::Path,
    paths: &InstallPaths,
    windows: bool,
) -> Vec<String> {
    if windows && raw_args.is_empty() && install::same_path(current_exe, &paths.exe) {
        paths
            .launch_args()
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    } else {
        raw_args.to_vec()
    }
}

/// One-shot helpers must never open ordinary environment-selected log files,
/// including when rejecting private input. Only normal startup initializes them.
fn prepare_startup<T>(
    args: &[String],
    get_env: impl Fn(&'static str) -> Option<std::ffi::OsString>,
    initialize_normal: impl FnOnce(&StartupOptions) -> T,
) -> Result<StartupAction<T>, String> {
    if let Some(request) = tze_hud_runtime::remote_firewall::parse_private_child(args)? {
        return Ok(StartupAction::Child(request));
    }
    let opts = parse_options(args, get_env)?;
    if let Some(action) = opts.remote_action {
        return Ok(StartupAction::Remote(action, opts));
    }
    let normal = initialize_normal(&opts);
    Ok(StartupAction::Normal(opts, normal))
}

/// Resolve once for normal startup, before opening logs. Loading later reuses
/// this exact identity, including absolute interpretation of relative paths.
fn normal_startup_paths(
    config: Option<&str>,
    cwd: &Path,
    resolve: impl FnOnce(Option<&str>) -> Result<String, Vec<String>>,
    select_logs: impl FnOnce(Option<&Path>) -> LogPaths,
) -> (Result<String, Vec<String>>, LogPaths) {
    let selected = resolve(config).map(|path| {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }
        .to_string_lossy()
        .into_owned()
    });
    let logs = select_logs(selected.as_deref().ok().map(Path::new));
    (selected, logs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupSecurityMode {
    Strict,
    DevInsecureOverride,
}

fn startup_security_mode_for_env(
    dev_override_env: Option<&str>,
    is_debug_build: bool,
) -> StartupSecurityMode {
    if is_debug_build && dev_override_env == Some("1") {
        StartupSecurityMode::DevInsecureOverride
    } else {
        StartupSecurityMode::Strict
    }
}

fn startup_security_mode() -> StartupSecurityMode {
    startup_security_mode_for_env(
        std::env::var(DEV_ALLOW_INSECURE_STARTUP_ENV)
            .ok()
            .as_deref(),
        cfg!(debug_assertions),
    )
}

/// Load the paired agents from `agents.toml` beside the config file (or in the
/// platform config dir with no config). A missing file is an empty store; an
/// unreadable or invalid one fails strict startup.
fn load_agents(
    config_file_path: Option<&str>,
    security_mode: StartupSecurityMode,
) -> AgentDirectory {
    let Some(path) = agents_path_for(config_file_path.map(std::path::Path::new)) else {
        tracing::warn!("no platform config dir for agents.toml; no agent can authenticate");
        return AgentDirectory::default();
    };
    match agents_file::load(&path).and_then(|file| file.directory()) {
        Ok(agents) => {
            if agents.is_empty() {
                tracing::warn!(
                    path = %path.display(),
                    "no paired agents; no agent can authenticate until one is paired"
                );
            } else {
                tracing::info!(path = %path.display(), "paired agents loaded");
            }
            agents
        }
        Err(e) if security_mode == StartupSecurityMode::Strict => {
            eprintln!("error: {}: {e}", path.display());
            std::process::exit(1);
        }
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "agents file unusable; no agent can authenticate"
            );
            AgentDirectory::default()
        }
    }
}

/// Only send coordinates over the handoff channel. Neither the source nor the
/// parser diagnostic is safe to copy into the panel or admin status.
fn report_invalid_config(spec: &handoff::ChildSpec, source: &str) -> std::io::Result<()> {
    use std::io::{Read, Write};
    use std::time::Duration;
    let timeout = Duration::from_secs(2);
    let location = match tze_hud_config::loader::TzeHudConfig::parse(source) {
        Err(e) => format!("[{},{}]", e.line, e.column),
        Ok(_) => "null".into(),
    };
    let mut stream = std::net::TcpStream::connect_timeout(&spec.addr, timeout)?;
    stream.set_write_timeout(Some(timeout))?;
    stream.set_read_timeout(Some(timeout))?;
    writeln!(stream, "CONFIG {} {location}", spec.nonce)?;
    // Keep the child alive until the parent consumes the report. An older
    // parent drops unknown reports and will still see the ordinary exit code.
    let _ = stream.read(&mut [0])?;
    Ok(())
}

fn validate_config_toml_for_startup(toml_src: &str) -> Result<(), String> {
    validate_config(toml_src).map_err(|errors| {
        let mut rendered = String::new();
        for (idx, err) in errors.iter().enumerate() {
            if idx > 0 {
                rendered.push_str("; ");
            }
            rendered.push_str(&format!(
                "[{:?}] {} (expected: {}, got: {}, hint: {})",
                err.code, err.field_path, err.expected, err.got, err.hint
            ));
        }
        format!(
            "config validation failed with {} error(s): {}",
            errors.len(),
            rendered
        )
    })
}

fn parse_emit_path(value: String, source: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        Err(format!("{source} requires a non-empty path"))
    } else {
        Ok(value)
    }
}

fn parse_quiescent_scenario(value: &str, source: &str) -> Result<QuiescentScenario, String> {
    match value.trim() {
        "static" | "quiescent_static_scene" => Ok(QuiescentScenario::StaticScene),
        "dormant-with-content" | "dormant_with_content" => {
            Ok(QuiescentScenario::DormantWithContent)
        }
        other => Err(format!(
            "{source}: expected 'static' or 'dormant-with-content', got {other:?}"
        )),
    }
}

/// Parse startup options from CLI arguments and environment variables.
///
/// CLI flags take priority over environment variables.
fn parse_options(
    args: &[String],
    get_env: impl Fn(&'static str) -> Option<std::ffi::OsString>,
) -> Result<StartupOptions, String> {
    let text = |key| get_env(key)?.into_string().ok();
    let mut opts = StartupOptions::default();
    let mut scan = 0;
    while scan < args.len() {
        let arg = args[scan].as_str();
        let action = match arg {
            "--allow-remote" => Some(tze_hud_runtime::remote_firewall::RemoteAction::Allow),
            "--disallow-remote" => Some(tze_hud_runtime::remote_firewall::RemoteAction::Disallow),
            _ => None,
        };
        if let Some(action) = action {
            if opts.remote_action.replace(action).is_some() {
                return Err("choose --allow-remote or --disallow-remote exactly once".into());
            }
        }
        if matches!(
            arg,
            "--config"
                | "--window-mode"
                | "--width"
                | "--height"
                | "--grpc-port"
                | "--mcp-port"
                | "--fps"
                | "--updated-from"
                | "--quiescent-efficiency-emit"
                | "--quiescent-efficiency-scenario"
        ) || (arg == "--handoff"
            && args
                .get(scan + 1)
                .is_some_and(|value| !value.starts_with("--")))
        {
            scan += 1;
        }
        scan += 1;
    }
    let mut remote_mcp_override = false;
    let mut remote_grpc_override = false;
    if opts.remote_action.is_some() {
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--allow-remote" | "--disallow-remote" => {}
                "--config" => {
                    i += 1;
                }
                "--mcp-port" => {
                    remote_mcp_override = true;
                    i += 1;
                }
                "--grpc-port" => {
                    remote_grpc_override = true;
                    i += 1;
                }
                _ => {
                    return Err(format!(
                        "{} cannot be mixed with a remote command; only --config and listen-port overrides are accepted",
                        args[i]
                    ));
                }
            }
            i += 1;
        }
    }

    // Unrelated startup environment cannot obstruct an undo or retarget a child.
    // Normal startup retains its existing environment parsing behavior.
    if opts.remote_action.is_none() {
        // Apply environment variables first (lowest priority).
        if let Some(v) = text("TZE_HUD_WINDOW_MODE") {
            opts.window_mode = parse_window_mode(&v)?;
            opts.sources.window_mode = Source::Env("TZE_HUD_WINDOW_MODE");
        }
        if let Some(v) = text("TZE_HUD_WINDOW_WIDTH") {
            opts.width = v
                .parse::<u32>()
                .map_err(|_| format!("TZE_HUD_WINDOW_WIDTH: invalid integer: {v:?}"))?;
            opts.explicit_width = true;
            opts.sources.window_width = Source::Env("TZE_HUD_WINDOW_WIDTH");
        }
        if let Some(v) = text("TZE_HUD_WINDOW_HEIGHT") {
            opts.height = v
                .parse::<u32>()
                .map_err(|_| format!("TZE_HUD_WINDOW_HEIGHT: invalid integer: {v:?}"))?;
            opts.explicit_height = true;
            opts.sources.window_height = Source::Env("TZE_HUD_WINDOW_HEIGHT");
        }
        if let Some(v) = text("TZE_HUD_GRPC_PORT") {
            opts.grpc_port = v
                .parse::<u16>()
                .map_err(|_| format!("TZE_HUD_GRPC_PORT: invalid port: {v:?}"))?;
            opts.sources.grpc_port = Source::Env("TZE_HUD_GRPC_PORT");
        }
        if let Some(v) = text("TZE_HUD_MCP_PORT") {
            opts.mcp_port = v
                .parse::<u16>()
                .map_err(|_| format!("TZE_HUD_MCP_PORT: invalid port: {v:?}"))?;
            opts.sources.mcp_port = Source::Env("TZE_HUD_MCP_PORT");
        }
        if let Some(v) = text("TZE_HUD_FPS") {
            opts.fps = v
                .parse::<u32>()
                .map_err(|_| format!("TZE_HUD_FPS: invalid integer: {v:?}"))?;
            opts.sources.fps = Source::Env("TZE_HUD_FPS");
        }
        if text("TZE_HUD_DEBUG_ZONES").as_deref() == Some("1") {
            opts.debug_zones = true;
            opts.sources.debug_zones = Source::Env("TZE_HUD_DEBUG_ZONES");
        }
        if get_env("TZE_HUD_FILE_LOG").is_some() {
            opts.sources.log_level = Source::Env("TZE_HUD_FILE_LOG");
        }
        if let Some(v) = text("TZE_HUD_QUIESCENT_EFFICIENCY_EMIT") {
            opts.quiescent_efficiency_emit =
                Some(parse_emit_path(v, "TZE_HUD_QUIESCENT_EFFICIENCY_EMIT")?);
        }
        if let Some(v) = text("TZE_HUD_QUIESCENT_EFFICIENCY_SCENARIO") {
            opts.quiescent_efficiency_scenario =
                parse_quiescent_scenario(&v, "TZE_HUD_QUIESCENT_EFFICIENCY_SCENARIO")?;
        }
    } else if opts.remote_action == Some(tze_hud_runtime::remote_firewall::RemoteAction::Allow) {
        for (cli_override, variable, destination) in [
            (remote_mcp_override, "TZE_HUD_MCP_PORT", &mut opts.mcp_port),
            (
                remote_grpc_override,
                "TZE_HUD_GRPC_PORT",
                &mut opts.grpc_port,
            ),
        ] {
            if !cli_override {
                if let Some(value) = text(variable) {
                    *destination = value
                        .parse::<u16>()
                        .map_err(|_| format!("{variable}: invalid listen port"))?;
                }
            }
        }
    }
    // Parse CLI flags (override env vars).
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                // The console is already attached once at the top of `main`,
                // so the help text reaches the launching terminal
                // on Windows without a per-arm attach here.
                print_help();
                // `process::exit` skips destructors, so flush the buffered
                // text first — matching the `--print-attach-info` pattern
                // below (Gemini review on PR #1143).
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                print_version();
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            "--print-attach-info" => {
                // Handled after parsing completes (main), so all attach-relevant
                // flags (--config, --mcp-port, --grpc-port)
                // are already applied. Does not start the runtime.
                opts.print_attach_info = true;
            }
            "--allow-remote" | "--disallow-remote" => {}
            "--install" => opts.install = true,
            "--uninstall" => opts.uninstall = true,
            "--purge" => opts.purge = true,
            "--updated-from" => {
                i += 1;
                let sha = args
                    .get(i)
                    .filter(|v| {
                        (7..=40).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                    .ok_or("--updated-from requires a hex git sha")?;
                opts.updated_from = Some(sha.clone());
            }
            "--pair" => opts.pair = true,
            "--handoff" => match args.get(i + 1).filter(|next| !next.starts_with("--")) {
                // A restart's `--handoff <ip:port:nonce>`.
                Some(spec) => {
                    opts.handoff_child = Some(
                        handoff::ChildSpec::parse(spec).map_err(|e| format!("--handoff: {e}"))?,
                    );
                    i += 1;
                }
                None => opts.handoff = true,
            },
            "--config" => {
                i += 1;
                opts.config_path = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| "--config requires a path argument".to_string())?,
                );
            }
            "--window-mode" => {
                i += 1;
                let val = args.get(i).ok_or_else(|| {
                    "--window-mode requires an argument: fullscreen | overlay".to_string()
                })?;
                opts.window_mode = parse_window_mode(val)?;
                opts.sources.window_mode = Source::Flag("--window-mode");
            }
            "--width" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--width requires a pixel count argument".to_string())?;
                opts.width = val
                    .parse::<u32>()
                    .map_err(|_| format!("--width: invalid integer: {val:?}"))?;
                opts.explicit_width = true;
                opts.sources.window_width = Source::Flag("--width");
            }
            "--height" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--height requires a pixel count argument".to_string())?;
                opts.height = val
                    .parse::<u32>()
                    .map_err(|_| format!("--height: invalid integer: {val:?}"))?;
                opts.explicit_height = true;
                opts.sources.window_height = Source::Flag("--height");
            }
            "--grpc-port" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--grpc-port requires a port number argument".to_string())?;
                opts.grpc_port = val
                    .parse::<u16>()
                    .map_err(|_| format!("--grpc-port: invalid port: {val:?}"))?;
                opts.sources.grpc_port = Source::Flag("--grpc-port");
            }
            "--mcp-port" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--mcp-port requires a port number argument".to_string())?;
                opts.mcp_port = val
                    .parse::<u16>()
                    .map_err(|_| format!("--mcp-port: invalid port: {val:?}"))?;
                opts.sources.mcp_port = Source::Flag("--mcp-port");
            }
            "--fps" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--fps requires an integer argument".to_string())?;
                opts.fps = val
                    .parse::<u32>()
                    .map_err(|_| format!("--fps: invalid integer: {val:?}"))?;
                opts.sources.fps = Source::Flag("--fps");
            }
            "--debug-zones" => {
                opts.debug_zones = true;
                opts.sources.debug_zones = Source::Flag("--debug-zones");
            }
            "--quiescent-efficiency-emit" => {
                i += 1;
                let path = args.get(i).cloned().ok_or_else(|| {
                    "--quiescent-efficiency-emit requires a path argument".to_string()
                })?;
                opts.quiescent_efficiency_emit =
                    Some(parse_emit_path(path, "--quiescent-efficiency-emit")?);
            }
            "--quiescent-efficiency-scenario" => {
                i += 1;
                let val = args.get(i).cloned().ok_or_else(|| {
                    "--quiescent-efficiency-scenario requires static|dormant-with-content"
                        .to_string()
                })?;
                opts.quiescent_efficiency_scenario =
                    parse_quiescent_scenario(&val, "--quiescent-efficiency-scenario")?;
            }
            flag if flag.starts_with('-') => {
                return Err(format!(
                    "unknown flag: {flag}\nRun '{BIN_NAME} --help' for usage."
                ));
            }
            _ => {
                return Err(format!(
                    "unexpected positional argument: {}\nRun '{BIN_NAME} --help' for usage.",
                    args[i]
                ));
            }
        }
        i += 1;
    }

    if opts.install && opts.uninstall {
        return Err("--install and --uninstall cannot be used together".to_string());
    }
    if opts.purge && !opts.uninstall {
        return Err("--purge is only valid with --uninstall".to_string());
    }

    if opts.remote_action == Some(tze_hud_runtime::remote_firewall::RemoteAction::Allow)
        && opts.mcp_port == 0
        && opts.grpc_port == 0
    {
        return Err("--allow-remote requires at least one nonzero listen port".into());
    }
    Ok(opts)
}

fn parse_window_mode(s: &str) -> Result<WindowMode, String> {
    match s.to_lowercase().as_str() {
        "fullscreen" => Ok(WindowMode::Fullscreen),
        "overlay" => Ok(WindowMode::Overlay),
        other => Err(format!(
            "unknown window mode: {other:?}; expected \"fullscreen\" or \"overlay\""
        )),
    }
}

/// On Windows, reattach the process's standard handles to the launching
/// terminal's console.
///
/// This binary is a GUI-subsystem app (`#![windows_subsystem = "windows"]`), so a
/// launch from PowerShell/cmd gives the process *no* console and `print!` output
/// is silently discarded unless the caller redirected the standard handles.
/// `AttachConsole(ATTACH_PARENT_PROCESS)` binds the standard handles to the
/// parent's console, but only when a handle is not already set — so an explicit
/// redirect (`tze_hud --print-attach-info > info.txt`) is preserved. It is a
/// harmless no-op when there is no parent console (e.g. a double-click launch,
/// which has no terminal to show the block on anyway).
///
/// Called ONCE at the very top of `main`. A single early attach
/// covers every output path — `--help`/`--version`, `--print-attach-info`, the
/// `tracing` log stream, and every startup `eprintln!` + `exit(1)` failure —
/// so no per-path call is needed. It never `AllocConsole`s, so the double-click
/// happy path shows no flashing console window.
///
/// Empirically verified live on the hud-windows VM testhost:
/// `AttachConsole` alone — with no `CONOUT$`/`CONIN$` reopen or `SetStdHandle`
/// call, which the canonical hybrid console/GUI C/C++ pattern normally
/// requires — is sufficient for Rust's `println!`/`eprintln!` here. A prior
/// review flagged this as unconfirmed (PR #1112 only verified the FFI links
/// compiled, not that output actually became visible). Live-tested `--version`,
/// `--help`, and an invalid-flag error path from both a real interactive
/// `cmd.exe` and `powershell.exe` session (no redirection) against this exact
/// binary: all three printed correctly in both shells. An A/B negative control
/// (same matrix, same binary, with this call's only production call site
/// disabled) confirmed the output is silent without it — this call is the
/// actual cause, not a coincidence of the test setup. The likely reason the
/// classic C/C++ `freopen` step is unnecessary here: Rust's `Stdout`/`Stderr`
/// resolve `GetStdHandle` lazily on first use (no CRT-buffered `FILE*` bound
/// at process start), and that first use happens after this call already ran,
/// by which point `GetStdHandle` resolves against the newly-attached console.
#[cfg(windows)]
fn attach_parent_console() {
    // (DWORD)-1 — attach to the console of the parent process.
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    // Safety: FFI call into kernel32 with a constant argument; it touches no
    // memory we own and is defined to no-op / fail cleanly when the process
    // already has (or has no) console.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Non-Windows platforms already run the fast path on a normal console; nothing
/// to attach.
#[cfg(not(windows))]
#[inline]
fn attach_parent_console() {}

/// On Windows, ignore CTRL+C for the calling process.
///
/// Before hoisting `attach_parent_console` to run unconditionally at the top
/// of `main`, the console attach only ever happened on a fast-exit path
/// (`--help`/`--version`/`--print-attach-info`), each immediately followed by
/// `process::exit`, so the process was attached to the launching terminal's
/// console for a negligible window. Now the long-running canonical runtime
/// path attaches too and stays attached for the process's entire lifetime.
/// Windows delivers CTRL_C_EVENT to every process sharing a console by
/// default, and this binary installs no handler of its own — so an operator
/// pressing Ctrl+C in that terminal for an unrelated reason (or out of habit)
/// could kill the running HUD process, which never had this failure mode
/// before (a GUI-subsystem process has no console at all by default, so it
/// was never Ctrl+C-reachable in the first place).
///
/// `SetConsoleCtrlHandler(NULL, TRUE)` is the documented WinAPI idiom for
/// "ignore CTRL+C input for the calling process" — it affects CTRL_C_EVENT
/// only. CTRL_BREAK_EVENT, window-close, logoff, and shutdown console events
/// are untouched and keep their OS default handling, so the process remains
/// stoppable through those paths; this narrowly restores the previous
/// invariant (immune to console Ctrl+C) rather than removing an existing
/// shutdown mechanism (none existed).
#[cfg(windows)]
fn ignore_console_ctrl_c() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler_routine: *const core::ffi::c_void, add: i32) -> i32;
    }
    // Safety: FFI call into kernel32 with a null handler routine and a
    // constant `add` flag; touches no memory we own. A NULL `HandlerRoutine`
    // with `Add = TRUE` is documented to mean "ignore CTRL+C input" rather
    // than "install this callback," so no callback trampoline is needed.
    unsafe {
        let _ = SetConsoleCtrlHandler(core::ptr::null(), 1);
    }
}

/// Non-Windows platforms never attach to a console in the first place, so
/// there is nothing to shield from console control events.
#[cfg(not(windows))]
#[inline]
fn ignore_console_ctrl_c() {}

/// Compute the attach-info block for the current startup options.
///
/// Resolves the same config the runtime would use (honouring `--config`) for the
/// informational `config:` line, and derives the MCP/gRPC endpoint addresses from
/// the resolved ports so the printed info matches the runtime it
/// describes. Rendering is delegated to
/// `tze_hud_runtime::windowed::render_attach_info` — the single source of truth
/// for the attach block, shared with the startup banner so the two never drift.
///
/// The returned block never contains the PSK: only ports/addresses and the
/// config path are passed down, and the JSON snippet uses a PSK placeholder.
fn render_attach_info_block(opts: &StartupOptions) -> String {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    // The endpoint a local client connects to; the runtime also listens on the
    // host's Tailscale addresses.
    let host: IpAddr = Ipv4Addr::LOCALHOST.into();
    let mcp_addr = (opts.mcp_port != 0).then(|| SocketAddr::new(host, opts.mcp_port));
    let grpc_addr = (opts.grpc_port != 0).then(|| SocketAddr::new(host, opts.grpc_port));

    // Resolve the config path the runtime would load (honours --config, env, and
    // platform defaults) purely for the informational line. Attach-info never
    // requires a readable/valid config — a resolution failure is simply reported
    // as "none resolved" rather than fail-closed as in canonical startup.
    let config_path = resolve_config_path(opts.config_path.as_deref()).ok();

    let mut block =
        tze_hud_runtime::windowed::render_attach_info(mcp_addr, grpc_addr, config_path.as_deref());
    block.push('\n');
    block
}

/// Fill the settings no flag or variable set from `[runtime]` in the
/// config, recording that they came from there.
fn apply_runtime_config(opts: &mut StartupOptions, config_toml: Option<&str>) {
    let Some(runtime) = config_toml.and_then(tze_hud_config::runtime_section) else {
        return;
    };
    let sources = &mut opts.sources;
    sources
        .mcp_port
        .take_config(&mut opts.mcp_port, runtime.mcp_port);
    sources
        .grpc_port
        .take_config(&mut opts.grpc_port, runtime.grpc_port);
    sources.fps.take_config(&mut opts.fps, runtime.fps);
    sources
        .answer_window_ms
        .take_config(&mut opts.answer_window_ms, runtime.answer_window_ms);
    sources
        .debug_zones
        .take_config(&mut opts.debug_zones, runtime.debug_zones);
    let mut level = String::new();
    if sources.log_level.take_config(&mut level, runtime.log_level) {
        if let Err(e) = tze_hud_runtime::operator::logs::set_file_level(&level) {
            tracing::warn!(level, error = %e, "config log_level not applied");
        }
    }
}

/// Stdout logging (gated by `TZE_HUD_LOG`, JSON if `TZE_HUD_LOG_JSON=1`) plus
/// a durable plain-text file in the log directory (`info` unless
/// `TZE_HUD_FILE_LOG` says otherwise), because the overlay has no console.
fn init_logging() {
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, fmt};

    let stdout_filter = EnvFilter::from_env("TZE_HUD_LOG");
    let stdout = if std::env::var("TZE_HUD_LOG_JSON").as_deref() == Ok("1") {
        fmt::layer().json().with_filter(stdout_filter).boxed()
    } else {
        fmt::layer().with_filter(stdout_filter).boxed()
    };

    let log_path = tze_hud_runtime::operator::logs::log_path();
    let (file, file_err) = match tze_hud_runtime::operator::logs::RotatingFile::open(
        log_path.clone(),
        tze_hud_runtime::operator::logs::MAX_LOG_BYTES,
    ) {
        Ok(f) => (Some(f), None),
        Err(e) => (None, Some(e)),
    };
    let file_layer = file.map(|f| {
        // An env filter can be any directive string; the panel's level row
        // then shows it pinned. Otherwise the level is reloadable.
        let initial = std::env::var("TZE_HUD_FILE_LOG")
            .unwrap_or_else(|_| tze_hud_config::DEFAULT_LOG_LEVEL.to_owned());
        let (layer, set_level) = file_log_layer(
            move || tze_hud_runtime::operator::logs::LogWriter(f.clone()),
            &initial,
        );
        tze_hud_runtime::operator::logs::install_file_level(&initial, set_level);
        layer
    });
    tracing_subscriber::registry()
        .with(stdout)
        .with(file_layer)
        .init();
    match file_err {
        None => tracing::info!(path = %log_path.display(), "log file"),
        Some(e) => {
            tracing::warn!(path = %log_path.display(), error = %e, "log file unavailable; logging to stdout only")
        }
    }
}

/// The log file's layer, filtered at `initial`, and a setter that changes
/// the filter while the HUD runs (the control panel's Log level row).
#[allow(clippy::type_complexity)]
fn file_log_layer<S, W>(
    writer: W,
    initial: &str,
) -> (
    impl tracing_subscriber::Layer<S> + use<S, W>,
    Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
)
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    use tracing_subscriber::Layer;
    use tracing_subscriber::{EnvFilter, fmt};
    let (filter, handle) = tracing_subscriber::reload::Layer::new(EnvFilter::new(initial));
    let set_level = Box::new(move |level: &str| {
        handle
            .reload(EnvFilter::new(level))
            .map_err(|e| e.to_string())
    });
    let layer = fmt::layer()
        .with_ansi(false)
        .with_writer(writer)
        .with_filter(filter);
    (layer, set_level)
}

/// `--install` / bare first launch: install, then exit; the installed copy runs.
fn run_install(current_exe: &std::path::Path, paths: &InstallPaths) -> ! {
    match install::install(current_exe, paths, DEFAULT_CONFIG) {
        Ok(staged) => {
            tracing::info!(
                exe = %paths.exe.display(),
                config = %paths.config_file.display(),
                config_written = staged.config_written,
                "installed; relaunched from the install dir"
            );
            println!("installed to {}", paths.install_dir.display());
            std::process::exit(0);
        }
        Err(e) => {
            tracing::error!(error = %e, "install failed");
            eprintln!("error: install failed: {e}");
            std::process::exit(1);
        }
    }
}

/// `--uninstall [--purge]`: reverse the install, then exit.
fn run_uninstall(paths: &InstallPaths, purge: bool) -> ! {
    match install::uninstall(paths, purge) {
        Ok(()) => {
            tracing::info!(
                purge,
                "uninstalled; install dir is removed after this process exits"
            );
            println!("uninstalled");
            std::process::exit(0);
        }
        Err(e) => {
            tracing::error!(error = %e, "uninstall failed");
            eprintln!("error: uninstall failed: {e}");
            std::process::exit(1);
        }
    }
}

/// `--pair`: ask the running instance to open pairing, then exit.
fn run_pair() -> ! {
    if install::signal_pair() {
        println!("pairing code is on the HUD; valid for 5 minutes");
        std::process::exit(0);
    }
    eprintln!("error: no running tze_hud to pair with (start it first; --pair is Windows only)");
    std::process::exit(1);
}

#[cfg(any(windows, test))]
mod dev_release;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Bind the standard handles to the launching terminal ONCE, before any
    // output is produced. A single GUI-subsystem console attachment also
    // covers --print-attach-info, --help/--version, every startup `eprintln!` +
    // `exit(1)` failure (unknown flag, config/PSK/validation errors) and the
    // `tracing` log stream, all of which were otherwise silently discarded on
    // the Windows GUI-subsystem binary. Safe on the happy path: it attaches to
    // an existing parent console (terminal launch) or no-ops when there is none
    // (double-click) — it never AllocConsole's, so no console window flashes —
    // and it preserves an explicit redirect (`tze_hud … > out.txt`). No-op off
    // Windows. Because it runs before the per-arm/attach-info calls it made
    // redundant were removed, those paths now rely on this single attach.
    attach_parent_console();
    // The attach above now covers the long-running canonical runtime path
    // too, not just fast-exit paths — so the process stays attached to the
    // launching terminal's console for its entire lifetime. Shield it from
    // that console's Ctrl+C the same way a process with no console at all
    // (the previous default) was always immune (Codex P2 on PR #1143).
    ignore_console_ctrl_c();

    // Keep the original argv for install selection; the runtime and its
    // replacements use the effective installed-launch arguments.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let args = if cfg!(windows) && raw_args.is_empty() {
        match (std::env::current_exe(), InstallPaths::from_env()) {
            (Ok(exe), Ok(paths)) => runtime_launch_args(&raw_args, &exe, &paths, true),
            _ => raw_args.clone(),
        }
    } else {
        raw_args.clone()
    };

    let startup = prepare_startup(&args, std::env::var_os, |opts| {
        let installed = cfg!(windows)
            && match (std::env::current_exe(), InstallPaths::from_env()) {
                (Ok(exe), Ok(paths)) => install::same_path(&exe, &paths.exe),
                _ => false,
            };
        let (selected_config, log_paths) = normal_startup_paths(
            opts.config_path.as_deref(),
            &std::env::current_dir().unwrap_or_default(),
            resolve_config_path,
            |config| LogPaths::from_environment(config, installed),
        );
        logs::install_paths(log_paths);
        init_logging();
        tze_hud_runtime::operator::status::set_build_info(
            tze_hud_runtime::operator::status::BuildInfo {
                sha: env!("TZE_HUD_GIT_SHA_FULL").to_owned(),
                channel: env!("TZE_HUD_CHANNEL").to_owned(),
            },
        );
        // Keep normal runtime panic diagnostics; helper results use only the
        // protected result transport and the attached console.
        tze_hud_runtime::diag::install_panic_hook();
        selected_config
    })
    .unwrap_or_else(|error| {
        eprintln!("error: {error}");
        std::process::exit(1);
    });

    let (mut opts, selected_config_path) = match startup {
        StartupAction::Normal(opts, selected_config) => (opts, selected_config),
        StartupAction::Child(request) => {
            finish_remote(tze_hud_runtime::remote_firewall::execute_child(request))
        }
        // This one-shot path precedes ordinary logs/diagnostics, install/cleanup,
        // instance lock, agents, GPU and listeners. Config never supplies ports.
        StartupAction::Remote(action, opts) => {
            if let Some(path) = opts.config_path.as_deref() {
                let validation = resolve_config_path(Some(path))
                    .map_err(|_| "explicit configuration file was not found".to_string())
                    .and_then(|path| {
                        std::fs::read_to_string(path)
                            .map_err(|e| format!("cannot read explicit configuration: {e}"))
                    })
                    .and_then(|text| {
                        tze_hud_config::validate_config(&text).map_err(|errors| {
                            errors
                                .iter()
                                .map(|e| format!("{}: {}", e.field_path, e.hint))
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                    });
                if let Err(error) = validation {
                    finish_remote(Err(error));
                }
            }
            finish_remote(tze_hud_runtime::remote_firewall::execute(
                action,
                [opts.mcp_port, opts.grpc_port],
            ));
        }
    };

    // ── Attach-info fast path ─────────────────────────────────────
    // Print the MCP attach-info block and exit *before* acquiring the GPU lock,
    // reading/validating a config, or starting the runtime. This is an
    // onboarding aid that works on any platform without a shell, so it must not
    // fail-closed on a missing/invalid config the way canonical startup does.
    if opts.print_attach_info {
        // The console was attached once at the top of `main`, so on
        // Windows this GUI-subsystem binary's block reaches the launching
        // terminal (Codex P2, PR #1112) without a per-branch attach here.
        print!("{}", render_attach_info_block(&opts));
        // `process::exit` skips destructors, so flush the buffered block first.
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(0);
    }

    // ── `--pair`: signal the running instance and exit ────────────────────────
    if opts.pair {
        run_pair();
    }

    // ── Install / uninstall / single instance (T6) ────────────────────────────
    let request = install::Request {
        any_args: !raw_args.is_empty(),
        install: opts.install,
        uninstall: opts.uninstall,
        purge: opts.purge,
    };
    let current_exe = std::env::current_exe().unwrap_or_else(|e| {
        eprintln!("error: cannot determine this executable's path: {e}");
        std::process::exit(1);
    });
    let install_paths = InstallPaths::from_env();
    match &install_paths {
        Ok(paths) => match install::decide(request, &current_exe, paths, cfg!(windows)) {
            Action::Install => run_install(&current_exe, paths),
            Action::Uninstall { purge } => run_uninstall(paths, purge),
            Action::Run => {}
        },
        Err(e) if opts.install || opts.uninstall => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        Err(_) => {}
    }
    let wait = if opts.handoff {
        install::HANDOFF_WAIT
    } else {
        std::time::Duration::ZERO
    };
    // A restart's replacement does not take the instance mutex now: the old
    // instance holds it until the replacement reports ready (first frame), and
    // the replacement then takes it over (see `HandoffChild::first_present`).
    let _instance = if opts.handoff_child.is_some() {
        None
    } else {
        match install::acquire_single_instance(wait)
            .map_err(|e| format!("could not acquire the single-instance mutex: {e}"))?
        {
            Acquire::Acquired(guard) => {
                // Handoff children and duplicate launches must leave the parent's
                // rollback copy alone until it has surrendered the mutex.
                if let Ok(paths) = &install_paths {
                    install::cleanup_old_exe(paths);
                }
                Some(guard)
            }
            Acquire::AlreadyRunning => {
                // Silent exit 0 only for a bare launch or the autostart command;
                // a launch with explicit args (measurement, validation, CI) did not
                // do its work and must say so.
                let canonical = install_paths
                    .as_ref()
                    .map(|p| install::is_canonical_launch(&args, p))
                    .unwrap_or(args.is_empty());
                if canonical {
                    tracing::info!("tze_hud is already running; exiting");
                    std::process::exit(0);
                }
                tracing::error!(
                    "tze_hud is already running; refusing to start with explicit arguments"
                );
                eprintln!(
                    "error: tze_hud is already running for this user; not starting another instance \
(stop it, or pass --handoff to wait for it to exit)"
                );
                std::process::exit(2);
            }
        }
    };

    // Read the config selected before logging; never resolve a second identity.
    // The resolved path is logged so operators can confirm which file is in use.
    // We track both the TOML content and the file path so that relative
    // [widget_bundles].paths entries can be resolved relative to the config file's
    // parent directory.
    let security_mode = startup_security_mode();
    let mut searched_paths_for_missing: Vec<String> = Vec::new();
    let mut config_read_error_detail: Option<String> = None;
    let (config_toml, config_file_path): (Option<String>, Option<String>) =
        match selected_config_path {
            Ok(path) => {
                match std::fs::read_to_string(&path) {
                    Ok(toml_src) => {
                        tracing::info!(config_path = %path, "config file loaded");
                        (Some(toml_src), Some(path))
                    }
                    Err(io_err) => {
                        // If a path was explicitly given via --config, this is a hard error.
                        // If it was auto-resolved, treat it as a warning and continue.
                        if opts.config_path.is_some() {
                            eprintln!("error: failed to read config file {path:?}: {io_err}");
                            std::process::exit(1);
                        }
                        searched_paths_for_missing = vec![path.clone()];
                        config_read_error_detail =
                            Some(format!("failed to read config file {path:?}: {io_err}"));
                        if security_mode == StartupSecurityMode::Strict {
                            tracing::warn!(
                                config_path = %path,
                                error = %io_err,
                                "config file found but not readable; strict startup will fail"
                            );
                        } else {
                            tracing::warn!(
                                config_path = %path,
                                error = %io_err,
                                "config file found but not readable; using flag/env-var defaults"
                            );
                        }
                        (None, None)
                    }
                }
            }
            Err(searched) => {
                searched_paths_for_missing = searched;
                // No config file found at any location.
                if opts.config_path.is_some() {
                    // --config was given explicitly but the file was not found.
                    // This is a hard error.
                    eprintln!(
                        "error: config file not found: {}",
                        searched_paths_for_missing
                            .first()
                            .map(String::as_str)
                            .unwrap_or("(unknown path)")
                    );
                    std::process::exit(1);
                }
                if security_mode == StartupSecurityMode::Strict {
                    tracing::debug!(
                        searched = ?searched_paths_for_missing,
                        "no config file found; strict startup will fail"
                    );
                } else {
                    // Config files are optional in dev-insecure override mode.
                    tracing::debug!(
                        searched = ?searched_paths_for_missing,
                        "no config file found; using flag/env-var defaults"
                    );
                }
                (None, None)
            }
        };

    if security_mode == StartupSecurityMode::Strict {
        if config_toml.is_none() {
            let searched_joined = if searched_paths_for_missing.is_empty() {
                "(no search paths reported)".to_string()
            } else {
                searched_paths_for_missing.join(", ")
            };
            eprintln!(
                "error: canonical startup requires a readable config file; searched: {searched_joined}"
            );
            if let Some(detail) = &config_read_error_detail {
                eprintln!("detail: {detail}");
            }
            eprintln!(
                "hint: this fail-closed behavior is mandatory for production startup. \
set {DEV_ALLOW_INSECURE_STARTUP_ENV}=1 only in debug/dev runs if you need fallback defaults."
            );
            std::process::exit(1);
        }

        let toml_src = config_toml
            .as_ref()
            .expect("strict mode already checked config_toml presence");
        if let Err(msg) = validate_config_toml_for_startup(toml_src) {
            if let Some(spec) = &opts.handoff_child {
                let _ = report_invalid_config(spec, toml_src);
            }
            eprintln!("error: {msg}");
            std::process::exit(1);
        }
    } else {
        tracing::warn!(
            env = DEV_ALLOW_INSECURE_STARTUP_ENV,
            "development insecure startup override enabled; allowing permissive fallback behavior"
        );
    }

    // Auto-size is enabled for overlay mode when neither --width nor --height
    // was explicitly set (env var or CLI flag).  If either dimension was given
    // explicitly, auto-detection is disabled so the user's intent is honoured.
    let overlay_auto_size =
        opts.window_mode == WindowMode::Overlay && !opts.explicit_width && !opts.explicit_height;
    let quiescent_efficiency =
        opts.quiescent_efficiency_emit
            .as_ref()
            .map(|path| WindowedQuiescentEfficiencyConfig {
                emit_path: std::path::PathBuf::from(path),
                build: format!("{VERSION}+{GIT_SHA}"),
                scenario: opts.quiescent_efficiency_scenario,
            });

    apply_runtime_config(&mut opts, config_toml.as_deref());

    tracing::info!(
        version = VERSION,
        git_sha = GIT_SHA,
        window_mode = %opts.window_mode,
        width = opts.width,
        height = opts.height,
        overlay_auto_size,
        grpc_port = opts.grpc_port,
        mcp_port = opts.mcp_port,
        fps = opts.fps,
        quiescent_efficiency = quiescent_efficiency.is_some(),
        "tze_hud runtime starting"
    );

    let agents = load_agents(config_file_path.as_deref(), security_mode);

    let config = WindowedConfig {
        window: WindowConfig {
            mode: opts.window_mode,
            width: opts.width,
            height: opts.height,
            title: "tze_hud".to_string(),
        },
        overlay_auto_size,
        grpc_port: opts.grpc_port,
        mcp_port: opts.mcp_port,
        agents: agents.shared(),
        target_fps: opts.fps,
        answer_window_ms: opts.answer_window_ms,
        config_toml,
        config_file_path,
        debug_zones: opts.debug_zones,
        quiescent_efficiency,
        relaunch: Some(Relaunch {
            exe: current_exe,
            #[cfg(windows)]
            monitor_dev: dev_release::start,
            args: args.clone(),
        }),
        handoff: opts.handoff_child.take().map(HandoffChild::new),
        updated_from: opts.updated_from.take(),
        sources: opts.sources,
    };

    let runtime = WindowedRuntime::new(config);
    let result = runtime.run();
    tracing::info!(
        ok = result.is_ok(),
        "windowed runtime returned; exiting process"
    );
    result
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    type Env<'a> = &'a [(&'a str, &'a str)];

    /// Give the real startup dispatch a private environment without
    /// opening files or executing a remote operation.
    fn parse_with_env(env: Env, args: &[&str]) -> Result<StartupOptions, String> {
        let get_env = |key| {
            env.iter()
                .find_map(|&(name, value)| (key == name).then(|| value.into()))
        };
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let initialized = std::cell::Cell::new(false);
        let result =
            prepare_startup(&args, get_env, |_| initialized.set(true)).map(
                |startup| match startup {
                    StartupAction::Normal(opts, ()) => {
                        assert!(initialized.get());
                        opts
                    }
                    StartupAction::Remote(action, opts) => {
                        assert!(!initialized.get());
                        assert_eq!(opts.remote_action, Some(action));
                        opts
                    }
                    StartupAction::Child(_) => {
                        panic!("unexpected private child in public parser case")
                    }
                },
            );
        if result.is_err() {
            assert!(!initialized.get());
        }
        result
    }

    /// Text settings ignore invalid Unicode, while any file log override
    /// reserves its place above the config even when the OS value is opaque.
    #[cfg(any(unix, windows))]
    #[test]
    fn startup_preserves_non_unicode_environment_semantics() {
        use std::ffi::OsString;
        #[cfg(unix)]
        let opaque = <OsString as std::os::unix::ffi::OsStringExt>::from_vec(vec![0xff]);
        #[cfg(windows)]
        let opaque = <OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800]);
        let opts = parse_options(&[], |_| Some(opaque.clone())).unwrap();
        assert_eq!(opts.sources.log_level, Source::Env("TZE_HUD_FILE_LOG"));
        assert_eq!(opts.sources.mcp_port, Source::Default);
        assert_eq!(opts.sources.window_mode, Source::Default);
        assert!(opts.quiescent_efficiency_emit.is_none());
    }

    /// Normal startup selects one config identity and log directory; real file
    /// output keeps its live level filter for every path/override combination.
    #[test]
    fn file_log_level_reloads_live() {
        use std::cell::Cell;
        use tracing_subscriber::layer::SubscriberExt;

        let scratch = tempfile::tempdir().unwrap();
        // Launch settings are (installed, explicit, resolved config).
        let config = Some("selected/config.toml");
        let installed = (true, true, config);
        let explicit = (false, true, config);
        let auto = (false, false, config);
        let relative = (false, true, Some("./selected/config.toml"));
        let relative_auto = (false, false, Some("tze_hud.toml"));
        let missing = (false, false, None);
        let bare_install = (true, false, None);

        // Overrides are (log directory, diagnostic file).
        let defaults = (None, None);
        let directory = Some("override");
        let diagnostic = Some("diagnostic-only.log");
        let logs_only = (directory, None);
        let diag_only = (None, diagnostic);
        let both = (directory, diagnostic);
        let empty = (Some(""), Some(""));
        let platform = "platform/logs";
        let selected = "selected/logs";
        let cases = [
            ("installed", installed, defaults, platform),
            ("explicit", explicit, defaults, selected),
            ("auto", auto, defaults, selected),
            ("relative explicit", relative, defaults, selected),
            ("relative auto", relative_auto, defaults, "logs"),
            ("in-place override", explicit, logs_only, "override"),
            ("installed override", installed, logs_only, "override"),
            ("diag override", explicit, diag_only, selected),
            ("both overrides", explicit, both, "override"),
            ("empty overrides", explicit, empty, selected),
            ("no config", missing, defaults, platform),
            ("installed empty overrides", bare_install, empty, platform),
        ];
        for (index, (name, launch, overrides, expected)) in cases.into_iter().enumerate() {
            let (installed, explicit, resolved) = launch;
            let (log_override, diag_override) = overrides;
            let root = scratch.path().join(index.to_string());
            let resolved = resolved.map(|path| {
                if path.starts_with("./") || path == "tze_hud.toml" {
                    path.to_owned()
                } else {
                    root.join(path).to_string_lossy().into_owned()
                }
            });
            if let Some(path) = &resolved {
                let path = root.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "selected config").unwrap();
            }
            let requested = if explicit { resolved.as_deref() } else { None };
            let override_path = |value: Option<&str>| {
                value.map(|path| {
                    if path.is_empty() {
                        PathBuf::new()
                    } else {
                        root.join(path)
                    }
                })
            };
            let directory_override = override_path(log_override);
            let diagnostic_override = override_path(diag_override);
            let resolutions = Cell::new(0);
            let (selected, paths) = normal_startup_paths(
                requested,
                &root,
                |config| {
                    resolutions.set(resolutions.get() + 1);
                    assert_eq!(config, requested, "{name}");
                    resolved
                        .clone()
                        .ok_or_else(|| vec!["missing config".to_owned()])
                },
                |config| {
                    LogPaths::select(
                        config,
                        installed,
                        directory_override.as_deref(),
                        diagnostic_override.as_deref(),
                        root.join("platform/logs"),
                    )
                },
            );
            assert_eq!(resolutions.get(), 1, "{name}");
            if let Ok(config) = selected {
                assert!(Path::new(&config).is_absolute(), "{name}");
                assert_eq!(
                    std::fs::read_to_string(config).unwrap(),
                    "selected config",
                    "{name}"
                );
            } else {
                assert!(resolved.is_none(), "{name}");
            }
            let expected_dir = root.join(expected);
            assert_eq!(paths.directory(), expected_dir, "{name}");
            let log_path = paths.log_path();
            assert_eq!(log_path, expected_dir.join(logs::LOG_FILE_NAME), "{name}");
            let file = logs::RotatingFile::open(log_path.clone(), logs::MAX_LOG_BYTES).unwrap();
            let (layer, set_level) = file_log_layer(
                move || logs::LogWriter(file.clone()),
                tze_hud_config::DEFAULT_LOG_LEVEL,
            );
            let subscriber = tracing_subscriber::registry().with(layer);
            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!("hidden at info");
                set_level("debug").unwrap();
                tracing::debug!("shown at debug");
                set_level("warn").unwrap();
                tracing::info!("hidden at warn");
            });
            let log = std::fs::read_to_string(log_path).unwrap();
            assert!(!log.contains("hidden at"), "{name}: {log}");
            assert!(log.contains("shown at debug"), "{name}: {log}");
            let diagnostic = paths.diagnostic_path();
            let expected_diag = diag_override
                .filter(|s| !s.is_empty())
                .map_or_else(|| expected_dir.join("hud-diag.log"), |path| root.join(path));
            assert_eq!(diagnostic, expected_diag, "{name}");
            logs::append_rotating(&diagnostic, b"diagnostic output\n", logs::MAX_LOG_BYTES)
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(diagnostic).unwrap(),
                "diagnostic output\n",
                "{name}"
            );
        }
        scratch.close().unwrap();
    }

    /// The window's mode and size keep where they came from for the
    /// control panel's System card: a flag over a variable over the default.
    #[test]
    fn window_settings_keep_their_source() {
        let opts = parse_with_env(&[], &[]).unwrap();
        assert_eq!(opts.sources.window_mode, Source::Default);
        assert_eq!(opts.sources.window_width, Source::Default);
        assert_eq!(opts.sources.window_height, Source::Default);
        let opts = parse_with_env(
            &[
                ("TZE_HUD_WINDOW_MODE", "overlay"),
                ("TZE_HUD_WINDOW_WIDTH", "1280"),
            ],
            &["--height", "720"],
        )
        .unwrap();
        assert_eq!(opts.sources.window_mode, Source::Env("TZE_HUD_WINDOW_MODE"));
        assert_eq!(
            opts.sources.window_width,
            Source::Env("TZE_HUD_WINDOW_WIDTH")
        );
        assert_eq!(opts.sources.window_height, Source::Flag("--height"));
        let opts = parse_with_env(
            &[("TZE_HUD_WINDOW_WIDTH", "1280")],
            &["--window-mode", "fullscreen", "--width", "1024"],
        )
        .unwrap();
        assert_eq!(opts.sources.window_mode, Source::Flag("--window-mode"));
        assert_eq!(
            opts.sources.window_width,
            Source::Flag("--width"),
            "a flag beats the variable"
        );
    }

    /// Flag > env > `[runtime]` > default, with each value's source kept for
    /// the control panel: config fills only what nothing higher set.
    #[test]
    fn runtime_config_fills_below_flags_and_env() {
        let mut defaults = StartupOptions::default();
        apply_runtime_config(
            &mut defaults,
            Some("[runtime]\nprofile = \"full-display\"\n"),
        );
        assert_eq!(
            (defaults.answer_window_ms, defaults.sources.answer_window_ms),
            (60_000, Source::Default)
        );
        for value in [1, 15_000, 60_000, 123_456, 300_000] {
            let mut opts = StartupOptions::default();
            apply_runtime_config(
                &mut opts,
                Some(&format!(
                    "[runtime]\nprofile = \"full-display\"\nanswer_window_ms = {value}\n"
                )),
            );
            assert_eq!(
                (opts.answer_window_ms, opts.sources.answer_window_ms),
                (value, Source::Config)
            );
        }
        let config = "[runtime]\nprofile = \"full-display\"\nmcp_port = 9290\ngrpc_port = 50061\nfps = 30\ndebug_zones = true\n";
        let mut opts =
            parse_with_env(&[("TZE_HUD_GRPC_PORT", "50071")], &["--mcp-port", "9390"]).unwrap();
        apply_runtime_config(&mut opts, Some(config));
        assert_eq!(
            (opts.mcp_port, opts.sources.mcp_port),
            (9390, Source::Flag("--mcp-port"))
        );
        assert_eq!(
            (opts.grpc_port, opts.sources.grpc_port),
            (50071, Source::Env("TZE_HUD_GRPC_PORT"))
        );
        assert_eq!((opts.fps, opts.sources.fps), (30, Source::Config));
        assert_eq!(
            (opts.debug_zones, opts.sources.debug_zones),
            (true, Source::Config)
        );

        // log_level: config fills it unless TZE_HUD_FILE_LOG pins it.
        let level = "[runtime]\nprofile = \"full-display\"\nlog_level = \"debug\"\n";
        let mut opts = parse_with_env(&[], &[]).unwrap();
        apply_runtime_config(&mut opts, Some(level));
        assert_eq!(opts.sources.log_level, Source::Config);
        let mut opts = parse_with_env(&[("TZE_HUD_FILE_LOG", "trace")], &[]).unwrap();
        apply_runtime_config(&mut opts, Some(level));
        assert_eq!(opts.sources.log_level, Source::Env("TZE_HUD_FILE_LOG"));

        // An invalid [runtime] is ignored here (loading reports it).
        let mut opts = parse_with_env(&[], &[]).unwrap();
        apply_runtime_config(
            &mut opts,
            Some("[runtime]\nprofile = \"full-display\"\nfps = 0\n"),
        );
        assert_eq!((opts.fps, opts.sources.fps), (60, Source::Default));
    }

    /// Every distinct (env, args) -> parsed-options case. `check` asserts the
    /// fields the case is about.
    #[test]
    fn parse_options_accepts() {
        type Check = fn(&StartupOptions);
        let cases: &[(&str, Env, &[&str], Check)] = &[
            ("defaults", &[], &[], |o| {
                assert_eq!(o.window_mode, WindowMode::Fullscreen);
                assert_eq!((o.width, o.height), (1920, 1080));
                assert!(!o.explicit_width && !o.explicit_height);
                assert_eq!((o.grpc_port, o.mcp_port, o.fps), (50051, 9090, 60));
                assert!(o.config_path.is_none());
                assert!(o.remote_action.is_none());
                assert!(o.quiescent_efficiency_emit.is_none());
                assert!(
                    !(o.print_attach_info
                        || o.debug_zones
                        || o.install
                        || o.uninstall
                        || o.purge
                        || o.pair
                        || o.handoff
                        || o.handoff_child.is_some()
                        || o.updated_from.is_some())
                );
            }),
            (
                "allow flag-looking config filename",
                &[("TZE_HUD_MCP_PORT", "9290")],
                &["--allow-remote", "--config", "--mcp-port"],
                |o| {
                    assert_eq!(o.config_path.as_deref(), Some("--mcp-port"));
                    assert_eq!(o.mcp_port, 9290);
                },
            ),
            ("allow remote defaults", &[], &["--allow-remote"], |o| {
                assert_eq!(
                    o.remote_action,
                    Some(tze_hud_runtime::remote_firewall::RemoteAction::Allow)
                );
                assert_eq!((o.mcp_port, o.grpc_port), (9090, 50051));
            }),
            (
                "allow remote original ports",
                &[("TZE_HUD_MCP_PORT", "9290"), ("TZE_HUD_GRPC_PORT", "50052")],
                &["--allow-remote"],
                |o| {
                    assert_eq!((o.mcp_port, o.grpc_port), (9290, 50052));
                },
            ),
            (
                "allow remote CLI precedence",
                &[
                    ("TZE_HUD_MCP_PORT", "invalid"),
                    ("TZE_HUD_GRPC_PORT", "invalid"),
                ],
                &["--allow-remote", "--mcp-port", "9300", "--grpc-port", "0"],
                |o| {
                    assert_eq!((o.mcp_port, o.grpc_port), (9300, 0));
                },
            ),
            (
                "disallow ignores startup environment",
                &[
                    ("TZE_HUD_MCP_PORT", "invalid"),
                    ("TZE_HUD_GRPC_PORT", "invalid"),
                    ("TZE_HUD_WINDOW_MODE", "invalid"),
                ],
                &["--disallow-remote"],
                |o| {
                    assert_eq!(
                        o.remote_action,
                        Some(tze_hud_runtime::remote_firewall::RemoteAction::Disallow)
                    );
                },
            ),
            (
                "allow explicit config",
                &[],
                &["--allow-remote", "--config", "my.toml", "--mcp-port", "0"],
                |o| {
                    assert_eq!(o.config_path.as_deref(), Some("my.toml"));
                    assert_eq!(o.mcp_port, 0);
                },
            ),
            ("install", &[], &["--install"], |o| {
                assert!(o.install && !o.uninstall);
            }),
            ("uninstall --purge", &[], &["--uninstall", "--purge"], |o| {
                assert!(o.uninstall && o.purge);
            }),
            ("pair", &[], &["--pair"], |o| assert!(o.pair)),
            ("handoff", &[], &["--handoff"], |o| {
                assert!(o.handoff && o.handoff_child.is_none())
            }),
            // A restart's replacement: the spec is a value, not a bare flag.
            (
                "handoff spec",
                &[],
                &[
                    "--handoff",
                    "127.0.0.1:4242:abcdef0123456789",
                    "--mcp-port",
                    "9",
                ],
                |o| assert!(!o.handoff && o.handoff_child.is_some() && o.mcp_port == 9),
            ),
            ("updated-from", &[], &["--updated-from", "0123abc"], |o| {
                assert_eq!(o.updated_from.as_deref(), Some("0123abc"))
            }),
            ("print-attach-info", &[], &["--print-attach-info"], |o| {
                assert!(o.print_attach_info)
            }),
            ("debug-zones", &[], &["--debug-zones"], |o| {
                assert!(o.debug_zones)
            }),
            (
                "config",
                &[],
                &["--config", "/etc/tze_hud/config.toml"],
                |o| assert_eq!(o.config_path.as_deref(), Some("/etc/tze_hud/config.toml")),
            ),
            ("fps", &[], &["--fps", "30"], |o| assert_eq!(o.fps, 30)),
            ("grpc-port 0 disables", &[], &["--grpc-port", "0"], |o| {
                assert_eq!(o.grpc_port, 0)
            }),
            ("mcp-port", &[], &["--mcp-port", "8080"], |o| {
                assert_eq!(o.mcp_port, 8080)
            }),
            ("mcp-port 0 disables", &[], &["--mcp-port", "0"], |o| {
                assert_eq!(o.mcp_port, 0)
            }),
            // Window mode is case-insensitive.
            (
                "window-mode FULLSCREEN",
                &[],
                &["--window-mode", "FULLSCREEN"],
                |o| assert_eq!(o.window_mode, WindowMode::Fullscreen),
            ),
            // overlay auto-sizes only when neither dimension is explicit.
            (
                "overlay, no dims -> auto-size",
                &[],
                &["--window-mode", "Overlay"],
                |o| {
                    assert_eq!(o.window_mode, WindowMode::Overlay);
                    assert!(!o.explicit_width && !o.explicit_height);
                },
            ),
            // bug-report command line.
            (
                "overlay 2560x1440",
                &[],
                &[
                    "--window-mode",
                    "overlay",
                    "--width",
                    "2560",
                    "--height",
                    "1440",
                ],
                |o| {
                    assert_eq!(o.window_mode, WindowMode::Overlay);
                    assert_eq!((o.width, o.height), (2560, 1440));
                    assert!(o.explicit_width && o.explicit_height);
                },
            ),
            (
                "overlay 4k",
                &[],
                &[
                    "--window-mode",
                    "overlay",
                    "--width",
                    "3840",
                    "--height",
                    "2160",
                ],
                |o| {
                    assert_eq!(o.window_mode, WindowMode::Overlay);
                    assert_eq!((o.width, o.height), (3840, 2160));
                },
            ),
            (
                "width only is explicit",
                &[],
                &["--window-mode", "overlay", "--width", "1280"],
                |o| {
                    assert_eq!(o.width, 1280);
                    assert!(o.explicit_width && !o.explicit_height);
                },
            ),
            ("height only is explicit", &[], &["--height", "720"], |o| {
                assert_eq!(o.height, 720);
                assert!(!o.explicit_width && o.explicit_height);
            }),
            (
                "env dims are explicit",
                &[
                    ("TZE_HUD_WINDOW_MODE", "overlay"),
                    ("TZE_HUD_WINDOW_WIDTH", "3840"),
                    ("TZE_HUD_WINDOW_HEIGHT", "2160"),
                ],
                &[],
                |o| {
                    assert_eq!(o.window_mode, WindowMode::Overlay);
                    assert_eq!((o.width, o.height), (3840, 2160));
                    assert!(o.explicit_width && o.explicit_height);
                },
            ),
            (
                "cli overrides env",
                &[("TZE_HUD_FPS", "30"), ("TZE_HUD_WINDOW_MODE", "overlay")],
                &["--fps", "45", "--window-mode", "fullscreen"],
                |o| {
                    assert_eq!(o.fps, 45);
                    assert_eq!(o.window_mode, WindowMode::Fullscreen);
                },
            ),
            (
                "former benchmark env is inert",
                &[
                    ("TZE_HUD_BENCHMARK_EMIT", "artifacts/removed.json"),
                    ("TZE_HUD_BENCHMARK_FRAMES", "invalid"),
                    ("TZE_HUD_BENCHMARK_WARMUP_FRAMES", "invalid"),
                ],
                &[],
                |o| {
                    assert!(o.quiescent_efficiency_emit.is_none());
                    assert_eq!(o.fps, 60);
                },
            ),
            (
                "quiescent env",
                &[("TZE_HUD_QUIESCENT_EFFICIENCY_EMIT", "env.json")],
                &[],
                |o| assert_eq!(o.quiescent_efficiency_emit.as_deref(), Some("env.json")),
            ),
            (
                "quiescent env and cli override",
                &[("TZE_HUD_QUIESCENT_EFFICIENCY_EMIT", "env.json")],
                &["--quiescent-efficiency-emit", "cli.json"],
                |o| assert_eq!(o.quiescent_efficiency_emit.as_deref(), Some("cli.json")),
            ),
            (
                "quiescent-efficiency-scenario-env",
                &[
                    ("TZE_HUD_QUIESCENT_EFFICIENCY_EMIT", "env.json"),
                    (
                        "TZE_HUD_QUIESCENT_EFFICIENCY_SCENARIO",
                        "dormant_with_content",
                    ),
                ],
                &[],
                |o| {
                    assert_eq!(o.quiescent_efficiency_emit.as_deref(), Some("env.json"));
                    assert_eq!(
                        o.quiescent_efficiency_scenario,
                        QuiescentScenario::DormantWithContent
                    );
                },
            ),
            (
                "quiescent-efficiency-emit",
                &[],
                &[
                    "--quiescent-efficiency-emit",
                    "artifacts/idle-efficiency.json",
                    "--quiescent-efficiency-scenario",
                    "dormant-with-content",
                ],
                |o| {
                    assert_eq!(
                        o.quiescent_efficiency_emit.as_deref(),
                        Some("artifacts/idle-efficiency.json")
                    );
                    assert_eq!(
                        o.quiescent_efficiency_scenario,
                        QuiescentScenario::DormantWithContent
                    );
                },
            ),
        ];
        assert!(
            parse_with_env(&[], &["--quiescent-efficiency-scenario", "bogus"])
                .unwrap_err()
                .contains("dormant-with-content")
        );
        for (name, env, args, check) in cases {
            let opts = parse_with_env(env, args)
                .unwrap_or_else(|e| panic!("case {name:?} should parse, got: {e}"));
            check(&opts);
        }
        // Valid private input also bypasses ordinary initialization and the
        // alternate administrator's startup environment. No child is executed.
        let payload = r#"{"version":1,"action":"allow","program":"C:\\HUD\\tze_hud.exe","ports":[9090,50051],"parent_pid":123,"parent_created":456,"nonce":"1234567890abcdef1234567890abcdef"}"#.into();
        let initialized = std::cell::Cell::new(false);
        assert!(matches!(
            prepare_startup(
                &[tze_hud_runtime::remote_firewall::CHILD_FLAG.into(), payload],
                |key| panic!("private child read {key}"),
                |_| initialized.set(true)
            )
            .unwrap(),
            StartupAction::Child(_)
        ));
        assert!(!initialized.get());
    }

    /// Every distinct (env, args) -> error case; the message must carry the hint.
    #[test]
    fn parse_options_rejects() {
        let cases: &[(&str, Env, &[&str], &[&str])] = &[
            (
                "remote conflicting modes",
                &[],
                &["--allow-remote", "--disallow-remote"],
                &["remote"],
            ),
            (
                "remote repeated mode",
                &[],
                &["--allow-remote", "--allow-remote"],
                &["remote"],
            ),
            (
                "remote repeated disallow",
                &[],
                &["--disallow-remote", "--disallow-remote"],
                &["remote"],
            ),
            (
                "remote install conflict",
                &[],
                &["--allow-remote", "--install"],
                &["--install"],
            ),
            (
                "remote pairing conflict",
                &[],
                &["--disallow-remote", "--pair"],
                &["--pair"],
            ),
            (
                "remote attach conflict",
                &[],
                &["--allow-remote", "--print-attach-info"],
                &["--print-attach-info"],
            ),
            (
                "remote both ports disabled",
                &[],
                &["--allow-remote", "--mcp-port", "0", "--grpc-port", "0"],
                &["nonzero"],
            ),
            (
                "remote invalid inherited port",
                &[("TZE_HUD_MCP_PORT", "invalid")],
                &["--allow-remote"],
                &["TZE_HUD_MCP_PORT"],
            ),
            (
                "remote invalid private flag",
                &[],
                &["--tze-hud-firewall-child"],
                &["invalid internal firewall arguments"],
            ),
            (
                "remote invalid private payload",
                &[("TZE_HUD_MCP_PORT", "invalid")],
                &["--tze-hud-firewall-child", "{}"],
                &["invalid internal firewall payload"],
            ),
            (
                "handoff spec off loopback",
                &[],
                &["--handoff", "10.0.0.1:4242:abcdef0123456789"],
                &["--handoff", "not loopback"],
            ),
            (
                "updated-from not a sha",
                &[],
                &["--updated-from", "not-hex!"],
                &["--updated-from"],
            ),
            (
                "unknown flag",
                &[],
                &["--unknown-flag", "value"],
                &["unknown flag: --unknown-flag"],
            ),
            // --psk is gone: agents authenticate with paired PSKs (agents.toml).
            (
                "removed --psk",
                &[],
                &["--psk", "value"],
                &["unknown flag: --psk"],
            ),
            (
                "removed --bind-all-interfaces",
                &[],
                &["--bind-all-interfaces"],
                &["unknown flag: --bind-all-interfaces"],
            ),
            (
                "positional",
                &[],
                &["unexpected"],
                &["unexpected positional argument"],
            ),
            (
                "--install + --uninstall",
                &[],
                &["--install", "--uninstall"],
                &["--install", "--uninstall"],
            ),
            (
                "--purge alone",
                &[],
                &["--purge"],
                &["--purge", "--uninstall"],
            ),
            (
                "window-mode unknown",
                &[],
                &["--window-mode", "windowed"],
                &["windowed", "fullscreen"],
            ),
            (
                "env window-mode unknown",
                &[("TZE_HUD_WINDOW_MODE", "windowed")],
                &[],
                &["windowed"],
            ),
            (
                "removed benchmark-emit",
                &[],
                &["--benchmark-emit", "removed.json"],
                &["unknown flag", "--benchmark-emit"],
            ),
            (
                "removed benchmark-frames",
                &[],
                &["--benchmark-frames", "600"],
                &["unknown flag", "--benchmark-frames"],
            ),
            (
                "removed benchmark-warmup-frames",
                &[],
                &["--benchmark-warmup-frames", "120"],
                &["unknown flag", "--benchmark-warmup-frames"],
            ),
            (
                "empty quiescent env path",
                &[("TZE_HUD_QUIESCENT_EFFICIENCY_EMIT", "")],
                &[],
                &["TZE_HUD_QUIESCENT_EFFICIENCY_EMIT", "non-empty path"],
            ),
            (
                "empty quiescent-efficiency-emit path",
                &[],
                &["--quiescent-efficiency-emit", ""],
                &["--quiescent-efficiency-emit", "non-empty path"],
            ),
            (
                "env width non-integer",
                &[("TZE_HUD_WINDOW_WIDTH", "bad")],
                &[],
                &["TZE_HUD_WINDOW_WIDTH"],
            ),
        ];
        fn rejects(name: &str, env: Env, args: &[&str], hints: &[&str]) {
            let err = parse_with_env(env, args)
                .err()
                .unwrap_or_else(|| panic!("case {name:?} should be rejected"));
            for hint in hints {
                assert!(err.contains(hint), "case {name:?}: {err:?} lacks {hint:?}");
            }
        }
        for &(name, env, args, hints) in cases {
            rejects(name, env, args, hints);
        }
        for flag in [
            "--window-mode",
            "--config",
            "--width",
            "--height",
            "--grpc-port",
            "--mcp-port",
            "--fps",
            "--quiescent-efficiency-emit",
        ] {
            rejects(&format!("{flag} missing"), &[], &[flag], &[flag]);
        }
        for (flag, value) in [
            ("--width", "bad"),
            ("--height", "bad"),
            ("--grpc-port", "70000"),
            ("--mcp-port", "x"),
            ("--fps", "x"),
        ] {
            rejects(&format!("{flag} {value}"), &[], &[flag, value], &[flag]);
        }
    }

    #[test]
    fn installed_bare_launch_uses_autostart_args_without_changing_other_launches() {
        use std::path::Path;

        let paths = InstallPaths::from_dirs(
            Path::new(r"C:\Local AppData"),
            Path::new(r"C:\Roaming AppData"),
        );
        let installed_config = paths.config_file.to_string_lossy();
        let outside = Path::new(r"C:\Downloads\tze_hud.exe");
        struct LaunchCase<'a> {
            name: &'a str,
            exe: &'a Path,
            windows: bool,
            raw: &'a [&'a str],
            mode: WindowMode,
            config: Option<&'a str>,
            action: Action,
        }
        let fullscreen = LaunchCase {
            name: "explicit fullscreen",
            exe: &paths.exe,
            windows: true,
            raw: &["--window-mode", "fullscreen"],
            mode: WindowMode::Fullscreen,
            config: None,
            action: Action::Run,
        };
        let installed = LaunchCase {
            name: "installed",
            raw: &[],
            mode: WindowMode::Overlay,
            config: Some(&installed_config),
            ..fullscreen
        };
        let cases = [
            LaunchCase {
                name: "installed path spelling",
                exe: Path::new("c:/local appdata/programs/tze_hud/TZE_HUD.EXE"),
                ..installed
            },
            installed,
            LaunchCase {
                name: "downloaded",
                exe: outside,
                raw: &[],
                action: Action::Install,
                ..fullscreen
            },
            LaunchCase {
                name: "non-Windows",
                windows: false,
                raw: &[],
                ..fullscreen
            },
            LaunchCase {
                name: "explicit config",
                raw: &["--config", "custom.toml"],
                config: Some("custom.toml"),
                ..fullscreen
            },
            LaunchCase {
                name: "explicit quiescent measurement",
                exe: outside,
                raw: &["--quiescent-efficiency-emit", "report.json"],
                ..fullscreen
            },
            fullscreen,
        ];
        for LaunchCase {
            name,
            exe,
            windows,
            raw,
            mode,
            config,
            action,
        } in cases
        {
            let raw_args = raw.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            let args = runtime_launch_args(&raw_args, exe, &paths, windows);
            let argv = args.iter().map(String::as_str).collect::<Vec<_>>();
            let opts = parse_with_env(
                &[
                    ("TZE_HUD_WINDOW_MODE", "fullscreen"),
                    ("TZE_HUD_CONFIG", "other.toml"),
                    ("TZE_HUD_MCP_PORT", "9191"),
                ],
                &argv,
            )
            .unwrap_or_else(|error| panic!("case {name}: {error}"));
            assert_eq!(opts.window_mode, mode, "case {name}");
            assert_eq!(opts.mcp_port, 9191, "case {name}: unrelated env override");
            assert_eq!(opts.config_path.as_deref(), config, "case {name}");
            assert_eq!(
                install::decide(
                    install::Request {
                        any_args: !raw_args.is_empty(),
                        ..Default::default()
                    },
                    exe,
                    &paths,
                    windows,
                ),
                action,
                "case {name}: install selection uses raw argv",
            );
            assert_eq!(
                runtime_launch_args(&args, exe, &paths, windows),
                args,
                "case {name}: effective argv remains stable on relaunch",
            );
            if mode == WindowMode::Overlay {
                let canonical = paths
                    .launch_args()
                    .into_iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                assert_eq!(args, canonical, "case {name}: matches the Run command");
                assert!(install::is_canonical_launch(&args, &paths));
                assert_eq!(
                    handoff::child_args(&args),
                    args,
                    "the runtime's effective args survive restart/update",
                );
            } else {
                assert_eq!(args, raw_args, "case {name}: explicit/dev argv preserved");
            }
        }
    }

    #[test]
    fn default_config_is_valid_and_has_no_agents_table() {
        validate_config_toml_for_startup(DEFAULT_CONFIG).expect("default config validates");
        let table: toml::Table = DEFAULT_CONFIG.parse().unwrap();
        assert!(
            !table.contains_key("agents"),
            "agents belong in agents.toml"
        );
        // Widget bundles are built in: nothing to stage next to the config.
        assert!(!table.contains_key("widget_bundles"));
    }

    // ── parse_options: CLI flags ─────────────────────────────────────────────

    /// `main` calls `attach_parent_console()` once at startup so
    /// every output path — `--help`/`--version`, `--print-attach-info`, tracing
    /// logs, and startup `eprintln!` + `exit(1)` errors — reaches the launching
    /// terminal on the Windows GUI-subsystem binary. That call site runs before
    /// `std::process::exit` and drives real handles, so it cannot be exercised
    /// in-process; this pins the one thing a unit test CAN assert: the function
    /// is callable and a true no-op on this (non-Windows) platform. The
    /// `#[cfg(windows)]` variant is covered by the windows-gnu cross-target
    /// clippy/build gate instead.
    #[test]
    fn attach_parent_console_is_a_callable_noop_off_windows() {
        attach_parent_console();
    }

    /// (Codex P2 on PR #1143): `main` also calls
    /// `ignore_console_ctrl_c()` once at startup, right after
    /// `attach_parent_console()`, so the now-always-attached long-running
    /// process is not killed by a Ctrl+C its console receives for an
    /// unrelated reason. The real `SetConsoleCtrlHandler` call drives a
    /// process-global OS handler and cannot be meaningfully exercised
    /// in-process; this pins the one thing a unit test CAN assert: the
    /// function is callable and a true no-op on this (non-Windows) platform.
    /// The `#[cfg(windows)]` variant is covered by the windows-gnu
    /// cross-target clippy/build gate instead.
    #[test]
    fn ignore_console_ctrl_c_is_a_callable_noop_off_windows() {
        ignore_console_ctrl_c();
    }

    fn attach_without_config(mcp_port: u16) -> String {
        let root = tempfile::tempdir().unwrap();
        let block = render_attach_info_block(&StartupOptions {
            config_path: Some(root.path().join("missing.toml").to_str().unwrap().into()),
            mcp_port,
            grpc_port: 50051,
            ..StartupOptions::default()
        });
        assert!(block.contains("none resolved"));
        block
    }

    #[test]
    fn render_attach_info_block_has_sections() {
        let block = attach_without_config(9090);
        assert!(
            block.contains("http://127.0.0.1:9090/mcp"),
            "MCP endpoint URL missing:\n{block}"
        );
        assert!(
            block.contains("127.0.0.1:50051"),
            "gRPC addr missing:\n{block}"
        );
        assert!(
            block.contains("allow list must include"),
            "allow-list rule missing:\n{block}"
        );
        assert!(
            block.contains("\"mcpServers\""),
            "paste-ready MCP client config missing:\n{block}"
        );
    }

    #[test]
    fn render_attach_info_block_disabled_mcp_omits_snippet() {
        let block = attach_without_config(0);
        assert!(
            block.contains("MCP endpoint : disabled"),
            "disabled MCP must be reported:\n{block}"
        );
        assert!(
            !block.contains("\"mcpServers\""),
            "disabled MCP must not emit a client snippet:\n{block}"
        );
    }

    #[test]
    fn startup_security_mode_debug_with_override_is_dev_insecure() {
        let mode = startup_security_mode_for_env(Some("1"), true);
        assert_eq!(mode, StartupSecurityMode::DevInsecureOverride);
    }

    #[test]
    fn startup_security_mode_debug_without_override_is_strict() {
        let mode = startup_security_mode_for_env(None, true);
        assert_eq!(mode, StartupSecurityMode::Strict);
    }

    #[test]
    fn startup_security_mode_release_ignores_override_and_is_strict() {
        let mode = startup_security_mode_for_env(Some("1"), false);
        assert_eq!(mode, StartupSecurityMode::Strict);
    }

    #[test]
    fn validate_config_toml_for_startup_accepts_minimal_valid_config() {
        let toml = r#"
[runtime]
profile = "full-display"

[[tabs]]
name = "Main"
"#;
        let result = validate_config_toml_for_startup(toml);
        assert!(result.is_ok(), "valid config should pass, got: {result:?}");
    }

    #[test]
    fn validate_config_toml_for_startup_rejects_invalid_toml() {
        let bad = "not valid toml [";
        let result = validate_config_toml_for_startup(bad);
        assert!(
            result.is_err(),
            "invalid TOML must be rejected by startup validation"
        );
    }

    #[test]
    fn validate_config_toml_for_startup_rejects_validation_errors() {
        let invalid = r#"
[runtime]
profile = "full-display"
"#;
        let result = validate_config_toml_for_startup(invalid);
        assert!(
            result.is_err(),
            "config missing [[tabs]] must be rejected by startup validation"
        );
    }
}
