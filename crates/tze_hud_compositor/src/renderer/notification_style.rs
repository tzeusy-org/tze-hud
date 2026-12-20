//! Resolved notification-card and alert-banner styles from design tokens.

use std::collections::HashMap;

use tze_hud_config::tokens::{CANONICAL_TOKENS, px_scale};
use tze_hud_scene::types::{ChromeLocalState, NotificationPayload, Rect, RenderingPolicy, Rgba};

use super::control_panel::{MIN_TEXT_CONTRAST, contrast};
use super::token_colors::parse_hex_color;

/// The × glyph, drawn as text so its diagonals are antialiased.
pub(super) const DISMISS_GLYPH: &str = "\u{d7}";

/// The alert banner severity mark's glyph: `i` for info, `!` for caution
/// and critical.
pub(super) fn severity_glyph(urgency: u32) -> &'static str {
    if urgency >= 2 { "!" } else { "i" }
}

fn canonical(key: &str) -> &'static str {
    CANONICAL_TOKENS
        .iter()
        .find(|t| t.key == key)
        .map(|t| t.default_value)
        .unwrap_or_else(|| panic!("notification style token {key} must be canonical"))
}

pub(super) fn number(tokens: &HashMap<String, String>, key: &str) -> f32 {
    let parse = |v: &str| v.trim().trim_end_matches("px").parse::<f32>().ok();
    tokens
        .get(key)
        .and_then(|v| parse(v))
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| parse(canonical(key)))
        .expect("canonical notification number")
}

/// A logical-dp size token in physical px.
pub(super) fn dp(tokens: &HashMap<String, String>, key: &str) -> f32 {
    number(tokens, key) * px_scale(tokens)
}

pub(super) fn color(tokens: &HashMap<String, String>, key: &str) -> Rgba {
    tokens
        .get(key)
        .and_then(|v| parse_hex_color(v))
        .or_else(|| parse_hex_color(canonical(key)))
        .expect("canonical notification color")
}

/// `base` with `layer` composited over it at `opacity` (a state layer).
fn overlay(base: Option<Rgba>, layer: Rgba, opacity: f32) -> Rgba {
    match base {
        Some(b) => Rgba::new(
            b.r + (layer.r - b.r) * opacity,
            b.g + (layer.g - b.g) * opacity,
            b.b + (layer.b - b.b) * opacity,
            b.a + (1.0 - b.a) * opacity,
        ),
        None => Rgba::new(layer.r, layer.g, layer.b, opacity),
    }
}

/// Text contrast on `bg` (taken as opaque) that holds both at rest and under
/// one `hover` layer of `layer`: the lower of the two. Accent fallbacks gate on
/// this so a label that passes at rest cannot fail once its control is hovered.
pub(super) fn steady_contrast(text: Rgba, bg: Rgba, layer: Rgba, hover: f32) -> f32 {
    let opaque = Rgba { a: 1.0, ..bg };
    contrast(text, opaque).min(contrast(text, overlay(Some(opaque), layer, hover)))
}

/// Colours of one urgency level.
#[derive(Clone, Copy, Debug)]
pub(super) struct NotificationTone {
    /// Card fill, `opacity.notification` already applied.
    pub(super) fill: Rgba,
    /// The 1 dp hairline.
    pub(super) outline: Rgba,
    pub(super) title: Rgba,
    pub(super) body: Rgba,
    /// The severity mark's tint (alert banners); `None` draws no mark.
    pub(super) mark: Option<Rgba>,
    /// A destructive action's label: `color.error` on a neutral tone where
    /// it holds text contrast on the fill at rest and hovered, else the tone's
    /// own text role.
    destructive: Rgba,
    /// The hold sweep: `color.error.container`, or on a tone whose fill it
    /// would vanish into (the error card) the inverted pair's
    /// `color.on_error.container`.
    hold_fill: Rgba,
    /// The held label over [`Self::hold_fill`]: the other role of that pair.
    held_label: Rgba,
}

/// Pick the first candidate meeting `min` WCAG contrast against opaque `bg`,
/// else whichever candidate (or white/black) maximizes contrast.
pub(super) fn best_contrast(bg: Rgba, min: f32, candidates: &[Rgba]) -> Rgba {
    let opaque = Rgba { a: 1.0, ..bg };
    candidates
        .iter()
        .copied()
        .find(|&c| contrast(c, opaque) >= min)
        .unwrap_or_else(|| {
            candidates
                .iter()
                .copied()
                .chain([Rgba::WHITE, Rgba::BLACK])
                .max_by(|a, b| contrast(*a, opaque).total_cmp(&contrast(*b, opaque)))
                .unwrap_or(Rgba::WHITE)
        })
}

/// Non-text contrast (WCAG 1.4.11) a hold sweep or focus ring keeps.
pub(super) const MIN_SWEEP_CONTRAST: f32 = 3.0;
const MIN_HIT_TARGET_DP: f32 = 24.0;

/// One text line role (title, body or action label).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TextRole {
    pub(super) size: f32,
    pub(super) line_height: f32,
    pub(super) weight: u16,
}

/// The `size`, `line_height` and `weight` keys of one type role.
type RoleKeys = [&'static str; 3];
const TITLE: RoleKeys = [
    "type.notification.title.size",
    "type.notification.title.line_height",
    "type.notification.title.weight",
];
const BODY: RoleKeys = [
    "type.notification.body.size",
    "type.notification.body.line_height",
    "type.notification.body.weight",
];
const ALERT_TITLE: RoleKeys = [
    "type.alert.title.size",
    "type.alert.title.line_height",
    "type.alert.title.weight",
];
const ALERT_BODY: RoleKeys = [
    "type.alert.body.size",
    "type.alert.body.line_height",
    "type.alert.body.weight",
];
const ACTION: RoleKeys = [
    "type.body.m.size",
    "type.body.m.line_height",
    "type.label.m.weight",
];
const CHORD_HINT: RoleKeys = [
    "type.label.s.size",
    "type.label.s.line_height",
    "type.label.s.weight",
];

impl TextRole {
    fn resolve(
        tokens: &HashMap<String, String>,
        [size, line, weight]: RoleKeys,
        factor: f32,
    ) -> Self {
        Self {
            size: dp(tokens, size) * factor,
            line_height: dp(tokens, line) * factor,
            weight: number(tokens, weight) as u16,
        }
    }
    /// `TextItem::line_height_multiplier` for this role.
    pub(super) fn multiplier(&self) -> f32 {
        if self.size > 0.0 {
            self.line_height / self.size
        } else {
            1.0
        }
    }
}

/// The token keys one kind of notification surface reads; each array is
/// indexed by urgency 0-3.
struct Roles {
    fills: [&'static str; 4],
    outlines: [&'static str; 4],
    titles: [&'static str; 4],
    bodies: [&'static str; 4],
    /// Severity mark tints (alert banners only).
    marks: Option<[&'static str; 4]>,
    opacity: &'static str,
    padding_h: &'static str,
    padding_v: &'static str,
    /// Outer inset from the zone's sides and top, and between stacked
    /// surfaces; `None`: flush, stacked `space.s` apart.
    margin: Option<&'static str>,
    title: RoleKeys,
    body: RoleKeys,
    icon: &'static str,
    /// A lone message line takes the title role (else the body role).
    lone_title: bool,
    /// Draws a labeled session's caption (cards; never alert banners).
    captioned: bool,
}

const CARD: Roles = Roles {
    fills: [
        "color.notification.container.low",
        "color.notification.container",
        "color.caution.container",
        "color.error.container",
    ],
    outlines: [
        "color.notification.outline",
        "color.notification.outline",
        "color.notification.caution.outline",
        "color.notification.error.outline",
    ],
    titles: [
        "color.on_surface",
        "color.on_surface",
        "color.on_notification.caution",
        "color.on_notification.error",
    ],
    bodies: [
        "color.on_notification.variant",
        "color.on_notification.variant",
        "color.on_notification.caution",
        "color.on_notification.error",
    ],
    marks: None,
    opacity: "opacity.notification",
    padding_h: "space.notification",
    padding_v: "space.notification",
    margin: None,
    title: TITLE,
    body: BODY,
    icon: "space.xxl",
    lone_title: false,
    captioned: true,
};

const ALERT: Roles = Roles {
    fills: [
        "color.alert.container",
        "color.alert.container",
        "color.alert.caution.container",
        "color.alert.error.container",
    ],
    outlines: ["color.alert.outline"; 4],
    titles: [
        "color.on_alert",
        "color.on_alert",
        "color.on_alert",
        "color.on_alert.error",
    ],
    bodies: [
        "color.on_alert.variant",
        "color.on_alert.variant",
        "color.on_alert.variant",
        "color.on_alert.error",
    ],
    marks: Some([
        "color.severity.info",
        "color.severity.info",
        "color.severity.warning",
        "color.severity.critical",
    ]),
    opacity: "opacity.alert",
    padding_h: "space.alert.horizontal",
    padding_v: "space.alert.vertical",
    margin: Some("space.alert.margin"),
    title: ALERT_TITLE,
    body: ALERT_BODY,
    icon: "space.xl",
    lone_title: true,
    captioned: false,
};

/// Resolved notification-card style, all sizes in physical px.
#[derive(Clone, Debug)]
pub(super) struct NotificationStyle {
    /// Inset from the zone's sides and top (alert banners; cards are flush).
    pub(super) margin: f32,
    pub(super) padding_h: f32,
    pub(super) padding_v: f32,
    pub(super) hairline: f32,
    /// Left severity accent bar width & inset (alert banners with a visible mark).
    pub(super) accent_edge: f32,
    /// Ring stroke width for the alert severity mark.
    pub(super) mark_stroke: f32,
    /// Between stacked cards.
    pub(super) stack_gap: f32,
    pub(super) icon_size: f32,
    pub(super) icon_gap: f32,
    pub(super) title: TextRole,
    pub(super) body: TextRole,
    /// A lone message line (no title): the body role on a card, the title
    /// role on a banner.
    pub(super) lone: TextRole,
    captioned: bool,
    progress_height: f32,
    progress_gap: f32,
    progress_track: Rgba,
    /// The dismiss button: a square as tall as the title line.
    pub(super) dismiss_size: f32,
    pub(super) dismiss_gap: f32,
    pub(super) dismiss_glyph: TextRole,
    pub(super) action_height: f32,
    pub(super) action_padding: f32,
    pub(super) action_label: TextRole,
    pub(super) chord_hint: TextRole,
    pub(super) action_gap: f32,
    pub(super) action_row_gap: f32,
    pub(super) control_radius: f32,
    pub(super) focus_width: f32,
    pub(super) focus_offset: f32,
    pub(super) min_hit_target: f32,
    hover: f32,
    pressed: f32,
    on_surface: Rgba,
    primary: Rgba,
    primary_container: Rgba,
    on_primary_container: Rgba,
    error: Rgba,
    focus: Rgba,
    tones: [NotificationTone; 4],
}

impl NotificationStyle {
    /// The notification-card style (`notification-area` and any other zone
    /// but `alert-banner`).
    pub(super) fn resolve(tokens: &HashMap<String, String>, policy: &RenderingPolicy) -> Self {
        Self::resolve_roles(&CARD, tokens, policy)
    }

    /// The style of `zone_name`'s notifications: alert banners read the
    /// alert roles, every other zone the card roles.
    pub(super) fn for_zone(
        zone_name: &str,
        tokens: &HashMap<String, String>,
        policy: &RenderingPolicy,
    ) -> Self {
        if super::token_colors::is_alert_banner_zone(zone_name) {
            Self::resolve_roles(&ALERT, tokens, policy)
        } else {
            Self::resolve(tokens, policy)
        }
    }

    /// Resolve from the zone's (monitor-scaled) token map. Zone policy
    /// sizes keep precedence (margins, radius, title size and weight, fill
    /// opacity); colours are token roles, restyled through
    /// `[design_tokens]`. Whether a card has a backdrop at all stays the
    /// policy's `backdrop` switch, checked by the callers.
    fn resolve_roles(
        roles: &Roles,
        tokens: &HashMap<String, String>,
        policy: &RenderingPolicy,
    ) -> Self {
        let title_token = dp(tokens, roles.title[0]);
        // An explicit title size scales the whole type ramp with it.
        let factor = policy
            .font_size_px
            .filter(|s| s.is_finite() && *s > 0.0 && title_token > 0.0)
            .map_or(1.0, |s| s / title_token);
        let mut title = TextRole::resolve(tokens, roles.title, factor);
        if let Some(weight) = policy.font_weight {
            title.weight = weight;
        }
        let body = TextRole::resolve(tokens, roles.body, factor);
        let action_label = TextRole::resolve(tokens, ACTION, factor);
        let chord_hint = TextRole::resolve(tokens, CHORD_HINT, factor);
        let opacity = policy
            .backdrop_opacity
            .unwrap_or_else(|| number(tokens, roles.opacity))
            .clamp(0.0, 1.0);
        let error = color(tokens, "color.error");
        let error_container = color(tokens, "color.error.container");
        let on_error_container = color(tokens, "color.on_error.container");
        let hover = number(tokens, "state.hover.opacity").clamp(0.0, 1.0);
        let on_surface = color(tokens, "color.on_surface");
        let tones = std::array::from_fn(|i| {
            let mut fill = color(tokens, roles.fills[i]);
            let title = color(tokens, roles.titles[i]);
            let opaque = Rgba { a: 1.0, ..fill };
            fill.a *= opacity;
            let (hold_fill, held_label) = if contrast(error_container, opaque) >= MIN_SWEEP_CONTRAST
            {
                (error_container, on_error_container)
            } else {
                (on_error_container, error_container)
            };
            NotificationTone {
                fill,
                outline: color(tokens, roles.outlines[i]),
                title,
                destructive: Some(error)
                    .filter(|e| {
                        i <= 1
                            && steady_contrast(*e, opaque, on_surface, hover) >= MIN_TEXT_CONTRAST
                    })
                    .unwrap_or(title),
                hold_fill,
                held_label,
                body: color(tokens, roles.bodies[i]),
                mark: roles
                    .marks
                    .map(|marks| color(tokens, marks[i]))
                    .filter(|c| c.a > 0.0),
            }
        });
        let margin = roles.margin.map_or(0.0, |key| dp(tokens, key));
        Self {
            margin,
            padding_h: policy
                .margin_horizontal
                .or(policy.margin_px)
                .unwrap_or_else(|| dp(tokens, roles.padding_h)),
            padding_v: policy
                .margin_vertical
                .or(policy.margin_px)
                .unwrap_or_else(|| dp(tokens, roles.padding_v)),
            hairline: dp(tokens, "stroke.border.width"),
            accent_edge: dp(tokens, "space.xs"),
            mark_stroke: dp(tokens, "focus.ring.width").max(dp(tokens, "stroke.border.width")),
            stack_gap: if roles.margin.is_some() {
                margin
            } else {
                dp(tokens, "space.s")
            },
            icon_size: dp(tokens, roles.icon),
            icon_gap: dp(tokens, "space.m"),
            dismiss_size: title.line_height,
            dismiss_gap: dp(tokens, "space.s"),
            // The × glyph fills the title line box (its cross spans about
            // half the em), like the mock's 16 dp icon in a 28 dp button.
            dismiss_glyph: TextRole {
                size: title.line_height,
                ..title
            },
            lone: if roles.lone_title { title } else { body },
            captioned: roles.captioned,
            progress_height: dp(tokens, "progress.track.height"),
            progress_gap: dp(tokens, "space.xs"),
            progress_track: color(tokens, "color.outline.variant"),
            title,
            body,
            action_height: dp(tokens, "space.xxl"),
            action_padding: dp(tokens, "space.m"),
            action_label,
            chord_hint,
            action_gap: dp(tokens, "space.xs"),
            action_row_gap: dp(tokens, "space.m"),
            control_radius: dp(tokens, "shape.s"),
            focus_width: dp(tokens, "focus.ring.width"),
            focus_offset: dp(tokens, "focus.ring.offset"),
            min_hit_target: MIN_HIT_TARGET_DP * px_scale(tokens),
            hover,
            pressed: number(tokens, "state.pressed.opacity").clamp(0.0, 1.0),
            on_surface,
            primary: color(tokens, "color.primary"),
            primary_container: color(tokens, "color.primary.container"),
            on_primary_container: color(tokens, "color.on_primary.container"),
            error,
            focus: color(tokens, "color.primary"),
            tones,
        }
    }

    /// Urgency 0 and 1 neutral (each its own fill), 2 caution, 3 (and
    /// above) error.
    pub(super) fn tone(&self, urgency: u32) -> NotificationTone {
        self.tones[urgency.min(3) as usize]
    }

    /// Text column inset from the card's left edge.
    pub(super) fn text_left(&self, icon_shown: bool) -> f32 {
        self.padding_h
            + if icon_shown {
                self.icon_size + self.icon_gap
            } else {
                0.0
            }
    }

    /// Height of the text block alone (padding, title and body lines).
    pub(super) fn text_block_height(&self, has_title: bool) -> f32 {
        2.0 * self.padding_v
            + if has_title {
                self.title.line_height + self.body.line_height
            } else {
                self.lone.line_height
            }
    }

    /// The session caption line above the title: the body role, so it never
    /// competes with the title; nothing for an unlabeled publication.
    pub(super) fn caption_height(&self, caption: Option<&str>) -> f32 {
        self.caption(caption).map_or(0.0, |_| self.body.line_height)
    }

    pub(super) fn progress_reserve(&self, payload: &NotificationPayload) -> f32 {
        if payload.progress.is_some() && self.progress_height > 0.0 {
            self.progress_gap + self.progress_height
        } else {
            0.0
        }
    }

    /// Track and fill for the progress strip between the text and actions.
    pub(super) fn progress_bar(
        &self,
        card: Rect,
        payload: &NotificationPayload,
        caption: Option<&str>,
    ) -> Option<[(Rect, Rgba); 2]> {
        let fraction = payload.progress?;
        let width = card.width - 2.0 * self.padding_h;
        let header_h = if payload.blocks.is_empty() {
            self.text_block_height(!payload.title.is_empty()) - self.padding_v
        } else {
            let text_h = match (!payload.title.is_empty(), !payload.text.is_empty()) {
                (true, true) => self.title.line_height + self.body.line_height,
                (true, false) => self.title.line_height,
                (false, true) => self.lone.line_height,
                (false, false) => 0.0,
            };
            self.padding_v + text_h
        };
        let y = self.caption_height(caption) + header_h + self.progress_gap;
        if width <= 0.0 || self.progress_height <= 0.0 || y + self.progress_height > card.height {
            return None;
        }
        let track = Rect::new(
            card.x + self.padding_h,
            card.y + y,
            width,
            self.progress_height,
        );
        let fill = Rect::new(track.x, track.y, width * fraction, track.height);
        Some([(track, self.progress_track), (fill, self.primary)])
    }

    /// The caption this style draws: a card's, never a banner's.
    pub(super) fn caption<'a>(&self, caption: Option<&'a str>) -> Option<&'a str> {
        caption.filter(|_| self.captioned)
    }

    /// The severity mark of a publication at `urgency` (alert banners), when
    /// no agent icon takes the icon column.
    pub(super) fn mark(&self, urgency: u32, agent_icon: bool) -> Option<Rgba> {
        (!agent_icon).then(|| self.tone(urgency).mark).flatten()
    }

    /// Bounds of the icon column's square (agent icon or severity mark) in a
    /// card at (`x`, `slot_y`): at the padding, centred on the text block
    /// below any caption.
    pub(super) fn icon_bounds(
        &self,
        x: f32,
        slot_y: f32,
        has_title: bool,
        caption: Option<&str>,
    ) -> tze_hud_scene::types::Rect {
        let text_h = self.text_block_height(has_title);
        tze_hud_scene::types::Rect::new(
            x + self.padding_h,
            slot_y + self.caption_height(caption) + (text_h - self.icon_size).max(0.0) * 0.5,
            self.icon_size,
            self.icon_size,
        )
    }

    /// Fill of a control in `state` over its idle fill: pressed wins over
    /// hovered (the `state.*` layers of `color.on_surface`).
    pub(super) fn control_fill(&self, state: ChromeLocalState, idle: Option<Rgba>) -> Option<Rgba> {
        if state.pressed {
            Some(overlay(idle, self.on_surface, self.pressed))
        } else if state.hovered {
            Some(overlay(idle, self.on_surface, self.hover))
        } else {
            idle
        }
    }

    /// Idle fill of action `index`: only the primary action (the first that
    /// is not destructive) is filled.
    pub(super) fn action_fill(&self, payload: &NotificationPayload, index: usize) -> Option<Rgba> {
        (payload.primary_action() == Some(index)).then_some(self.primary_container)
    }

    /// Label colour of action `index`: the filled primary action's
    /// on-container role; a destructive one its tone's destructive label;
    /// the other transparent ones `color.primary` on a neutral card where it
    /// holds text contrast at rest and hovered, else the tone's own text role
    /// (primary blue does not hold contrast on caution/error containers).
    /// Over a hold fill, the tone's held label.
    pub(super) fn action_label_color(
        &self,
        payload: &NotificationPayload,
        index: usize,
        held: bool,
    ) -> Rgba {
        let tone = self.tone(payload.urgency);
        if held {
            tone.held_label
        } else if payload.primary_action() == Some(index) {
            self.on_primary_container
        } else if payload
            .actions
            .get(index)
            .is_some_and(|a| a.is_destructive())
        {
            tone.destructive
        } else if payload.urgency <= 1
            && steady_contrast(self.primary, tone.fill, self.on_surface, self.hover)
                >= MIN_TEXT_CONTRAST
        {
            self.primary
        } else {
            tone.title
        }
    }

    /// The first candidate holding `min` on `bg` both at rest and under one
    /// hover layer ([`steady_contrast`]), for colours drawn on a control's own
    /// surface. Where none holds in both states the palette cannot meet the
    /// rule there; the resting pick ([`best_contrast`]) keeps the colour the
    /// control's other text uses.
    fn steady_best(&self, bg: Rgba, min: f32, candidates: &[Rgba]) -> Rgba {
        candidates
            .iter()
            .copied()
            .find(|&c| steady_contrast(c, bg, self.on_surface, self.hover) >= min)
            .unwrap_or_else(|| best_contrast(bg, min, candidates))
    }

    /// Error text on a hoverable control (a failed action, the Go to cue):
    /// judged at rest and hovered so it cannot drop below AA under the pointer.
    pub(super) fn error_text_on(&self, bg: Rgba, fallback: Rgba) -> Rgba {
        self.steady_best(
            bg,
            MIN_TEXT_CONTRAST,
            &[self.error, fallback, self.on_surface],
        )
    }

    pub(super) fn action_error_color(&self, payload: &NotificationPayload, index: usize) -> Rgba {
        let bg = self
            .action_fill(payload, index)
            .unwrap_or_else(|| self.tone(payload.urgency).fill);
        self.error_text_on(bg, self.action_label_color(payload, index, false))
    }

    /// A destructive action's hairline outline: `color.error` on every tone.
    pub(super) fn destructive_outline(&self) -> Rgba {
        self.error
    }

    /// The fill that sweeps across a held destructive action on a card of
    /// `urgency`.
    pub(super) fn hold_fill(&self, urgency: u32) -> Rgba {
        self.tone(urgency).hold_fill
    }

    /// Contrast-guarded focus ring colour (>=3:1 against `bg`). The ring
    /// usually sits outside its control, on the card, which takes no hover.
    pub(super) fn focus_color_on(&self, bg: Rgba, tone: NotificationTone) -> Rgba {
        best_contrast(bg, MIN_SWEEP_CONTRAST, &self.focus_candidates(tone))
    }

    /// Focus ring colour for a ring drawn over its control's edge (no ring
    /// offset): >=3:1 against the control's idle surface `bg` at rest and
    /// hovered.
    pub(super) fn focus_color_on_control(&self, bg: Rgba, tone: NotificationTone) -> Rgba {
        self.steady_best(bg, MIN_SWEEP_CONTRAST, &self.focus_candidates(tone))
    }

    fn focus_candidates(&self, tone: NotificationTone) -> [Rgba; 3] {
        [self.focus, tone.title, self.on_surface]
    }
}

pub(super) fn go_to_label(
    cue: Option<tze_hud_scene::graph::overlay::GoToCue>,
) -> std::borrow::Cow<'static, str> {
    use tze_hud_scene::graph::overlay::GoToCue;
    match cue {
        None => "Go to".into(),
        Some(GoToCue::Switching) => "Switching…".into(),
        Some(GoToCue::NotFound) => "Window not found".into(),
        Some(GoToCue::Ambiguous(n)) => format!("{n} windows match").into(),
        Some(GoToCue::Blocked) => "Windows blocked the switch".into(),
    }
}

/// The fixed caption-row affordance and its current owner-only feedback.
pub(super) fn go_to_control(
    scene: &tze_hud_scene::graph::SceneGraph,
    record: &tze_hud_scene::ZonePublishRecord,
    style: &NotificationStyle,
    card: Rect,
    font: tze_hud_scene::types::FontFamily,
    fonts: &mut glyphon::FontSystem,
) -> Option<(Rect, Option<tze_hud_scene::graph::overlay::GoToCue>)> {
    style.caption(record.caption.as_deref())?;
    if scene
        .overlay
        .notification_choices
        .contains_key(&record.publication_id)
    {
        return None;
    }
    let state = scene
        .overlay
        .notification_go_to
        .get(&record.publication_id)?;
    if !state.available {
        return None;
    }
    let row_width = (card.width - 2.0 * style.padding_h).max(1.0);
    let label = go_to_label(state.cue);
    let shaped =
        crate::text::single_line_width(fonts, &label, style.body.size, font, style.body.weight)
            .ceil();
    let pad = style.action_gap;
    let width = (shaped + 2.0 * pad)
        .max(style.min_hit_target)
        .min(row_width);
    let height = style
        .body
        .line_height
        .max(style.min_hit_target)
        .min(card.height)
        .max(1.0);
    let split_y = card.y + style.padding_v + style.body.line_height;
    let cy = card.y + style.padding_v + style.body.line_height * 0.5;
    let max_y = (split_y - height)
        .min(card.y + card.height - height)
        .max(card.y);
    let y = (cy - height * 0.5).clamp(card.y, max_y);
    Some((
        Rect::new(
            card.x + card.width - style.padding_h - width,
            y,
            width,
            height,
        ),
        state.cue,
    ))
}

/// Bounds of a notification's dismiss × (>=24dp scaled hit target centered on title row).
pub(super) fn dismiss_bounds(
    zone_name: &str,
    tokens: &HashMap<String, String>,
    policy: &RenderingPolicy,
    card: Rect,
    caption: Option<&str>,
) -> Rect {
    let style = NotificationStyle::for_zone(zone_name, tokens, policy);
    let visual = style.dismiss_size;
    let size = visual.max(style.min_hit_target);
    let top = (style.padding_v + style.caption_height(caption)).min((card.height - 1.0).max(0.0));
    let cx = card.x + card.width - style.padding_h - visual * 0.5;
    let cy = card.y + top + visual * 0.5;
    let w = size.min(card.width).max(1.0);
    let h = size.min(card.height).max(1.0);
    let x = (cx - w * 0.5).clamp(card.x, (card.x + card.width - w).max(card.x));
    let min_y = if style.caption(caption).is_some() {
        (card.y + top).min((card.y + card.height - h).max(card.y))
    } else {
        card.y
    };
    let y = (cy - h * 0.5).clamp(min_y, (card.y + card.height - h).max(min_y));
    Rect::new(x, y, w, h)
}
