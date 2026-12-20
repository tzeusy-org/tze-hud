//! HUD control panel chrome.
//!
//! The panel is runtime chrome like the system card: the runtime pushes a
//! platform-neutral [`ControlPanelModel`] through
//! [`Compositor::set_control_panel`]. It never enters the scene graph, so no
//! agent surface can observe it (docs/invariants.md §3), and `/admin/screenshot`
//! leaves it out. The final chrome pass draws it on its chosen display;
//! the system card belongs to the primary.
//!
//! Every size, color and font comes from the theme's role tokens (`color.*`,
//! `shape.*`, `space.*`, `type.*`, `state.*`, `focus.*`) plus the
//! `control_panel.*` tokens, so a new theme restyles the panel with no code
//! change. Missing tokens take their canonical defaults from `tze_hud_config`.
//! Resolved sizes are clamped to a legible range, and text colors that an
//! override made unreadable on the panel surfaces they are drawn on (contrast
//! below 4.5:1) fall back to the canonical colors. Colors drawn as fills or
//! accents (primary, success, outlines) are not contrast-checked.
//!
//! Layout is a pure function of (style, model, surface size, text measurer).
//! Besides draw commands it yields the [`ControlPanelGeometry`] the runtime
//! uses for pointer hits, wheel scrolling and scroll-into-view, so what is
//! clicked is always what was drawn.

use std::collections::HashMap;

use tze_hud_scene::types::{FontFamily, RenderingPolicy, TextAlign, TextOverflow};

use super::safe_mode_overlay::OverlayRect;
use super::token_colors::{parse_hex_color, resolve_token_color};
use super::*;
use crate::pipeline::{RoundedRectBorder, RoundedRectClip};

// ─── Model (pushed by the runtime) ───────────────────────────────────────────

/// Everything the panel shows. Built by the runtime's control-panel model;
/// the compositor only lays it out and draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlPanelModel {
    /// Search text typed so far (empty: the sections show).
    pub query: String,
    /// The search caret and selection (UTF-8 byte offsets into `query`),
    /// while typing goes to the search.
    pub search_caret: Option<PanelCaret>,
    /// Shown in the search field while `query` is empty.
    pub placeholder: String,
    /// A short notice in the search field, e.g. that Windows refused focus.
    pub notice: Option<String>,
    /// Quick-action tiles, left to right.
    pub tiles: Vec<PanelItem>,
    /// Section jump chips, left to right.
    pub chips: Vec<PanelChip>,
    /// One-line summary beside the chips.
    pub state_line: String,
    pub body: PanelBody,
    /// Footer key hints, left to right.
    pub hints: Vec<String>,
    /// Footer hint at the right edge (how to close).
    pub hint_end: String,
    pub focus: PanelFocus,
    pub hover: Option<PanelHitTarget>,
    /// Body scroll offset in px; the layout clamps it to the content.
    pub scroll_px: f32,
}

/// What the scrolling body shows.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelBody {
    /// Section cards flowing into as many columns as fit.
    Sections(Vec<PanelSection>),
    /// One ranked list of search matches across all sections.
    Results {
        title: String,
        items: Vec<PanelItem>,
    },
    /// Nothing to list (e.g. no search match): one explanatory line.
    Empty(String),
    /// One full-width card: a monospace text block beside a column of rows
    /// (e.g. Connect an agent: the setup prompt, its code and actions).
    Connect(PanelConnect),
}

/// A card with a text block to copy and the rows that act on it.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelConnect {
    pub title: String,
    /// One line beside the title.
    pub subtitle: String,
    /// The text block, one entry per line, drawn monospace.
    pub block: Vec<String>,
    /// Rows beside the block (fields, facts, actions), top to bottom.
    pub items: Vec<PanelItem>,
    /// A line under the rows (e.g. what the last action did).
    pub status: Option<(String, PanelTone)>,
    /// Warnings shown under the card.
    pub banners: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelSection {
    pub id: String,
    pub title: String,
    /// Jump accelerator shown in the card header (e.g. `Alt+1`).
    pub key: Option<String>,
    pub items: Vec<PanelItem>,
}

/// One setting or action, drawn as a row in a section or as a quick tile.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelItem {
    /// Stable id, unique across the panel (`<section>.<row>`).
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
    pub detail_tone: PanelTone,
    /// Section name, shown beside search results.
    pub context: Option<String>,
    pub control: PanelControl,
    pub badge: Option<PanelBadge>,
    /// Accelerator hint (e.g. `Alt+H`).
    pub shortcut: Option<String>,
    /// `Caution` marks a suppressing state (agents paused, content hidden);
    /// `Danger` a destructive action or a pending confirmation.
    pub emphasis: PanelTone,
    /// A status dot before the label: `Success` filled (e.g. connected),
    /// `Muted` an outline (offline). `None`: no dot.
    pub status: Option<PanelTone>,
    /// The value differs from its default: a `Reset` link before the badge
    /// and control puts it back (rows only, not tiles).
    pub reset: bool,
    /// Sub-row under an expanded disclosure, visually indented.
    pub indent: bool,
    /// Muted placeholder drawn inside an empty unfocused field.
    pub placeholder: Option<String>,
}

/// The control drawn at the right of an item.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelControl {
    /// Label (and detail) only.
    None,
    /// An editable value shown as text.
    Value {
        text: String,
        mono: bool,
    },
    /// A single-line local editor. Offsets are UTF-8 byte boundaries.
    Field {
        text: String,
        caret: Option<PanelCaret>,
    },
    /// A value the panel cannot change here (set elsewhere, or a fact).
    ReadOnly {
        text: String,
        mono: bool,
    },
    Toggle(bool),
    /// One of several options, cycled with Left/Right: `‹ text ›`.
    Choice(String),
    /// A numeric value with − and + buttons.
    Stepper(String),
    /// The whole item is a button (label drawn in the action color).
    Action,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelCaret {
    pub cursor: usize,
    pub anchor: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelTone {
    #[default]
    Normal,
    Muted,
    Success,
    Caution,
    Danger,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelBadge {
    pub text: String,
    pub tone: PanelTone,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelChip {
    pub title: String,
    pub key: String,
}

/// Where keyboard focus is.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PanelFocus {
    #[default]
    Search,
    Tile(usize),
    /// A row, by item id (in sections or results).
    Row(String),
}

/// Which part of an item a point is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelPart {
    Body,
    /// The − button of a stepper, or the ‹ of a choice.
    Decrement,
    /// The + button of a stepper, or the › of a choice.
    Increment,
    /// The `Reset` link of a changed row.
    Reset,
}

/// What a pointer position on the panel addresses.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelHitTarget {
    Search,
    Chip(usize),
    Tile(usize, PanelPart),
    Row(String, PanelPart),
    /// Inside the panel but over nothing interactive.
    Panel,
}

// ─── Geometry (handed back to the runtime) ───────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PanelRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PanelRect {
    pub(crate) fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    fn intersect(&self, other: &PanelRect) -> Option<PanelRect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        (x1 > x0 && y1 > y0).then_some(PanelRect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelHit {
    pub target: PanelHitTarget,
    pub rect: PanelRect,
}

/// A row or section's vertical extent in body content coordinates (before
/// scrolling).
#[derive(Clone, Debug, PartialEq)]
pub struct PanelSpan {
    pub id: String,
    pub top: f32,
    pub bottom: f32,
}

/// Where things were drawn, for pointer input and scrolling.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlPanelGeometry {
    /// The panel surface. Points inside it belong to the panel; points
    /// outside it pass through to the desktop.
    pub panel: PanelRect,
    /// Interactive regions, most specific first.
    pub hits: Vec<PanelHit>,
    pub viewport_height: f32,
    pub max_scroll: f32,
    pub rows: Vec<PanelSpan>,
    pub sections: Vec<PanelSpan>,
}

impl ControlPanelGeometry {
    /// The most specific target at `(x, y)`, or `None` outside the panel.
    pub fn hit(&self, x: f32, y: f32) -> Option<PanelHitTarget> {
        if !self.panel.contains(x, y) {
            return None;
        }
        Some(
            self.hits
                .iter()
                .find(|h| h.rect.contains(x, y))
                .map_or(PanelHitTarget::Panel, |h| h.target.clone()),
        )
    }

    /// The scroll offset that keeps `span` fully visible, starting from
    /// `scroll` and moving as little as possible.
    pub fn reveal(&self, span: &PanelSpan, scroll: f32) -> f32 {
        let top = span.top;
        let bottom = span.bottom;
        let scroll = if top < scroll {
            top
        } else if bottom > scroll + self.viewport_height {
            bottom - self.viewport_height
        } else {
            scroll
        };
        scroll.clamp(0.0, self.max_scroll)
    }
}

// ─── Style (resolved from tokens) ────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
struct TypeStyle {
    size: f32,
    line: f32,
    weight: u16,
}

/// Every token-derived value the layout uses, already scaled and clamped.
#[derive(Clone, Debug, PartialEq)]
struct PanelStyle {
    scrim: Rgba,
    surface: Rgba,
    card: Rgba,
    field: Rgba,
    on_surface: Rgba,
    on_surface_variant: Rgba,
    outline: Rgba,
    outline_variant: Rgba,
    primary: Rgba,
    primary_container: Rgba,
    on_primary_container: Rgba,
    success: Rgba,
    caution: Rgba,
    caution_container: Rgba,
    on_caution_container: Rgba,
    caution_outline: Rgba,
    error: Rgba,
    error_container: Rgba,
    on_error_container: Rgba,
    hover_alpha: f32,
    border_width: f32,
    ring: f32,
    scale: f32,
    shape_panel: f32,
    shape_card: f32,
    shape_row: f32,
    space_xs: f32,
    space_s: f32,
    space_m: f32,
    space_l: f32,
    space_xl: f32,
    inset: f32,
    column_min: f32,
    search: TypeStyle,
    title: TypeStyle,
    body: TypeStyle,
    label: TypeStyle,
    label_s: TypeStyle,
    readout: TypeStyle,
}

/// Legible range of px per dp for the panel: `ui.scale` × the monitor's
/// scale, kept readable and on screen.
const SCALE_RANGE: (f32, f32) = (0.75, 3.0);
/// WCAG AA for body text; a pair below it falls back to the defaults.
pub(super) const MIN_TEXT_CONTRAST: f32 = 4.5;

fn luminance(c: Rgba) -> f32 {
    0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
}

pub(super) fn contrast(a: Rgba, b: Rgba) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

fn with_alpha(c: Rgba, a: f32) -> Rgba {
    Rgba::new(c.r, c.g, c.b, a.clamp(0.0, 1.0))
}

impl PanelStyle {
    fn resolve(tokens: &HashMap<String, String>, scale: f32) -> Self {
        let scale = if scale.is_finite() {
            scale.clamp(SCALE_RANGE.0, SCALE_RANGE.1)
        } else {
            1.0
        };
        // Every default is the canonical token's (`tze_hud_config` owns them),
        // so the panel and the token table cannot drift apart.
        let default = |key: &str| {
            tze_hud_config::tokens::CANONICAL_TOKENS
                .iter()
                .find(|t| t.key == key)
                .map(|t| t.default_value)
        };
        let default_color = |key: &str| {
            default(key)
                .and_then(parse_hex_color)
                .unwrap_or(Rgba::WHITE)
        };
        let color =
            |key: &str| resolve_token_color(tokens, key).unwrap_or_else(|| default_color(key));
        let parse = |v: &str| {
            v.trim()
                .trim_end_matches("px")
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
        };
        let num = |key: &str, min: f32, max: f32| {
            tokens
                .get(key)
                .and_then(|v| parse(v))
                .or_else(|| default(key).and_then(parse))
                .unwrap_or(min)
                .clamp(min, max)
        };
        let px = |key: &str, max: f32| num(key, 0.0, max) * scale;
        let ty = |name: &str, min_size: f32| {
            let size = num(&format!("type.{name}.size"), min_size, 48.0);
            let line = num(&format!("type.{name}.line_height"), size, size * 2.0);
            TypeStyle {
                size: size * scale,
                line: line * scale,
                weight: num(&format!("type.{name}.weight"), 100.0, 900.0) as u16,
            }
        };

        // Every text color must stay readable on every panel surface it is
        // drawn on, whatever a theme or override says; otherwise the whole
        // neutral set falls back to the canonical pairs. Status text falls
        // back per pair.
        let neutral = |pick: &dyn Fn(&str) -> Rgba| {
            (
                [
                    pick("color.surface.container.high"),
                    pick("color.surface.container"),
                    pick("color.surface.container.low"),
                ],
                [pick("color.on_surface"), pick("color.on_surface.variant")],
            )
        };
        let readable = |texts: &[Rgba], surfaces: &[Rgba]| {
            texts.iter().all(|t| {
                surfaces
                    .iter()
                    .all(|s| contrast(*t, *s) >= MIN_TEXT_CONTRAST)
            })
        };
        let (mut surfaces, mut texts) = neutral(&color);
        if !readable(&texts, &surfaces) {
            (surfaces, texts) = neutral(&default_color);
        }
        let pair = |text: &str, fill: &str| {
            let (t, f) = (color(text), color(fill));
            if readable(&[t], &[f]) {
                (t, f)
            } else {
                (default_color(text), default_color(fill))
            }
        };
        let (on_primary_container, primary_container) =
            pair("color.on_primary.container", "color.primary.container");
        let (on_caution_container, caution_container) =
            pair("color.on_caution.container", "color.caution.container");
        let (on_error_container, error_container) =
            pair("color.on_error.container", "color.error.container");
        let scrim_alpha = num("opacity.scrim", 0.0, 0.9);

        Self {
            scrim: with_alpha(color("color.surface"), scrim_alpha),
            // The panel itself is opaque so content behind never bleeds through.
            surface: with_alpha(surfaces[0], 1.0),
            card: with_alpha(surfaces[1], 1.0),
            field: with_alpha(surfaces[2], 1.0),
            on_surface: texts[0],
            on_surface_variant: texts[1],
            outline: color("color.outline"),
            outline_variant: color("color.outline.variant"),
            primary: color("color.primary"),
            primary_container,
            on_primary_container,
            success: color("color.success"),
            caution: color("color.caution"),
            caution_container,
            on_caution_container,
            caution_outline: color("color.caution.outline"),
            error: color("color.error"),
            error_container,
            on_error_container,
            hover_alpha: num("state.hover.opacity", 0.0, 0.3),
            border_width: px("stroke.border.width", 4.0).max(1.0),
            ring: px("focus.ring.width", 4.0).max(1.0),
            scale,
            shape_panel: px("shape.xl", 48.0),
            shape_card: px("shape.l", 32.0),
            shape_row: px("shape.s", 16.0),
            space_xs: px("space.xs", 12.0),
            space_s: px("space.s", 16.0),
            space_m: px("space.m", 24.0),
            space_l: px("space.l", 32.0),
            space_xl: px("space.xl", 48.0),
            inset: px("control_panel.inset", 160.0),
            column_min: num("control_panel.column.min_width", 240.0, 1200.0) * scale,
            search: ty("headline.s", 14.0),
            title: ty("title.m", 12.0),
            body: ty("body.m", 12.0),
            label: ty("label.m", 11.0),
            label_s: ty("label.s", 10.0),
            readout: ty("readout", 12.0),
        }
    }

    fn row_height(&self) -> f32 {
        (self.body.line + self.label.line + self.space_m).max(48.0 * self.body.size / 14.0)
    }
}

// ─── Layout ──────────────────────────────────────────────────────────────────

/// A rounded rectangle in straight-alpha linear color, before `gpu_color`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PanelShape {
    pub(super) rect: PanelRect,
    pub(super) radius: f32,
    pub(super) fill: Rgba,
    pub(super) border: Option<(f32, Rgba)>,
    pub(super) clip: Option<PanelRect>,
}

/// Draw commands (back to front) and geometry for one panel frame.
pub(super) struct ControlPanelLayout {
    pub(super) flat: Vec<OverlayRect>,
    pub(super) shapes: Vec<PanelShape>,
    pub(super) texts: Vec<TextItem>,
    pub(super) geometry: ControlPanelGeometry,
}

/// Width of `text` at a type style; `mono` selects the monospace role.
pub(super) type Measure<'a> = dyn FnMut(&str, f32, u16, bool) -> f32 + 'a;

struct Painter<'m, 'a> {
    style: PanelStyle,
    measure: &'m mut Measure<'a>,
    shapes: Vec<PanelShape>,
    texts: Vec<TextItem>,
    hits: Vec<PanelHit>,
}

use TextAlign as Align;

/// The runtime supplies valid byte offsets; clamp malformed external models
/// before slicing so rendering cannot panic on a UTF-8 interior byte.
fn field_prefix(text: &str, byte: usize) -> &str {
    let mut end = byte.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl Painter<'_, '_> {
    fn width(&mut self, text: &str, ty: TypeStyle, mono: bool) -> f32 {
        (self.measure)(text, ty.size, ty.weight, mono).ceil()
    }

    fn shape(
        &mut self,
        rect: PanelRect,
        radius: f32,
        fill: Rgba,
        border: Option<(f32, Rgba)>,
        clip: Option<PanelRect>,
    ) {
        let clip = match clip {
            Some(c) => match rect.intersect(&c) {
                Some(visible) if visible == rect => None,
                Some(visible) => Some(visible),
                None => return,
            },
            None => None,
        };
        self.shapes.push(PanelShape {
            rect,
            radius: radius.min(rect.w / 2.0).min(rect.h / 2.0),
            fill,
            border,
            clip,
        });
    }

    /// One line of text vertically centred on `cy`, in a box `w` wide starting
    /// at `x`. Text that does not fit ends in an ellipsis.
    #[allow(clippy::too_many_arguments)]
    fn wrap_lines(&mut self, text: &str, max_w: f32, ty: TypeStyle) -> Vec<String> {
        let mut lines = Vec::new();
        let mut cur = String::new();
        for word in text.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_owned()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty() && self.width(&cand, ty, false) > max_w {
                lines.push(std::mem::replace(&mut cur, word.to_owned()));
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() || lines.is_empty() {
            lines.push(cur);
        }
        lines
    }

    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        text: &str,
        x: f32,
        cy: f32,
        w: f32,
        ty: TypeStyle,
        color: Rgba,
        mono: bool,
        align: Align,
        clip: Option<PanelRect>,
    ) {
        if text.is_empty() || w < 1.0 {
            return;
        }
        let y = cy - ty.line / 2.0;
        let rect = PanelRect {
            x,
            y,
            w,
            h: ty.line,
        };
        let Some(visible) = clip.map_or(Some(rect), |c| rect.intersect(&c)) else {
            return;
        };
        let policy = RenderingPolicy {
            font_size_px: Some(ty.size),
            font_weight: Some(ty.weight),
            font_family: Some(if mono {
                FontFamily::SystemMonospace
            } else {
                FontFamily::SystemSansSerif
            }),
            text_color: Some(color),
            text_align: Some(align),
            overflow: Some(TextOverflow::Ellipsis),
            margin_px: Some(0.0),
            ..Default::default()
        };
        let mut item = TextItem::from_zone_policy(text, x, y, w, ty.line, &policy, 1.0, 1.0);
        item.line_height_multiplier = ty.line / ty.size;
        item.clip_pixel_x = visible.x;
        item.clip_pixel_y = visible.y;
        item.clip_bounds_width = visible.w;
        item.clip_bounds_height = visible.h;
        self.texts.push(item);
    }

    fn hit(&mut self, target: PanelHitTarget, rect: PanelRect, clip: Option<PanelRect>) {
        if let Some(rect) = clip.map_or(Some(rect), |c| rect.intersect(&c)) {
            self.hits.push(PanelHit { target, rect });
        }
    }

    fn tone_color(&self, tone: PanelTone) -> Rgba {
        match tone {
            PanelTone::Normal => self.style.on_surface,
            PanelTone::Muted => self.style.on_surface_variant,
            PanelTone::Success => self.style.success,
            PanelTone::Caution => self.style.caution,
            PanelTone::Danger => self.style.error,
        }
    }

    /// Draw single-line editable text with optional selection highlight (using
    /// `on_primary_container` text over `primary_container`) and steady caret.
    #[allow(clippy::too_many_arguments)]
    fn editable_text(
        &mut self,
        text: &str,
        text_x: f32,
        text_w: f32,
        cy: f32,
        ty: TypeStyle,
        text_color: Rgba,
        mono: bool,
        caret: Option<PanelCaret>,
        clip: PanelRect,
    ) {
        let s = self.style.clone();
        let right = clip.x + clip.w;
        let sel = caret.and_then(|c| {
            let (a, b) = (c.cursor.min(c.anchor), c.cursor.max(c.anchor));
            (a != b).then(|| {
                let x0 = (text_x + self.width(field_prefix(text, a), ty, mono)).min(right);
                let x1 = (text_x + self.width(field_prefix(text, b), ty, mono)).min(right);
                (x0, x1)
            })
        });
        if let Some((x0, x1)) = sel {
            let r = PanelRect::new(x0, cy - ty.line / 2.0, (x1 - x0).max(1.0), ty.line);
            self.shape(r, 0.0, s.primary_container, None, Some(clip));
        }
        if let Some(c) = caret {
            let cx = text_x + self.width(field_prefix(text, c.cursor), ty, mono);
            let x = if mono {
                cx
            } else {
                (cx + 1.0).min((right - s.ring.max(1.0)).max(clip.x))
            };
            let r = PanelRect::new(x, cy - ty.size * 0.6, s.ring.max(1.0), ty.size * 1.2);
            self.shape(r, 0.0, s.primary, None, Some(clip));
        }
        if let Some((x0, x1)) = sel {
            let bands = [
                (clip.x, x0, text_color),
                (x0, x1, s.on_primary_container),
                (x1, right, text_color),
            ];
            for (bx0, bx1, color) in bands {
                if bx1 - bx0 >= 1.0 {
                    let band = PanelRect::new(bx0, clip.y, bx1 - bx0, clip.h);
                    if let Some(bc) = band.intersect(&clip) {
                        self.text(
                            text,
                            text_x,
                            cy,
                            text_w,
                            ty,
                            color,
                            mono,
                            Align::Start,
                            Some(bc),
                        );
                    }
                }
            }
        } else {
            self.text(
                text,
                text_x,
                cy,
                text_w,
                ty,
                text_color,
                mono,
                Align::Start,
                Some(clip),
            );
        }
    }

    fn draw(
        &mut self,
        t: &str,
        r: (f32, f32, f32),
        ty: TypeStyle,
        c: Rgba,
        a: Align,
        clip: Option<PanelRect>,
    ) {
        self.text(t, r.0, r.1, r.2, ty, c, false, a, clip);
    }

    fn draw_m(
        &mut self,
        t: &str,
        r: (f32, f32, f32),
        ty: TypeStyle,
        c: Rgba,
        a: Align,
        clip: Option<PanelRect>,
    ) {
        self.text(t, r.0, r.1, r.2, ty, c, true, a, clip);
    }

    /// A pill badge ending at `right`; returns its left edge.
    fn badge(&mut self, badge: &PanelBadge, right: f32, cy: f32, clip: Option<PanelRect>) -> f32 {
        let s = self.style.clone();
        let ty = s.label_s;
        let w = self.width(&badge.text, ty, false) + s.space_s * 2.0;
        let h = ty.line + s.space_xs;
        let rect = PanelRect::new(right - w, cy - h / 2.0, w, h);
        let (fill, border, text) = match badge.tone {
            PanelTone::Caution => (
                s.caution_container,
                s.caution_outline,
                s.on_caution_container,
            ),
            PanelTone::Danger => (s.error_container, s.error, s.on_error_container),
            tone => (
                with_alpha(s.surface, 0.0),
                s.outline_variant,
                self.tone_color(tone),
            ),
        };
        self.shape(rect, h / 2.0, fill, Some((s.border_width, border)), clip);
        self.draw(&badge.text, (rect.x, cy, w), ty, text, Align::Center, clip);
        rect.x
    }

    /// A `Reset` link ending at `right`; returns its left edge.
    fn reset_link(
        &mut self,
        right: f32,
        cy: f32,
        target: PanelHitTarget,
        hovered: bool,
        clip: Option<PanelRect>,
    ) -> f32 {
        let s = self.style.clone();
        let ty = s.label_s;
        let min_hit = 24.0 * s.scale;
        let w = (self.width("Reset", ty, false) + s.space_s * 2.0).max(min_hit);
        let h = (ty.line + s.space_xs).max(min_hit);
        let rect = PanelRect::new(right - w, cy - h / 2.0, w, h);
        if hovered {
            let tint = with_alpha(s.on_surface, s.hover_alpha);
            self.shape(rect, s.shape_row, tint, None, clip);
        }
        self.draw("Reset", (rect.x, cy, w), ty, s.primary, Align::Center, clip);
        self.hit(target, rect, clip);
        rect.x
    }

    /// A round − or + button centred on `cx`.
    #[allow(clippy::too_many_arguments)]
    fn round_button(
        &mut self,
        glyph: &str,
        cx: f32,
        cy: f32,
        d: f32,
        target: PanelHitTarget,
        hovered: bool,
        clip: Option<PanelRect>,
    ) {
        let s = self.style.clone();
        let rect = PanelRect::new(cx - d / 2.0, cy - d / 2.0, d, d);
        let a = if hovered { s.hover_alpha } else { 0.0 };
        self.shape(
            rect,
            d / 2.0,
            with_alpha(s.on_surface, a),
            Some((s.border_width, s.on_surface_variant)),
            clip,
        );
        self.draw(
            glyph,
            (rect.x, cy, d),
            s.title,
            s.on_surface,
            Align::Center,
            clip,
        );
        self.hit(target, rect, clip);
    }

    /// Draw `item`'s right-hand control ending at `right`; returns the left
    /// edge of what was drawn.
    #[allow(clippy::too_many_arguments)]
    fn control(
        &mut self,
        item: &PanelItem,
        target: &dyn Fn(PanelPart) -> PanelHitTarget,
        right: f32,
        max_width: f32,
        cy: f32,
        text_color: Rgba,
        muted: Rgba,
        hovered_part: Option<PanelPart>,
        clip: Option<PanelRect>,
    ) -> f32 {
        let s = self.style.clone();
        let min_hit = 24.0 * s.scale;
        match &item.control {
            PanelControl::None | PanelControl::Action => right,
            PanelControl::Field { text, caret } => {
                let ty = s.readout;
                let pad = s.space_s;
                let ph = (text.is_empty() && caret.is_none())
                    .then_some(item.placeholder.as_deref())
                    .flatten();
                let shown = ph.unwrap_or(text.as_str());
                let text_w = self.width(shown, ty, true) + s.ring.max(1.0);
                let w = (text_w + pad * 2.0)
                    .max(s.space_xl * 3.0)
                    .min(max_width.max(1.0));
                let rect = PanelRect::new(
                    right - w,
                    cy - (ty.line + s.space_xs) / 2.0,
                    w,
                    ty.line + s.space_xs,
                );
                let border = if caret.is_some() {
                    (s.ring, s.primary)
                } else {
                    (s.border_width, s.on_surface_variant)
                };
                self.shape(rect, s.shape_row, s.field, Some(border), clip);
                let inner =
                    PanelRect::new(rect.x + pad, rect.y, (rect.w - pad * 2.0).max(1.0), rect.h);
                let Some(inner_clip) = clip.map_or(Some(inner), |c| inner.intersect(&c)) else {
                    return rect.x;
                };
                if ph.is_some() {
                    self.draw_m(
                        shown,
                        (inner.x, cy, inner.w),
                        ty,
                        muted,
                        Align::Start,
                        Some(inner_clip),
                    );
                } else {
                    let cx = caret.map(|c| self.width(field_prefix(text, c.cursor), ty, true));
                    let scroll = cx.map_or(0.0, |x| {
                        (x + s.ring.max(1.0) - inner.w)
                            .max(0.0)
                            .min((text_w - inner.w).max(0.0))
                    });
                    self.editable_text(
                        text,
                        inner.x - scroll,
                        text_w,
                        cy,
                        ty,
                        text_color,
                        true,
                        *caret,
                        inner_clip,
                    );
                }
                rect.x
            }
            PanelControl::Value { text, mono } | PanelControl::ReadOnly { text, mono } => {
                let ty = if *mono { s.readout } else { s.body };
                let color = if matches!(item.control, PanelControl::ReadOnly { .. }) {
                    muted
                } else {
                    text_color
                };
                let w = (self.width(text, ty, *mono) + 2.0).min(max_width.max(1.0));
                self.text(text, right - w, cy, w, ty, color, *mono, Align::End, clip);
                right - w
            }
            PanelControl::Toggle(on) => {
                let (h, w) = (s.space_xl, s.space_xl * 5.0 / 3.0);
                let track = PanelRect::new(right - w, cy - h / 2.0, w, h);
                let (fill, border, knob) = if *on {
                    (s.primary_container, s.primary, s.on_primary_container)
                } else {
                    (s.field, s.on_surface_variant, s.on_surface_variant)
                };
                self.shape(track, h / 2.0, fill, Some((s.border_width, border)), clip);
                let pad = (s.space_xs - 1.0).max(1.0);
                let d = h - pad * 2.0;
                let kx = if *on {
                    track.x + w - pad - d
                } else {
                    track.x + pad
                };
                self.shape(
                    PanelRect::new(kx, cy - d / 2.0, d, d),
                    d / 2.0,
                    knob,
                    None,
                    clip,
                );
                track.x
            }
            PanelControl::Choice(text) => {
                let arrow = s.space_xl.max(min_hit);
                let w =
                    (self.width(text, s.body, false) + 2.0).min((max_width - arrow * 2.0).max(1.0));
                let left = right - arrow * 2.0 - w;
                let half = |x: f32| PanelRect::new(x, cy - arrow / 2.0, arrow, arrow);
                let hf = with_alpha(s.on_surface, s.hover_alpha);
                if hovered_part == Some(PanelPart::Decrement) {
                    self.shape(half(left), s.shape_row, hf, None, clip);
                }
                if hovered_part == Some(PanelPart::Increment) {
                    self.shape(half(right - arrow), s.shape_row, hf, None, clip);
                }
                self.draw("‹", (left, cy, arrow), s.title, muted, Align::Center, clip);
                self.draw(
                    text,
                    (left + arrow, cy, w),
                    s.body,
                    text_color,
                    Align::Center,
                    clip,
                );
                self.draw(
                    "›",
                    (right - arrow, cy, arrow),
                    s.title,
                    muted,
                    Align::Center,
                    clip,
                );
                self.hit(target(PanelPart::Decrement), half(left), clip);
                self.hit(target(PanelPart::Increment), half(right - arrow), clip);
                left
            }
            PanelControl::Stepper(text) => {
                let d = (s.space_xl + s.space_s).max(min_hit);
                let w = (self.width(text, s.readout, true) + 2.0).max(d * 1.5);
                let plus_cx = right - d / 2.0;
                let minus_cx = right - d - s.space_xs - w - s.space_xs - d / 2.0;
                let (inc, dec) = (
                    hovered_part == Some(PanelPart::Increment),
                    hovered_part == Some(PanelPart::Decrement),
                );
                self.round_button("+", plus_cx, cy, d, target(PanelPart::Increment), inc, clip);
                self.draw_m(
                    text,
                    (plus_cx - d / 2.0 - s.space_xs - w, cy, w),
                    s.readout,
                    text_color,
                    Align::Center,
                    clip,
                );
                self.round_button(
                    "−",
                    minus_cx,
                    cy,
                    d,
                    target(PanelPart::Decrement),
                    dec,
                    clip,
                );
                minus_cx - d / 2.0
            }
        }
    }

    /// One row of a section card or the results list.
    #[allow(clippy::too_many_arguments)]
    fn row(
        &mut self,
        item: &PanelItem,
        rect: PanelRect,
        focused: bool,
        hovered_part: Option<PanelPart>,
        context_w: f32,
        clip: Option<PanelRect>,
    ) {
        let s = self.style.clone();
        if focused || hovered_part.is_some() {
            // One hover layer per pixel: a hovered part (Reset, a Choice
            // arrow, a +/- button) draws its own, so the row keeps only its
            // focus ring then. Stacked layers would push text under 4.5:1.
            let part = hovered_part.is_some_and(|p| p != PanelPart::Body);
            let b = focused.then_some((s.ring, s.primary));
            let tint = if part { 0.0 } else { s.hover_alpha };
            self.shape(rect, s.shape_row, with_alpha(s.on_surface, tint), b, clip);
        }
        let (cy, pad) = (rect.y + rect.h / 2.0, s.space_m);
        let id = item.id.clone();
        let target = move |part| PanelHitTarget::Row(id.clone(), part);
        let max_w = ((rect.w - pad * 2.0) * 0.45).max(1.0);
        let mut right = self.control(
            item,
            &target,
            rect.x + rect.w - pad,
            max_w,
            cy,
            s.on_surface,
            s.on_surface_variant,
            hovered_part,
            clip,
        );
        if let Some(badge) = &item.badge {
            right = self.badge(badge, right - s.space_s, cy, clip);
        }
        if item.reset {
            let rh = hovered_part == Some(PanelPart::Reset);
            right = self.reset_link(right - s.space_s, cy, target(PanelPart::Reset), rh, clip);
        }
        if let Some(shortcut) = &item.shortcut {
            let w = self.width(shortcut, s.label_s, true) + 2.0;
            let x = right - s.space_s - w;
            self.draw_m(
                shortcut,
                (x, cy, w),
                s.label_s,
                s.on_surface_variant,
                Align::End,
                clip,
            );
            right = x;
        }
        if let Some(context) = &item.context
            && context_w > 0.0
        {
            let x = right - s.space_l - context_w;
            self.draw(
                context,
                (x, cy, context_w),
                s.label,
                s.on_surface_variant,
                Align::Start,
                clip,
            );
            right = x;
        }
        let mut label_x = rect.x + pad;
        if item.indent {
            let guide = PanelRect::new(
                label_x + s.space_xs,
                rect.y + s.space_xs,
                s.border_width,
                (rect.h - s.space_s).max(1.0),
            );
            self.shape(guide, 0.0, s.outline_variant, None, clip);
            label_x += s.space_l;
        }
        if let Some(tone) = item.status {
            let d = s.label.line / 2.0;
            let dot = PanelRect::new(label_x, cy - d / 2.0, d, d);
            let color = self.tone_color(tone);
            let (f, b) = match tone {
                PanelTone::Muted => (with_alpha(color, 0.0), Some((s.border_width, color))),
                _ => (color, None),
            };
            self.shape(dot, d / 2.0, f, b, clip);
            label_x += d + s.space_xs;
        }
        let label_w = (right - s.space_m - label_x).max(1.0);
        let label_color = match (item.emphasis, &item.control) {
            (PanelTone::Danger, _) => s.error,
            (_, PanelControl::Action) => s.primary,
            _ => s.on_surface,
        };
        match &item.detail {
            Some(detail) => {
                let top = cy - (s.body.line + s.label.line) / 2.0;
                self.draw(
                    &item.label,
                    (label_x, top + s.body.line / 2.0, label_w),
                    s.body,
                    label_color,
                    Align::Start,
                    clip,
                );
                let dc = match item.detail_tone {
                    PanelTone::Normal => s.on_surface_variant,
                    tone => self.tone_color(tone),
                };
                self.draw(
                    detail,
                    (label_x, top + s.body.line + s.label.line / 2.0, label_w),
                    s.label,
                    dc,
                    Align::Start,
                    clip,
                );
            }
            None => self.draw(
                &item.label,
                (label_x, cy, label_w),
                s.body,
                label_color,
                Align::Start,
                clip,
            ),
        }
        // Parts were pushed first, so they win over the whole-row body.
        self.hit(
            PanelHitTarget::Row(item.id.clone(), PanelPart::Body),
            rect,
            clip,
        );
    }

    /// One quick-action tile.
    fn tile(
        &mut self,
        index: usize,
        item: &PanelItem,
        rect: PanelRect,
        focused: bool,
        hovered_part: Option<PanelPart>,
    ) {
        let s = self.style.clone();
        let (fill, border, text, muted) = if item.emphasis == PanelTone::Caution {
            (
                s.caution_container,
                s.caution_outline,
                s.on_caution_container,
                s.on_caution_container,
            )
        } else {
            (
                s.card,
                s.outline_variant,
                s.on_surface,
                s.on_surface_variant,
            )
        };
        let border = if focused {
            (s.ring, s.primary)
        } else {
            (s.border_width, border)
        };
        self.shape(rect, s.shape_card, fill, Some(border), None);
        // One hover layer per pixel: a hovered stepper button tints itself.
        if hovered_part == Some(PanelPart::Body) {
            self.shape(
                rect,
                s.shape_card,
                with_alpha(s.on_surface, s.hover_alpha),
                None,
                None,
            );
        }
        let cy = rect.y + rect.h / 2.0;
        let mut x = rect.x + s.space_l;
        if let PanelControl::Toggle(on) = item.control {
            let d = s.space_s + s.space_xs / 2.0;
            let dot = PanelRect::new(x, cy - d / 2.0, d, d);
            let (f, b) = if on {
                (s.caution, None)
            } else {
                (
                    with_alpha(fill, 0.0),
                    Some((s.border_width, s.on_surface_variant)),
                )
            };
            self.shape(dot, d / 2.0, f, b, None);
            x += d + s.space_m;
        }
        let target = move |part| PanelHitTarget::Tile(index, part);
        let mut right = rect.x + rect.w - s.space_l;
        if matches!(item.control, PanelControl::Stepper(_)) {
            right = self.control(
                item,
                &target,
                right,
                rect.w * 0.45,
                cy,
                text,
                muted,
                hovered_part,
                None,
            );
        } else if let Some(shortcut) = &item.shortcut {
            let w = self.width(shortcut, s.label_s, true) + 2.0;
            self.draw_m(
                shortcut,
                (right - w, cy, w),
                s.label_s,
                muted,
                Align::End,
                None,
            );
            right -= w;
        }
        let w = (right - s.space_s - x).max(1.0);
        let top = cy - (s.title.line + s.label.line) / 2.0;
        self.draw(
            &item.label,
            (x, top + s.title.line / 2.0, w),
            s.title,
            text,
            Align::Start,
            None,
        );
        let detail = item.detail.as_deref().or(match &item.control {
            PanelControl::Choice(choice) => Some(choice.as_str()),
            _ => None,
        });
        if let Some(detail) = detail {
            self.draw(
                detail,
                (x, top + s.title.line + s.label.line / 2.0, w),
                s.label,
                muted,
                Align::Start,
                None,
            );
        }
        self.hit(PanelHitTarget::Tile(index, PanelPart::Body), rect, None);
    }
}

/// Split `heights` (in order) into at most `columns` contiguous runs so the
/// tallest column is as short as possible; returns each item's column. Keeping
/// runs contiguous keeps reading order top-to-bottom, then left-to-right, which
/// is also the Up/Down keyboard order.
fn balance_columns(heights: &[f32], columns: usize, gap: f32) -> Vec<usize> {
    let n = heights.len();
    let k = columns.clamp(1, n.max(1));
    if n == 0 {
        return Vec::new();
    }
    // run(i, j): height of items i..j stacked with gaps.
    let run = |i: usize, j: usize| -> f32 {
        heights[i..j].iter().sum::<f32>() + gap * (j - i).saturating_sub(1) as f32
    };
    // best[c][j]: minimal tallest column placing the first j items in c columns.
    let mut best = vec![vec![f32::INFINITY; n + 1]; k + 1];
    let mut cut = vec![vec![0usize; n + 1]; k + 1];
    best[0][0] = 0.0;
    for c in 1..=k {
        for j in 1..=n {
            for i in (c - 1)..j {
                let cost = best[c - 1][i].max(run(i, j));
                if cost < best[c][j] {
                    best[c][j] = cost;
                    cut[c][j] = i;
                }
            }
        }
    }
    // Use the fewest columns that reach the optimum (no empty columns).
    let c_best = (1..=k)
        .min_by(|a, b| best[*a][n].total_cmp(&best[*b][n]))
        .unwrap_or(1);
    let mut out = vec![0; n];
    let (mut c, mut j) = (c_best, n);
    while c > 0 {
        let i = cut[c][j];
        for slot in out.iter_mut().take(j).skip(i) {
            *slot = c - 1;
        }
        j = i;
        c -= 1;
    }
    out
}

pub(super) fn control_panel_layout(
    tokens: &HashMap<String, String>,
    model: &ControlPanelModel,
    sw: f32,
    sh: f32,
    measure: &mut Measure<'_>,
) -> ControlPanelLayout {
    let style = PanelStyle::resolve(tokens, tze_hud_config::tokens::px_scale(tokens));
    let s = style.clone();
    let mut p = Painter {
        style,
        measure,
        shapes: Vec::new(),
        texts: Vec::new(),
        hits: Vec::new(),
    };
    let flat = vec![OverlayRect {
        x: 0.0,
        y: 0.0,
        w: sw,
        h: sh,
        color: s.scrim.to_array(),
    }];

    let inset = s.inset.min(sw / 4.0).min(sh / 4.0);
    let panel = PanelRect {
        x: inset,
        y: inset,
        w: (sw - inset * 2.0).max(1.0),
        h: (sh - inset * 2.0).max(1.0),
    };
    p.shape(
        panel,
        s.shape_panel,
        s.surface,
        Some((s.border_width, s.outline_variant)),
        None,
    );
    let pad_x = s.space_xl;
    let inner_x = panel.x + pad_x;
    let inner_w = (panel.w - pad_x * 2.0).max(1.0);
    let mut y = panel.y + s.space_l + s.space_xs;

    // ── Search field ──────────────────────────────────────────────────────
    let search_h = s.search.line + s.space_m * 2.0;
    let field = PanelRect::new(inner_x, y, inner_w, search_h);
    let search_focused = model.focus == PanelFocus::Search;
    let field_border = if search_focused {
        (s.ring, s.primary)
    } else {
        (s.border_width, s.on_surface_variant)
    };
    p.shape(field, s.shape_card, s.field, Some(field_border), None);
    let cy = y + search_h / 2.0;
    let text_x = field.x + s.space_l;
    let mut text_right = field.x + field.w - s.space_l;
    if let Some(notice) = &model.notice {
        let badge = PanelBadge {
            text: notice.clone(),
            tone: PanelTone::Caution,
        };
        text_right = p.badge(&badge, text_right, cy, None) - s.space_m;
    }
    let text_w = (text_right - text_x).max(1.0);
    let search_clip = PanelRect::new(text_x, field.y, text_w, field.h);
    if model.query.is_empty() {
        if model.search_caret.is_some() {
            let caret = PanelRect::new(
                (text_x + 1.0).min(text_right),
                cy - s.search.size * 0.6,
                s.ring.max(1.0),
                s.search.size * 1.2,
            );
            p.shape(caret, 0.0, s.primary, None, None);
        }
        p.text(
            &model.placeholder,
            text_x,
            cy,
            text_w,
            s.search,
            s.on_surface_variant,
            false,
            Align::Start,
            None,
        );
    } else {
        p.editable_text(
            &model.query,
            text_x,
            text_w,
            cy,
            s.search,
            s.on_surface,
            false,
            model.search_caret,
            search_clip,
        );
    }
    p.hit(PanelHitTarget::Search, field, None);
    y += search_h + s.space_m;

    // ── Quick-action tiles ────────────────────────────────────────────────
    if !model.tiles.is_empty() {
        let gap = s.space_m;
        let min_w = (s.column_min * 0.65).min(inner_w);
        let cols = (((inner_w + gap) / (min_w + gap)).floor() as usize).clamp(1, model.tiles.len());
        let slots = if cols == model.tiles.len() {
            (cols as f32).max(((inner_w + gap) / (s.column_min + gap)).floor().max(1.0))
        } else {
            cols as f32
        };
        let tile_w = ((inner_w - gap * (slots - 1.0)) / slots).max(1.0);
        let tile_h = s.space_l * 2.0 + s.title.line + s.label.line;
        for (i, item) in model.tiles.iter().enumerate() {
            let (row, col) = (i / cols, i % cols);
            let rect = PanelRect::new(
                inner_x + col as f32 * (tile_w + gap),
                y + row as f32 * (tile_h + gap),
                tile_w,
                tile_h,
            );
            let focused = model.focus == PanelFocus::Tile(i);
            let hovered = match model.hover {
                Some(PanelHitTarget::Tile(h, part)) if h == i => Some(part),
                _ => None,
            };
            p.tile(i, item, rect, focused, hovered);
        }
        let tile_rows = model.tiles.len().div_ceil(cols);
        y += tile_rows as f32 * tile_h + tile_rows.saturating_sub(1) as f32 * gap + s.space_m;
    }

    // ── Section chips and the state line ──────────────────────────────────
    let chip_h = s.label.line + s.space_m;
    let mut x = inner_x;
    let mut chip_y = y;
    for (i, chip) in model.chips.iter().enumerate() {
        let kw = p.width(&chip.key, s.label_s, true);
        let tw = p.width(&chip.title, s.label, false);
        let w = (s.space_m * 2.0 + kw + s.space_s + tw).min(inner_w);
        if x > inner_x && x + w > inner_x + inner_w + 0.5 {
            x = inner_x;
            chip_y += chip_h + s.space_xs;
        }
        let rect = PanelRect::new(x, chip_y, w, chip_h);
        let cy = chip_y + chip_h / 2.0;
        let fill = with_alpha(
            s.on_surface,
            if model.hover == Some(PanelHitTarget::Chip(i)) {
                s.hover_alpha
            } else {
                0.0
            },
        );
        p.shape(
            rect,
            chip_h / 2.0,
            fill,
            Some((s.border_width, s.outline_variant)),
            None,
        );
        p.draw_m(
            &chip.key,
            (x + s.space_m, cy, kw + 2.0),
            s.label_s,
            s.on_surface_variant,
            Align::Start,
            None,
        );
        let title_x = x + s.space_m + kw + s.space_s;
        let title_w = (x + w - s.space_m - title_x).max(1.0);
        p.draw(
            &chip.title,
            (title_x, cy, title_w),
            s.label,
            s.on_surface,
            Align::Start,
            None,
        );
        p.hit(PanelHitTarget::Chip(i), rect, None);
        x += w + s.space_s;
    }
    let paused_color = |t: &str| {
        if t == "Paused" || t.starts_with("Paused · ") {
            s.caution
        } else {
            s.on_surface_variant
        }
    };
    if !model.state_line.is_empty() {
        let color = paused_color(&model.state_line);
        let state_w = p.width(&model.state_line, s.label, false) + 2.0;
        let state_x = if model.chips.is_empty() {
            inner_x
        } else {
            x + s.space_l
        };
        let wrap = !model.chips.is_empty() && state_x + state_w > inner_x + inner_w + 0.5;
        let (pos, align, next_y) = if wrap {
            chip_y += chip_h + s.space_xs;
            (
                (inner_x, chip_y + s.label.line / 2.0, inner_w),
                Align::Start,
                chip_y + s.label.line,
            )
        } else {
            let w = (inner_x + inner_w - state_x).max(1.0);
            (
                (state_x, chip_y + chip_h / 2.0, w),
                Align::End,
                chip_y + chip_h,
            )
        };
        p.draw(&model.state_line, pos, s.label, color, align, None);
        y = next_y + s.space_l;
    } else {
        y = chip_y + chip_h + s.space_l;
    }
    let divider = |y: f32| PanelRect::new(panel.x, y, panel.w, s.border_width);
    p.shape(divider(y), 0.0, s.outline_variant, None, None);
    let body_top = y + s.border_width;

    // ── Footer ────────────────────────────────────────────────────────────
    let footer_h = s.label.line + s.space_l + s.space_xs;
    let footer_y = panel.y + panel.h - footer_h;
    p.shape(divider(footer_y), 0.0, s.outline_variant, None, None);
    let footer_cy = footer_y + footer_h / 2.0;
    let end_w = p.width(&model.hint_end, s.label, false) + 2.0;
    let end_x = inner_x + inner_w - end_w;
    p.draw(
        &model.hint_end,
        (end_x, footer_cy, end_w),
        s.label,
        s.on_surface_variant,
        Align::End,
        None,
    );
    let mut hx = inner_x;
    for hint in &model.hints {
        let w = p.width(hint, s.label, false) + 2.0;
        if hx + w > end_x - s.space_xl {
            break;
        }
        p.draw(
            hint,
            (hx, footer_cy, w),
            s.label,
            s.on_surface_variant,
            Align::Start,
            None,
        );
        hx += w + s.space_xl;
    }

    // ── Scrolling body ────────────────────────────────────────────────────
    let viewport = PanelRect::new(panel.x, body_top, panel.w, (footer_y - body_top).max(0.0));
    let row_h = s.row_height();
    let head_h = s.label.line + s.space_m + s.space_xs;
    let card_pad = s.space_s;
    let col_gap = s.space_l;
    let content_w = inner_w;
    let mut rows: Vec<PanelSpan> = Vec::new();
    let mut sections: Vec<PanelSpan> = Vec::new();
    // Items to draw once the scroll offset is known: (item, rect in content
    // coordinates, context width).
    let mut row_items: Vec<(&PanelItem, PanelRect, f32)> = Vec::new();
    let mut cards: Vec<PanelRect> = Vec::new();
    let mut heads: Vec<(String, Option<String>, PanelRect)> = Vec::new();
    let mut empty_line: Option<&str> = None;
    // Connect: (title, subtitle) rect, text block rect and lines, status
    // line rect, banner rects; all in content coordinates.
    let mut connect = None;
    let content_h = match &model.body {
        PanelBody::Sections(list) => {
            let heights: Vec<f32> = list
                .iter()
                .map(|sec| card_pad * 2.0 + head_h + row_h * sec.items.len() as f32)
                .collect();
            let fit = ((content_w + col_gap) / (s.column_min + col_gap))
                .floor()
                .max(1.0) as usize;
            let columns = fit.min(list.len().max(1));
            let col_w = (content_w - col_gap * (columns as f32 - 1.0)) / columns as f32;
            let assignment = balance_columns(&heights, columns, col_gap);
            let mut col_y = vec![s.space_l; columns];
            for (i, sec) in list.iter().enumerate() {
                let c = assignment[i];
                let card =
                    PanelRect::new(c as f32 * (col_w + col_gap), col_y[c], col_w, heights[i]);
                cards.push(card);
                heads.push((
                    sec.title.clone(),
                    sec.key.clone(),
                    PanelRect::new(
                        card.x + card_pad,
                        card.y + card_pad,
                        card.w - card_pad * 2.0,
                        head_h,
                    ),
                ));
                sections.push(PanelSpan {
                    id: sec.id.clone(),
                    top: card.y,
                    bottom: card.y + card.h,
                });
                for (r, item) in sec.items.iter().enumerate() {
                    let rect = PanelRect::new(
                        card.x + card_pad,
                        card.y + card_pad + head_h + r as f32 * row_h,
                        card.w - card_pad * 2.0,
                        row_h,
                    );
                    row_items.push((item, rect, 0.0));
                }
                col_y[c] += card.h + col_gap;
            }
            col_y.iter().copied().fold(0.0, f32::max) - col_gap + s.space_l
        }
        PanelBody::Results { title, items } => {
            let card = PanelRect::new(
                0.0,
                s.space_l,
                content_w,
                card_pad * 2.0 + head_h + row_h * items.len() as f32,
            );
            cards.push(card);
            heads.push((
                title.clone(),
                None,
                PanelRect::new(
                    card.x + card_pad,
                    card.y + card_pad,
                    card.w - card_pad * 2.0,
                    head_h,
                ),
            ));
            let context_w = (content_w * 0.18).clamp(0.0, 200.0 * s.body.size / 14.0);
            for (r, item) in items.iter().enumerate() {
                let rect = PanelRect::new(
                    card.x + card_pad,
                    card.y + card_pad + head_h + r as f32 * row_h,
                    card.w - card_pad * 2.0,
                    row_h,
                );
                row_items.push((item, rect, context_w));
            }
            card.y + card.h + s.space_l
        }
        PanelBody::Empty(line) => {
            empty_line = Some(line);
            s.space_l * 2.0 + s.body.line
        }
        PanelBody::Connect(c) => {
            let (pad, gap) = (s.space_m, s.space_l);
            let inner = content_w - pad * 2.0;
            let side_w = (s.column_min * 1.5).min(inner);
            let stacked = inner < side_w + gap + s.column_min;
            let head = PanelRect::new(pad, s.space_l + pad, inner, s.title.line.max(s.body.line));
            let block_h = s.readout.line * c.block.len() as f32 + pad * 2.0;
            let rows_h = row_h * c.items.len() as f32;
            let status_h = if c.status.is_some() {
                s.body.line + s.space_s
            } else {
                0.0
            };
            let top = head.y + head.h + s.space_s;
            let (block, side_x, side_y) = if stacked {
                (
                    PanelRect::new(pad, top, inner, block_h),
                    pad,
                    top + block_h + gap,
                )
            } else {
                (
                    PanelRect::new(
                        pad,
                        top,
                        inner - side_w - gap,
                        block_h.max(rows_h + status_h),
                    ),
                    pad + inner - side_w,
                    top,
                )
            };
            let side_w = if stacked { inner } else { side_w };
            for (r, item) in c.items.iter().enumerate() {
                row_items.push((
                    item,
                    PanelRect::new(side_x, side_y + r as f32 * row_h, side_w, row_h),
                    0.0,
                ));
            }
            let status = PanelRect::new(
                side_x + s.space_m,
                side_y + rows_h + s.space_s,
                side_w - s.space_m,
                s.body.line,
            );
            let body_bottom = if stacked {
                side_y + rows_h + status_h
            } else {
                (block.y + block.h).max(side_y + rows_h + status_h)
            };
            let card = PanelRect::new(0.0, s.space_l, content_w, body_bottom + pad - s.space_l);
            cards.push(card);
            sections.push(PanelSpan {
                id: "connect".to_owned(),
                top: card.y,
                bottom: card.y + card.h,
            });
            // Full-width wrapped banners under the card so warnings never clip.
            let text_w = (content_w - s.space_m * 2.0).max(1.0);
            let mut banners = Vec::new();
            let mut y = card.y + card.h + s.space_m;
            for text in &c.banners {
                let lines = p.wrap_lines(text, text_w, s.body);
                let h = s.body.line * lines.len() as f32 + s.space_m;
                banners.push((PanelRect::new(0.0, y, content_w, h), lines));
                y += h + s.space_s;
            }
            connect = Some((c, head, block, status, banners));
            y + s.space_l - s.space_s
        }
    };
    let max_scroll = (content_h - viewport.h).max(0.0);
    let scroll = if model.scroll_px.is_finite() {
        model.scroll_px.clamp(0.0, max_scroll)
    } else {
        0.0
    };
    // Content coordinates → screen.
    let ox = inner_x;
    let oy = viewport.y - scroll;
    let place = |r: PanelRect| PanelRect {
        x: r.x + ox,
        y: r.y + oy,
        ..r
    };
    let clip = Some(viewport);
    for card in &cards {
        p.shape(place(*card), s.shape_card, s.card, None, clip);
    }
    if let Some((c, head, block, status, banners)) = &connect {
        let r = place(*head);
        let cy = r.y + r.h / 2.0;
        let tw = p.width(&c.title, s.title, false) + 2.0;
        p.draw(
            &c.title,
            (r.x, cy, tw.min(r.w)),
            s.title,
            s.on_surface,
            Align::Start,
            clip,
        );
        p.draw(
            &c.subtitle,
            (r.x + tw + s.space_s, cy, (r.w - tw - s.space_s).max(0.0)),
            s.body,
            paused_color(&c.subtitle),
            Align::Start,
            clip,
        );
        let b = place(*block);
        p.shape(
            b,
            s.shape_row,
            s.field,
            Some((s.border_width, s.outline_variant)),
            clip,
        );
        let (line, bw) = (s.readout.line, (b.w - s.space_m * 2.0).max(1.0));
        for (i, text) in c.block.iter().enumerate() {
            p.draw_m(
                text,
                (
                    b.x + s.space_m,
                    b.y + s.space_m + line * (i as f32 + 0.5),
                    bw,
                ),
                s.readout,
                s.on_surface,
                Align::Start,
                clip,
            );
        }
        if let Some((text, tone)) = &c.status {
            let r = place(*status);
            let color = match tone {
                PanelTone::Normal => s.on_surface_variant,
                tone => p.tone_color(*tone),
            };
            p.draw(
                text,
                (r.x, r.y + r.h / 2.0, r.w),
                s.body,
                color,
                Align::Start,
                clip,
            );
        }
        for (rect, lines) in banners {
            let r = place(*rect);
            p.shape(
                r,
                s.shape_row,
                s.caution_container,
                Some((s.border_width, s.caution_outline)),
                clip,
            );
            let iw = (r.w - s.space_m * 2.0).max(1.0);
            for (i, line) in lines.iter().enumerate() {
                p.draw(
                    line,
                    (
                        r.x + s.space_m,
                        r.y + s.space_m / 2.0 + s.body.line * (i as f32 + 0.5),
                        iw,
                    ),
                    s.body,
                    s.on_caution_container,
                    Align::Start,
                    clip,
                );
            }
        }
    }
    for (title, key, rect) in &heads {
        let r = place(*rect);
        let cy = r.y + r.h / 2.0;
        let mut right = r.x + r.w - s.space_s;
        if let Some(key) = key {
            let w = p.width(key, s.label_s, true) + 2.0;
            p.draw_m(
                key,
                (right - w, cy, w),
                s.label_s,
                s.on_surface_variant,
                Align::End,
                clip,
            );
            right -= w + s.space_s;
        }
        let tw = (right - r.x - s.space_s).max(1.0);
        p.draw(
            &title.to_uppercase(),
            (r.x + s.space_s, cy, tw),
            s.label,
            s.on_surface_variant,
            Align::Start,
            clip,
        );
    }
    for (item, rect, context_w) in &row_items {
        rows.push(PanelSpan {
            id: item.id.clone(),
            top: rect.y,
            bottom: rect.y + rect.h,
        });
        let focused = model.focus == PanelFocus::Row(item.id.clone());
        let hovered = match &model.hover {
            Some(PanelHitTarget::Row(id, part)) if *id == item.id => Some(*part),
            _ => None,
        };
        p.row(item, place(*rect), focused, hovered, *context_w, clip);
    }
    if let Some(line) = empty_line {
        p.draw(
            line,
            (inner_x, viewport.y + s.space_l + s.body.line / 2.0, inner_w),
            s.body,
            s.on_surface_variant,
            Align::Center,
            clip,
        );
    }
    if max_scroll > 0.0 {
        let track_h = (viewport.h - s.space_s * 2.0).max(1.0);
        let thumb_h = (track_h * viewport.h / content_h)
            .max(s.space_xl)
            .min(track_h);
        let thumb = PanelRect::new(
            panel.x + panel.w - s.space_s - s.space_xs,
            viewport.y + s.space_s + (track_h - thumb_h) * scroll / max_scroll,
            s.space_xs,
            thumb_h,
        );
        p.shape(thumb, s.space_xs / 2.0, s.on_surface_variant, None, None);
    }

    let geometry = ControlPanelGeometry {
        panel,
        hits: p.hits,
        viewport_height: viewport.h,
        max_scroll,
        rows,
        sections,
    };
    ControlPanelLayout {
        flat,
        shapes: p.shapes,
        texts: p.texts,
        geometry,
    }
}

/// What the panel keeps on screen while it is closed (e.g. "Widgets hidden"),
/// and the chord that opens it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelNotice {
    pub text: String,
    /// The chord, drawn in the monospace role after the text.
    pub key: String,
}

/// How far above the surface's bottom margin the notice sits, as a fraction
/// of the surface height: clear of the Windows taskbar clock.
const NOTICE_LIFT: f32 = 0.05;

/// The closed panel's notice: a caution-styled pill at the bottom right of a
/// `sw` x `sh` surface, lifted clear of both the Windows taskbar and any
/// bottom-right status-bar. Line 1 carries a caution dot + hidden summary;
/// line 2 names the action that reopens the panel.
pub(super) fn closed_notice_layout(
    tokens: &HashMap<String, String>,
    notice: &PanelNotice,
    sw: f32,
    sh: f32,
    measure: &mut Measure<'_>,
) -> (Vec<PanelShape>, Vec<TextItem>) {
    let px = tze_hud_config::tokens::px_scale(tokens);
    let style = PanelStyle::resolve(tokens, px);
    let s = style.clone();
    let mut p = Painter {
        style,
        measure,
        shapes: Vec::new(),
        texts: Vec::new(),
        hits: Vec::new(),
    };
    let (text_ty, key_ty) = (s.label, s.label_s);
    let (pad, gap) = (s.space_s, s.space_xs / 2.0);
    let dot_d = text_ty.line / 2.0;
    let dot_w = dot_d + s.space_xs;
    let max_w = (sw - s.space_m * 2.0).max(1.0);
    let inner_max = (max_w - pad * 2.0).max(1.0);
    let text_w = p
        .width(&notice.text, text_ty, false)
        .min((inner_max - dot_w).max(1.0));
    let key_w = p.width(&notice.key, key_ty, true).min(inner_max);
    let w = ((dot_w + text_w).max(key_w) + pad * 2.0).min(max_w);
    let h = text_ty.line + gap + key_ty.line + pad * 2.0;
    let status_top = (super::notification_style::number(tokens, "space.status.margin")
        + super::notification_style::number(tokens, "size.status.height"))
        * px;
    let bottom = (sh * NOTICE_LIFT + s.space_m).max(status_top + s.space_s);
    let rect = PanelRect {
        x: (sw - s.space_m - w).max(0.0),
        y: (sh - bottom - h).max(0.0),
        w,
        h,
    };
    p.shape(
        rect,
        s.shape_row,
        s.caution_container,
        Some((s.border_width, s.caution)),
        None,
    );
    let text_cy = rect.y + pad + text_ty.line / 2.0;
    let key_cy = rect.y + pad + text_ty.line + gap + key_ty.line / 2.0;
    let dot = PanelRect::new(rect.x + pad, text_cy - dot_d / 2.0, dot_d, dot_d);
    p.shape(dot, dot_d / 2.0, s.caution, None, None);
    for (t, x, cy, w, ty, mono) in [
        (
            &notice.text,
            rect.x + pad + dot_w,
            text_cy,
            text_w,
            text_ty,
            false,
        ),
        (&notice.key, rect.x + pad, key_cy, key_w, key_ty, true),
    ] {
        p.text(
            t,
            x,
            cy,
            w,
            ty,
            s.on_caution_container,
            mono,
            Align::Start,
            None,
        );
    }
    (p.shapes, p.texts)
}

/// Text width estimate for a compositor without a text rasterizer (tests,
/// text-less headless runs): about half an em per glyph.
fn estimate_width(text: &str, size: f32, _weight: u16, mono: bool) -> f32 {
    let em = if mono { 0.6 } else { 0.55 };
    text.chars().count() as f32 * size * em
}

/// The geometry `model` would have on a `sw` x `sh` surface, with estimated
/// text widths. For GPU-free hosts (the event-loop harness) that need the
/// panel's hit regions without a compositor; drawing uses exact widths.
pub fn estimate_control_panel_geometry(
    tokens: &HashMap<String, String>,
    model: &ControlPanelModel,
    sw: f32,
    sh: f32,
) -> ControlPanelGeometry {
    control_panel_layout(tokens, model, sw, sh, &mut estimate_width).geometry
}

impl Compositor {
    /// Mirror the runtime's control panel (`None`: closed); returns true when
    /// it changed (the caller must then repaint once, since no scene change
    /// accompanies it). The panel uses the primary display by default.
    pub fn set_control_panel(&mut self, panel: Option<ControlPanelModel>) -> bool {
        self.set_control_panel_on_display(panel, None)
    }

    /// Mirror the panel and the normalized display it chose on opening.
    pub fn set_control_panel_on_display(
        &mut self,
        panel: Option<ControlPanelModel>,
        display: Option<String>,
    ) -> bool {
        if self.control_panel == panel && self.control_panel_display == display {
            return false;
        }
        self.control_panel = panel;
        self.control_panel_display = display;
        self.control_panel_layout = None;
        self.invalidate_prepared_encode_cache();
        true
    }

    pub(super) fn control_panel_secondary(&self) -> Option<&crate::DisplayRect> {
        let selected = self.control_panel_display.as_ref()?;
        self.display_layout
            .displays()
            .iter()
            .find(|display| !display.primary && &display.name == selected)
    }

    pub fn control_panel_open(&self) -> bool {
        self.control_panel.is_some()
    }

    /// Mirror the panel's notice for while it is closed (`None`: no notice);
    /// returns true when it changed (the caller must then repaint once).
    pub fn set_closed_notice(&mut self, notice: Option<PanelNotice>) -> bool {
        if self.closed_notice == notice {
            return false;
        }
        self.closed_notice = notice;
        self.invalidate_prepared_encode_cache();
        true
    }

    /// The notice pill on a `sw` x `sh` surface; empty while the panel is
    /// open (it shows the same state itself) or without a notice.
    fn closed_notice_draw(&mut self, sw: f32, sh: f32) -> (Vec<PanelShape>, Vec<TextItem>) {
        let Some(notice) = self
            .closed_notice
            .as_ref()
            .filter(|_| self.control_panel.is_none())
        else {
            return Default::default();
        };
        match self.text_rasterizer.as_mut() {
            Some(tr) => closed_notice_layout(
                &self.token_map,
                notice,
                sw,
                sh,
                &mut |t, size, weight, mono| {
                    let family = if mono {
                        FontFamily::SystemMonospace
                    } else {
                        FontFamily::SystemSansSerif
                    };
                    tr.measure_single_line(t, size, family, weight)
                },
            ),
            None => closed_notice_layout(&self.token_map, notice, sw, sh, &mut estimate_width),
        }
    }

    /// Lay the panel out for a `sw` x `sh` surface, reusing the last layout
    /// when neither the model, the tokens nor the size changed.
    pub(super) fn ensure_control_panel_layout(
        &mut self,
        sw: f32,
        sh: f32,
    ) -> Option<&ControlPanelLayout> {
        let model = self.control_panel.as_ref()?;
        let secondary_key = self
            .control_panel_secondary()
            .map(|display| crate::display::placed_zone_key("control-panel", &display.name));
        let tokens = secondary_key
            .as_ref()
            .and_then(|key| self.secondary_zone_tokens.get(key))
            .unwrap_or(&self.token_map);
        let scale = tze_hud_config::tokens::px_scale(tokens);
        let key = (sw.to_bits(), sh.to_bits(), scale.to_bits());
        if self
            .control_panel_layout
            .as_ref()
            .is_none_or(|(k, _)| *k != key)
        {
            let layout = match self.text_rasterizer.as_mut() {
                Some(tr) => {
                    control_panel_layout(tokens, model, sw, sh, &mut |text, size, weight, mono| {
                        let family = if mono {
                            FontFamily::SystemMonospace
                        } else {
                            FontFamily::SystemSansSerif
                        };
                        tr.measure_single_line(text, size, family, weight)
                    })
                }
                None => control_panel_layout(tokens, model, sw, sh, &mut estimate_width),
            };
            self.control_panel_layout = Some((key, layout));
            self.control_panel_layout_generation += 1;
        }
        self.control_panel_layout.as_ref().map(|(_, l)| l)
    }

    /// Geometry of the panel as drawn on a `sw` x `sh` surface, with a
    /// generation that changes whenever it is recomputed; `None` while closed.
    pub fn control_panel_geometry(
        &mut self,
        sw: f32,
        sh: f32,
    ) -> Option<(u64, &ControlPanelGeometry)> {
        let (sw, sh) = self.control_panel_secondary().map_or((sw, sh), |display| {
            (display.rect.width, display.rect.height)
        });
        self.ensure_control_panel_layout(sw, sh)?;
        let generation = self.control_panel_layout_generation;
        self.control_panel_layout
            .as_ref()
            .map(|(_, layout)| (generation, &layout.geometry))
    }

    /// Flat quads of the final chrome pass: the panel scrim while the panel is
    /// open. System cards use rounded shapes below.
    pub(super) fn final_chrome_vertices(
        &mut self,
        sw: f32,
        sh: f32,
        panel_here: bool,
    ) -> Vec<RectVertex> {
        if !panel_here || self.control_panel.is_none() {
            return Vec::new();
        }
        let rects = match self.ensure_control_panel_layout(sw, sh) {
            Some(layout) => layout.flat.clone(),
            None => return Vec::new(),
        };
        rects
            .iter()
            .flat_map(|r| rect_vertices(r.x, r.y, r.w, r.h, sw, sh, self.gpu_color_raw(r.color)))
            .collect()
    }

    /// Rounded shapes of the final chrome pass, in `gpu_color` form: the
    /// panel's while it is open, else its notice pill and system card. The count is
    /// how many leading shapes are the notice's, which the admin capture
    /// leaves out.
    pub(super) fn final_chrome_rounded_rects(
        &mut self,
        sw: f32,
        sh: f32,
        panel_here: bool,
    ) -> (Vec<RoundedRectDrawCmd>, usize) {
        let (shapes, notice) = match panel_here
            .then(|| self.ensure_control_panel_layout(sw, sh))
            .flatten()
        {
            Some(layout) => (layout.shapes.clone(), 0),
            None => {
                let mut shapes = self.closed_notice_draw(sw, sh).0;
                let notice = shapes.len();
                shapes.extend(self.system_card_shapes(sw, sh));
                (shapes, notice)
            }
        };
        let cmds = shapes
            .iter()
            .map(|shape| RoundedRectDrawCmd {
                x: shape.rect.x,
                y: shape.rect.y,
                width: shape.rect.w,
                height: shape.rect.h,
                radius: shape.radius,
                color: self.gpu_color(shape.fill),
                border: shape.border.map(|(width, color)| RoundedRectBorder {
                    width,
                    color: self.gpu_color(color),
                }),
                clip: shape.clip.map(|c| RoundedRectClip {
                    x: c.x,
                    y: c.y,
                    width: c.w,
                    height: c.h,
                }),
            })
            .collect();
        (cmds, notice)
    }

    /// Text of the final chrome pass: the panel's while it is open, else the
    /// panel notice's and the system card's. The count is how many leading
    /// items belong to the notice, which the admin capture leaves out.
    pub(super) fn final_chrome_text_items(
        &mut self,
        sw: f32,
        sh: f32,
        panel_here: bool,
    ) -> (Vec<TextItem>, usize) {
        if !panel_here || self.control_panel.is_none() {
            let mut items = self.closed_notice_draw(sw, sh).1;
            let notice = items.len();
            items.extend(self.system_card_text_items(sw, sh));
            return (items, notice);
        }
        let items = self
            .ensure_control_panel_layout(sw, sh)
            .map(|layout| layout.texts.clone())
            .unwrap_or_default();
        (items, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, label: &str, control: PanelControl) -> PanelItem {
        PanelItem {
            id: id.into(),
            label: label.into(),
            detail: None,
            detail_tone: PanelTone::Normal,
            context: None,
            control,
            badge: None,
            shortcut: None,
            emphasis: PanelTone::Normal,
            status: None,
            reset: false,
            indent: false,
            placeholder: None,
        }
    }

    fn section(id: &str, rows: usize) -> PanelSection {
        let items = (0..rows)
            .map(|r| {
                item(
                    &format!("{id}.{r}"),
                    &format!("Row {r}"),
                    PanelControl::Toggle(r % 2 == 0),
                )
            })
            .collect();
        PanelSection {
            id: id.into(),
            title: id.into(),
            key: Some("Alt+1".into()),
            items,
        }
    }

    fn model(body: PanelBody) -> ControlPanelModel {
        let pause = PanelItem {
            emphasis: PanelTone::Caution,
            ..item("agents.pause", "Agents paused", PanelControl::Toggle(true))
        };
        let zoom = item(
            "appearance.zoom",
            "Zoom",
            PanelControl::Stepper("100%".into()),
        );
        ControlPanelModel {
            query: String::new(),
            search_caret: None,
            placeholder: "Search every HUD setting".into(),
            notice: None,
            tiles: vec![pause, zoom],
            chips: vec![PanelChip {
                title: "Agents".into(),
                key: "1".into(),
            }],
            state_line: String::new(),
            body,
            hints: vec!["↑↓ move".into()],
            hint_end: "Esc close".into(),
            focus: PanelFocus::Search,
            hover: None,
            scroll_px: 0.0,
        }
    }

    fn layout_with(
        t: &HashMap<String, String>,
        m: &ControlPanelModel,
        w: f32,
        h: f32,
    ) -> ControlPanelLayout {
        control_panel_layout(t, m, w, h, &mut estimate_width)
    }
    fn layout(m: &ControlPanelModel, w: f32, h: f32) -> ControlPanelLayout {
        layout_with(&HashMap::new(), m, w, h)
    }
    fn hit_rect(g: &ControlPanelGeometry, target: PanelHitTarget) -> PanelRect {
        g.hits
            .iter()
            .find(|h| h.target == target)
            .expect("hit")
            .rect
    }
    fn row_hit(g: &ControlPanelGeometry, id: &str, part: PanelPart) -> PanelRect {
        hit_rect(g, PanelHitTarget::Row(id.into(), part))
    }
    fn one_sec(id: &str, items: Vec<PanelItem>) -> ControlPanelModel {
        let s = PanelSection {
            id: id.into(),
            title: id.into(),
            key: None,
            items,
        };
        model(PanelBody::Sections(vec![s]))
    }

    /// The panel draws `state.hover.opacity` as is (no floor,
    /// no small-target boost) and exactly one hover layer under any hovered
    /// pixel, so a theme's hover contrast contract holds on the panel.
    #[test]
    fn panel_draws_one_unboosted_hover_layer_per_pixel() {
        let choice = PanelItem {
            reset: true,
            ..item("a.choice", "Theme", PanelControl::Choice("Classic".into()))
        };
        let zoom = item("a.zoom", "Zoom", PanelControl::Stepper("100%".into()));
        for hover in ["0.01", "0.034"] {
            let t = HashMap::from([("state.hover.opacity".to_owned(), hover.to_owned())]);
            let style = PanelStyle::resolve(&t, 1.0);
            let want: f32 = hover.parse().unwrap();
            assert_eq!(style.hover_alpha, want, "no floor");
            let tints_at = |l: &ControlPanelLayout, r: PanelRect| {
                let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
                l.shapes
                    .iter()
                    .filter(|s| s.rect.contains(x, y) && s.fill.a > 0.0)
                    .filter(|s| {
                        (s.fill.r, s.fill.g, s.fill.b)
                            == (style.on_surface.r, style.on_surface.g, style.on_surface.b)
                    })
                    .map(|s| s.fill.a)
                    .collect::<Vec<_>>()
            };
            let base = one_sec("a", vec![choice.clone(), zoom.clone()]);
            let geometry = layout_with(&t, &base, 1600.0, 900.0).geometry;
            let mut targets: Vec<PanelHitTarget> = [
                ("a.choice", PanelPart::Body),
                ("a.choice", PanelPart::Decrement),
                ("a.choice", PanelPart::Increment),
                ("a.choice", PanelPart::Reset),
                ("a.zoom", PanelPart::Increment),
            ]
            .into_iter()
            .map(|(id, part)| PanelHitTarget::Row(id.into(), part))
            .collect();
            targets.push(PanelHitTarget::Tile(1, PanelPart::Increment));
            targets.push(PanelHitTarget::Tile(1, PanelPart::Body));
            targets.push(PanelHitTarget::Chip(0));
            for target in targets {
                for focused in [false, true] {
                    let mut m = base.clone();
                    m.hover = Some(target.clone());
                    if focused && let PanelHitTarget::Row(id, _) = &target {
                        m.focus = PanelFocus::Row(id.clone());
                    }
                    let l = layout_with(&t, &m, 1600.0, 900.0);
                    let r = hit_rect(&geometry, target.clone());
                    assert_eq!(tints_at(&l, r), [want], "{target:?} focused={focused}");
                }
            }
        }
    }

    #[test]
    fn panel_spans_the_display_minus_the_inset() {
        let l = layout(
            &model(PanelBody::Sections(vec![section("a", 2)])),
            1600.0,
            900.0,
        );
        assert!(
            l.geometry.panel == PanelRect::new(32.0, 32.0, 1536.0, 836.0)
                && (l.flat[0].w, l.flat[0].h) == (1600.0, 900.0)
        );
        let tokens = HashMap::from([("control_panel.inset".into(), "64".into())]);
        let l = layout_with(&tokens, &model(PanelBody::Sections(vec![])), 1600.0, 900.0);
        assert_eq!(l.geometry.panel.x, 64.0);
    }

    #[test]
    fn quick_tiles_take_column_sized_slots() {
        let tile_rects = |n: usize| {
            let mut m = model(PanelBody::Sections(vec![section("a", 1)]));
            m.tiles = (0..n)
                .map(|i| item(&format!("t.{i}"), "Tile", PanelControl::Toggle(false)))
                .collect();
            let g = layout(&m, 1600.0, 900.0).geometry;
            (0..n)
                .map(|i| hit_rect(&g, PanelHitTarget::Tile(i, PanelPart::Body)))
                .collect::<Vec<_>>()
        };
        let (one, six) = (tile_rects(1), tile_rects(6));
        assert!(
            one[0].w >= 360.0
                && one[0].w < 400.0
                && six
                    .windows(2)
                    .all(|p| (p[0].w - p[1].w).abs() < 0.01 && p[1].x > p[0].x)
                && six[5].x + six[5].w <= 1600.0 - 32.0
        );
    }
    #[test]
    fn sections_flow_into_as_many_columns_as_fit() {
        let secs: Vec<_> = (0..6)
            .map(|i| section(&format!("s{i}"), 2 + i % 3))
            .collect();
        let columns = |l: &ControlPanelLayout| {
            let mut tops: Vec<f32> = l
                .geometry
                .hits
                .iter()
                .filter_map(|h| match &h.target {
                    PanelHitTarget::Row(id, PanelPart::Body) if id.ends_with(".0") => {
                        Some(h.rect.x)
                    }
                    _ => None,
                })
                .collect();
            tops.sort_by(f32::total_cmp);
            tops.dedup();
            tops.len()
        };
        assert_eq!(
            columns(&layout(
                &model(PanelBody::Sections(secs.clone())),
                1600.0,
                2000.0
            )),
            4
        );
        assert_eq!(
            columns(&layout(&model(PanelBody::Sections(secs)), 700.0, 2000.0)),
            1
        );
    }
    #[test]
    fn balance_columns_is_contiguous_and_minimises_the_tallest_column() {
        assert!(
            balance_columns(&[1.0, 1.0, 1.0, 1.0], 2, 0.0) == vec![0, 0, 1, 1]
                && balance_columns(&[3.0, 1.0, 1.0, 1.0], 2, 0.0) == vec![0, 1, 1, 1]
                && balance_columns(&[1.0], 3, 0.0) == vec![0]
                && balance_columns(&[], 3, 0.0).is_empty()
                && balance_columns(&[2.0, 5.0, 1.0, 1.0, 4.0, 2.0], 3, 1.0)
                    .windows(2)
                    .all(|w| w[0] <= w[1])
        );
    }

    #[test]
    fn tall_content_scrolls_and_reveal_keeps_the_row_visible() {
        let mut m = model(PanelBody::Sections(vec![section("a", 30)]));
        let l = layout(&m, 1600.0, 900.0);
        let g = &l.geometry;
        let last = g.rows.last().unwrap().clone();
        let hit_ids = |g: &ControlPanelGeometry| -> Vec<String> {
            g.hits
                .iter()
                .filter_map(|h| match &h.target {
                    PanelHitTarget::Row(id, PanelPart::Body) => Some(id.clone()),
                    _ => None,
                })
                .collect()
        };
        let scroll = g.reveal(&last, 0.0);
        assert!(
            g.max_scroll > 0.0
                && !hit_ids(g).contains(&last.id)
                && scroll > 0.0
                && scroll <= g.max_scroll
                && last.bottom - scroll <= g.viewport_height + 0.01
                && g.reveal(&g.rows[0], 0.0) == 0.0
        );
        for s in [scroll, 1e9] {
            m.scroll_px = s;
            assert!(hit_ids(&layout(&m, 1600.0, 900.0).geometry).contains(&last.id));
        }
    }

    fn find_caret<'a>(
        l: &'a ControlPanelLayout,
        s: &PanelStyle,
        band: PanelRect,
    ) -> &'a PanelShape {
        l.shapes
            .iter()
            .find(|sh| {
                sh.fill == s.primary
                    && sh.border.is_none()
                    && sh.rect.w <= s.ring.max(1.0) + 0.01
                    && sh.rect.y >= band.y
                    && sh.rect.y + sh.rect.h <= band.y + band.h
            })
            .expect("steady caret drawn")
    }

    #[test]
    fn hits_resolve_parts_first_and_pass_through_outside() {
        let zoom = item(
            "appearance.zoom",
            "Zoom",
            PanelControl::Stepper("100%".into()),
        );
        let g = layout(&one_sec("appearance", vec![zoom]), 1600.0, 900.0).geometry;
        let inc = PanelHitTarget::Row("appearance.zoom".into(), PanelPart::Increment);
        let (plus, tile) = (
            hit_rect(&g, inc.clone()),
            hit_rect(&g, PanelHitTarget::Tile(0, PanelPart::Body)),
        );
        assert!(
            g.hit(5.0, 5.0).is_none()
                && g.hit(g.panel.x + 2.0, g.panel.y + g.panel.h - 2.0)
                    == Some(PanelHitTarget::Panel)
                && g.hit(plus.x + plus.w / 2.0, plus.y + plus.h / 2.0) == Some(inc)
                && g.hit(tile.x + 4.0, tile.y + 4.0)
                    == Some(PanelHitTarget::Tile(0, PanelPart::Body))
        );
        let text = "a👩‍💻e\u{301}z".repeat(80);
        let style = PanelStyle::resolve(&HashMap::new(), 1.0);
        let sel_fg = crate::text::rgba_to_srgb_u8(style.on_primary_container);
        for width in [700.0, 1600.0] {
            for (cursor, anchor) in [(0, 0), (text.len(), text.len()), (text.len(), 0), (2, 3)] {
                let f = PanelControl::Field {
                    text: text.clone(),
                    caret: Some(PanelCaret { cursor, anchor }),
                };
                let mut m = one_sec("text", vec![item("text.field", "Value", f)]);
                m.focus = PanelFocus::Row("text.field".into());
                let l = layout(&m, width, 900.0);
                let row = row_hit(&l.geometry, "text.field", PanelPart::Body);
                let bands: Vec<_> = l
                    .texts
                    .iter()
                    .filter(|t| t.text.as_ref() == text.as_str())
                    .collect();
                assert!(!bands.is_empty(), "draft drawn");
                let clip_x0 = bands
                    .iter()
                    .map(|t| t.clip_pixel_x)
                    .fold(f32::INFINITY, f32::min);
                let clip_x1 = bands
                    .iter()
                    .map(|t| t.clip_pixel_x + t.clip_bounds_width)
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(
                    clip_x1 - clip_x0 <= row.w * 0.45
                        && clip_x0 >= row.x
                        && clip_x1 <= row.x + row.w
                );
                let caret = find_caret(&l, &style, row);
                let vc = caret.clip.unwrap_or(caret.rect);
                assert!(
                    vc.x >= clip_x0 - 0.01 && vc.x + vc.w <= clip_x1 + 0.01,
                    "caret at {cursor}"
                );
                if cursor == text.len() {
                    assert!(bands[0].pixel_x < clip_x0, "long draft scrolls to caret");
                }
                if cursor != anchor && cursor == text.len() {
                    assert!(l.shapes.iter().any(|s| {
                        let v = s.clip.unwrap_or(s.rect);
                        s.fill == style.primary_container
                            && v.w > 0.0
                            && v.x >= clip_x0 - 0.01
                            && v.x + v.w <= clip_x1 + 0.01
                            && v.y >= row.y
                            && v.y + v.h <= row.y + row.h
                    }));
                    assert!(bands.iter().any(|t| t.color == sel_fg));
                }
            }
        }
    }

    #[test]
    fn search_caret_and_selection_follow_the_cursor() {
        let style = PanelStyle::resolve(&HashMap::new(), 1.0);
        let query = "pause agents";
        let drawn = |cursor, anchor| {
            let mut m = model(PanelBody::Sections(Vec::new()));
            m.query = query.into();
            m.search_caret = Some(PanelCaret { cursor, anchor });
            let l = layout(&m, 1000.0, 600.0);
            let field = hit_rect(&l.geometry, PanelHitTarget::Search);
            let caret = find_caret(&l, &style, field).rect;
            let sel = l
                .shapes
                .iter()
                .find(|s| {
                    s.fill == style.primary_container
                        && s.rect.y >= field.y
                        && s.rect.y + s.rect.h <= field.y + field.h
                })
                .map(|s| s.rect);
            let text_x = l.texts.iter().find(|t| &*t.text == query).unwrap().pixel_x;
            (caret.x, sel, text_x)
        };
        let ((start, none, text_x), (middle, _, _), (end, _, _)) =
            (drawn(0, 0), drawn(5, 5), drawn(query.len(), query.len()));
        assert!(none.is_none() && start < middle && middle < end);
        let (caret, sel, _) = drawn(5, 0);
        let sel = sel.expect("selection drawn");
        assert!(
            (caret - middle).abs() < 0.01
                && (sel.x - text_x).abs() <= 1.0
                && (sel.x + sel.w + 1.0 - middle).abs() <= 1.0
                && drawn(0, 5).1 == Some(sel)
        );
    }
    #[test]
    fn a_changed_row_has_a_reset_link_beside_its_control() {
        let hits = |reset| {
            let zoom = PanelItem {
                reset,
                ..item(
                    "appearance.zoom",
                    "Zoom",
                    PanelControl::Stepper("120%".into()),
                )
            };
            layout(&one_sec("appearance", vec![zoom]), 1600.0, 900.0).geometry
        };
        let reset = PanelHitTarget::Row("appearance.zoom".into(), PanelPart::Reset);
        assert!(!hits(false).hits.iter().any(|h| h.target == reset));
        let g = hits(true);
        let (link, minus) = (
            hit_rect(&g, reset.clone()),
            row_hit(&g, "appearance.zoom", PanelPart::Decrement),
        );
        assert!(
            link.x + link.w <= minus.x
                && link.w >= 24.0
                && link.h >= 24.0
                && g.hit(link.x + link.w / 2.0, link.y + link.h / 2.0) == Some(reset)
        );
        let long = "DEL0001-VERY-LONG-EDID-DISPLAY-KEY-THAT-MUST-NOT-CRUSH-LABELS";
        let ro = PanelControl::ReadOnly {
            text: long.into(),
            mono: true,
        };
        let mut m = one_sec(
            "layout",
            vec![
                item(
                    "layout.z",
                    "Notifications display",
                    PanelControl::Choice(long.into()),
                ),
                item("layout.ro", "Window", ro),
            ],
        );
        let inc_t = PanelHitTarget::Row("layout.z".into(), PanelPart::Increment);
        m.hover = Some(inc_t.clone());
        let l = layout(&m, 900.0, 900.0);
        let inc = hit_rect(&l.geometry, inc_t);
        assert!(
            inc.w >= 24.0
                && inc.h >= 24.0
                && l.shapes.iter().any(|s| s.rect == inc && s.fill.a > 0.0)
        );
        let row = row_hit(&l.geometry, "layout.z", PanelPart::Body);
        for name in ["Notifications display", "Window"] {
            assert!(
                l.texts
                    .iter()
                    .find(|t| &*t.text == name)
                    .unwrap()
                    .bounds_width
                    >= row.w * 0.45
            );
        }
    }

    #[test]
    fn illegible_color_overrides_fall_back_to_defaults() {
        let tok = |p: &[(&str, &str)]| {
            p.iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect::<HashMap<String, String>>()
        };
        let s = PanelStyle::resolve(
            &tok(&[
                ("color.on_surface", "#222833"),
                ("color.surface.container.high", "#232934"),
            ]),
            1.0,
        );
        assert!(
            [s.surface, s.card, s.field]
                .into_iter()
                .all(|f| contrast(s.on_surface, f) >= MIN_TEXT_CONTRAST
                    && contrast(s.on_surface_variant, f) >= MIN_TEXT_CONTRAST)
        );
        let s = PanelStyle::resolve(&tok(&[("color.surface.container", "#B0B4BA")]), 1.0);
        assert!(contrast(s.on_surface_variant, s.card) >= MIN_TEXT_CONTRAST);
        let white = parse_hex_color("#FFFFFF").unwrap();
        let s = PanelStyle::resolve(
            &tok(&[
                ("color.on_caution.container", "#4B3B11"),
                ("color.on_surface", "#FFFFFF"),
            ]),
            1.0,
        );
        assert!(
            contrast(s.on_caution_container, s.caution_container) >= MIN_TEXT_CONTRAST
                && s.on_surface == white
                && PanelStyle::resolve(&tok(&[("color.on_surface", "#FFFFFF")]), 1.0).on_surface
                    == white
        );

        let mut bp = tze_hud_config::themes::resolve_config_tokens(&tok(&[
            ("theme", "blueprint"),
            ("stroke.border.width", "2"),
        ]));
        let bs = PanelStyle::resolve(&bp, 1.0);
        assert!(
            contrast(bs.on_primary_container, bs.primary_container) >= MIN_TEXT_CONTRAST
                && contrast(bs.on_surface_variant, bs.surface) >= 3.0
                && bs.border_width == 2.0
        );
        let mut danger = item("a.on", "On", PanelControl::Toggle(true));
        danger.badge = Some(PanelBadge {
            text: "Failed".into(),
            tone: PanelTone::Danger,
        });
        let m = one_sec(
            "a",
            vec![danger, item("a.off", "Off", PanelControl::Toggle(false))],
        );
        let l = layout_with(&bp, &m, 1280.0, 720.0);
        assert!(
            l.shapes.iter().any(|sh| sh.fill == bs.on_primary_container)
                && l.shapes
                    .iter()
                    .any(|sh| sh.fill == bs.error_container && sh.border == Some((2.0, bs.error)))
        );
        bp.insert("runtime.px_scale".into(), "2".into());
        let mut big = model(PanelBody::Sections(vec![section("a", 2)]));
        big.tiles = (0..5)
            .map(|i| {
                item(
                    &format!("t.{i}"),
                    &format!("Tile {i}"),
                    PanelControl::Action,
                )
            })
            .collect();
        big.chips = (1..=9)
            .map(|i| PanelChip {
                title: format!("Section {i}"),
                key: i.to_string(),
            })
            .collect();
        big.state_line = "Paused · 3 agents · 2 portals".into();
        for (t, sw) in [(&HashMap::new(), 1280.0), (&bp, 1920.0)] {
            let l = layout_with(t, &big, sw, 1080.0);
            let p = l.geometry.panel;
            let st = l
                .texts
                .iter()
                .find(|t| &*t.text == "Paused · 3 agents · 2 portals")
                .unwrap();
            let s = PanelStyle::resolve(t, tze_hud_config::tokens::px_scale(t));
            assert!(
                l.geometry
                    .hits
                    .iter()
                    .all(|h| h.rect.x + h.rect.w <= p.x + p.w + 0.5)
                    && st.bounds_width >= 100.0
                    && st.color == crate::text::rgba_to_srgb_u8(s.caution)
            );
        }
        let notice = PanelNotice {
            text: "Widgets hidden".into(),
            key: "Open panel: Ctrl+Shift+F11".into(),
        };
        for (t, sw, sh) in [(&HashMap::new(), 1280.0, 720.0), (&bp, 1920.0, 1080.0)] {
            let (shs, ts) = closed_notice_layout(t, &notice, sw, sh, &mut estimate_width);
            let px = tze_hud_config::tokens::px_scale(t);
            let s = PanelStyle::resolve(t, px);
            assert!(
                shs.len() == 2
                    && shs[0].fill == s.caution_container
                    && shs[0].border == Some((s.border_width, s.caution))
                    && shs[1].fill == s.caution
                    && shs[0].rect.y + shs[0].rect.h <= sh - 52.0 * px
                    && ts.len() == 2
                    && ts[1].text.starts_with("Open panel: ")
            );
        }
    }

    #[test]
    fn sizes_follow_tokens_and_scale_within_a_legible_clamp() {
        let sz = |t: &[(&str, &str)], sc| {
            let map = t.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            PanelStyle::resolve(&map, sc).body.size
        };
        assert!(
            sz(&[], 1.0) == 14.0
                && sz(&[], 1.5) == 21.0
                && sz(&[], 50.0) == 42.0
                && sz(&[("type.body.m.size", "3")], 1.0) == 12.0
                && sz(&[("type.body.m.size", "18")], 1.0) == 18.0
        );
    }
    #[test]
    fn results_and_empty_bodies_lay_out() {
        let ro = PanelControl::ReadOnly {
            text: "Ctrl+Shift+F12".into(),
            mono: true,
        };
        let mut found = item("input.pause", "Pause chord", ro);
        found.context = Some("Input".into());
        let res = PanelBody::Results {
            title: "1 result".into(),
            items: vec![found],
        };
        let g = layout(&model(res), 1600.0, 900.0).geometry;
        let empty = layout(
            &model(PanelBody::Empty("No settings match “x”".into())),
            1600.0,
            900.0,
        );
        assert!(
            g.rows.len() == 1
                && empty.geometry.rows.is_empty()
                && empty
                    .texts
                    .iter()
                    .any(|t| t.text.contains("No settings match"))
        );
    }
    #[test]
    fn connect_body_puts_the_rows_beside_or_under_the_prompt() {
        let mut card = PanelConnect {
            title: "Connect an agent".into(),
            subtitle: "Paste this into any agent session.".into(),
            block: (0..18).map(|i| format!("prompt line {i}")).collect(),
            items: ["connect.name", "connect.code", "connect.copy"]
                .map(|id| item(id, id, PanelControl::Action))
                .into(),
            status: Some(("Copied. Waiting for a to pair…".into(), PanelTone::Success)),
            banners: vec!["Tailscale isn't up".into()],
        };
        let wide = layout(&model(PanelBody::Connect(card.clone())), 1600.0, 2000.0);
        let block_y = |l: &ControlPanelLayout| {
            l.texts
                .iter()
                .find(|t| &*t.text == "prompt line 0")
                .unwrap()
                .clone()
        };
        let (name, line) = (
            row_hit(&wide.geometry, "connect.name", PanelPart::Body),
            block_y(&wide),
        );
        assert!(
            wide.geometry.rows.len() == 3 && name.x > line.pixel_x && name.y < line.pixel_y + 50.0
        );
        for text in [
            "Copied. Waiting for a to pair…",
            "Tailscale isn't up",
            "Connect an agent",
        ] {
            assert!(wide.texts.iter().any(|t| &*t.text == text), "{text} drawn");
        }
        let long_banner = "Windows Firewall blocks tailnet agents. Until it allows them the prompt won't work: Network above opens Remote agents.";
        let st = PanelStyle::resolve(&HashMap::new(), 1.0);
        let sub_color =
            |l: &ControlPanelLayout, s: &str| l.texts.iter().find(|t| &*t.text == s).unwrap().color;
        assert_eq!(
            sub_color(&wide, &card.subtitle),
            crate::text::rgba_to_srgb_u8(st.on_surface_variant)
        );
        card.subtitle = "Paused · Paste this into any agent session.".into();
        card.banners = vec![long_banner.into()];
        let narrow = layout(&model(PanelBody::Connect(card.clone())), 700.0, 2000.0);
        assert!(
            sub_color(&narrow, &card.subtitle) == crate::text::rgba_to_srgb_u8(st.caution)
                && row_hit(&narrow.geometry, "connect.name", PanelPart::Body).y
                    > block_y(&narrow).pixel_y
                && narrow
                    .texts
                    .iter()
                    .filter(|t| long_banner.contains(&*t.text) && !t.text.is_empty())
                    .count()
                    >= 2
        );
    }
}
