//! Owner-only pairing cards and toasts, above scene content and safe mode.
//!
//! Semantic surface/type roles and logical-dp geometry come from canonical
//! tokens, the selected theme and owner overrides. The runtime owns content,
//! expiry and firewall verdicts; none of this model enters an agent surface.
//! The retained layout measures with the renderer's actual fonts only when
//! content, tokens, fonts or surface dimensions change.

use std::collections::HashMap;

use glyphon::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Weight};
use tze_hud_config::tokens::{parse_numeric, px_scale};
use tze_hud_scene::types::{FontFamily, RenderingPolicy, TextAlign};

use super::control_panel::{PanelRect, PanelShape};
use super::token_colors::{canonical_color, canonical_number, resolve_token_color};
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SystemCardKind {
    /// Lines are producer-owned slots: code, MCP row, validity, then
    /// optional warnings emitted only for an actual blocked firewall verdict.
    Pairing,
    /// Bottom-centre toast; every line uses the body role.
    #[default]
    Toast,
}

/// An owner-local control on a pairing card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemCardControl {
    /// Copy the code.
    Code,
    /// Copy the MCP URL.
    Mcp,
    /// Close pairing (×).
    Close,
}

impl SystemCardControl {
    /// The stable admin id (`/admin/status`, gesture targets).
    pub fn id(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Mcp => "mcp",
            Self::Close => "close",
        }
    }
}

/// A control the card draws, with its pointer and copy-feedback state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemCardControlState {
    pub control: SystemCardControl,
    pub hovered: bool,
    pub pressed: bool,
    /// While a copy's feedback holds: "Copied" (`true`) or "Copy failed".
    pub copied: Option<bool>,
}

/// Platform-neutral, owner-only content. Expiry remains the runtime's concern.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemCardModel {
    pub kind: SystemCardKind,
    pub title: String,
    pub lines: Vec<String>,
    /// Optional local host identity supplied by the pairing producer.
    pub host: Option<String>,
    /// A pairing card's hint naming the bound pairing chord.
    pub hint: Option<String>,
    /// A pairing card's controls; toasts have none.
    pub controls: Vec<SystemCardControlState>,
}

/// Where a pairing card and its controls were drawn, in surface pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemCardGeometry {
    pub card: PanelRect,
    pub controls: Vec<(SystemCardControl, PanelRect)>,
}

impl SystemCardGeometry {
    /// `None` off the card, `Some(None)` on its body, else the control.
    pub fn hit(&self, x: f32, y: f32) -> Option<Option<SystemCardControl>> {
        let control = self.controls.iter().find(|(_, r)| r.contains(x, y));
        self.card.contains(x, y).then(|| control.map(|(c, _)| *c))
    }
}

pub(super) struct SystemCardLayout {
    pub(super) shapes: Vec<PanelShape>,
    pub(super) texts: Vec<TextItem>,
    /// Pairing cards only: what a pointer can hit.
    pub(super) geometry: Option<SystemCardGeometry>,
}

/// The labels a Copy control shows; its width fits the widest.
const COPY_LABELS: [&str; 3] = ["Copy", "Copied", "Copy failed"];

fn number(tokens: &HashMap<String, String>, key: &str) -> f32 {
    tokens
        .get(key)
        .and_then(|v| parse_numeric(v))
        .filter(|v| *v >= 0.0)
        .unwrap_or_else(|| canonical_number(key))
}
fn color(tokens: &HashMap<String, String>, key: &str) -> Rgba {
    resolve_token_color(tokens, key)
        .or_else(|| canonical_color(key))
        .unwrap_or_else(|| panic!("system card color {key} must be canonical"))
}

#[derive(Clone, Copy)]
struct TypeRole {
    size: f32,
    line: f32,
    weight: u16,
    family: FontFamily,
}
impl TypeRole {
    fn resolve(tokens: &HashMap<String, String>, role: &str, mono: bool) -> Self {
        let scale = px_scale(tokens);
        Self {
            size: (number(tokens, &format!("type.{role}.size")) * scale).max(f32::EPSILON),
            line: (number(tokens, &format!("type.{role}.line_height")) * scale).max(f32::EPSILON),
            weight: number(tokens, &format!("type.{role}.weight")) as u16,
            family: if mono {
                FontFamily::SystemMonospace
            } else {
                FontFamily::SystemSansSerif
            },
        }
    }
    fn item(self, text: &str, rect: PanelRect, tint: Rgba, align: TextAlign) -> TextItem {
        let policy = RenderingPolicy {
            font_size_px: Some(self.size),
            font_weight: Some(self.weight),
            font_family: Some(self.family),
            text_color: Some(tint),
            text_align: Some(align),
            margin_px: Some(0.0),
            ..Default::default()
        };
        let mut item =
            TextItem::from_zone_policy(text, rect.x, rect.y, rect.w, rect.h, &policy, 1.0, 1.0);
        item.font_size_px = self.size;
        item.line_height_multiplier = self.line / self.size;
        item
    }
    fn shape_buffer(
        self,
        fonts: &mut FontSystem,
        text: &str,
        width: f32,
        height: Option<f32>,
    ) -> Buffer {
        let mut buffer = Buffer::new(fonts, Metrics::new(self.size, self.line));
        buffer.set_size(fonts, Some(width.max(f32::EPSILON)), height);
        buffer.set_wrap(fonts, crate::text::WRAPPED_TEXT_WRAP);
        let fam = match self.family {
            FontFamily::SystemMonospace => Family::Monospace,
            FontFamily::SystemSerif => Family::Serif,
            FontFamily::SystemSansSerif => Family::SansSerif,
        };
        let attrs = Attrs::new()
            .family(fam)
            .weight(Weight(self.weight.clamp(100, 900)));
        buffer.set_text(fonts, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(fonts, false);
        buffer
    }
    fn height(self, fonts: &mut FontSystem, text: &str, width: f32) -> f32 {
        self.shape_buffer(fonts, text, width, None)
            .layout_runs()
            .count()
            .max(1) as f32
            * self.line
    }
    fn width(self, fonts: &mut FontSystem, text: &str) -> f32 {
        crate::text::single_line_width(fonts, text, self.size, self.family, self.weight)
    }
}

/// Byte offsets where a pairing address may start a new line: after a `/`
/// (`http://` or a path step), before an IPv6 `[` and before the `:port`.
/// Never inside the host, a bracketed address or the port digits.
fn address_breaks(text: &str) -> Vec<usize> {
    let mut breaks = Vec::new();
    let mut bracketed = false;
    let mut prev = None;
    for (i, c) in text.char_indices() {
        let port = c == ':' && !bracketed && !text[i + 1..].starts_with('/');
        if (prev == Some('/') && c != '/') || c == '[' || port {
            breaks.push(i);
        }
        bracketed = (bracketed || c == '[') && c != ']';
        prev = Some(c);
    }
    breaks
}

/// Byte offsets after whitespace: prose breaks only between words, so a flag
/// such as `--allow-remote` is never split at its hyphens.
fn space_breaks(text: &str) -> Vec<usize> {
    text.char_indices()
        .zip(text.chars().skip(1))
        .filter(|((_, c), next)| c.is_whitespace() && !next.is_whitespace())
        .map(|((i, c), _)| i + c.len_utf8())
        .collect()
}

/// Lay `text` out as explicit lines no wider than `width`, starting a line
/// only at `breaks`. A segment too wide for any line shrinks the role rather
/// than splitting, so the shared glyph-fallback wrap never fires here.
fn break_lines(
    fonts: &mut FontSystem,
    mut role: TypeRole,
    text: &str,
    width: f32,
    breaks: &[usize],
) -> (TypeRole, String) {
    // The whole card may later scale by one factor; keep a little slack so
    // rounding at that size cannot re-wrap a line that fits exactly.
    let width = width * 0.99;
    let mut starts = vec![0];
    starts.extend(breaks.iter().copied().filter(|&b| b > 0 && b < text.len()));
    starts.push(text.len());
    let segments: Vec<&str> = starts.windows(2).map(|w| &text[w[0]..w[1]]).collect();
    let widest = segments
        .iter()
        .map(|s| role.width(fonts, s.trim_end()))
        .fold(0.0, f32::max);
    if widest > width {
        let fit = width / widest;
        role.size *= fit;
        role.line *= fit;
    }
    let mut out = String::with_capacity(text.len() + segments.len());
    let mut line_start = 0;
    for segment in segments {
        let candidate = format!("{}{segment}", &out[line_start..]);
        if out.len() > line_start && role.width(fonts, candidate.trim_end()) > width {
            out.truncate(out.trim_end().len());
            out.push('\n');
            line_start = out.len();
        }
        out.push_str(segment);
    }
    (role, out)
}

pub(super) fn system_card_layout(
    tokens: &HashMap<String, String>,
    card: &SystemCardModel,
    w: f32,
    h: f32,
    fonts: &mut FontSystem,
) -> SystemCardLayout {
    let dp = |key| number(tokens, key) * px_scale(tokens);
    let margin = dp("space.l").min(w / 2.0).min(h / 2.0);
    let width = dp("size.system_card.width").min((w - margin * 2.0).max(f32::EPSILON));
    let padding = dp("space.system_card.padding").min(width / 2.0);
    let inner = (width - padding * 2.0).max(f32::EPSILON);
    let gap = dp("space.system_card.group_gap");
    let title = TypeRole::resolve(tokens, "headline.s", false);
    let body = TypeRole::resolve(tokens, "body.m", false);
    let meta = TypeRole::resolve(tokens, "system_card.metadata", false);
    let value = TypeRole {
        size: TypeRole::resolve(tokens, "label.m", true).size,
        family: FontFamily::SystemMonospace,
        ..meta
    };
    let mut code = TypeRole::resolve(tokens, "code.display", true);
    let primary = color(tokens, "color.on_surface");
    let muted = color(tokens, "color.on_surface.variant");
    let label = TypeRole::resolve(tokens, "label.m", false);
    let button_h = dp("space.xxl");
    let button_w = COPY_LABELS
        .map(|text| label.width(fonts, text))
        .into_iter()
        .fold(0.0, f32::max)
        + dp("space.m") * 2.0;
    // Both Copy controls share one trailing edge, inside the code well.
    let copy_x = padding + inner - dp("space.s") - button_w;
    let close_size = dp("tile.close_button.size_px").max(button_h);
    let close = PanelRect {
        x: width - dp("space.m") - close_size,
        y: padding + (title.line - close_size) / 2.0,
        w: close_size,
        h: close_size,
    };
    let has = |control| card.controls.iter().any(|c| c.control == control);
    let mut controls = Vec::new();
    if has(SystemCardControl::Close) {
        controls.push((SystemCardControl::Close, close));
    }
    let title_width = if controls.is_empty() {
        inner
    } else {
        (close.x - dp("space.s") - padding).max(f32::EPSILON)
    };
    let mut texts = Vec::new();
    let mut shapes = Vec::new();
    let mut y = padding;
    let mut push = |text: &str, role: TypeRole, tint: Rgba, x: f32, at: f32, w: f32, align| {
        let h = role.height(fonts, text, w);
        texts.push(role.item(text, PanelRect { x, y: at, w, h }, tint, align));
        h
    };
    y += push(
        &card.title,
        title,
        primary,
        padding,
        y,
        title_width,
        TextAlign::Start,
    );
    match card.kind {
        SystemCardKind::Pairing => {
            y += dp("space.xs");
            let intro = match card.lines.get(2) {
                Some(validity) => {
                    format!("Give this code to the agent. It works once and is {validity}.")
                }
                None => "Give this code to the agent. It works once.".to_owned(),
            };
            y += push(&intro, body, muted, padding, y, inner, TextAlign::Start);
            y += gap;
            if let Some(digits) = card.lines.first() {
                let inset = dp("space.l").min(inner / 2.0);
                // The code must remain on one line, even on a narrow display.
                let grouped = digits.len() == 6 && digits.bytes().all(|c| c.is_ascii_digit());
                let tracking = code.size * number(tokens, "type.code.display.tracking_em");
                let advances: Vec<_> = if grouped {
                    digits
                        .chars()
                        .map(|d| code.width(fonts, &d.to_string()))
                        .collect()
                } else {
                    Vec::new()
                };
                let group_space = if grouped { code.width(fonts, " ") } else { 0.0 };
                let natural = if grouped {
                    advances.iter().sum::<f32>() + tracking * 6.0 + group_space
                } else {
                    code.width(fonts, digits)
                };
                // Copy sits at the well's trailing edge while the code still fits at full size.
                let copy = has(SystemCardControl::Code);
                let beside_w = inner - inset * 2.0 - button_w - dp("space.s");
                let beside = copy && natural <= beside_w;
                let measure = if beside {
                    beside_w
                } else {
                    inner - inset * 2.0
                }
                .max(f32::EPSILON);
                let fit = (measure / natural.max(f32::EPSILON)).min(1.0);
                code.size *= fit;
                code.line *= fit;
                let below = if copy && !beside {
                    button_h + dp("space.s")
                } else {
                    0.0
                };
                let well_height = code.line + inset * 2.0 + below;
                let well = PanelRect {
                    x: padding,
                    y,
                    w: inner,
                    h: well_height,
                };
                shapes.push(PanelShape {
                    rect: well,
                    radius: dp("shape.l"),
                    fill: color(tokens, "color.surface.container"),
                    border: None,
                    clip: None,
                });
                if grouped {
                    let mut x = padding + inset + (measure - natural * fit) / 2.0;
                    for (i, (digit, advance)) in digits.chars().zip(advances).enumerate() {
                        let w = (advance + tracking) * fit;
                        texts.push(code.item(
                            &digit.to_string(),
                            PanelRect {
                                x,
                                y: y + inset,
                                w,
                                h: code.line,
                            },
                            primary,
                            TextAlign::Start,
                        ));
                        x += w + if i == 2 {
                            (group_space + tracking) * fit
                        } else {
                            0.0
                        };
                    }
                } else {
                    texts.push(code.item(
                        digits,
                        PanelRect {
                            x: padding + inset,
                            y: y + inset,
                            w: measure,
                            h: code.line,
                        },
                        primary,
                        TextAlign::Center,
                    ));
                }
                if copy {
                    let at_y = if beside {
                        y + (well_height - button_h) / 2.0
                    } else {
                        y + inset + code.line + dp("space.s")
                    };
                    controls.push((
                        SystemCardControl::Code,
                        PanelRect {
                            x: copy_x,
                            y: at_y,
                            w: button_w,
                            h: button_h,
                        },
                    ));
                }
                y += well_height + gap;
            }
            let key_width = dp("size.system_card.metadata_key").min(inner / 2.0);
            let mut first_row = true;
            for (label, text, control) in [
                ("MCP", card.lines.get(1), Some(SystemCardControl::Mcp)),
                ("Host", card.host.as_ref(), None),
            ] {
                let Some(text) = text.filter(|t| !t.is_empty()) else {
                    continue;
                };
                if !first_row {
                    y += dp("space.system_card.row_gap");
                }
                first_row = false;
                let copy = control.filter(|c| has(*c));
                let trailing = copy.map_or(0.0, |_| button_w + dp("space.s") * 2.0);
                let vw = (inner - key_width - trailing).max(f32::EPSILON);
                let (value, text) = break_lines(fonts, value, text, vw, &address_breaks(text));
                let text_h = meta.line.max(value.height(fonts, &text, vw));
                let row_h = text_h.max(copy.map_or(0.0, |_| button_h));
                let text_y = y + (row_h - text_h) / 2.0;
                texts.push(meta.item(
                    label,
                    PanelRect {
                        x: padding,
                        y: text_y,
                        w: key_width,
                        h: text_h,
                    },
                    muted,
                    TextAlign::Start,
                ));
                texts.push(value.item(
                    &text,
                    PanelRect {
                        x: padding + key_width,
                        y: text_y,
                        w: vw,
                        h: text_h,
                    },
                    primary,
                    TextAlign::Start,
                ));
                if let Some(control) = copy {
                    controls.push((
                        control,
                        PanelRect {
                            x: copy_x,
                            y: y + (row_h - button_h) / 2.0,
                            w: button_w,
                            h: button_h,
                        },
                    ));
                }
                y += row_h;
            }
            // Caution warnings, then the muted chord hint at the foot.
            let caution = color(tokens, "color.caution");
            let warnings = card.lines.iter().skip(3).map(|text| (text, body, caution));
            for (text, role, tint) in warnings.chain(card.hint.iter().map(|h| (h, meta, muted))) {
                y += gap;
                let (role, text) = break_lines(fonts, role, text, inner, &space_breaks(text));
                let height = role.height(fonts, &text, inner);
                texts.push(role.item(
                    &text,
                    PanelRect {
                        x: padding,
                        y,
                        w: inner,
                        h: height,
                    },
                    tint,
                    TextAlign::Start,
                ));
                y += height;
            }
        }
        SystemCardKind::Toast => {
            for line in &card.lines {
                y += dp("space.xs");
                y += push(line, body, muted, padding, y, inner, TextAlign::Start);
            }
        }
    }
    let pair = |fg: &str, bg: &str| {
        let (f, b) = (color(tokens, fg), color(tokens, bg));
        let hover = number(tokens, "state.hover.opacity").clamp(0.0, 1.0);
        if super::notification_style::steady_contrast(f, b, primary, hover) >= 4.5 {
            (f, b)
        } else {
            (
                canonical_color(fg).unwrap_or(f),
                canonical_color(bg).unwrap_or(b),
            )
        }
    };
    let mut pill = |rect, radius, fill, border| {
        shapes.push(PanelShape {
            rect,
            radius,
            fill,
            border,
            clip: None,
        });
    };
    for (control, rect) in &controls {
        let Some(state) = card.controls.iter().find(|c| c.control == *control) else {
            continue;
        };
        let (text, role, tint) = match (control, state.copied) {
            (SystemCardControl::Close, _) => (super::token_colors::TILE_CLOSE_GLYPH, title, muted),
            (_, Some(false)) => {
                let (fg, bg) = pair("color.on_error.container", "color.error.container");
                let b = Some((dp("stroke.border.width"), color(tokens, "color.error")));
                pill(*rect, dp("shape.s"), bg, b);
                ("Copy failed", label, fg)
            }
            (_, copied) => {
                let (fg, bg) = pair("color.on_primary.container", "color.primary.container");
                let b = Some((dp("stroke.border.width"), color(tokens, "color.primary")));
                pill(*rect, dp("shape.s"), bg, b);
                (COPY_LABELS[copied.is_some() as usize], label, fg)
            }
        };
        if state.hovered || state.pressed {
            let layer = ["state.hover.opacity", "state.pressed.opacity"][state.pressed as usize];
            let mut fill = primary;
            fill.a *= number(tokens, layer).clamp(0.0, 1.0);
            pill(*rect, dp("shape.s"), fill, None);
        }
        let at = PanelRect {
            y: rect.y + (rect.h - role.line) / 2.0,
            h: role.line,
            ..*rect
        };
        texts.push(role.item(text, at, tint, TextAlign::Center));
    }
    let height = y + padding;
    let fit = ((h - margin * 2.0).max(f32::EPSILON) / height.max(f32::EPSILON)).min(1.0);
    let x = (w - width * fit) / 2.0;
    let top = match card.kind {
        SystemCardKind::Pairing => (h - height * fit) / 2.0,
        SystemCardKind::Toast => (h - height * fit - dp("space.xxl").min(margin * 2.0)).max(0.0),
    };
    let mut fill = color(tokens, "color.surface.container.highest");
    fill.a *= number(tokens, "opacity.system_card").clamp(0.0, 1.0);
    shapes.insert(
        0,
        PanelShape {
            rect: PanelRect {
                x: 0.0,
                y: 0.0,
                w: width,
                h: height,
            },
            radius: dp("shape.xl"),
            fill,
            border: Some((
                dp("stroke.border.width"),
                color(tokens, "color.outline.variant"),
            )),
            clip: None,
        },
    );
    let place = |r: PanelRect| PanelRect {
        x: x + r.x * fit,
        y: top + r.y * fit,
        w: r.w * fit,
        h: r.h * fit,
    };
    for shape in &mut shapes {
        shape.rect = place(shape.rect);
        shape.radius *= fit;
        if let Some((stroke, _)) = &mut shape.border {
            *stroke *= fit;
        }
    }
    for item in &mut texts {
        item.pixel_x = x + item.pixel_x * fit;
        item.pixel_y = top + item.pixel_y * fit;
        item.bounds_width *= fit;
        item.bounds_height *= fit;
        item.font_size_px *= fit;
        item.clip_pixel_x = item.pixel_x;
        item.clip_pixel_y = item.pixel_y;
        item.clip_bounds_width = item.bounds_width;
        item.clip_bounds_height = item.bounds_height;
    }
    let geometry = (card.kind == SystemCardKind::Pairing).then(|| SystemCardGeometry {
        card: shapes[0].rect,
        controls: controls.into_iter().map(|(c, r)| (c, place(r))).collect(),
    });
    SystemCardLayout {
        shapes,
        texts,
        geometry,
    }
}

/// [`Compositor::system_card_geometry`] without a compositor, measured with
/// the bundled fonts (GPU-free input tests).
pub fn estimate_system_card_geometry(
    tokens: &HashMap<String, String>,
    card: &SystemCardModel,
    w: f32,
    h: f32,
) -> Option<SystemCardGeometry> {
    let fonts = &mut crate::fonts::bundled_font_system();
    system_card_layout(tokens, card, w, h, fonts).geometry
}

impl Compositor {
    /// Mirror the runtime's current card and invalidate only on a real change.
    pub fn set_system_card(&mut self, card: Option<SystemCardModel>) -> bool {
        if self.system_card == card {
            return false;
        }
        self.system_card = card;
        self.system_card_layout = None;
        true
    }
    pub fn set_debug_zone_tints(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.debug_zone_tints, on) != on
    }
    pub(super) fn ensure_system_card_layout(
        &mut self,
        sw: f32,
        sh: f32,
    ) -> Option<&SystemCardLayout> {
        let card = self.system_card.as_ref()?;
        let key = (sw.to_bits(), sh.to_bits());
        if self
            .system_card_layout
            .as_ref()
            .is_none_or(|(old, _)| *old != key)
        {
            let fonts = self.text_rasterizer.as_mut()?.font_system_mut();
            let layout = system_card_layout(&self.token_map, card, sw, sh, fonts);
            self.system_card_layout = Some((key, layout));
        }
        self.system_card_layout.as_ref().map(|(_, layout)| layout)
    }
    /// The pairing card's drawn geometry, for pointer input. `None` for a
    /// toast, and while the open panel's final pass replaces the card on the
    /// primary display: a hidden card captures nothing.
    pub fn system_card_geometry(&mut self, sw: f32, sh: f32) -> Option<SystemCardGeometry> {
        if self.control_panel_open() && self.control_panel_secondary().is_none() {
            return None;
        }
        self.ensure_system_card_layout(sw, sh)?.geometry.clone()
    }
    pub(super) fn system_card_shapes(&mut self, sw: f32, sh: f32) -> Vec<PanelShape> {
        self.ensure_system_card_layout(sw, sh)
            .map(|layout| layout.shapes.clone())
            .unwrap_or_default()
    }
    pub(super) fn system_card_text_items(&mut self, sw: f32, sh: f32) -> Vec<TextItem> {
        self.ensure_system_card_layout(sw, sh)
            .map(|layout| layout.texts.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::SystemCardControl as Control;
    use super::*;
    fn pairing() -> SystemCardModel {
        SystemCardModel {
            kind: SystemCardKind::Pairing,
            title: "Connect an agent".into(),
            lines: [
                "482913",
                "http://192.0.2.10:9090/mcp",
                "valid for 5 minutes",
            ]
            .map(Into::into)
            .into(),
            host: Some("hud-example".into()),
            hint: Some("Ctrl+Shift+F10: Connect an agent from the keyboard".into()),
            controls: [Control::Code, Control::Mcp, Control::Close]
                .map(idle)
                .into(),
        }
    }
    fn idle(control: Control) -> SystemCardControlState {
        SystemCardControlState {
            control,
            hovered: false,
            pressed: false,
            copied: None,
        }
    }
    fn themed(theme: &str) -> HashMap<String, String> {
        tze_hud_config::themes::resolve_config_tokens(&HashMap::from([(
            "theme".into(),
            theme.into(),
        )]))
    }
    fn layout(
        tokens: &HashMap<String, String>,
        card: &SystemCardModel,
        w: f32,
        h: f32,
    ) -> SystemCardLayout {
        system_card_layout(tokens, card, w, h, &mut crate::fonts::bundled_font_system())
    }
    #[test]
    fn system_card_pairing_layout_is_centred_with_code_line() {
        let layout = layout(&HashMap::new(), &pairing(), 1920.0, 1080.0);
        let bg = layout.shapes[0].rect;
        assert!(
            bg.w == 440.0
                && bg.x + bg.w / 2.0 == 960.0
                && (bg.y + bg.h / 2.0 - 540.0).abs() < 0.01
                && layout.shapes.len() == 4
                && layout.shapes[0].radius == 28.0
                && layout.shapes[0].border.unwrap().0 == 1.0
        );
        let digits: Vec<_> = layout
            .texts
            .iter()
            .filter(|t| t.text.len() == 1 && t.text.bytes().all(|c| c.is_ascii_digit()))
            .collect();
        let code = digits[0];
        assert!(
            digits.iter().map(|t| &*t.text).collect::<String>() == "482913"
                && digits[3].pixel_x - digits[2].pixel_x > digits[1].pixel_x - digits[0].pixel_x
                && code.font_size_px == 40.0
                && code.font_family == FontFamily::SystemMonospace
                && code.line_height_multiplier == 48.0 / 40.0
                && code.font_weight == 500
                && layout.texts.iter().all(|t| {
                    t.pixel_x >= bg.x
                        && t.pixel_x + t.bounds_width <= bg.x + bg.w + 0.01
                        && t.pixel_y >= bg.y
                        && t.pixel_y + t.bounds_height <= bg.y + bg.h + 0.01
                })
        );
    }
    fn painted_rows(fonts: &mut FontSystem, item: &TextItem) -> Vec<String> {
        let role = TypeRole {
            size: item.font_size_px,
            line: item.font_size_px * item.line_height_multiplier,
            weight: item.font_weight,
            family: item.font_family,
        };
        role.shape_buffer(
            fonts,
            &item.text,
            item.bounds_width,
            Some(item.bounds_height),
        )
        .layout_runs()
        .filter_map(|r| {
            Some(
                r.text[r.glyphs.first()?.start..r.glyphs.last()?.end]
                    .trim_end()
                    .to_owned(),
            )
        })
        .collect()
    }
    #[test]
    fn system_card_breaks_addresses_and_flags_only_between_tokens() {
        const URL: &str = "http://[fd7a:115c:a1e0:ab12:4843:cd96:6258:b57d]:9090/mcp";
        let warning = "Windows Firewall blocks remote agents: run tze_hud.exe \
                       --allow-remote with the same --mcp-port/--grpc-port overrides as the HUD";
        let mut fonts = crate::fonts::bundled_font_system();
        for theme in ["tonal-glass", "classic", "blueprint"] {
            let tokens = themed(theme);
            let mut card = pairing();
            card.lines[1] = URL.into();
            card.lines.push(warning.into());
            for (w, h) in [(1920.0, 1080.0), (1280.0, 720.0), (360.0, 300.0)] {
                let result = system_card_layout(&tokens, &card, w, h, &mut fonts);
                let mut rows_of = |p: &str| {
                    let t = result.texts.iter().find(|t| t.text.starts_with(p)).unwrap();
                    painted_rows(&mut fonts, t)
                };
                let url_rows = rows_of("http://");
                assert_eq!(url_rows.concat(), URL, "{theme} {w}x{h}: {url_rows:?}");
                assert!(
                    url_rows
                        .iter()
                        .any(|r| r.contains("[fd7a:115c:a1e0:ab12:4843:cd96:6258:b57d]"))
                        && url_rows.iter().any(|r| r.contains(":9090"))
                );
                let warning_rows = rows_of("Windows Firewall");
                assert_eq!(warning_rows.join(" "), warning, "{theme} {w}x{h}");
                for flag in ["--allow-remote", "--mcp-port/--grpc-port", "tze_hud.exe"] {
                    assert!(
                        warning_rows.iter().any(|r| r.contains(flag)),
                        "{theme}: {flag}"
                    );
                }
            }
        }
    }
    #[test]
    fn address_breaks_keep_host_and_port_whole() {
        fn segs(text: &str) -> Vec<&str> {
            let mut b = vec![0];
            b.extend(address_breaks(text));
            b.push(text.len());
            b.windows(2).map(|w| &text[w[0]..w[1]]).collect()
        }
        assert_eq!(
            segs("http://[fd7a:115c::b57d]:9090/mcp"),
            ["http://", "[fd7a:115c::b57d]", ":9090/", "mcp"]
        );
        assert_eq!(
            segs("http://hud.example.test:9090/mcp"),
            ["http://", "hud.example.test", ":9090/", "mcp"]
        );
        assert_eq!(segs("hud-example"), ["hud-example"]);
        assert_eq!(space_breaks("run  --allow-remote now"), [5, 20]);
    }
    #[test]
    fn system_card_toast_anchors_bottom_centre() {
        let toast = SystemCardModel {
            kind: SystemCardKind::Toast,
            title: "Updated to dev-abc1234".into(),
            lines: vec!["Restart complete".into()],
            ..Default::default()
        };
        let l = layout(&HashMap::new(), &toast, 1920.0, 1080.0);
        let bg = l.shapes[0].rect;
        assert!(
            bg.x + bg.w / 2.0 == 960.0
                && bg.y + bg.h == 1080.0 - 32.0
                && l.shapes.len() == 1
                && l.texts.len() == 2
                && l.shapes[0].border.is_some()
                && l.geometry.is_none()
        );
    }
    #[test]
    fn system_card_text_items_follow_tokens() {
        for theme in ["tonal-glass", "classic", "blueprint"] {
            for (monitor, ui, scale) in [(1.0, 1.0, 1.0), (1.5, 1.0, 1.5), (1.5, 1.25, 1.875)] {
                let mut tokens = themed(theme);
                tokens.insert("ui.scale".into(), ui.to_string());
                tze_hud_config::tokens::set_px_scale(&mut tokens, monitor);
                let card = pairing();
                let result = layout(&tokens, &card, 3840.0, 2160.0);
                let bg = &result.shapes[0];
                let code = result.texts.iter().find(|t| &*t.text == "4").unwrap();
                assert!(
                    (bg.rect.w - 440.0 * scale).abs() < 0.01
                        && bg.fill.a == number(&tokens, "opacity.system_card")
                        && (code.font_size_px - number(&tokens, "type.code.display.size") * scale)
                            .abs()
                            < 0.01
                );
                let mut warned = card.clone();
                warned.lines[1] = "http://example.test/".repeat(30);
                warned.lines.push(
                    "Windows Firewall blocks remote agents: run the local allow-remote command. "
                        .repeat(8),
                );
                let small = layout(&tokens, &warned, 320.0, 240.0);
                let b = small.shapes[0].rect;
                assert!(b.x >= 0.0 && b.y >= 0.0 && b.x + b.w <= 320.01 && b.y + b.h <= 240.01);
                let controls = small.geometry.unwrap().controls;
                let rects = small
                    .texts
                    .iter()
                    .map(|t| PanelRect::new(t.pixel_x, t.pixel_y, t.bounds_width, t.bounds_height));
                assert!(rects.chain(controls.iter().map(|(_, r)| *r)).all(|r| {
                    r.x >= b.x
                        && r.y >= b.y
                        && r.x + r.w <= b.x + b.w + 0.01
                        && r.y + r.h <= b.y + b.h + 0.01
                }));
                let digits: Vec<_> = small.texts.iter().filter(|t| t.text.len() == 1).collect();
                let copy = controls[1].1;
                assert!(digits.iter().all(|d| d.pixel_y == digits[0].pixel_y
                    && (d.pixel_x + d.bounds_width <= copy.x
                        || d.pixel_y + d.bounds_height <= copy.y)));
                let warning = small
                    .texts
                    .iter()
                    .find(|t| t.text.starts_with("Windows"))
                    .unwrap();
                assert_eq!(
                    warning.color,
                    crate::text::rgba_to_srgb_u8(color(&tokens, "color.caution"))
                );
            }
        }
        let tokens = HashMap::from([
            ("size.system_card.width".into(), "600".into()),
            ("type.code.display.size".into(), "64".into()),
            ("color.surface.container.highest".into(), "#FF0000".into()),
            ("color.on_surface".into(), "#00FF00".into()),
        ]);
        let r = layout(&tokens, &pairing(), 1920.0, 1080.0);
        assert!(
            r.shapes[0].rect.w == 600.0
                && r.shapes[0].fill.r == 1.0
                && r.texts.iter().any(|t| &*t.text == "4"
                    && t.font_size_px == 64.0
                    && t.color[..3] == [0, 255, 0])
        );
    }
    /// PC-1/2/6/13: under every theme each control's hit rect is the rect it
    /// draws in, at least an action button tall; hover and press fill exactly
    /// that rect with a token state layer; feedback swaps only the label; the
    /// unbound fallback has no MCP Copy; the hint line follows the model.
    #[test]
    fn copy_controls_layout_matches_hit_rects_under_three_themes() {
        let inside = |t: &TextItem, r: &PanelRect| {
            t.pixel_x >= r.x - 0.01
                && t.pixel_x + t.bounds_width <= r.x + r.w + 0.01
                && t.pixel_y >= r.y - 0.01
                && t.pixel_y + t.bounds_height <= r.y + r.h + 0.01
        };
        let order = |g: &SystemCardGeometry| g.controls.iter().map(|(c, _)| *c).collect::<Vec<_>>();
        for theme in ["tonal-glass", "classic", "blueprint"] {
            let tokens = themed(theme);
            let idle_layout = layout(&tokens, &pairing(), 1920.0, 1080.0);
            let geometry = idle_layout.geometry.clone().unwrap();
            assert_eq!(
                order(&geometry),
                [Control::Close, Control::Code, Control::Mcp]
            );
            let title = idle_layout
                .texts
                .iter()
                .find(|t| &*t.text == "Connect an agent")
                .unwrap();
            assert!(title.pixel_x + title.bounds_width <= geometry.controls[0].1.x);
            for (control, rect) in &geometry.controls {
                assert!(
                    rect.h >= number(&tokens, "space.xxl"),
                    "{theme} {control:?}"
                );
                let labels: Vec<_> = idle_layout
                    .texts
                    .iter()
                    .filter(|t| inside(t, rect))
                    .collect();
                let want = if *control == Control::Close {
                    "\u{d7}"
                } else {
                    "Copy"
                };
                assert_eq!(labels.iter().map(|t| &*t.text).collect::<Vec<_>>(), [want]);
                if *control != Control::Close {
                    let pill = idle_layout
                        .shapes
                        .iter()
                        .find(|s| s.rect == *rect)
                        .expect("pill");
                    // The themed pair when it holds 4.5:1 at rest and under
                    // one hover layer; else the canonical pair (Blueprint's
                    // white on blue3 is 4.72:1 at rest, 4.15:1 hovered).
                    let steady = |fg| {
                        super::notification_style::steady_contrast(
                            fg,
                            pill.fill,
                            color(&tokens, "color.on_surface"),
                            number(&tokens, "state.hover.opacity"),
                        )
                    };
                    let fg = if theme == "blueprint" {
                        canonical_color("color.on_primary.container").unwrap()
                    } else {
                        color(&tokens, "color.on_primary.container")
                    };
                    assert!(steady(fg) >= 4.5 && pill.border.is_some(), "{theme}");
                    assert_eq!(labels[0].color, crate::text::rgba_to_srgb_u8(fg));
                }
                for (hovered, pressed, layer) in [
                    (true, false, "state.hover.opacity"),
                    (true, true, "state.pressed.opacity"),
                ] {
                    let mut card = pairing();
                    let st = card
                        .controls
                        .iter_mut()
                        .find(|c| c.control == *control)
                        .unwrap();
                    *st = SystemCardControlState {
                        hovered,
                        pressed,
                        ..idle(*control)
                    };
                    let lit = layout(&tokens, &card, 1920.0, 1080.0);
                    let fill = lit.shapes.iter().rev().find(|s| s.rect == *rect).unwrap();
                    assert_eq!(lit.geometry.as_ref(), Some(&geometry));
                    assert_eq!(
                        (fill.rect, lit.shapes.len()),
                        (*rect, idle_layout.shapes.len() + 1)
                    );
                    assert_eq!(
                        fill.fill.a,
                        number(&tokens, layer) * color(&tokens, "color.on_surface").a
                    );
                }
            }
            for (copied, label, f_k, b_k) in [
                (
                    true,
                    "Copied",
                    "color.on_primary.container",
                    "color.primary.container",
                ),
                (
                    false,
                    "Copy failed",
                    "color.on_error.container",
                    "color.error.container",
                ),
            ] {
                let mut card = pairing();
                card.controls[0].copied = Some(copied);
                let shown = layout(&tokens, &card, 1920.0, 1080.0);
                let copy = geometry.controls[1].1;
                let text = shown.texts.iter().find(|t| inside(t, &copy)).unwrap();
                let pill = shown.shapes.iter().find(|s| s.rect == copy).unwrap();
                // The themed pair unless it drops below 4.5:1 at rest or
                // hovered; then the canonical pair, which holds in both.
                let steady = |fg, bg| {
                    super::notification_style::steady_contrast(
                        fg,
                        bg,
                        color(&tokens, "color.on_surface"),
                        number(&tokens, "state.hover.opacity"),
                    )
                };
                let (mut fg, mut bg) = (color(&tokens, f_k), color(&tokens, b_k));
                if steady(fg, bg) < 4.5 {
                    (fg, bg) = (canonical_color(f_k).unwrap(), canonical_color(b_k).unwrap());
                }
                assert_eq!(shown.geometry.as_ref(), Some(&geometry));
                assert_eq!(
                    (&*text.text, text.color, pill.fill),
                    (label, crate::text::rgba_to_srgb_u8(fg), bg)
                );
                assert!(steady(fg, bg) >= 4.5, "{theme} {label}");
            }
            let mut unbound = pairing();
            unbound.lines[1] = "this machine, port 9090".into();
            unbound.controls.retain(|c| c.control != Control::Mcp);
            unbound.hint = None;
            let bare = layout(&tokens, &unbound, 1920.0, 1080.0);
            let has_hint =
                |l: &SystemCardLayout| l.texts.iter().any(|t| t.text.starts_with("Ctrl+Shift+F10"));
            assert_eq!(
                order(&bare.geometry.clone().unwrap()),
                [Control::Close, Control::Code]
            );
            assert!(has_hint(&idle_layout) && !has_hint(&bare));
        }
    }
}
