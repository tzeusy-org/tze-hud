use std::path::PathBuf;

use crate::window::WindowConfig;

/// Scenario measured by a bounded quiescent-efficiency run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QuiescentScenario {
    /// Static scene with 5 s settle + 60 s observation (`quiescent_static_scene`).
    #[default]
    StaticScene,
    /// Held content (notification card, widget, focused portal composer) with
    /// 6 s settle (clearing the default 5 s OS caret blink timeout) + 60 s
    /// observation (`dormant_with_content`).
    DormantWithContent,
}

impl QuiescentScenario {
    pub fn scenario_name(self) -> &'static str {
        match self {
            Self::StaticScene => tze_hud_telemetry::QUIESCENT_SCENARIO_NAME,
            Self::DormantWithContent => tze_hud_telemetry::DORMANT_CONTENT_SCENARIO_NAME,
        }
    }

    pub fn settling_min_ms(self) -> u64 {
        match self {
            Self::StaticScene => tze_hud_telemetry::QUIESCENT_SETTLING_MIN_MS,
            Self::DormantWithContent => tze_hud_telemetry::DORMANT_CONTENT_SETTLING_MIN_MS,
        }
    }
}

/// Bounded, event-driven quiescent-efficiency measurement for the real
/// windowed compositor.
///
/// This mode never requests a render cadence. The runtime first observes a
/// real presentation, settles for the scenario's mandatory settling duration,
/// then measures the untouched windowed scene for sixty seconds and emits the
/// counter delta at `emit_path`.
#[derive(Debug, Clone)]
pub struct WindowedQuiescentEfficiencyConfig {
    /// Destination for the runtime-emitted artifact consumed by the CI gate.
    pub emit_path: PathBuf,
    /// Immutable build identity supplied by the application entry point.
    pub build: String,
    /// Which idle-efficiency scenario this run records.
    pub scenario: QuiescentScenario,
}

/// How `POST /admin/restart` relaunches this process: the current exe and the
/// argv it was started with. Taken from the process itself, never from a request.
#[derive(Debug, Clone)]
pub struct Relaunch {
    #[cfg(windows)]
    pub monitor_dev: fn(&tokio::runtime::Handle, Option<crate::operator::handoff::BindGate>),
    pub exe: PathBuf,
    pub args: Vec<String>,
}

/// Configuration for the windowed runtime.
#[derive(Debug, Clone)]
pub struct WindowedConfig {
    /// Window configuration (mode, dimensions, title).
    ///
    /// The `mode` field controls whether the runtime starts in fullscreen or
    /// overlay/HUD mode. Use `WindowMode::Fullscreen` (default) for the
    /// compositor to own the entire display, or `WindowMode::Overlay` for a
    /// transparent, borderless, always-on-top window with per-region input
    /// passthrough.
    pub window: WindowConfig,
    /// When `true` and the window mode is `Overlay`, auto-detect the primary
    /// monitor resolution at startup and use it as the window dimensions.
    ///
    /// Explicit `--width`/`--height` flags (or `TZE_HUD_WINDOW_WIDTH` /
    /// `TZE_HUD_WINDOW_HEIGHT` env vars) set this to `false`, causing the
    /// configured `window.width`/`window.height` values to be used instead.
    ///
    /// Has no effect in fullscreen mode (fullscreen always uses the monitor's
    /// native resolution via `Fullscreen::Borderless`).
    ///
    /// Default: `true`.
    pub overlay_auto_size: bool,
    /// gRPC server port.  Set to `0` to disable the gRPC server.
    ///
    /// gRPC and MCP listen on loopback plus the local Tailscale addresses only
    /// (see [`crate::net_addrs`]).
    pub grpc_port: u16,
    /// MCP HTTP server port.  Set to `0` to disable the MCP server.
    ///
    /// The MCP server listens on the same addresses as gRPC.  It enforces
    /// PSK authentication on every request via HTTP `Authorization: Bearer
    /// <psk>` or the JSON-RPC `_auth` param field.
    ///
    /// Default: 9090.
    pub mcp_port: u16,
    /// Paired agents (loaded from `agents.toml`), shared live by gRPC and
    /// MCP. Empty means no agent can authenticate until one is paired.
    pub agents: tze_hud_scene::config::SharedAgents,
    /// Target frames per second.  Default: 60.
    pub target_fps: u32,
    /// Live saved omission default for notifications with actions.
    pub answer_window_ms: u32,
    /// Raw TOML content of the configuration file, if one was loaded.
    ///
    /// When `Some`, the windowed runtime parses this at startup and builds the
    /// `RuntimeContext` from it. When `None`, the runtime falls back to
    /// `RuntimeContext::headless_default()` (dev).
    ///
    /// ## Source
    ///
    /// Populated by the application binary when `resolve_config_path` succeeds:
    /// ```rust,ignore
    /// let config_path = resolve_config_path(opts.config_path.as_deref());
    /// let config_toml = config_path.ok().and_then(|p| std::fs::read_to_string(&p).ok());
    /// ```
    pub config_toml: Option<String>,
    /// Filesystem path of the loaded configuration file, if known.
    ///
    /// Used to resolve relative `[widget_bundles].paths` entries relative to the
    /// config file's parent directory.
    /// When `None`, relative paths are resolved from the current working directory.
    ///
    /// ## Source
    ///
    /// Populated by the application binary alongside `config_toml`:
    /// ```rust,ignore
    /// let config_path = resolve_config_path(opts.config_path.as_deref());
    /// if let Ok(ref p) = config_path {
    ///     config.config_file_path = Some(p.clone());
    ///     config.config_toml = std::fs::read_to_string(p).ok();
    /// }
    /// ```
    pub config_file_path: Option<String>,
    /// Render zone boundaries with colored debug tints.  Default: `false`.
    pub debug_zones: bool,
    /// Optional bounded, event-driven quiescent-efficiency measurement.
    pub quiescent_efficiency: Option<WindowedQuiescentEfficiencyConfig>,
    /// Enables `POST /admin/restart`. `None`: the endpoint answers 503.
    pub relaunch: Option<Relaunch>,
    /// Set when this instance was started with `--handoff <spec>` by a running
    /// one: report ready after the first frame, take over, then bind the ports.
    pub handoff: Option<crate::operator::handoff::HandoffChild>,
    /// Set when `POST /admin/update` started this instance (`--updated-from
    /// <old sha>`): show the "Updated to..." toast.
    pub updated_from: Option<String>,
    /// Which settings a flag or variable pinned, and which came from config,
    /// for the control panel.
    pub sources: crate::launch::LaunchSources,
}

impl Default for WindowedConfig {
    fn default() -> Self {
        Self {
            window: WindowConfig::default(),
            overlay_auto_size: true,
            grpc_port: 50051,
            mcp_port: 9090,
            agents: Default::default(),
            target_fps: tze_hud_config::DEFAULT_FPS,
            answer_window_ms: tze_hud_config::DEFAULT_ANSWER_WINDOW_MS,
            config_toml: None,
            config_file_path: None,
            debug_zones: false,
            quiescent_efficiency: None,
            relaunch: None,
            updated_from: None,
            handoff: None,
            sources: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::WindowMode;

    #[test]
    fn windowed_config_default_mode_is_fullscreen() {
        let cfg = WindowedConfig::default();
        assert_eq!(
            cfg.window.mode,
            WindowMode::Fullscreen,
            "default mode must be fullscreen"
        );
    }
}
