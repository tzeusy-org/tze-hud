//! Widget Bundles v2 parsing, validation, and disk security helpers.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use tze_hud_scene::types::{Rgba, WidgetNormalizedRect, WidgetParamType, WidgetParameterValue};
use tze_hud_scene::{
    WIDGET_F32_SERIES_MAX_LEN, WIDGET_ITEM_LABEL_MAX_BYTES, WIDGET_ITEMS_MAX_LEN,
    WIDGET_THRESHOLD_MAX_STOPS, WidgetBarOrientation, WidgetColorSource, WidgetFormatSpec,
    WidgetGpuLayer, WidgetGpuLayerKind, WidgetItem, WidgetNumberFormat, WidgetSeriesReduce,
    WidgetTextAlign, WidgetTextRole, WidgetThresholdStop,
};

use crate::error::BundleError;
use crate::loader::{parse_hex_color, parse_normalized_rect, resolve_manifest_tokens};
use crate::manifest::{RawColorStops, RawGpuLayer, RawThresholdStop};

pub const MAX_BUNDLE_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_BUNDLE_SVG_BYTES: usize = 256 * 1024;
pub const MAX_BUNDLE_LAYERS: usize = 16;
pub const MAX_BUNDLE_PARAMS: usize = 32;
pub const MAX_BUNDLES_PER_ROOT: usize = 32;

/// Read a regular file strictly inside `bundle_dir`, rejecting `..`, escaping symlinks,
/// non-regular files, and files exceeding `max_bytes`.
pub(crate) fn read_bundle_file_checked(
    bundle_dir: &Path,
    filename: &str,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    use std::path::Component;
    let rel = Path::new(filename);
    if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("bundle filename {filename:?} escapes bundle directory"),
        ));
    }
    let canon_dir = std::fs::canonicalize(bundle_dir)?;
    let full = bundle_dir.join(rel);
    let canon_file = std::fs::canonicalize(&full)?;
    if !canon_file.starts_with(&canon_dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("bundle file {filename:?} symlink escapes bundle directory"),
        ));
    }
    let meta = std::fs::metadata(&canon_file)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("bundle entry {filename:?} is not a regular file"),
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "bundle file {filename:?} ({} bytes) exceeds limit of {max_bytes} bytes",
                meta.len()
            ),
        ));
    }
    use std::io::Read;
    let file = std::fs::File::open(&canon_file)?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bundle file {filename:?} exceeds limit of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

pub(crate) fn parse_view_box(
    raw: Option<[f64; 2]>,
    path_str: &str,
    context: &str,
) -> Result<Option<(f32, f32)>, BundleError> {
    let Some([w, h]) = raw else {
        return Ok(None);
    };
    if !w.is_finite()
        || !h.is_finite()
        || !(1.0..=4096.0).contains(&w)
        || !(1.0..=4096.0).contains(&h)
    {
        return Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!("{context} view_box dimensions must be finite in 1.0..=4096.0"),
        });
    }
    Ok(Some((w as f32, h as f32)))
}

pub(crate) fn parse_f32_series_default(
    raw: &toml::Value,
    name: &str,
    path_str: &str,
) -> Result<WidgetParameterValue, BundleError> {
    let arr = raw.as_array().ok_or_else(|| BundleError::InvalidManifest {
        path: path_str.into(),
        detail: format!("parameter '{name}': f32_series default must be an array of finite floats"),
    })?;
    if arr.len() > WIDGET_F32_SERIES_MAX_LEN {
        return Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!(
                "parameter '{name}': f32_series default length {} exceeds {WIDGET_F32_SERIES_MAX_LEN}",
                arr.len()
            ),
        });
    }
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let f = match v {
            toml::Value::Float(f) => *f as f32,
            toml::Value::Integer(i) => *i as f32,
            _ => {
                return Err(BundleError::InvalidManifest {
                    path: path_str.into(),
                    detail: format!(
                        "parameter '{name}': f32_series default elements must be numeric"
                    ),
                });
            }
        };
        if !f.is_finite() {
            return Err(BundleError::InvalidManifest {
                path: path_str.into(),
                detail: format!("parameter '{name}': f32_series default elements must be finite"),
            });
        }
        out.push(f);
    }
    Ok(WidgetParameterValue::F32Series(out))
}

pub(crate) fn parse_items_default(
    raw: &toml::Value,
    name: &str,
    path_str: &str,
) -> Result<WidgetParameterValue, BundleError> {
    let arr = raw.as_array().ok_or_else(|| BundleError::InvalidManifest {
        path: path_str.into(),
        detail: format!("parameter '{name}': items default must be an array of tables"),
    })?;
    if arr.len() > WIDGET_ITEMS_MAX_LEN {
        return Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!(
                "parameter '{name}': items default length {} exceeds {WIDGET_ITEMS_MAX_LEN}",
                arr.len()
            ),
        });
    }
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let table = entry
            .as_table()
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.into(),
                detail: format!("parameter '{name}': each items default entry must be a table"),
            })?;
        if let Some(unknown) = table
            .keys()
            .find(|k| !matches!(k.as_str(), "label" | "value" | "state"))
        {
            return Err(BundleError::InvalidManifest {
                path: path_str.into(),
                detail: format!("parameter '{name}': unknown key {unknown:?} in items default"),
            });
        }
        let label = table
            .get("label")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.into(),
                detail: format!("parameter '{name}': items default entry missing string 'label'"),
            })?
            .to_string();
        let value = match table.get("value") {
            None => None,
            Some(toml::Value::Float(f)) if (*f as f32).is_finite() => Some(*f as f32),
            Some(toml::Value::Integer(i)) => Some(*i as f32),
            _ => {
                return Err(BundleError::InvalidManifest {
                    path: path_str.into(),
                    detail: format!(
                        "parameter '{name}': items default 'value' must be a finite number"
                    ),
                });
            }
        };
        let state = match table.get("state") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!(
                            "parameter '{name}': items default 'state' must be a string"
                        ),
                    })?
                    .to_string(),
            ),
        };
        out.push(WidgetItem {
            label,
            value,
            state,
        });
    }
    Ok(WidgetParameterValue::Items(out))
}

pub(crate) fn validate_v2_constraints(
    param_type: WidgetParamType,
    c: &crate::manifest::RawConstraints,
    name: &str,
    path_str: &str,
) -> Result<(), BundleError> {
    let err = |detail: String| BundleError::InvalidManifest {
        path: path_str.into(),
        detail: format!("parameter '{name}': {detail}"),
    };
    if let Some(n) = c.series_max_len
        && (param_type != WidgetParamType::F32Series
            || n == 0
            || n as usize > WIDGET_F32_SERIES_MAX_LEN)
    {
        return Err(err(format!(
            "series_max_len must be 1..={WIDGET_F32_SERIES_MAX_LEN} on an f32_series param"
        )));
    }
    if let Some(n) = c.items_max_len
        && (param_type != WidgetParamType::Items || n == 0 || n as usize > WIDGET_ITEMS_MAX_LEN)
    {
        return Err(err(format!(
            "items_max_len must be 1..={WIDGET_ITEMS_MAX_LEN} on an items param"
        )));
    }
    if let Some(n) = c.item_label_max_bytes
        && (param_type != WidgetParamType::Items
            || n == 0
            || n as usize > WIDGET_ITEM_LABEL_MAX_BYTES)
    {
        return Err(err(format!(
            "item_label_max_bytes must be 1..={WIDGET_ITEM_LABEL_MAX_BYTES} on an items param"
        )));
    }
    if (c.item_value_min.is_some()
        || c.item_value_max.is_some()
        || !c.item_allowed_states.is_empty())
        && param_type != WidgetParamType::Items
    {
        return Err(err(
            "item_* constraints are only valid on an items param".into()
        ));
    }
    if c.item_value_min.is_some_and(|v| !(v as f32).is_finite())
        || c.item_value_max.is_some_and(|v| !(v as f32).is_finite())
    {
        return Err(err("item_value_min/max must be finite f32".into()));
    }
    if let (Some(lo), Some(hi)) = (c.item_value_min, c.item_value_max)
        && lo > hi
    {
        return Err(err("item_value_min must be <= item_value_max".into()));
    }
    if c.item_allowed_states.iter().any(|s| s.is_empty()) {
        return Err(err("item_allowed_states entries must be non-empty".into()));
    }
    Ok(())
}

pub(crate) fn parse_series_reduce(
    s: &str,
    path_str: &str,
    ctx: &str,
) -> Result<WidgetSeriesReduce, BundleError> {
    match s {
        "last" => Ok(WidgetSeriesReduce::Last),
        "min" => Ok(WidgetSeriesReduce::Min),
        "max" => Ok(WidgetSeriesReduce::Max),
        "avg" => Ok(WidgetSeriesReduce::Avg),
        "count" => Ok(WidgetSeriesReduce::Count),
        other => Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!(
                "{ctx}: unknown series_reduce '{other}' (expected last|min|max|avg|count)"
            ),
        }),
    }
}

pub(crate) fn parse_number_format(
    s: &str,
    path_str: &str,
    ctx: &str,
) -> Result<WidgetNumberFormat, BundleError> {
    match s {
        "raw" => Ok(WidgetNumberFormat::Raw),
        "int" => Ok(WidgetNumberFormat::Int),
        "fixed1" => Ok(WidgetNumberFormat::Fixed1),
        "fixed2" => Ok(WidgetNumberFormat::Fixed2),
        "percent" => Ok(WidgetNumberFormat::Percent),
        "compact_si" => Ok(WidgetNumberFormat::CompactSi),
        other => Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!(
                "{ctx}: unknown format '{other}' (expected raw|int|fixed1|fixed2|percent|compact_si)"
            ),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_format_spec(
    param_type: WidgetParamType,
    scale: Option<f64>,
    offset: Option<f64>,
    series_reduce: Option<&str>,
    format: Option<&str>,
    prefix: Option<&str>,
    suffix: Option<&str>,
    empty_text: Option<&str>,
    path_str: &str,
    ctx: &str,
) -> Result<WidgetFormatSpec, BundleError> {
    let err = |detail: String| BundleError::InvalidManifest {
        path: path_str.into(),
        detail: format!("{ctx}: {detail}"),
    };
    let scale = scale.unwrap_or(1.0);
    let offset = offset.unwrap_or(0.0);
    if !(scale as f32).is_finite() || !(offset as f32).is_finite() {
        return Err(err("scale and offset must be finite f32".into()));
    }
    let reduce = match series_reduce {
        Some(r) => {
            if param_type != WidgetParamType::F32Series {
                return Err(err(
                    "series_reduce is only valid for f32_series params".into()
                ));
            }
            Some(parse_series_reduce(r, path_str, ctx)?)
        }
        None => {
            if param_type == WidgetParamType::F32Series {
                return Err(err(
                    "f32_series formatted binding requires series_reduce".into()
                ));
            }
            None
        }
    };
    let fmt = match format {
        Some(f) => parse_number_format(f, path_str, ctx)?,
        None => WidgetNumberFormat::Raw,
    };
    for (label, text) in [("prefix", prefix), ("suffix", suffix)] {
        if let Some(t) = text {
            if t.len() > 16 || t.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(err(format!(
                    "{label} must be <= 16 UTF-8 bytes without ASCII control characters"
                )));
            }
        }
    }
    let empty_text = empty_text
        .map(str::to_string)
        .unwrap_or_else(tze_hud_scene::default_empty_text);
    if empty_text.len() > 16 || empty_text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(err(
            "empty_text must be <= 16 UTF-8 bytes without ASCII control characters".into(),
        ));
    }
    Ok(WidgetFormatSpec {
        scale: scale as f32,
        offset: offset as f32,
        series_reduce: reduce,
        format: fmt,
        prefix: prefix.unwrap_or("").to_string(),
        suffix: suffix.unwrap_or("").to_string(),
        empty_text,
    })
}

pub(crate) fn parse_threshold_stops(
    raw_stops: &[RawThresholdStop],
    raw_below: &toml::Value,
    tokens: &HashMap<String, String>,
    path_str: &str,
    ctx: &str,
) -> Result<(String, Vec<WidgetThresholdStop>), BundleError> {
    let err = |detail: String| BundleError::InvalidManifest {
        path: path_str.into(),
        detail: format!("{ctx}: {detail}"),
    };
    if raw_stops.is_empty() || raw_stops.len() > WIDGET_THRESHOLD_MAX_STOPS {
        return Err(err(format!(
            "threshold stops must contain 1..={WIDGET_THRESHOLD_MAX_STOPS} entries"
        )));
    }
    let below = resolve_toml_output(raw_below, tokens, path_str, ctx)?;
    let mut stops = Vec::with_capacity(raw_stops.len());
    let mut prev: Option<f32> = None;
    for s in raw_stops {
        if !s.at.is_finite() || s.at.abs() > f64::from(f32::MAX) {
            return Err(err("threshold stop 'at' must be finite".into()));
        }
        let at = s.at as f32;
        if prev.is_some_and(|p| at <= p) {
            return Err(err(
                "threshold stops must have strictly ascending 'at' values".into(),
            ));
        }
        prev = Some(at);
        let value = resolve_toml_output(&s.value, tokens, path_str, ctx)?;
        stops.push(WidgetThresholdStop { at, value });
    }
    Ok((below, stops))
}

fn resolve_toml_output(
    val: &toml::Value,
    tokens: &HashMap<String, String>,
    path_str: &str,
    ctx: &str,
) -> Result<String, BundleError> {
    match val {
        toml::Value::String(s) => resolve_manifest_tokens(s, tokens, path_str),
        toml::Value::Float(f) if f.is_finite() => Ok(f.to_string()),
        toml::Value::Integer(i) => Ok(i.to_string()),
        _ => Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!("{ctx}: stop value must be a finite number or string"),
        }),
    }
}

pub(crate) fn parse_color_value(
    val: &toml::Value,
    tokens: &HashMap<String, String>,
    path_str: &str,
    ctx: &str,
) -> Result<Rgba, BundleError> {
    if let Some(s) = val.as_str() {
        let resolved = resolve_manifest_tokens(s, tokens, path_str)?;
        return parse_hex_color(&resolved).ok_or_else(|| BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!("{ctx}: color {s:?} resolved to {resolved:?}, not #RRGGBB[AA]"),
        });
    }
    let arr = val.as_array().ok_or_else(|| BundleError::InvalidManifest {
        path: path_str.into(),
        detail: format!("{ctx}: color must be #RRGGBB[AA], token, or [r,g,b,a]"),
    })?;
    if arr.len() != 4 {
        return Err(BundleError::InvalidManifest {
            path: path_str.into(),
            detail: format!("{ctx}: color array must have 4 integers [r,g,b,a]"),
        });
    }
    let mut c = [0u8; 4];
    for (i, v) in arr.iter().enumerate() {
        let n = v
            .as_integer()
            .filter(|n| (0..=255).contains(n))
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.into(),
                detail: format!("{ctx}: color channel {i} must be an integer in 0..=255"),
            })?;
        c[i] = n as u8;
    }
    Ok(Rgba::new(
        f32::from(c[0]) / 255.0,
        f32::from(c[1]) / 255.0,
        f32::from(c[2]) / 255.0,
        f32::from(c[3]) / 255.0,
    ))
}

fn parse_color_source(
    raw: Option<&toml::Value>,
    raw_stops: Option<&RawColorStops>,
    param_types: &HashMap<&str, WidgetParamType>,
    tokens: &HashMap<String, String>,
    path_str: &str,
    ctx: &str,
) -> Result<Option<WidgetColorSource>, BundleError> {
    if let Some(cs) = raw_stops {
        let Some(&pt) = param_types.get(cs.param.as_str()) else {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.into(),
                detail: format!(
                    "{ctx}: color_stops param '{}' not in parameter_schema",
                    cs.param
                ),
            });
        };
        let reduce = match (pt, cs.series_reduce.as_deref()) {
            (WidgetParamType::F32, None) => None,
            (WidgetParamType::F32Series, Some(r)) => Some(parse_series_reduce(r, path_str, ctx)?),
            _ => {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.into(),
                    detail: format!(
                        "{ctx}: color_stops needs f32 (without series_reduce) or f32_series (with series_reduce)"
                    ),
                });
            }
        };
        if cs.stops.is_empty() || cs.stops.len() > WIDGET_THRESHOLD_MAX_STOPS {
            return Err(BundleError::InvalidManifest {
                path: path_str.into(),
                detail: format!(
                    "{ctx}: color_stops must have 1..={WIDGET_THRESHOLD_MAX_STOPS} stops"
                ),
            });
        }
        let below = parse_color_value(&cs.below, tokens, path_str, ctx)?;
        let mut stops = Vec::with_capacity(cs.stops.len());
        let mut prev: Option<f32> = None;
        for s in &cs.stops {
            if !s.at.is_finite() || s.at.abs() > f64::from(f32::MAX) {
                return Err(BundleError::InvalidManifest {
                    path: path_str.into(),
                    detail: format!("{ctx}: color_stops 'at' must be finite"),
                });
            }
            let at = s.at as f32;
            if prev.is_some_and(|p| at <= p) {
                return Err(BundleError::InvalidManifest {
                    path: path_str.into(),
                    detail: format!("{ctx}: color_stops must be strictly ascending"),
                });
            }
            prev = Some(at);
            stops.push((at, parse_color_value(&s.value, tokens, path_str, ctx)?));
        }
        return Ok(Some(WidgetColorSource::Stops {
            param: cs.param.clone(),
            series_reduce: reduce,
            below,
            stops,
        }));
    }
    let Some(val) = raw else {
        return Ok(None);
    };
    if let Some(param_name) = val.as_str().and_then(|s| s.strip_prefix("param:")) {
        if param_types.get(param_name) != Some(&WidgetParamType::Color) {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.into(),
                detail: format!("{ctx}: color reference 'param:{param_name}' needs a color param"),
            });
        }
        return Ok(Some(WidgetColorSource::Param(param_name.to_string())));
    }
    Ok(Some(WidgetColorSource::Fixed(parse_color_value(
        val, tokens, path_str, ctx,
    )?)))
}

fn parse_state_colors(
    raw: &BTreeMap<String, toml::Value>,
    tokens: &HashMap<String, String>,
    path_str: &str,
    ctx: &str,
) -> Result<BTreeMap<String, Rgba>, BundleError> {
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        out.insert(k.clone(), parse_color_value(v, tokens, path_str, ctx)?);
    }
    Ok(out)
}

pub(crate) fn parse_gpu_layers(
    raw_layers: &[RawGpuLayer],
    param_types: &HashMap<&str, WidgetParamType>,
    tokens: &HashMap<String, String>,
    path_str: &str,
    section: &str,
) -> Result<Vec<WidgetGpuLayer>, BundleError> {
    let mut out = Vec::with_capacity(raw_layers.len());
    for (idx, raw) in raw_layers.iter().enumerate() {
        let ctx = format!("{section}[{idx}]");
        let bounds: WidgetNormalizedRect = parse_normalized_rect(&raw.bounds, tokens, path_str)?;
        let Some(&param_type) = param_types.get(raw.param.as_str()) else {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.into(),
                detail: format!("{ctx}: param '{}' is not in parameter_schema", raw.param),
            });
        };
        let color = parse_color_source(
            raw.color.as_ref(),
            raw.color_stops.as_ref(),
            param_types,
            tokens,
            path_str,
            &ctx,
        )?;
        let kind = match raw.kind.as_str() {
            "sparkline" => {
                if param_type != WidgetParamType::F32Series {
                    return Err(BundleError::BindingUnresolvable {
                        path: path_str.into(),
                        detail: format!("{ctx}: sparkline requires an f32_series param"),
                    });
                }
                let stroke_width = raw.stroke_width.unwrap_or(2.0);
                if !stroke_width.is_finite() || !(0.5..=16.0).contains(&stroke_width) {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!("{ctx}: stroke_width must be in 0.5..=16.0"),
                    });
                }
                let y_min = raw.y_min.map(|v| v as f32);
                let y_max = raw.y_max.map(|v| v as f32);
                if y_min.is_some_and(|v| !v.is_finite()) || y_max.is_some_and(|v| !v.is_finite()) {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!("{ctx}: y_min/y_max must be finite"),
                    });
                }
                if let (Some(lo), Some(hi)) = (y_min, y_max)
                    && lo >= hi
                {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!("{ctx}: y_min must be < y_max"),
                    });
                }
                WidgetGpuLayerKind::Sparkline {
                    stroke_width: stroke_width as f32,
                    area_fill: raw.area_fill.unwrap_or(true),
                    track_color: parse_color_source(
                        raw.track_color.as_ref(),
                        None,
                        param_types,
                        tokens,
                        path_str,
                        &ctx,
                    )?,
                    fill_top_color: parse_color_source(
                        raw.fill_top_color.as_ref(),
                        None,
                        param_types,
                        tokens,
                        path_str,
                        &ctx,
                    )?,
                    fill_bottom_color: parse_color_source(
                        raw.fill_bottom_color.as_ref(),
                        None,
                        param_types,
                        tokens,
                        path_str,
                        &ctx,
                    )?,
                    y_min,
                    y_max,
                    end_dot: raw.end_dot.unwrap_or(false),
                }
            }
            "arc" => {
                if param_type != WidgetParamType::F32 {
                    return Err(BundleError::BindingUnresolvable {
                        path: path_str.into(),
                        detail: format!("{ctx}: arc requires an f32 param"),
                    });
                }
                let start = raw.start_angle_deg.unwrap_or(-90.0);
                let sweep = raw.sweep_angle_deg.unwrap_or(360.0);
                let thickness_pct = raw.thickness_pct.unwrap_or(0.18);
                if !start.is_finite()
                    || !sweep.is_finite()
                    || sweep == 0.0
                    || !(-360.0..=360.0).contains(&sweep)
                    || !thickness_pct.is_finite()
                    || !(0.01..=0.5).contains(&thickness_pct)
                {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!("{ctx}: invalid arc angle or thickness_pct"),
                    });
                }
                WidgetGpuLayerKind::Arc {
                    start_angle_deg: start as f32,
                    sweep_angle_deg: sweep as f32,
                    thickness_pct: thickness_pct as f32,
                    round_caps: raw.round_caps.unwrap_or(true),
                    track_color: parse_color_source(
                        raw.track_color.as_ref(),
                        None,
                        param_types,
                        tokens,
                        path_str,
                        &ctx,
                    )?,
                }
            }
            "bar_group" => {
                if !matches!(
                    param_type,
                    WidgetParamType::F32Series | WidgetParamType::Items
                ) {
                    return Err(BundleError::BindingUnresolvable {
                        path: path_str.into(),
                        detail: format!("{ctx}: bar_group requires an f32_series or items param"),
                    });
                }
                let orientation = match raw.orientation.as_deref().unwrap_or("horizontal") {
                    "horizontal" => WidgetBarOrientation::Horizontal,
                    "vertical" => WidgetBarOrientation::Vertical,
                    "segmented" => WidgetBarOrientation::Segmented,
                    other => {
                        return Err(BundleError::InvalidManifest {
                            path: path_str.into(),
                            detail: format!("{ctx}: unknown bar_group orientation '{other}'"),
                        });
                    }
                };
                let radius_dp = raw.radius_dp.unwrap_or(4.0);
                let gap_dp = raw.gap_dp.unwrap_or(2.0);
                if !radius_dp.is_finite()
                    || !(0.0..=32.0).contains(&radius_dp)
                    || !gap_dp.is_finite()
                    || !(0.0..=16.0).contains(&gap_dp)
                {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!(
                            "{ctx}: radius_dp (0..=32) or gap_dp (0..=16) out of range"
                        ),
                    });
                }
                WidgetGpuLayerKind::BarGroup {
                    orientation,
                    radius_dp: radius_dp as f32,
                    gap_dp: gap_dp as f32,
                    track_color: parse_color_source(
                        raw.track_color.as_ref(),
                        None,
                        param_types,
                        tokens,
                        path_str,
                        &ctx,
                    )?,
                    state_colors: parse_state_colors(&raw.state_colors, tokens, path_str, &ctx)?,
                    show_labels: raw.show_labels.unwrap_or(false),
                }
            }
            "grid" => {
                if param_type != WidgetParamType::Items {
                    return Err(BundleError::BindingUnresolvable {
                        path: path_str.into(),
                        detail: format!("{ctx}: grid requires an items param"),
                    });
                }
                let columns = raw.columns.unwrap_or(2);
                let gap_dp = raw.gap_dp.unwrap_or(4.0);
                let cell_radius_dp = raw.cell_radius_dp.unwrap_or(6.0);
                if !(1..=8).contains(&columns)
                    || !gap_dp.is_finite()
                    || !(0.0..=16.0).contains(&gap_dp)
                    || !cell_radius_dp.is_finite()
                    || !(0.0..=16.0).contains(&cell_radius_dp)
                    || raw
                        .max_visible_cells
                        .is_some_and(|m| m == 0 || m as usize > WIDGET_ITEMS_MAX_LEN)
                {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.into(),
                        detail: format!(
                            "{ctx}: invalid grid columns, gap_dp, cell_radius_dp, or max_visible_cells"
                        ),
                    });
                }
                WidgetGpuLayerKind::Grid {
                    columns,
                    gap_dp: gap_dp as f32,
                    cell_radius_dp: cell_radius_dp as f32,
                    state_colors: parse_state_colors(&raw.state_colors, tokens, path_str, &ctx)?,
                    default_color: parse_color_source(
                        raw.default_color.as_ref(),
                        None,
                        param_types,
                        tokens,
                        path_str,
                        &ctx,
                    )?,
                    show_labels: raw.show_labels.unwrap_or(true),
                    max_visible_cells: raw.max_visible_cells,
                }
            }
            "text" => {
                if !matches!(
                    param_type,
                    WidgetParamType::String | WidgetParamType::F32 | WidgetParamType::F32Series
                ) {
                    return Err(BundleError::BindingUnresolvable {
                        path: path_str.into(),
                        detail: format!("{ctx}: text requires a string, f32, or f32_series param"),
                    });
                }
                let font_role = match raw.font_role.as_deref().unwrap_or("label") {
                    "label" => WidgetTextRole::Label,
                    "body" => WidgetTextRole::Body,
                    "readout" => WidgetTextRole::Readout,
                    other => {
                        return Err(BundleError::InvalidManifest {
                            path: path_str.into(),
                            detail: format!("{ctx}: unknown font_role '{other}'"),
                        });
                    }
                };
                let align = match raw.align.as_deref().unwrap_or("left") {
                    "left" => WidgetTextAlign::Left,
                    "center" => WidgetTextAlign::Center,
                    "right" => WidgetTextAlign::Right,
                    other => {
                        return Err(BundleError::InvalidManifest {
                            path: path_str.into(),
                            detail: format!("{ctx}: unknown align '{other}'"),
                        });
                    }
                };
                if let Some(sp) = raw.suffix_param.as_deref()
                    && param_types.get(sp) != Some(&WidgetParamType::String)
                {
                    return Err(BundleError::BindingUnresolvable {
                        path: path_str.into(),
                        detail: format!("{ctx}: suffix_param '{sp}' must be a string param"),
                    });
                }
                let format = if param_type == WidgetParamType::String {
                    if raw.format.is_some()
                        || raw.series_reduce.is_some()
                        || raw.scale.is_some()
                        || raw.offset.is_some()
                    {
                        return Err(BundleError::InvalidManifest {
                            path: path_str.into(),
                            detail: format!(
                                "{ctx}: numeric format fields are not valid on a string param"
                            ),
                        });
                    }
                    None
                } else {
                    Some(parse_format_spec(
                        param_type,
                        raw.scale,
                        raw.offset,
                        raw.series_reduce.as_deref(),
                        raw.format.as_deref(),
                        raw.prefix.as_deref(),
                        raw.suffix.as_deref(),
                        raw.empty_text.as_deref(),
                        path_str,
                        &ctx,
                    )?)
                };
                WidgetGpuLayerKind::Text {
                    font_role,
                    align,
                    format,
                    suffix_param: raw.suffix_param.clone(),
                }
            }
            other => {
                return Err(BundleError::InvalidManifest {
                    path: path_str.into(),
                    detail: format!(
                        "{ctx}: unsupported gpu_layer kind '{other}' (expected sparkline|arc|bar_group|grid|text)"
                    ),
                });
            }
        };
        out.push(WidgetGpuLayer {
            bounds,
            param: raw.param.clone(),
            color,
            kind,
        });
    }
    Ok(out)
}
