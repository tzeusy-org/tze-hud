//! TOML manifest deserialization for widget asset bundles.
//!
//! The `widget.toml` manifest format is defined in
//! Widget Asset Bundle Format.
//!
//! # widget.toml Example
//!
//! ```toml
//! name = "gauge"
//! version = "1.0.0"
//! description = "Vertical fill gauge"
//!
//! [[parameter_schema]]
//! name = "level"
//! type = "f32"
//! default = 0.0
//!
//! [parameter_schema.constraints]
//! f32_min = 0.0
//! f32_max = 1.0
//!
//! [[parameter_schema]]
//! name = "label"
//! type = "string"
//! default = ""
//!
//! [[parameter_schema]]
//! name = "fill_color"
//! type = "color"
//! default = [0, 180, 255, 255]
//!
//! [[layers]]
//! svg_file = "background.svg"
//!
//! [[layers]]
//! svg_file = "fill.svg"
//!
//! [[layers.bindings]]
//! param = "level"
//! target_element = "bar"
//! target_attribute = "height"
//! mapping = "linear"
//! attr_min = 0.0
//! attr_max = 200.0
//! ```

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ─── Raw manifest types ────────────────────────────────────────────────────────

/// The top-level `widget.toml` document.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawManifest {
    /// Kebab-case unique name, e.g. "gauge". Required.
    pub name: Option<String>,
    /// Semver version string, e.g. "1.0.0". Required.
    pub version: Option<String>,
    /// Human-readable description. Required.
    pub description: Option<String>,
    /// Optional logical `[width, height]` viewBox (required for GPU-only bundles).
    #[serde(default)]
    pub view_box: Option<[f64; 2]>,
    /// Ordered list of parameter declarations. Optional (empty widget if absent).
    #[serde(default, rename = "parameter_schema")]
    pub parameter_schema: Vec<RawParameterDeclaration>,
    /// Ordered list of SVG layers.
    #[serde(default)]
    pub layers: Vec<RawLayer>,
    /// Ordered list of GPU-native vector/text layers.
    #[serde(default)]
    pub gpu_layers: Vec<RawGpuLayer>,
    /// Optional default contention policy name.
    pub default_contention_policy: Option<String>,
    /// Optional default rendering policy name.
    pub default_rendering_policy: Option<String>,
    /// Optional runtime-managed hover behavior.
    #[serde(default)]
    pub hover_behavior: Option<RawHoverBehavior>,
    /// Owner-authored alternate selected only by the runtime widget dock.
    /// It shares this manifest's parameter schema and widget identity.
    #[serde(default)]
    pub dock: Option<RawDockPresentation>,
}

/// One dock presentation; it cannot declare another schema or widget type.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawDockPresentation {
    #[serde(default)]
    pub view_box: Option<[f64; 2]>,
    #[serde(default)]
    pub layers: Vec<RawLayer>,
    #[serde(default)]
    pub gpu_layers: Vec<RawGpuLayer>,
    #[serde(default)]
    pub hover_behavior: Option<RawHoverBehavior>,
}

/// A single parameter declaration in `[[parameter_schema]]`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawParameterDeclaration {
    /// Parameter name. Required.
    pub name: Option<String>,
    /// Writer: model (default), owner configuration, or runtime-local behavior.
    pub audience: Option<String>,
    /// Type string: "f32", "string", "color", "enum", "deadline", "f32_series", or "items".
    #[serde(rename = "type")]
    pub param_type: Option<String>,
    /// Default value. Required.
    pub default: Option<toml::Value>,
    /// Optional constraints table.
    pub constraints: Option<RawConstraints>,
}

/// Constraints for a parameter declaration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawConstraints {
    /// Minimum f32 value.
    pub f32_min: Option<f64>,
    /// Maximum f32 value.
    pub f32_max: Option<f64>,
    /// Whole numbers only (f32); bounds and default must be whole.
    #[serde(default)]
    pub f32_integer: bool,
    /// Deadline direction: "down" (default, a countdown) or "up" (elapsed).
    pub deadline_counts: Option<String>,
    /// Max UTF-8 byte length for string parameters.
    pub string_max_bytes: Option<u32>,
    /// Allowed values for enum parameters.
    #[serde(default)]
    pub enum_allowed_values: Vec<String>,
    /// Maximum elements for `f32_series` (1..=64).
    pub series_max_len: Option<u32>,
    /// Maximum entries for `items` (1..=16).
    pub items_max_len: Option<u32>,
    /// Maximum UTF-8 bytes for `items[].label` (1..=64).
    pub item_label_max_bytes: Option<u32>,
    /// Minimum finite value for `items[].value`.
    pub item_value_min: Option<f64>,
    /// Maximum finite value for `items[].value`.
    pub item_value_max: Option<f64>,
    /// Allowed `items[].state` values.
    #[serde(default)]
    pub item_allowed_states: Vec<String>,
}

/// A single entry in `[[layers]]`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawLayer {
    /// Filename within the bundle directory, e.g. "fill.svg". Required.
    pub svg_file: Option<String>,
    /// Ordered list of parameter bindings for this layer.
    #[serde(default)]
    pub bindings: Vec<RawBinding>,
}

/// A number or an owner design-token placeholder, resolved once at bundle load.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum RawNumber {
    Number(f64),
    Token(String),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawThresholdStop {
    pub at: f64,
    pub value: toml::Value,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawColorStops {
    pub param: String,
    #[serde(default)]
    pub series_reduce: Option<String>,
    pub below: toml::Value,
    pub stops: Vec<RawThresholdStop>,
}

/// A single parameter-to-SVG-attribute binding in `[[layers.bindings]]`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawBinding {
    /// Parameter name from the parameter schema. Required.
    pub param: Option<String>,
    /// SVG element ID in the layer's SVG file. Required.
    pub target_element: Option<String>,
    /// SVG attribute name, or the synthetic target `"text-content"`. Required.
    pub target_attribute: Option<String>,
    /// Mapping type: "linear", "direct", "discrete", "threshold", or "format".
    pub mapping: Option<String>,
    /// For legacy "threshold": compare an f32 value >= this number.
    pub threshold: Option<f64>,
    /// For "linear": minimum output. For legacy "threshold": below output (default 0).
    pub attr_min: Option<RawNumber>,
    /// For "linear": maximum output. For legacy "threshold": at-or-above output (default 1).
    pub attr_max: Option<RawNumber>,
    /// For multi-stop "threshold": fallback value below first stop.
    #[serde(default)]
    pub below: Option<toml::Value>,
    /// For multi-stop "threshold": 1..=8 ascending stops.
    #[serde(default)]
    pub stops: Vec<RawThresholdStop>,
    /// For "discrete" mapping: enum_value → attribute_value lookup table.
    #[serde(default)]
    pub value_map: BTreeMap<String, String>,
    /// Safe numeric transform/formatter fields (for "format" or f32_series threshold).
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub offset: Option<f64>,
    #[serde(default)]
    pub series_reduce: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub suffix: Option<String>,
    #[serde(default)]
    pub empty_text: Option<String>,
}

/// A single GPU-native layer entry in `[[gpu_layers]]` or `[[dock.gpu_layers]]`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawGpuLayer {
    pub kind: String,
    pub bounds: RawNormalizedRect,
    pub param: String,
    #[serde(default)]
    pub color: Option<toml::Value>,
    #[serde(default)]
    pub color_stops: Option<RawColorStops>,
    #[serde(default)]
    pub track_color: Option<toml::Value>,
    #[serde(default)]
    pub fill_top_color: Option<toml::Value>,
    #[serde(default)]
    pub fill_bottom_color: Option<toml::Value>,
    #[serde(default)]
    pub default_color: Option<toml::Value>,
    #[serde(default)]
    pub state_colors: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub stroke_width: Option<f64>,
    #[serde(default)]
    pub area_fill: Option<bool>,
    #[serde(default)]
    pub y_min: Option<f64>,
    #[serde(default)]
    pub y_max: Option<f64>,
    #[serde(default)]
    pub end_dot: Option<bool>,
    #[serde(default)]
    pub start_angle_deg: Option<f64>,
    #[serde(default)]
    pub sweep_angle_deg: Option<f64>,
    #[serde(default)]
    pub thickness_pct: Option<f64>,
    #[serde(default)]
    pub round_caps: Option<bool>,
    #[serde(default)]
    pub orientation: Option<String>,
    #[serde(default)]
    pub radius_dp: Option<f64>,
    #[serde(default)]
    pub gap_dp: Option<f64>,
    #[serde(default)]
    pub show_labels: Option<bool>,
    #[serde(default)]
    pub columns: Option<u8>,
    #[serde(default)]
    pub cell_radius_dp: Option<f64>,
    #[serde(default)]
    pub max_visible_cells: Option<u8>,
    #[serde(default)]
    pub font_role: Option<String>,
    #[serde(default)]
    pub align: Option<String>,
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub offset: Option<f64>,
    #[serde(default)]
    pub series_reduce: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub suffix: Option<String>,
    #[serde(default)]
    pub suffix_param: Option<String>,
    #[serde(default)]
    pub empty_text: Option<String>,
}

/// Runtime-managed hover behavior declaration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawHoverBehavior {
    /// Widget-local trigger rectangle in normalized coordinates.
    pub trigger_rect: Option<RawNormalizedRect>,
    /// Delay before visibility param is switched to `visible_value`.
    pub delay_ms: Option<RawNumber>,
    /// Parameter name to drive on hover transitions.
    pub visibility_param: Option<String>,
    /// Value written when hover is inactive.
    pub hidden_value: Option<f32>,
    /// Value written when hover dwell is satisfied.
    pub visible_value: Option<f32>,
}

/// Normalized rectangle in widget-local coordinates.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RawNormalizedRect {
    pub x_pct: Option<RawNumber>,
    pub y_pct: Option<RawNumber>,
    pub width_pct: Option<RawNumber>,
    pub height_pct: Option<RawNumber>,
}
