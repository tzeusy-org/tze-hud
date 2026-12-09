//! Raw TOML-deserialisable structs.
//!
//! These are the intermediate representations produced by `toml::from_str`.
//! The document, runtime and tab schemas reject unsupported fields. Optional
//! fields still let validation collect missing/invalid-value errors, and
//! intentionally dynamic maps retain their own key validation.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ─── Helper: AnyValue for `includes` field ────────────────────────────────────

/// Wrapper that accepts any TOML value during deserialization.
///
/// Used for keys that are rejected outright (`includes`, `[agents]`,
/// `[display_profile]`) so their presence can be reported with a hint, and for
/// widget `initial_params` values.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AnyValue(pub toml::Value);

// ─── [runtime] ───────────────────────────────────────────────────────────────

/// `[runtime]` table — required.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawRuntime {
    /// Display profile name.  Must be present.
    pub profile: Option<String>,
    /// Global chord that pauses agents and opens the control panel, e.g.
    /// `"Ctrl+Shift+F12"` (the default).
    pub safe_mode_hotkey: Option<String>,
    /// Global chord that opens the control panel without pausing
    /// (default `"Ctrl+Shift+F11"`).
    pub panel_hotkey: Option<String>,
    /// Global chord that opens pairing (default `"Ctrl+Shift+F10"`).
    pub pairing_hotkey: Option<String>,
    /// Global chord that focuses the newest unanswered callback card
    /// (default `"Ctrl+Shift+F9"`).
    pub answer_hotkey: Option<String>,
    /// Global chord that toggles Hide all without opening the panel
    /// (default `"Ctrl+Shift+F8"`).
    pub hide_hotkey: Option<String>,
    /// MCP HTTP port (default 9090; 0 disables). `--mcp-port` and
    /// `TZE_HUD_MCP_PORT` win over it. Read at start.
    pub mcp_port: Option<u16>,
    /// gRPC port (default 50051; 0 disables). `--grpc-port` and
    /// `TZE_HUD_GRPC_PORT` win over it. Read at start.
    pub grpc_port: Option<u16>,
    /// Frame rate cap, 1-240 (default 60). `--fps` and `TZE_HUD_FPS` win.
    pub fps: Option<u32>,
    /// Default lifetime for action notifications, 1-300000 ms (default 60000).
    pub answer_window_ms: Option<u32>,
    /// Where new questions appear: `focused` (default; the focused window's
    /// monitor), `pointer`, or `fixed` (the notification display).
    pub question_placement: Option<String>,
    /// Executable basenames eligible for notification-card window activation.
    /// An empty list disables it. The Windows runtime supplies the default.
    pub go_to_apps: Option<Vec<String>>,
    /// Log file level: `error`, `warn`, `info` (default), `debug` or
    /// `trace`. `TZE_HUD_FILE_LOG` wins.
    pub log_level: Option<String>,
    /// Draw zone outlines (default false). `--debug-zones` wins.
    pub debug_zones: Option<bool>,
    /// Keep every overlay window out of screen capture and sharing
    /// (`SetWindowDisplayAffinity`, Windows 10 2004+; default false).
    pub exclude_from_capture: Option<bool>,
    /// Listen on the tailnet (Network › Remote agents; default true).
    pub remote_agents: Option<bool>,
}

// ─── [[tabs]] ────────────────────────────────────────────────────────────────

/// A single entry in the `[[tabs]]` array.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawTab {
    /// Human-readable tab name.  Must be unique.
    pub name: Option<String>,

    /// Whether this is the default tab.
    #[serde(default)]
    pub default_tab: bool,

    /// Widget instances declared on this tab.
    ///
    /// Each entry must reference a widget type loaded from a bundle in
    /// `[widget_bundles].paths`. Unknown widget types produce
    /// `CONFIG_UNKNOWN_WIDGET_TYPE`.
    #[serde(default)]
    pub widgets: Vec<RawTabWidget>,
}

// ─── [widget_bundles] ────────────────────────────────────────────────────────

/// `[widget_bundles]` table — optional.
///
/// Specifies directories to scan for widget asset bundles. Each directory is
/// scanned for immediate subdirectories containing `widget.toml` manifests.
/// Paths are resolved relative to the configuration file's parent directory.
///
/// Absence of this section means no widget types are loaded (empty registry).
/// This is valid — the runtime starts with an empty widget registry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawWidgetBundles {
    /// Array of directory paths to scan for widget bundles.
    /// Each path is resolved relative to the config file's parent directory.
    #[serde(default)]
    pub paths: Vec<String>,
}

/// `[widget_runtime_assets]` table — optional.
///
/// Configures the durable runtime widget SVG asset store used for assets
/// registered while the runtime is active.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawWidgetRuntimeAssets {
    /// Root directory for durable widget SVG blobs + metadata index.
    /// Relative paths are resolved against the config file parent directory.
    pub store_path: Option<String>,
    /// Global durable footprint ceiling in bytes.
    pub max_total_bytes: Option<u64>,
    /// Per-agent durable footprint ceiling in bytes.
    pub max_agent_bytes: Option<u64>,
}

/// A `[[tabs.widgets]]` entry declaring a widget instance on a tab.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawTabWidget {
    /// Widget type name (must match a loaded bundle's widget type name).
    pub widget_type: Option<String>,

    /// Optional instance ID. When multiple instances of the same widget type
    /// exist on a tab, `instance_id` disambiguates them. When absent, the
    /// `widget_type` name is used as the instance name.
    pub instance_id: Option<String>,

    /// Optional geometry override (overrides the widget type's default_geometry_policy).
    pub geometry: Option<RawWidgetGeometry>,

    /// Optional initial parameter values. Validated against the widget type's
    /// parameter schema at startup.
    ///
    /// Uses `AnyValue` wrappers to satisfy `JsonSchema` (same approach as `includes`).
    #[serde(default)]
    pub initial_params: HashMap<String, AnyValue>,

    /// Contention policy override. When absent, the widget type's
    /// default_contention_policy is used.
    pub contention: Option<String>,

    /// Auto-clear TTL in milliseconds. When set, the widget occupancy is
    /// automatically cleared after this duration.
    pub auto_clear_ms: Option<u64>,
}

/// Inline geometry override for a widget instance.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawWidgetGeometry {
    /// Absolute pixel x-coordinate (top-left origin).
    pub x: Option<f32>,
    /// Absolute pixel y-coordinate.
    pub y: Option<f32>,
    /// Width in pixels.
    pub width: Option<f32>,
    /// Height in pixels.
    pub height: Option<f32>,
    /// Fractional x-position (0.0–1.0, relative to display width).
    pub x_pct: Option<f32>,
    /// Fractional y-position.
    pub y_pct: Option<f32>,
    /// Fractional width.
    pub width_pct: Option<f32>,
    /// Fractional height.
    pub height_pct: Option<f32>,
}

// ─── [design_tokens] ─────────────────────────────────────────────────────────

/// `[design_tokens]` table — optional.
///
/// A flat key→value map of design tokens.  All keys must match
/// `^[a-z][a-z0-9]*(\.[a-z][a-z0-9_]*)*$`.  Values are opaque strings
/// that are parsed into typed values at runtime (color, numeric, font family,
/// or literal string).
///
/// Unknown keys (non-canonical) are accepted and passed through unchanged.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawDesignTokens(pub HashMap<String, String>);

// ─── Top-level document ──────────────────────────────────────────────────────

/// The top-level TOML document.
///
/// All sections are optional to allow maximum error collection; the validator
/// enforces required fields. Unsupported section/field names fail parsing.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfig {
    /// Optional config schema version. Absent is treated as the current
    /// supported version (back-compatible for existing v1 configs); a value
    /// greater than the runtime's maximum supported version fails closed with
    /// `CONFIG_SCHEMA_VERSION_UNSUPPORTED`.
    #[serde(default)]
    pub schema_version: Option<u32>,

    /// `includes` is unsupported.  Presence must produce a hard error.
    /// Accepts any value — detection of presence triggers the error in validation.
    pub includes: Option<AnyValue>,

    pub runtime: Option<RawRuntime>,
    /// `[display_profile]` is rejected: the two built-in profiles are fixed.
    /// Accepts any value so presence can be reported with a hint.
    pub display_profile: Option<AnyValue>,

    #[serde(default)]
    pub tabs: Vec<RawTab>,

    /// `[agents]` is rejected: agents live in `agents.toml`. Accepts any
    /// value so presence can be reported with a hint.
    pub agents: Option<AnyValue>,
    /// Optional widget bundle directories to scan at startup.
    pub widget_bundles: Option<RawWidgetBundles>,
    /// Optional per-session widget dock. Its absence disables the surface.
    pub dock: Option<crate::dock::DockConfig>,
    /// Optional runtime widget asset store configuration.
    pub widget_runtime_assets: Option<RawWidgetRuntimeAssets>,
    /// Optional design token overrides.
    #[serde(default)]
    pub design_tokens: Option<RawDesignTokens>,
    /// Optional `[displays."<key>"]` tables placing zones on a non-primary
    /// monitor, keyed by the monitor's EDID key (e.g. `DEL41A2-7XK2N13`; see
    /// [`crate::displays`]).
    #[serde(default)]
    pub displays: Option<HashMap<String, RawDisplay>>,
}

// ─── [displays."<key>"] ──────────────────────────────────────────────────────

/// `[displays."<key>"]` table: which zones render on that monitor instead of
/// the primary.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawDisplay {
    #[serde(default)]
    pub zones: Vec<String>,
}
