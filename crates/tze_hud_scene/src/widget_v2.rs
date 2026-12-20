//! Widget Bundles v2 data types, GPU layer specs, and safe number formatters.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::{Rgba, WidgetNormalizedRect};

pub const WIDGET_F32_SERIES_MAX_LEN: usize = 64;
pub const WIDGET_ITEMS_MAX_LEN: usize = 16;
pub const WIDGET_ITEM_LABEL_MAX_BYTES: usize = 64;
pub const WIDGET_ITEM_LABEL_DEFAULT_MAX_BYTES: usize = 32;
pub const WIDGET_THRESHOLD_MAX_STOPS: usize = 8;

/// A single entry in a bounded `items` widget parameter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetItem {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// One stop in a multi-stop threshold mapping (strictly ascending finite `at`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetThresholdStop {
    pub at: f32,
    pub value: String,
}

/// Reduction applied to an `f32_series` parameter before scalar formatting/thresholding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetSeriesReduce {
    Last,
    Min,
    Max,
    Avg,
    Count,
}

/// Closed, non-scripted numeric formatter for widget text bindings and GPU `text` layers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetNumberFormat {
    #[default]
    Raw,
    Int,
    Fixed1,
    Fixed2,
    Percent,
    CompactSi,
}

/// Safe transform and formatting pipeline shared by SVG bindings and GPU `text` layers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetFormatSpec {
    #[serde(default = "default_scale")]
    pub scale: f32,
    #[serde(default)]
    pub offset: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_reduce: Option<WidgetSeriesReduce>,
    #[serde(default)]
    pub format: WidgetNumberFormat,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub suffix: String,
    #[serde(default = "default_empty_text")]
    pub empty_text: String,
}

fn default_scale() -> f32 {
    1.0
}

pub fn default_empty_text() -> String {
    "—".to_string()
}

impl Default for WidgetFormatSpec {
    fn default() -> Self {
        Self {
            scale: 1.0,
            offset: 0.0,
            series_reduce: None,
            format: WidgetNumberFormat::Raw,
            prefix: String::new(),
            suffix: String::new(),
            empty_text: default_empty_text(),
        }
    }
}

/// Color resolution source for a GPU widget layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WidgetColorSource {
    Fixed(Rgba),
    Param(String),
    Stops {
        param: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series_reduce: Option<WidgetSeriesReduce>,
        below: Rgba,
        stops: Vec<(f32, Rgba)>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetBarOrientation {
    Horizontal,
    Vertical,
    Segmented,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetTextRole {
    #[default]
    Label,
    Body,
    Readout,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetTextAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Kind-specific configuration for one `[[gpu_layers]]` entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WidgetGpuLayerKind {
    Sparkline {
        stroke_width: f32,
        area_fill: bool,
        track_color: Option<WidgetColorSource>,
        fill_top_color: Option<WidgetColorSource>,
        fill_bottom_color: Option<WidgetColorSource>,
        y_min: Option<f32>,
        y_max: Option<f32>,
        end_dot: bool,
    },
    Arc {
        start_angle_deg: f32,
        sweep_angle_deg: f32,
        thickness_pct: f32,
        round_caps: bool,
        track_color: Option<WidgetColorSource>,
    },
    BarGroup {
        orientation: WidgetBarOrientation,
        radius_dp: f32,
        gap_dp: f32,
        track_color: Option<WidgetColorSource>,
        state_colors: BTreeMap<String, Rgba>,
        show_labels: bool,
    },
    Grid {
        columns: u8,
        gap_dp: f32,
        cell_radius_dp: f32,
        state_colors: BTreeMap<String, Rgba>,
        default_color: Option<WidgetColorSource>,
        show_labels: bool,
        max_visible_cells: Option<u8>,
    },
    Text {
        font_role: WidgetTextRole,
        align: WidgetTextAlign,
        format: Option<WidgetFormatSpec>,
        suffix_param: Option<String>,
    },
}

/// One GPU-native layer declared in `[[gpu_layers]]` or `[[dock.gpu_layers]]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetGpuLayer {
    pub bounds: WidgetNormalizedRect,
    pub param: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<WidgetColorSource>,
    pub kind: WidgetGpuLayerKind,
}

/// Reduce a finite `f32_series` into a scalar; `Count` yields `Some(0.0)` on empty.
pub fn reduce_f32_series(values: &[f32], reduce: WidgetSeriesReduce) -> Option<f32> {
    match reduce {
        WidgetSeriesReduce::Count => Some(values.len() as f32),
        WidgetSeriesReduce::Last => values.last().copied(),
        WidgetSeriesReduce::Min => values.iter().copied().reduce(f32::min),
        WidgetSeriesReduce::Max => values.iter().copied().reduce(f32::max),
        WidgetSeriesReduce::Avg => (!values.is_empty()).then(|| {
            let sum: f64 = values.iter().map(|&v| f64::from(v)).sum();
            (sum / values.len() as f64) as f32
        }),
    }
}

/// Evaluate sorted ascending threshold stops (highest `at <= value`, else `below`).
pub fn eval_threshold_stops<'a>(
    value: f32,
    below: &'a str,
    stops: &'a [WidgetThresholdStop],
) -> &'a str {
    let mut out = below;
    for stop in stops {
        if value >= stop.at {
            out = stop.value.as_str();
        } else {
            break;
        }
    }
    out
}

/// Evaluate sorted ascending color threshold stops (highest `at <= value`, else `below`).
pub fn eval_color_stops(value: f32, below: Rgba, stops: &[(f32, Rgba)]) -> Rgba {
    let mut out = below;
    for &(at, color) in stops {
        if value >= at {
            out = color;
        } else {
            break;
        }
    }
    out
}

/// Format a finite scalar value using the closed safe formatter specification.
pub fn format_widget_number(raw: f32, spec: &WidgetFormatSpec) -> String {
    let v = f64::from(raw) * f64::from(spec.scale) + f64::from(spec.offset);
    if !v.is_finite() {
        return spec.empty_text.clone();
    }
    let body = match spec.format {
        WidgetNumberFormat::Raw => format_trimmed_f64(v),
        WidgetNumberFormat::Int => format!("{}", normalize_zero(v.round()) as i64),
        WidgetNumberFormat::Fixed1 => format!("{:.1}", normalize_zero(v)),
        WidgetNumberFormat::Fixed2 => format!("{:.2}", normalize_zero(v)),
        WidgetNumberFormat::Percent => format!("{}%", normalize_zero((v * 100.0).round()) as i64),
        WidgetNumberFormat::CompactSi => format_compact_si(v),
    };
    format!("{}{body}{}", spec.prefix, spec.suffix)
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

fn format_trimmed_f64(v: f64) -> String {
    let v = normalize_zero(v);
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

fn format_compact_si(v: f64) -> String {
    let neg = v < 0.0;
    let abs = v.abs();
    if abs < 0.05 {
        return "0".into();
    }
    let sign = if neg { "-" } else { "" };
    if abs < 999.95 {
        return if (abs - abs.round()).abs() < 0.05 {
            format!("{sign}{}", abs.round() as i64)
        } else {
            format!("{sign}{}", trim_one_decimal(abs))
        };
    }
    const UNITS: [(&str, f64); 4] = [("K", 1e3), ("M", 1e6), ("G", 1e9), ("T", 1e12)];
    let mut idx = 0;
    while idx + 1 < UNITS.len() && abs / UNITS[idx].1 >= 999.95 {
        idx += 1;
    }
    let (suffix, divisor) = UNITS[idx];
    format!("{sign}{}{suffix}", trim_one_decimal(abs / divisor))
}

fn trim_one_decimal(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").unwrap_or(&s).into()
}
