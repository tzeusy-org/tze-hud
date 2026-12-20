//! Pure SVG markup scanning, attribute substitution, and parameter binding resolution.

use std::collections::{BTreeMap, HashMap};

use tze_hud_scene::types::{Rgba, WidgetBinding, WidgetBindingMapping, WidgetParameterValue};

pub fn find_start_tag<'a>(svg_text: &'a str, name: &str) -> Option<&'a str> {
    let mut pos = 0usize;
    while let Some(rel) = svg_text[pos..].find('<') {
        let start = pos + rel;
        let rest = &svg_text[start..];
        if let Some(len) = non_tag_markup_len(rest)? {
            pos = start + len;
            continue;
        }
        if !rest.starts_with("</") && tag_name(rest) == Some(name) {
            let end = start + find_tag_end(rest)?;
            return Some(&svg_text[start..=end]);
        }
        pos = start + 1;
    }
    None
}

/// Length of a comment or `<?...?>` declaration at the start of `rest`.
///
/// `Some(Some(len))` skips that markup, `Some(None)` means `rest`
/// does not start with one, and `None` means it is unterminated. Quote
/// characters inside comments are prose, so callers skip these before
/// attribute-aware tag scanning.
pub fn non_tag_markup_len(rest: &str) -> Option<Option<usize>> {
    if let Some(body) = rest.strip_prefix("<!--") {
        return Some(Some(4 + body.find("-->")? + 3));
    }
    if let Some(body) = rest.strip_prefix("<?") {
        return Some(Some(2 + body.find("?>")? + 2));
    }
    Some(None)
}

pub fn tag_name(raw_tag: &str) -> Option<&str> {
    let trimmed = raw_tag.trim_start_matches('<').trim_start_matches('/');
    let end = trimmed
        .char_indices()
        .find_map(|(idx, ch)| (ch.is_whitespace() || ch == '>' || ch == '/').then_some(idx))
        .unwrap_or(trimmed.len());
    let name = &trimmed[..end];
    (!name.is_empty()).then_some(name)
}

pub fn parse_tag_attrs(raw_tag: &str) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    let mut i = match raw_tag.find(char::is_whitespace) {
        Some(pos) => pos + 1,
        None => return attrs,
    };
    let bytes = raw_tag.as_bytes();

    while i < raw_tag.len() {
        while i < raw_tag.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= raw_tag.len() || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }

        let key_start = i;
        while i < raw_tag.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = raw_tag[key_start..i].to_string();
        while i < raw_tag.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= raw_tag.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < raw_tag.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= raw_tag.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        i += 1;
        let value_start = i;
        while i < raw_tag.len() && bytes[i] != quote {
            i += 1;
        }
        if i <= raw_tag.len() {
            attrs.insert(key, raw_tag[value_start..i].to_string());
        }
        i += 1;
    }

    attrs
}

pub fn parse_f32_attr(attrs: &BTreeMap<String, String>, key: &str) -> Option<f32> {
    attrs.get(key).and_then(|value| parse_svg_number(value))
}

pub fn parse_svg_number(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    let end = trimmed
        .char_indices()
        .find_map(|(idx, ch)| {
            (!(ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+' | 'e' | 'E'))).then_some(idx)
        })
        .unwrap_or(trimmed.len());
    trimmed[..end].parse::<f32>().ok()
}

pub fn parse_svg_color(value: &str) -> Option<(u8, u8, u8, f32)> {
    let v = value.trim();
    if v == "none" {
        return None;
    }
    if let Some(hex) = v.strip_prefix('#') {
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1].repeat(2), 16).ok()?;
                let g = u8::from_str_radix(&hex[1..2].repeat(2), 16).ok()?;
                let b = u8::from_str_radix(&hex[2..3].repeat(2), 16).ok()?;
                Some((r, g, b, 1.0))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some((r, g, b, 1.0))
            }
            _ => None,
        };
    }
    if let Some(raw) = v.strip_prefix("rgba(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
        if parts.len() == 4 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            let a = parts[3].parse::<f32>().ok()?;
            return Some((r, g, b, a));
        }
    }
    None
}

pub fn escape_attr(value: &str) -> String {
    escape_text(value)
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn html_unescape_text(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Apply a single attribute change to an SVG element identified by `element_id`.
///
/// Finds the XML tag containing `id="element_id"` and sets the named attribute.
/// If the attribute already exists in the tag, its value is replaced. Otherwise
/// the attribute is inserted before the closing `>` or `/>`.
///
/// For the synthetic `text-content` target attribute, the text node content of
/// the element is replaced.
pub fn apply_svg_attribute(svg: &str, element_id: &str, attr: &str, value: &str) -> String {
    let id_patterns = [format!("id=\"{element_id}\""), format!("id='{element_id}'")];

    for id_pattern in &id_patterns {
        if let Some(elem_pos) = svg.find(id_pattern.as_str()) {
            let before_id = &svg[..elem_pos];
            let tag_start = match before_id.rfind('<') {
                Some(p) => p,
                None => continue,
            };

            let from_tag = &svg[tag_start..];

            if attr == "text-content" {
                return apply_svg_text_content(svg, element_id, value);
            }

            let tag_end_rel = match find_tag_end(from_tag) {
                Some(p) => p,
                None => continue,
            };
            let tag_end = tag_start + tag_end_rel;
            let tag_content = &svg[tag_start..tag_end];

            let attr_eq = format!("{attr}=\"");
            let attr_eq_single = format!("{attr}='");

            if let Some(attr_pos) = tag_content.find(attr_eq.as_str()) {
                let abs_start = tag_start + attr_pos + attr_eq.len();
                let val_end = svg[abs_start..].find('"').unwrap_or(0);
                let abs_end = abs_start + val_end;
                return format!("{}{}{}", &svg[..abs_start], value, &svg[abs_end..]);
            } else if let Some(attr_pos) = tag_content.find(attr_eq_single.as_str()) {
                let abs_start = tag_start + attr_pos + attr_eq_single.len();
                let val_end = svg[abs_start..].find('\'').unwrap_or(0);
                let abs_end = abs_start + val_end;
                return format!("{}{}{}", &svg[..abs_start], value, &svg[abs_end..]);
            } else {
                let insert_pos = tag_end;
                return format!(
                    "{} {}=\"{}\"{}",
                    &svg[..insert_pos],
                    attr,
                    value,
                    &svg[insert_pos..]
                );
            }
        }
    }

    svg.to_string()
}

/// Find the end of an XML start tag in `s` (the position of '>' or '/', where
/// the next char is '>', not being inside a quoted attribute value).
pub fn find_tag_end(s: &str) -> Option<usize> {
    let mut in_double_quote = false;
    let mut in_single_quote = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' if !in_single_quote => in_double_quote = !in_double_quote,
            '\'' if !in_double_quote => in_single_quote = !in_single_quote,
            '>' if !in_double_quote && !in_single_quote => {
                if i > 0 && s.as_bytes().get(i - 1) == Some(&b'/') {
                    return Some(i - 1);
                }
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// Replace the text content of an SVG element (for the synthetic `text-content`
/// binding target).
pub fn apply_svg_text_content(svg: &str, element_id: &str, value: &str) -> String {
    let id_patterns = [format!("id=\"{element_id}\""), format!("id='{element_id}'")];

    for id_pattern in &id_patterns {
        if let Some(elem_pos) = svg.find(id_pattern.as_str()) {
            let before_id = &svg[..elem_pos];
            let tag_start = match before_id.rfind('<') {
                Some(p) => p,
                None => continue,
            };

            let from_tag = &svg[tag_start..];
            let open_end = match from_tag.find('>') {
                Some(p) => tag_start + p + 1,
                None => continue,
            };

            let after_open = &svg[open_end..];
            let close_start = match after_open.find("</") {
                Some(p) => open_end + p,
                None => continue,
            };

            return format!("{}{}{}", &svg[..open_end], value, &svg[close_start..]);
        }
    }

    svg.to_string()
}

/// Compute the SVG attribute string value for a single binding.
///
/// Returns `None` if the binding cannot be resolved (e.g. parameter not found
/// in `params`).
pub fn resolve_binding_value(
    binding: &WidgetBinding,
    params: &HashMap<String, WidgetParameterValue>,
    param_constraints: &HashMap<String, (f32, f32)>,
) -> Option<String> {
    let param_val = params.get(&binding.param)?;

    match &binding.mapping {
        WidgetBindingMapping::Threshold {
            threshold,
            below,
            at_or_above,
        } => match param_val {
            WidgetParameterValue::F32(value) => Some(
                if value >= threshold {
                    *at_or_above
                } else {
                    *below
                }
                .to_string(),
            ),
            _ => None,
        },
        WidgetBindingMapping::ThresholdStops {
            below,
            stops,
            series_reduce,
        } => {
            let val = match (param_val, series_reduce) {
                (WidgetParameterValue::F32(v), None) => Some(*v),
                (WidgetParameterValue::F32Series(s), Some(r)) => {
                    tze_hud_scene::reduce_f32_series(s, *r)
                }
                _ => None,
            };
            Some(
                val.map_or(below.as_str(), |v| {
                    tze_hud_scene::eval_threshold_stops(v, below, stops)
                })
                .to_string(),
            )
        }
        WidgetBindingMapping::Formatted(spec) => match (param_val, spec.series_reduce) {
            (WidgetParameterValue::F32(v), None) => {
                Some(tze_hud_scene::format_widget_number(*v, spec))
            }
            (WidgetParameterValue::F32Series(s), Some(r)) => {
                Some(tze_hud_scene::reduce_f32_series(s, r).map_or_else(
                    || spec.empty_text.clone(),
                    |v| tze_hud_scene::format_widget_number(v, spec),
                ))
            }
            _ => None,
        },
        WidgetBindingMapping::Linear { attr_min, attr_max } => {
            let f = match param_val {
                WidgetParameterValue::F32(v) => *v,
                _ => return None,
            };
            let (p_min, p_max) = param_constraints
                .get(&binding.param)
                .copied()
                .unwrap_or((0.0, 1.0));
            let normalized = if (p_max - p_min).abs() < f32::EPSILON {
                0.0f32
            } else {
                ((f - p_min) / (p_max - p_min)).clamp(0.0, 1.0)
            };
            let attr_val = attr_min + normalized * (attr_max - attr_min);
            if binding.target_attribute == "text-content"
                || (attr_val - attr_val.round()).abs() < 0.001
            {
                let rounded = attr_val.round() as i64;
                Some(format!("{rounded}"))
            } else {
                Some(format!("{attr_val:.3}"))
            }
        }

        WidgetBindingMapping::Direct => match param_val {
            WidgetParameterValue::String(s) => Some(s.clone()),
            WidgetParameterValue::Color(rgba) => Some(rgba_to_svg_color(rgba)),
            _ => None,
        },

        WidgetBindingMapping::Discrete { value_map } => {
            let key = match param_val {
                WidgetParameterValue::Enum(s) => s.as_str(),
                _ => return None,
            };
            value_map.get(key).cloned()
        }
    }
}

fn rgba_to_svg_color(rgba: &Rgba) -> String {
    let r = (rgba.r * 255.0).round() as u8;
    let g = (rgba.g * 255.0).round() as u8;
    let b = (rgba.b * 255.0).round() as u8;
    let a = rgba.a;
    if (a - 1.0).abs() < 0.004 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("rgba({r},{g},{b},{a:.3})")
    }
}

pub fn bound_widget_svg(
    svg: &str,
    bindings: &[WidgetBinding],
    param_constraints: &HashMap<String, (f32, f32)>,
    params: &HashMap<String, WidgetParameterValue>,
) -> String {
    let mut bound = svg.to_owned();
    for binding in bindings {
        if let Some(value) = resolve_binding_value(binding, params, param_constraints) {
            let value = if binding.target_attribute == "text-content" {
                escape_text(&value)
            } else {
                escape_attr(&value)
            };
            bound = apply_svg_attribute(
                &bound,
                &binding.target_element,
                &binding.target_attribute,
                &value,
            );
        }
    }
    bound
}

pub fn hide_empty_svg_elements(
    svg: &str,
    params: &HashMap<String, WidgetParameterValue>,
) -> String {
    hide_marked_svg_elements(svg, "data-hide-when-empty=\"", |param| {
        match params.get(param) {
            Some(WidgetParameterValue::String(s)) => s.trim().is_empty(),
            None => true,
            _ => false,
        }
    })
}

/// Hide each `data-show-when-clipped="<element>"` element whose named text
/// element was not truncated to fit its clip, so a reveal never repeats a
/// label that is already fully visible.
pub fn hide_unclipped_reveals(svg: &str, clipped: &std::collections::BTreeSet<&str>) -> String {
    hide_marked_svg_elements(svg, "data-show-when-clipped=\"", |element| {
        !clipped.contains(element)
    })
}

/// Add `display="none"` to every element whose `attr` value satisfies `hide`.
fn hide_marked_svg_elements(svg: &str, attr: &str, hide: impl Fn(&str) -> bool) -> String {
    let mut out = svg.to_owned();
    let mut search = 0;
    while let Some(rel) = out[search..].find(attr) {
        let val_start = search + rel + attr.len();
        let Some(val_len) = out[val_start..].find('"') else {
            break;
        };
        if hide(&out[val_start..val_start + val_len])
            && let Some(tag_start) = out[..val_start].rfind('<')
            && let Some(tag_end_rel) = find_tag_end(&out[tag_start..])
        {
            let ins = tag_start + tag_end_rel;
            out.insert_str(ins, " display=\"none\"");
            search = ins + " display=\"none\"".len();
        } else {
            search = val_start + val_len + 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_bindings_preserve_fractional_attributes_and_resolve_typed_values() {
        let constraints = [("value".into(), (0.0, 1.0))].into();
        let resolve = |attribute: &str, mapping, value| {
            let binding = WidgetBinding {
                param: "value".into(),
                target_element: "target".into(),
                target_attribute: attribute.into(),
                mapping,
            };
            resolve_binding_value(&binding, &[("value".into(), value)].into(), &constraints)
                .unwrap()
        };
        let linear = |attr_max| WidgetBindingMapping::Linear {
            attr_min: 0.0,
            attr_max,
        };
        use WidgetParameterValue::{Color, F32, String};
        for (value, text, attr) in [
            (0.5, "50", "50"),
            (0.583, "58", "58.300"),
            (0.586, "59", "58.600"),
            (1.0, "100", "100"),
        ] {
            assert_eq!(resolve("text-content", linear(100.0), F32(value)), text);
            assert_eq!(resolve("width", linear(100.0), F32(value)), attr);
        }
        assert_eq!(resolve("height", linear(200.0), F32(0.5)), "100");
        for (attribute, value, expected) in [
            ("fill", Color(Rgba::new(1.0, 0.0, 0.0, 1.0)), "#ff0000"),
            ("text-content", String("CPU".into()), "CPU"),
        ] {
            assert_eq!(
                resolve(attribute, WidgetBindingMapping::Direct, value),
                expected
            );
        }
        assert_eq!(
            resolve(
                "fill",
                WidgetBindingMapping::Discrete {
                    value_map: [
                        ("info".into(), "#00ff00".into()),
                        ("warning".into(), "#ffff00".into()),
                    ]
                    .into(),
                },
                WidgetParameterValue::Enum("warning".into()),
            ),
            "#ffff00"
        );
        let svg = r#"<svg><text id="sep" data-hide-when-empty="reason">—</text></svg>"#;
        let empty_out = hide_empty_svg_elements(
            svg,
            &[("reason".into(), String("   ".into()))]
                .into_iter()
                .collect(),
        );
        assert!(empty_out.contains("display=\"none\""));
        let filled_out = hide_empty_svg_elements(
            svg,
            &[("reason".into(), String("Busy".into()))]
                .into_iter()
                .collect(),
        );
        assert!(!filled_out.contains("display=\"none\""));
        let reveal = r#"<svg><g id="r" data-show-when-clipped="label"><rect/></g></svg>"#;
        assert!(hide_unclipped_reveals(reveal, &Default::default()).contains("display=\"none\""));
        assert_eq!(
            hide_unclipped_reveals(reveal, &["label"].into_iter().collect()),
            reveal
        );
        assert_eq!(
            escape_attr("Font \"Display\" & 'Mono'"),
            "Font &quot;Display&quot; &amp; &apos;Mono&apos;"
        );
        let raw =
            r#"<svg><rect id="bar" width="50" fill="blue"/><text id="label">Old</text></svg>"#;
        for (id, attr, val, orig, repl) in [
            ("bar", "width", "80", r#"width="50""#, r#"width="80""#),
            (
                "bar",
                "height",
                "100",
                r#"fill="blue"/>"#,
                r#"fill="blue" height="100"/>"#,
            ),
            ("label", "text-content", "New", ">Old<", ">New<"),
            ("label", "text-content", "", ">Old<", "><"),
        ] {
            assert_eq!(
                apply_svg_attribute(raw, id, attr, val),
                raw.replace(orig, repl)
            );
        }
        assert_eq!(apply_svg_attribute(raw, "nonexistent", "width", "80"), raw);
        assert_eq!(rgba_to_svg_color(&Rgba::new(1.0, 0.0, 0.0, 1.0)), "#ff0000");
        assert!(rgba_to_svg_color(&Rgba::new(1.0, 0.0, 0.0, 0.5)).starts_with("rgba(255,0,0,"));
    }
}
