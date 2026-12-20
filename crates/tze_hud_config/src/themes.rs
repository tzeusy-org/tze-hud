//! Named themes: swappable, token-only layers over the canonical defaults.
//!
//! A theme is a flat TOML map of canonical design-token keys and the existing
//! portal color keys to values (no layout logic). Built-in themes live in
//! `assets/themes/<name>.toml` and are embedded in the binary. Config selects
//! one with the reserved key
//! `[design_tokens] theme = "<name>"`; unset selects [`DEFAULT_THEME`].
//!
//! Resolution (lowest to highest): canonical defaults → selected theme →
//! the remaining `[design_tokens]` entries. See [`resolve_config_tokens`].
//!
//! ## Error codes produced
//!
//! | Error code | Condition |
//! |---|---|
//! | `CONFIG_UNKNOWN_THEME` | `[design_tokens] theme` names no built-in theme |

use tze_hud_scene::config::{ConfigError, ConfigErrorCode};

use crate::portal_tokens;
use crate::raw::RawConfig;
use crate::tokens::{DesignTokenMap, parse_color_hex, resolve_tokens, validate_canonical_value};

/// Reserved `[design_tokens]` key that selects a theme. Never a token itself:
/// it is stripped before resolution.
pub const THEME_KEY: &str = "theme";

/// Theme used when `[design_tokens] theme` is unset.
pub const DEFAULT_THEME: &str = "tonal-glass";

/// Built-in themes: `(name, TOML source)`.
const BUILTIN_THEMES: &[(&str, &str)] = &[
    (
        "tonal-glass",
        include_str!("../../../assets/themes/tonal-glass.toml"),
    ),
    (
        "classic",
        include_str!("../../../assets/themes/classic.toml"),
    ),
    (
        "blueprint",
        include_str!("../../../assets/themes/blueprint.toml"),
    ),
];

// Existing documented portal colors are valid theme overrides without adding
// canonical defaults. Numeric/family portal keys (except the transcript prose
// measure, validated separately) and unknown names stay outside this exception.
// Use exact constants rather than a portal.* prefix rule.
const PORTAL_COLOR_KEYS: &[&str] = &[
    portal_tokens::PORTAL_TOKEN_FRAME_BACKGROUND,
    portal_tokens::PORTAL_TOKEN_FRAME_BORDER_COLOR,
    portal_tokens::PORTAL_TOKEN_HEADER_TEXT_COLOR,
    portal_tokens::PORTAL_TOKEN_COMPOSER_BACKGROUND,
    portal_tokens::PORTAL_TOKEN_COMPOSER_TEXT_COLOR,
    portal_tokens::PORTAL_TOKEN_COMPOSER_AT_CAPACITY_COLOR,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_BACKGROUND,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_TEXT_COLOR,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_SYSTEM_COLOR,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_CODE_BACKGROUND,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_CODE_TEXT,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_LINK_COLOR,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_DIM_TEXT_COLOR,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_DIM_BACKGROUND,
    portal_tokens::PORTAL_TOKEN_STALE_MARKER_COLOR,
    portal_tokens::PORTAL_TOKEN_DISCONNECT_BADGE_COLOR,
    portal_tokens::PORTAL_TOKEN_UNREAD_INDICATOR_COLOR,
    portal_tokens::PORTAL_TOKEN_AWAITING_REPLY_COLOR,
    portal_tokens::PORTAL_TOKEN_EMPTY_STATE_COLOR,
    portal_tokens::PORTAL_TOKEN_CONNECTING_MARKER_COLOR,
    portal_tokens::PORTAL_TOKEN_ACTIVITY_CUE_COLOR,
    portal_tokens::PORTAL_TOKEN_STREAMING_CURSOR_COLOR,
    portal_tokens::PORTAL_TOKEN_DELIVERY_INFLIGHT_COLOR,
    portal_tokens::PORTAL_TOKEN_DELIVERY_DELIVERED_COLOR,
    portal_tokens::PORTAL_TOKEN_DELIVERY_FAILED_COLOR,
    portal_tokens::PORTAL_TOKEN_TIMESTAMP_COLOR,
    portal_tokens::PORTAL_TOKEN_LIFECYCLE_ACTIVE_COLOR,
    portal_tokens::PORTAL_TOKEN_LIFECYCLE_ATTACHED_COLOR,
    portal_tokens::PORTAL_TOKEN_LIFECYCLE_ATTENTION_COLOR,
    portal_tokens::PORTAL_TOKEN_LIFECYCLE_INACTIVE_COLOR,
    portal_tokens::PORTAL_TOKEN_DIVIDER_COLOR,
    portal_tokens::PORTAL_TOKEN_UNREAD_DIVIDER_COLOR,
    portal_tokens::PORTAL_TOKEN_COLLAPSED_BACKGROUND,
    portal_tokens::PORTAL_TOKEN_COLLAPSED_TEXT_COLOR,
    portal_tokens::PORTAL_TOKEN_SCROLL_INDICATOR_COLOR,
    portal_tokens::PORTAL_TOKEN_COMPOSER_CARET_COLOR,
    portal_tokens::PORTAL_TOKEN_COMPOSER_SELECTION_COLOR,
    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_SELECTION_COLOR,
    portal_tokens::PORTAL_TOKEN_COMPOSER_PLACEHOLDER_COLOR,
    portal_tokens::PORTAL_TOKEN_FOCUS_RING_COLOR,
    portal_tokens::PORTAL_TOKEN_WINDOW_RESIZE_GRIP_COLOR,
    portal_tokens::PORTAL_TOKEN_WINDOW_RESIZE_GRIP_HOVER_COLOR,
];

fn validate_theme_value(key: &str, value: &str) -> Result<(), String> {
    // The transcript prose measure is the one numeric portal key a theme sets.
    if key == portal_tokens::PORTAL_TOKEN_TRANSCRIPT_MAX_MEASURE_PX {
        return value
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|_| ())
            .ok_or_else(|| "a non-negative number of dp".into());
    }
    if PORTAL_COLOR_KEYS.contains(&key) {
        parse_color_hex(value)
            .map(|_| ())
            .ok_or_else(|| "a color #RRGGBB or #RRGGBBAA".into())
    } else {
        validate_canonical_value(key, value)
    }
}

/// Names of the built-in themes, in declaration order.
pub fn builtin_theme_names() -> impl Iterator<Item = &'static str> {
    BUILTIN_THEMES.iter().map(|(name, _)| *name)
}

/// Parse and validate a theme source: canonical tokens, existing documented
/// portal color keys and the transcript prose measure
/// (`portal.transcript.max_measure_px`, a non-negative dp number), with string
/// values valid for their kind. Errors list every bad entry. These portal keys
/// do not add defaults or allow arbitrary portal keys.
///
/// Other keys are checked against [`crate::tokens::CANONICAL_TOKENS`] rather than
/// the `[design_tokens]` key pattern, so a theme can also set the runtime-only
/// `safe_mode.*` tokens that config cannot spell.
pub(crate) fn parse_theme(src: &str) -> Result<DesignTokenMap, Vec<String>> {
    let map: DesignTokenMap = toml::from_str(src).map_err(|e| vec![e.to_string()])?;
    let mut errors: Vec<String> = map
        .iter()
        .filter_map(|(key, value)| {
            if key == crate::tokens::UI_SCALE_KEY {
                // The owner's preference, not a theme value.
                return Some(format!(
                    "{key:?} = {value:?}: themes may not set ui.scale; it belongs in [design_tokens]"
                ));
            }
            validate_theme_value(key, value)
                .err()
                .map(|expected| format!("{key:?} = {value:?}: expected {expected}"))
        })
        .collect();
    if errors.is_empty() {
        Ok(map)
    } else {
        errors.sort();
        Err(errors)
    }
}

/// Tokens of the built-in theme `name`, or `None` if there is no such theme.
///
/// # Panics
///
/// If a built-in theme file is invalid; the `builtin_themes_are_valid` test
/// guarantees they are not.
pub fn builtin_theme(name: &str) -> Option<DesignTokenMap> {
    let (_, src) = BUILTIN_THEMES.iter().find(|(n, _)| *n == name)?;
    Some(parse_theme(src).unwrap_or_else(|e| panic!("built-in theme {name:?} invalid: {e:?}")))
}

/// The theme a `[design_tokens]` table selects ([`DEFAULT_THEME`] if unset).
pub fn selected_theme_name(config_tokens: &DesignTokenMap) -> &str {
    config_tokens
        .get(THEME_KEY)
        .map(String::as_str)
        .unwrap_or(DEFAULT_THEME)
}

/// Resolve a raw `[design_tokens]` table: canonical defaults → selected theme
/// → the table's other entries. The `theme` selector is not a token and is
/// not in the result.
///
/// Pure, so a later live theme swap can re-run it. An unknown theme name is
/// rejected by config validation, which fails strict
/// startup. Only the dev insecure-startup override
/// (`TZE_HUD_DEV_ALLOW_INSECURE_STARTUP`) runs with invalid config; there it
/// falls back to [`DEFAULT_THEME`] with a warning, like that mode's other
/// permissive fallbacks.
pub fn resolve_config_tokens(config_tokens: &DesignTokenMap) -> DesignTokenMap {
    let name = selected_theme_name(config_tokens);
    let theme = builtin_theme(name).unwrap_or_else(|| {
        tracing::warn!(theme = name, fallback = DEFAULT_THEME, "unknown theme");
        builtin_theme(DEFAULT_THEME).expect("default theme is built in")
    });
    let mut overrides = config_tokens.clone();
    overrides.remove(THEME_KEY);
    resolve_tokens(&theme, &overrides)
}

/// Check a whole `[design_tokens]` table the way config loading does (key
/// syntax, reserved keys, the theme name): the live-reload path refuses
/// what a restart would refuse. Returns the first problem as a sentence.
pub fn check_design_tokens(config_tokens: &DesignTokenMap) -> Result<(), String> {
    let raw = RawConfig {
        design_tokens: Some(crate::raw::RawDesignTokens(config_tokens.clone())),
        ..RawConfig::default()
    };
    let mut errors = Vec::new();
    crate::tokens::validate_design_tokens(&raw, &mut errors);
    validate_theme(&raw, &mut errors);
    errors.into_iter().next().map_or(Ok(()), |e| Err(e.hint))
}

/// Validate `[design_tokens] theme`: it must name a built-in theme.
pub(crate) fn validate_theme(raw: &RawConfig, errors: &mut Vec<ConfigError>) {
    let Some(name) = raw
        .design_tokens
        .as_ref()
        .and_then(|dt| dt.0.get(THEME_KEY))
    else {
        return;
    };
    if builtin_theme_names().any(|n| n == name) {
        return;
    }
    let available = builtin_theme_names().collect::<Vec<_>>().join(", ");
    errors.push(ConfigError {
        code: ConfigErrorCode::UnknownTheme,
        field_path: format!("design_tokens.{THEME_KEY}"),
        expected: format!("one of: {available}"),
        got: format!("{name:?}"),
        hint: format!("unknown theme {name:?}; available themes: {available}"),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::RawDesignTokens;
    use crate::tokens::CANONICAL_TOKENS;

    fn tokens(pairs: &[(&str, &str)]) -> DesignTokenMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn opaque_rgb(value: &str) -> [f64; 3] {
        let hex = value.trim().strip_prefix('#').unwrap();
        assert_eq!(hex.len(), 6, "{value} must be opaque #RRGGBB");
        [0, 2, 4].map(|i| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0)
    }

    fn linearize(c: f64) -> f64 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance(ch: [f64; 3]) -> f64 {
        0.2126 * ch[0] + 0.7152 * ch[1] + 0.0722 * ch[2]
    }

    fn contrast(a: [f64; 3], b: [f64; 3]) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn builtin_themes_are_valid() {
        for (name, src) in BUILTIN_THEMES {
            let map = parse_theme(src)
                .unwrap_or_else(|e| panic!("built-in theme {name:?} invalid: {e:#?}"));
            assert!(!map.is_empty(), "built-in theme {name:?} is empty");
            assert!(!map.contains_key(THEME_KEY), "{name:?} sets the selector");
        }
        assert!(builtin_theme_names().any(|n| n == DEFAULT_THEME));

        // Built-in portal colors come from each theme, not portal fallbacks.
        // Contrast models settled linear-light fills, not rendered screenshots,
        // fades, desktop composition during transitions, or user overrides.
        {
            let role_colors = [
                ("portal.frame.background", "color.surface.container"),
                ("portal.frame.border_color", "color.outline.variant"),
                ("portal.header.text_color", "color.on_surface"),
                (
                    "portal.composer.background",
                    "color.surface.container.highest",
                ),
                ("portal.composer.text_color", "color.on_surface"),
                ("portal.composer.at_capacity_color", "color.caution"),
                ("portal.transcript.background", "color.surface.container"),
                ("portal.transcript.text_color", "color.on_surface"),
                ("portal.transcript.system_color", "color.on_surface.variant"),
                (
                    "portal.transcript.code_background",
                    "color.surface.container.high",
                ),
                ("portal.transcript.code_text", "color.on_surface"),
                ("portal.transcript.link_color", "color.primary"),
                (
                    "portal.transcript.dim_text_color",
                    "color.on_surface.variant",
                ),
                (
                    "portal.transcript.dim_background",
                    "color.surface.container.low",
                ),
                ("portal.stale_marker.color", "color.caution"),
                ("portal.disconnect_badge.color", "color.caution"),
                ("portal.unread_indicator.color", "color.on_surface.variant"),
                ("portal.awaiting_reply.color", "color.primary"),
                ("portal.empty_state.color", "color.on_surface.variant"),
                ("portal.connecting_marker.color", "color.primary"),
                ("portal.activity_cue.color", "color.on_surface.variant"),
                ("portal.streaming_cursor.color", "color.on_surface.variant"),
                ("portal.delivery.inflight_color", "color.primary"),
                ("portal.delivery.delivered_color", "color.success"),
                ("portal.delivery.failed_color", "color.error"),
                ("portal.timestamp.color", "color.on_surface.variant"),
                ("portal.lifecycle.active_color", "color.success"),
                ("portal.lifecycle.attached_color", "color.primary"),
                ("portal.lifecycle.attention_color", "color.caution"),
                (
                    "portal.lifecycle.inactive_color",
                    "color.on_surface.variant",
                ),
                ("portal.divider.color", "color.outline.variant"),
                ("portal.unread_divider.color", "color.outline"),
                (
                    "portal.collapsed_card.background",
                    "color.surface.container",
                ),
                ("portal.collapsed_card.text_color", "color.on_surface"),
                ("portal.scroll_indicator.color", "color.outline"),
                ("portal.composer.caret_color", "color.on_surface"),
                (
                    "portal.composer.placeholder_color",
                    "color.on_surface.variant",
                ),
                ("portal.focus_ring.color", "color.primary"),
                ("portal.window.resize_grip.color", "color.outline"),
                (
                    "portal.window.resize_grip.hover_color",
                    "color.on_surface.variant",
                ),
            ];
            for (name, _) in BUILTIN_THEMES {
                let theme = builtin_theme(name).unwrap();
                let selected = resolve_config_tokens(&tokens(&[(THEME_KEY, name)]));
                assert_eq!(role_colors.len() + 2, PORTAL_COLOR_KEYS.len());
                for (key, role) in role_colors {
                    assert_eq!(theme[key], theme[role], "{name}: {key} must use {role}");
                    assert_eq!(selected[key], theme[key], "{name} must supply {key}");
                }
                for sel in [
                    portal_tokens::PORTAL_TOKEN_COMPOSER_SELECTION_COLOR,
                    portal_tokens::PORTAL_TOKEN_TRANSCRIPT_SELECTION_COLOR,
                ] {
                    assert!(
                        !theme.contains_key(sel),
                        "{name} must leave {sel} to portal default"
                    );
                }
                let part = portal_tokens::resolve_portal_tokens(&selected);
                assert_eq!(
                    part.frame_background,
                    parse_color_hex(&theme["color.surface.container"]).unwrap()
                );
                assert_eq!(part.transcript_background, part.frame_background);
                assert_eq!(part.collapsed_background, part.frame_background);
                assert_eq!(
                    part.composer_background,
                    parse_color_hex(&theme["color.surface.container.highest"]).unwrap()
                );
                assert_eq!(
                    part.composer_selection_color,
                    portal_tokens::PortalPartTokens::default().composer_selection_color
                );
                assert_eq!(
                    part.frame_opacity,
                    portal_tokens::PortalPartTokens::default().frame_opacity
                );
                for bg_key in [
                    "portal.frame.background",
                    "portal.transcript.background",
                    "portal.composer.background",
                ] {
                    let explicit =
                        resolve_config_tokens(&tokens(&[(THEME_KEY, name), (bg_key, "#abcdef")]));
                    assert_eq!(
                        explicit[bg_key], "#abcdef",
                        "explicit config wins over {name}"
                    );
                }
                let tx = "portal.transcript.background";
                for fg in [
                    "portal.transcript.text_color",
                    "portal.transcript.system_color",
                    "portal.transcript.link_color",
                    "portal.timestamp.color",
                    "portal.awaiting_reply.color",
                    "portal.connecting_marker.color",
                    "portal.activity_cue.color",
                    "portal.delivery.inflight_color",
                    "portal.delivery.delivered_color",
                    "portal.delivery.failed_color",
                    "portal.stale_marker.color",
                    "portal.disconnect_badge.color",
                    "portal.empty_state.color",
                ] {
                    let ratio = contrast(
                        opaque_rgb(&selected[fg]).map(linearize),
                        opaque_rgb(&selected[tx]).map(linearize),
                    );
                    assert!(ratio >= 4.5, "{name}: {fg}/{tx} contrast {ratio}");
                }
                for (fg, bg) in [
                    (
                        "portal.transcript.dim_text_color",
                        "portal.transcript.dim_background",
                    ),
                    (
                        "portal.transcript.code_text",
                        "portal.transcript.code_background",
                    ),
                    (
                        "portal.collapsed_card.text_color",
                        "portal.collapsed_card.background",
                    ),
                    ("portal.header.text_color", "portal.composer.background"),
                    ("portal.composer.text_color", "portal.composer.background"),
                    (
                        "portal.composer.placeholder_color",
                        "portal.composer.background",
                    ),
                    (
                        "portal.composer.at_capacity_color",
                        "portal.composer.background",
                    ),
                ] {
                    let ratio = contrast(
                        opaque_rgb(&selected[fg]).map(linearize),
                        opaque_rgb(&selected[bg]).map(linearize),
                    );
                    assert!(ratio >= 4.5, "{name}: {fg}/{bg} contrast {ratio}");
                }
                let opacity = f64::from(part.frame_opacity);
                let frame = opaque_rgb(&selected["portal.frame.background"]).map(linearize);
                for header in [
                    "portal.frame.background",
                    "portal.transcript.dim_background",
                ] {
                    let hrgb = opaque_rgb(&selected[header]).map(linearize);
                    for repeated in [false, true] {
                        let under = if repeated {
                            std::array::from_fn(|i| frame[i] * opacity + 1.0 - opacity)
                        } else {
                            [1.0; 3]
                        };
                        let bg =
                            std::array::from_fn(|i| hrgb[i] * opacity + under[i] * (1.0 - opacity));
                        let ratio = contrast(
                            opaque_rgb(&selected["portal.header.text_color"]).map(linearize),
                            bg,
                        );
                        assert!(
                            ratio >= 4.5,
                            "{name}: settled header {header}, repeated={repeated}, contrast {ratio}"
                        );
                    }
                }
            }
        }

        // Enumerate the documented keys independently of the validator list:
        // every existing color must accept both formats and preserve the input.
        let documented_colors = [
            "portal.frame.background",
            "portal.frame.border_color",
            "portal.header.text_color",
            "portal.composer.background",
            "portal.composer.text_color",
            "portal.composer.at_capacity_color",
            "portal.transcript.background",
            "portal.transcript.text_color",
            "portal.transcript.system_color",
            "portal.transcript.code_background",
            "portal.transcript.code_text",
            "portal.transcript.link_color",
            "portal.transcript.dim_text_color",
            "portal.transcript.dim_background",
            "portal.stale_marker.color",
            "portal.disconnect_badge.color",
            "portal.unread_indicator.color",
            "portal.awaiting_reply.color",
            "portal.empty_state.color",
            "portal.connecting_marker.color",
            "portal.activity_cue.color",
            "portal.streaming_cursor.color",
            "portal.delivery.inflight_color",
            "portal.delivery.delivered_color",
            "portal.delivery.failed_color",
            "portal.timestamp.color",
            "portal.lifecycle.active_color",
            "portal.lifecycle.attached_color",
            "portal.lifecycle.attention_color",
            "portal.lifecycle.inactive_color",
            "portal.divider.color",
            "portal.unread_divider.color",
            "portal.collapsed_card.background",
            "portal.collapsed_card.text_color",
            "portal.scroll_indicator.color",
            "portal.composer.caret_color",
            "portal.composer.selection_color",
            "portal.transcript.selection_color",
            "portal.composer.placeholder_color",
            "portal.focus_ring.color",
            "portal.window.resize_grip.color",
            "portal.window.resize_grip.hover_color",
        ];
        for value in ["#123456", "#abcdef80", "  #AaBbCcDd  "] {
            let src = documented_colors
                .iter()
                .map(|key| format!("{key:?} = {value:?}\n"))
                .collect::<String>();
            let theme = parse_theme(&src).unwrap();
            assert_eq!(theme.len(), documented_colors.len());
            for key in documented_colors {
                assert_eq!(theme[key], value, "{key} must retain {value:?}");
            }
        }
        // The exception must not seed portal defaults into every resolved map.
        let canonical: DesignTokenMap = CANONICAL_TOKENS
            .iter()
            .map(|token| (token.key.to_string(), token.default_value.to_string()))
            .collect();
        assert_eq!(
            resolve_tokens(&DesignTokenMap::new(), &DesignTokenMap::new()),
            canonical
        );
    }

    /// One `state.hover.opacity` layer of `color.on_surface`
    /// keeps every text role >= 4.5:1, in linear light (the renderer's blend
    /// space), on every opaque surface it hovers: the intended highest card
    /// and the control panel (section cards, the panel behind its chips, and
    /// caution tiles). The panel draws exactly one hover layer per pixel.
    #[test]
    fn hover_keeps_text_contrast_on_every_opaque_hovered_surface() {
        const CARD: [&str; 6] = [
            "color.on_surface",
            "color.on_surface.variant",
            "color.primary",
            "color.error",
            "color.success",
            "color.caution",
        ];
        let surfaces: [(&str, &[&str]); 4] = [
            (
                "color.surface.container.highest",
                &["color.on_surface", "color.on_surface.variant"],
            ),
            ("color.surface.container", &CARD),
            (
                "color.surface.container.high",
                &["color.on_surface", "color.on_surface.variant"],
            ),
            ("color.caution.container", &["color.on_caution.container"]),
        ];
        let mut failures = Vec::new();
        for name in ["classic", "tonal-glass", "blueprint"] {
            let t = resolve_config_tokens(&tokens(&[(THEME_KEY, name)]));
            let rgb = |key: &str| opaque_rgb(&t[key]).map(linearize);
            let hover = t["state.hover.opacity"].parse::<f64>().unwrap();
            assert!((0.0..=0.3).contains(&hover), "{name} hover {hover}");
            let layer = rgb("color.on_surface");
            for (surface, texts) in surfaces {
                let base = rgb(surface);
                let bg: [f64; 3] =
                    std::array::from_fn(|i| base[i] * (1.0 - hover) + layer[i] * hover);
                for text in texts {
                    let cr = contrast(rgb(text), bg);
                    if cr < 4.5 {
                        failures.push(format!(
                            "{name}: {text} on hovered {surface} at {hover}: {cr:.2}"
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Text on the notification, alert and system cards and on the
    /// `opacity.surface` fills (dock chip, dock tooltip, status bar) holds
    /// 4.5:1 over any desktop, at rest and under one `state.hover.opacity`
    /// layer of `color.on_surface`, in every built-in theme. Each surface is
    /// composited at its opacity token in linear light; composite luminance
    /// is linear in the desktop's, so the worst desktop is the point of the
    /// black-to-white span nearest the text. Filled pills are opaque, so only
    /// their own fill counts. Accent labels the renderer picks (secondary
    /// action, destructive) on neutral cards and info banners are the accent
    /// where it holds on the opaque fill at rest and hovered, else the title
    /// role. System card caution warnings are not under a hover layer and are
    /// checked at rest.
    #[test]
    fn card_text_holds_contrast_over_any_desktop() {
        let mut failures = Vec::new();
        for name in builtin_theme_names() {
            let t = resolve_config_tokens(&tokens(&[(THEME_KEY, name)]));
            let rgb = |key: &str| opaque_rgb(&t[key]).map(linearize);
            let lum = |key: &str| luminance(rgb(key));
            let hover = t["state.hover.opacity"].parse::<f64>().unwrap();
            let layer = lum("color.on_surface");
            let ratio = |a: f64, b: f64| (a.max(b) + 0.05) / (a.min(b) + 0.05);
            // Lower of rest and hovered contrast of `text` on an opaque `fill`.
            let steady = |text: &str, fill: &str| {
                let (tl, fl) = (lum(text), lum(fill));
                ratio(tl, fl).min(ratio(tl, fl * (1.0 - hover) + layer * hover))
            };
            let picked = |accent: &'static str, fill: &str, title: &'static str| {
                if steady(accent, fill) >= 4.5 {
                    accent
                } else {
                    title
                }
            };
            let neutral = |fill: &'static str| {
                (
                    fill,
                    Some("opacity.notification"),
                    vec![
                        "color.on_surface",
                        "color.on_notification.variant",
                        picked("color.primary", fill, "color.on_surface"),
                        picked("color.error", fill, "color.on_surface"),
                    ],
                )
            };
            let surfaces: Vec<(&str, Option<&str>, Vec<&str>)> = vec![
                neutral("color.notification.container.low"),
                neutral("color.notification.container"),
                (
                    "color.caution.container",
                    Some("opacity.notification"),
                    vec!["color.on_notification.caution"],
                ),
                (
                    "color.error.container",
                    Some("opacity.notification"),
                    vec!["color.on_notification.error"],
                ),
                (
                    "color.primary.container",
                    None,
                    vec!["color.on_primary.container"],
                ),
                (
                    "color.alert.container",
                    Some("opacity.alert"),
                    vec![
                        "color.on_alert",
                        "color.on_alert.variant",
                        picked("color.primary", "color.alert.container", "color.on_alert"),
                        picked("color.error", "color.alert.container", "color.on_alert"),
                    ],
                ),
                (
                    "color.alert.caution.container",
                    Some("opacity.alert"),
                    vec!["color.on_alert", "color.on_alert.variant"],
                ),
                (
                    "color.alert.error.container",
                    Some("opacity.alert"),
                    vec!["color.on_alert.error"],
                ),
                (
                    "color.surface.container.highest",
                    Some("opacity.system_card"),
                    vec![
                        "color.on_surface",
                        "color.on_surface.variant",
                        "color.caution",
                    ],
                ),
                (
                    "color.error.container",
                    None,
                    vec!["color.on_error.container"],
                ),
                (
                    "color.surface.container.low",
                    Some("opacity.surface"),
                    vec!["color.on_surface", "color.on_surface.variant"],
                ),
                (
                    "color.surface.container.high",
                    Some("opacity.surface"),
                    vec!["color.on_surface"],
                ),
            ];
            for (fill, opacity, texts) in surfaces {
                let alpha = opacity.map_or(1.0, |k| t[k].parse::<f64>().unwrap());
                let fl = lum(fill);
                for text in texts {
                    let tl = lum(text);
                    // System card warnings sit outside its hoverable controls.
                    let rest_only = text == "color.caution";
                    for h in [0.0, hover].into_iter().take(if rest_only { 1 } else { 2 }) {
                        // Composite luminance over a black and a white desktop.
                        let at = |desktop: f64| {
                            (fl * alpha + desktop * (1.0 - alpha)) * (1.0 - h) + layer * h
                        };
                        let cr = ratio(tl, tl.clamp(at(0.0), at(1.0)));
                        if cr < 4.5 {
                            failures.push(format!(
                                "{name}: {text} on {fill} at {opacity:?}, hover {h}: {cr:.2}"
                            ));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Blueprint's accent is its dark-theme text shade (blue5), so resting
    /// accent text (links, readouts, keywords) clears 4.5:1 on every container
    /// tier and `color.on_primary` clears it on the accent. Hovered accent
    /// text is covered where hover applies, by the hover test above. Its
    /// severity and notification copies follow the roles.
    #[test]
    fn blueprint_primary_is_aa_on_every_container() {
        let t = resolve_config_tokens(&tokens(&[(THEME_KEY, "blueprint")]));
        let rgb = |key: &str| opaque_rgb(&t[key]).map(linearize);
        let primary = rgb("color.primary");
        let failures: Vec<String> = [
            "color.surface.container.low",
            "color.surface.container",
            "color.surface.container.high",
            "color.surface.container.highest",
        ]
        .into_iter()
        .filter_map(|surface| {
            let cr = contrast(primary, rgb(surface));
            (cr < 4.5).then(|| format!("primary on {surface}: {cr:.2}"))
        })
        .collect();
        let on = contrast(rgb("color.on_primary"), primary);
        assert!(on >= 4.5, "on_primary on primary: {on:.2}");
        assert!(failures.is_empty(), "{failures:#?}");
        // Portal copies are pinned to their roles in builtin_themes_are_valid.
        assert_eq!(t["color.severity.info"], t["color.primary"]);
        assert_eq!(
            t["color.on_notification.variant"],
            t["color.on_surface.variant"]
        );
    }

    /// OKLCH hue in degrees of a linear-light sRGB color.
    fn oklch_hue(c: [f64; 3]) -> f64 {
        let lms = [
            0.4122214708 * c[0] + 0.5363325363 * c[1] + 0.0514459929 * c[2],
            0.2119034982 * c[0] + 0.6806995451 * c[1] + 0.1073969566 * c[2],
            0.0883024619 * c[0] + 0.2817188376 * c[1] + 0.6299787005 * c[2],
        ]
        .map(f64::cbrt);
        let a = 1.9779984951 * lms[0] - 2.4285922050 * lms[1] + 0.4505937099 * lms[2];
        let b = 0.0259040371 * lms[0] + 0.7827717662 * lms[1] - 0.8086757660 * lms[2];
        b.atan2(a).to_degrees().rem_euclid(360.0)
    }

    /// The owner-signed session-hue rule: every `color.session.N` is the same
    /// canonical value in every theme, at least 30 degrees of OKLCH hue from
    /// each theme's caution, error and success, equal to no status, muted or
    /// primary color, and at least 3:1 on the dock pill (container.low at
    /// opacity.surface) composited over any desktop from black to white.
    #[test]
    fn session_hues_follow_the_owner_rule_in_every_theme() {
        let themes = ["classic", "tonal-glass", "blueprint"];
        let resolved: Vec<_> = themes
            .iter()
            .map(|name| (*name, resolve_config_tokens(&tokens(&[(THEME_KEY, name)]))))
            .collect();
        let reserved = [
            "color.caution",
            "color.error",
            "color.success",
            "color.severity.info",
            "color.severity.warning",
            "color.severity.critical",
            "color.on_surface.variant",
            "color.primary",
        ];
        let mut failures = Vec::new();
        for n in 1..=8 {
            let key = format!("color.session.{n}");
            let canonical = crate::tokens::canonical_token(&key).unwrap().default_value;
            let hue = opaque_rgb(canonical).map(linearize);
            for (name, t) in &resolved {
                if !t[&key].eq_ignore_ascii_case(canonical) {
                    failures.push(format!("{name}: {key} {} is not canonical", t[&key]));
                }
                for role in reserved {
                    if t[role].eq_ignore_ascii_case(canonical) {
                        failures.push(format!("{name}: {key} equals {role}"));
                    }
                }
                for status in ["color.caution", "color.error", "color.success"] {
                    let d =
                        (oklch_hue(hue) - oklch_hue(opaque_rgb(&t[status]).map(linearize))).abs();
                    let d = d.min(360.0 - d);
                    if d < 30.0 {
                        failures.push(format!("{name}: {key} is {d:.1} deg from {status}"));
                    }
                }
                let alpha = t["opacity.surface"].parse::<f64>().unwrap();
                let fill = luminance(opaque_rgb(&t["color.surface.container.low"]).map(linearize));
                // The pill's luminance spans [over black, over white]; the
                // nearest point of that span to the swatch is the worst desktop.
                let (lo, hi) = (fill * alpha, fill * alpha + (1.0 - alpha));
                let worst = luminance(hue).clamp(lo, hi);
                let (a, b) = (luminance(hue), worst);
                let cr = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                if cr < 3.0 {
                    failures.push(format!("{name}: {key} on dock pill: {cr:.2}"));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Every built-in theme declares a complete semantic palette. Shared
    /// values are intentional declarations, rather than canonical fallback.
    #[test]
    fn full_themes_set_every_semantic_token() {
        let semantic = [
            "color.surface",
            "color.on_",
            "color.outline",
            "color.primary",
            "color.success",
            "color.caution",
            "color.error",
            "opacity.surface",
            "opacity.scrim",
            "color.notification",
            "opacity.notification",
            "color.alert",
            "color.severity",
            "opacity.alert",
            "state.",
            "focus.",
            "motion.",
            "shape.",
            "size.",
            "space.",
            "font.",
            "type.",
            "opacity.subtitle",
            "stroke.subtitle",
            "color.subtitle",
            "opacity.drag.",
        ];
        for name in builtin_theme_names() {
            let theme = builtin_theme(name).unwrap();
            let resolved = resolve_config_tokens(&tokens(&[(THEME_KEY, name)]));
            for t in CANONICAL_TOKENS {
                if semantic.iter().any(|p| t.key.starts_with(p)) {
                    assert!(theme.contains_key(t.key), "{name} misses {}", t.key);
                    assert_eq!(resolved[t.key], theme[t.key], "{name}: {} fell back", t.key);
                }
            }
            // Cross-theme tile-key parity: semantic palette fills + >= 24 dp close button.
            for (k, role) in [
                (
                    "color.tile.background.text_markdown",
                    "color.surface.container.high",
                ),
                (
                    "color.tile.background.default",
                    "color.surface.container.high",
                ),
                (
                    "color.tile.background.static_image",
                    "color.surface.container",
                ),
                ("tile.disconnect_badge.color", "color.caution"),
                (
                    "tile.disconnect_badge.label_background",
                    "color.caution.container",
                ),
                (
                    "tile.disconnect_badge.label_color",
                    "color.on_caution.container",
                ),
            ] {
                assert_eq!(
                    theme.get(k),
                    Some(&theme[role]),
                    "{name}: {k} must match {role}"
                );
            }
            for k in [
                "tile.disconnect_badge.label_size_px",
                "tile.disconnect_badge.label_weight",
                "tile.disconnect_badge.label_padding_px",
                "tile.close_button.margin_px",
            ] {
                assert!(theme.contains_key(k), "{name} misses {k}");
            }
            assert!(
                theme["tile.close_button.size_px"].parse::<f32>().unwrap() >= 24.0,
                "{name}"
            );
        }

        let classic = builtin_theme("classic").unwrap();
        // Values whose legacy keys or literals are retired (Classic preserves its look):
        for (role, legacy) in [
            ("color.on_surface", "#F5F7FA"),
            ("color.outline", "#6E7A91"),
            ("type.body.m.size", "15"),
            ("type.body.m.weight", "500"),
            ("color.notification.outline", "#6E7A91"),
            ("type.notification.title.size", "15"),
            ("type.notification.title.weight", "700"),
            ("color.alert.container", "#4A9EFF"),
            ("color.alert.caution.container", "#FFB800"),
            ("color.alert.error.container", "#FF0000"),
            ("color.on_alert", "#000000"),
            ("color.on_alert.variant", "#000000"),
            ("color.on_alert.error", "#000000"),
            ("opacity.alert", "0.90"),
            ("space.alert.horizontal", "8"),
            ("space.alert.vertical", "0"),
            ("type.alert.title.size", "24"),
            ("type.alert.title.weight", "700"),
            ("type.alert.body.weight", "400"),
        ] {
            assert_eq!(
                classic[role], legacy,
                "Classic {role} lost its legacy value"
            );
        }
        // The legacy card keeps its fills but is opaque, so its text holds
        // 4.5:1 over any desktop.
        assert_eq!(classic["opacity.notification"], "1.00");
        // The legacy banner is a flush, square, unoutlined strip with no
        // severity mark.
        for role in [
            "color.alert.outline",
            "color.severity.info",
            "color.severity.warning",
            "color.severity.critical",
        ] {
            assert_eq!(
                crate::tokens::parse_color_hex(&classic[role]).unwrap().a,
                0.0,
                "Classic {role} must draw nothing"
            );
        }
        let num = |key: &str| classic[key].parse::<f32>().unwrap();
        assert_eq!(num("space.alert.margin"), 0.0, "Classic's flush banner");
        assert_eq!(num("shape.alert"), 0.0, "Classic's square banner");
        // Classic's derived legacy metrics: bodies at the title size times
        // the 0.90 body scale, line boxes at 1.4 x size, the 9 dp card inset.
        for (body, title) in [
            (
                "type.notification.body.size",
                "type.notification.title.size",
            ),
            ("type.alert.body.size", "type.alert.title.size"),
        ] {
            assert!((num(body) - num(title) * 0.90).abs() < 1e-4, "{body}");
        }
        for role in [
            "type.notification.title",
            "type.notification.body",
            "type.alert.title",
            "type.alert.body",
        ] {
            assert!(
                (num(&format!("{role}.line_height")) - 1.4 * num(&format!("{role}.size"))).abs()
                    < 1e-4,
                "{role} line box"
            );
        }
        assert_eq!(
            num("space.notification"),
            9.0,
            "Classic's legacy card inset"
        );

        for (foreground, background) in [
            ("color.on_surface", "color.surface"),
            ("color.on_surface", "color.surface.container.low"),
            ("color.on_surface", "color.surface.container"),
            ("color.on_surface", "color.surface.container.high"),
            ("color.on_surface", "color.surface.container.highest"),
            ("color.on_surface.variant", "color.surface"),
            ("color.on_surface.variant", "color.surface.container.low"),
            ("color.on_surface.variant", "color.surface.container"),
            ("color.on_surface.variant", "color.surface.container.high"),
            (
                "color.on_surface.variant",
                "color.surface.container.highest",
            ),
            ("color.on_primary", "color.primary"),
            ("color.on_primary.container", "color.primary.container"),
            ("color.on_caution.container", "color.caution.container"),
            ("color.on_error.container", "color.error.container"),
        ] {
            let ratio = contrast(
                opaque_rgb(&classic[foreground]).map(linearize),
                opaque_rgb(&classic[background]).map(linearize),
            );
            assert!(
                ratio >= 4.5,
                "Classic {foreground} on {background}: {ratio}"
            );
        }
    }

    #[test]
    fn parse_theme_rejects_unknown_keys_and_bad_values() {
        let errors = parse_theme(
            r##""color.surface" = "teal"
"not.canonical" = "1"
"motion.enter.easing" = "bouncy"
"shape.m" = "12"
"##,
        )
        .unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            parse_theme("\"shape.m\" = 12").is_err(),
            "values are strings"
        );

        for value in ["", "teal", "#12345", "#1234567", "#GGGGGG", "#你好"] {
            let src = PORTAL_COLOR_KEYS
                .iter()
                .map(|key| format!("{key:?} = {value:?}\n"))
                .collect::<String>();
            let errors = parse_theme(&src).unwrap_err();
            let mut expected = PORTAL_COLOR_KEYS
                .iter()
                .map(|key| format!("{key:?} = {value:?}: expected a color #RRGGBB or #RRGGBBAA"))
                .collect::<Vec<_>>();
            expected.sort();
            assert_eq!(errors, expected, "invalid color {value:?}");
        }
        for key in PORTAL_COLOR_KEYS {
            assert!(
                parse_theme(&format!("{key:?} = 12")).is_err(),
                "{key} requires a string"
            );
        }
        for key in [
            "",
            "portal.fake.color",
            portal_tokens::PORTAL_TOKEN_FRAME_OPACITY,
            portal_tokens::PORTAL_TOKEN_TRANSCRIPT_CODE_FONT_FAMILY,
            portal_tokens::PORTAL_TOKEN_TIMESTAMP_GRANULARITY,
        ] {
            assert_eq!(
                parse_theme(&format!("{key:?} = \"#123456\"")).unwrap_err(),
                [format!(
                    "{key:?} = \"#123456\": expected a canonical token key"
                )]
            );
        }

        // Accepted theme entries traverse the real resolver. Explicit config
        // still wins, and an invalid direct config color keeps its fallback.
        let theme = parse_theme(
            r##""portal.frame.background" = "#12345680"
"portal.transcript.background" = "#234567"
"portal.composer.background" = "#345678"
"##,
        )
        .unwrap();
        let config = tokens(&[(portal_tokens::PORTAL_TOKEN_COMPOSER_BACKGROUND, "#abcdef40")]);
        let resolved = resolve_tokens(&theme, &config);
        let part = portal_tokens::resolve_portal_tokens(&resolved);
        assert_eq!(part.frame_background, parse_color_hex("#12345680").unwrap());
        assert_eq!(
            part.transcript_background,
            parse_color_hex("#234567").unwrap()
        );
        assert_eq!(
            part.composer_background,
            parse_color_hex("#abcdef40").unwrap()
        );
        let defaults = portal_tokens::PortalPartTokens::default();
        assert_eq!(part.header_text_color, defaults.header_text_color);
        let invalid_override = tokens(&[(portal_tokens::PORTAL_TOKEN_COMPOSER_BACKGROUND, "teal")]);
        let part = portal_tokens::resolve_portal_tokens(&resolve_tokens(&theme, &invalid_override));
        assert_eq!(part.composer_background, defaults.composer_background);
    }

    #[test]
    fn builtin_themes_cap_transcript_prose_at_720_dp() {
        let key = portal_tokens::PORTAL_TOKEN_TRANSCRIPT_MAX_MEASURE_PX;
        for name in builtin_theme_names() {
            let theme = builtin_theme(name).unwrap();
            assert_eq!(theme.get(key).map(String::as_str), Some("720"), "{name}");
        }
        assert!(
            !crate::tokens::CANONICAL_TOKENS.iter().any(|t| t.key == key),
            "no canonical default: an unthemed map stays unbounded"
        );
        for bad in ["-1", "nan", "inf", "wide"] {
            assert!(parse_theme(&format!("{key:?} = {bad:?}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn unset_theme_selects_default() {
        let resolved = resolve_config_tokens(&DesignTokenMap::new());
        let default = builtin_theme(DEFAULT_THEME).unwrap();
        for (k, v) in &default {
            assert_eq!(&resolved[k], v, "{k} must come from {DEFAULT_THEME}");
        }
        assert!(!resolved.contains_key(THEME_KEY));
    }

    #[test]
    fn selected_theme_layers_between_canonical_and_config() {
        let config = tokens(&[
            ("theme", "classic"),
            ("border.radius.medium", "3"),
            ("custom.key", "x"),
            ("color.on_surface", "#FFFFFF"),
            ("color.surface.container", "#102030"),
        ]);
        let resolved = resolve_config_tokens(&config);
        // classic sets these; config does not.
        assert_eq!(resolved["color.outline"], "#6E7A91");
        // config beats the theme.
        assert_eq!(resolved["border.radius.medium"], "3");
        assert_eq!(resolved["custom.key"], "x");
        // canonical fills what classic leaves out.
        assert_eq!(
            resolved["opacity.ambient.max"],
            crate::tokens::canonical_token("opacity.ambient.max")
                .unwrap()
                .default_value
        );
        assert!(!resolved.contains_key(THEME_KEY));
        // Explicit semantic overrides also beat selected Classic declarations.
        let classic = builtin_theme("classic").unwrap();
        for key in ["color.on_surface", "color.surface.container"] {
            assert_ne!(classic[key], config[key]);
            assert_eq!(resolved[key], config[key]);
        }
        let sub = |t: &DesignTokenMap| {
            crate::policy_builder::build_effective_policy("subtitle", &Default::default(), t)
        };
        for (theme, enter, exit) in [
            ("tonal-glass", 180, 120),
            ("classic", 150, 100),
            ("blueprint", 200, 100),
        ] {
            let resolved = resolve_config_tokens(&tokens(&[("theme", theme)]));
            let policy = sub(&resolved);
            assert_eq!(
                (policy.transition_in_ms, policy.transition_out_ms),
                (Some(enter), Some(exit)),
                "{theme}"
            );
            assert_eq!(
                crate::tokens::resolve_motion_duration_ms(&resolved, "motion.state.ms"),
                100
            );
            let overridden = resolve_config_tokens(&tokens(&[
                ("theme", theme),
                ("motion.enter.ms", "275"),
                ("motion.exit.ms", "0"),
                ("motion.state.ms", "250"),
            ]));
            let policy = sub(&overridden);
            assert_eq!(
                (policy.transition_in_ms, policy.transition_out_ms),
                (Some(275), Some(0))
            );
            assert_eq!(
                crate::tokens::resolve_motion_duration_ms(&overridden, "motion.state.ms"),
                250
            );
        }
    }

    #[test]
    fn unknown_theme_is_a_validation_error_listing_themes() {
        let raw = RawConfig {
            design_tokens: Some(RawDesignTokens(tokens(&[("theme", "neon")]))),
            ..RawConfig::default()
        };
        let mut errors = Vec::new();
        validate_theme(&raw, &mut errors);
        assert_eq!(errors.len(), 1);
        assert_eq!(
            (&errors[0].code, errors[0].field_path.as_str()),
            (&ConfigErrorCode::UnknownTheme, "design_tokens.theme")
        );
        for name in builtin_theme_names() {
            assert!(errors[0].hint.contains(name), "{}", errors[0].hint);
        }
        let resolved = resolve_config_tokens(&raw.design_tokens.unwrap().0);
        assert_eq!(
            resolved["color.surface"],
            builtin_theme(DEFAULT_THEME).unwrap()["color.surface"]
        );
    }

    #[test]
    fn known_or_absent_theme_validates() {
        let mut errors = Vec::new();
        validate_theme(&RawConfig::default(), &mut errors);
        for name in builtin_theme_names() {
            let dt = Some(RawDesignTokens(tokens(&[("theme", name)])));
            validate_theme(
                &RawConfig {
                    design_tokens: dt,
                    ..RawConfig::default()
                },
                &mut errors,
            );
        }
        assert!(errors.is_empty(), "{errors:?}");
    }
}
