//! The panel's pure core: the open/pause state machine, the view model built
//! from section rows, and keyboard/pointer handling. No I/O and no clock, so
//! every behaviour here is unit-tested directly; the task in `mod.rs` only
//! gathers rows, runs the resulting [`Effect`]s and publishes the model.

use tze_hud_compositor::{
    ControlPanelGeometry, ControlPanelModel, PanelBadge, PanelBody, PanelCaret, PanelChip,
    PanelConnect, PanelControl, PanelFocus, PanelHitTarget, PanelItem, PanelPart, PanelSection,
    PanelTone,
};
use tze_hud_input::composer_draft::{ComposerDraft, EditOutcome, MAX_DRAFT_BYTES};
use tze_hud_scene::config::ChordRole;

use super::connect::{self, ConnectPage, ConnectView};
use super::row::{Control, Edit, Row};
use super::search::{Haystack, score};
use super::sections::NetworkSection;

// ─── Chords ──────────────────────────────────────────────────────────────────

/// What the panel does when it opens or closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelChange {
    Open(ChordRole),
    Close,
    Keep,
}

/// The decision for one chord press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChordOutcome {
    /// Pause (`Some(true)`) or resume (`Some(false)`) agents.
    pub pause: Option<bool>,
    pub panel: PanelChange,
    /// Show Connect an agent (the pairing chord).
    pub connect: bool,
}

/// The chord state machine (spec CP-1):
///
/// ```text
/// Closed --pause chord--> Open(paused, opened_by=Pause)
/// Closed --panel chord--> Open(running, opened_by=Panel)
/// Open   --pause chord--> toggle pause; if opened_by=Pause and now running: close
/// Open   --panel chord--> close, resuming agents if paused
/// Closed --pairing chord--> Open(running, opened_by=Pairing) at Connect
/// Open   --pairing chord--> show Connect (pause unchanged)
/// any    --hide chord-->    unchanged (the task toggles Hide all)
/// ```
///
/// Closing always resumes, so "paused with the panel closed" cannot happen.
impl ChordOutcome {
    const fn of(pause: Option<bool>, panel: PanelChange) -> Self {
        Self {
            pause,
            panel,
            connect: false,
        }
    }
}

pub(crate) fn on_chord(
    opened_by: Option<ChordRole>,
    paused: bool,
    chord: ChordRole,
) -> ChordOutcome {
    use ChordOutcome as O;
    use PanelChange::*;
    match (opened_by, chord) {
        // The main-thread card route sends this only after finding a question.
        // Never open settings or change pause state from the answer chord.
        // Hide all is a visibility edit the panel task makes itself; the
        // chord never opens, closes, pauses or resumes anything.
        (_, ChordRole::Hide) => O::of(None, Keep),
        (opened, ChordRole::Answer) => O::of(
            None,
            if opened.is_some() && !paused {
                Close
            } else {
                Keep
            },
        ),
        (None, ChordRole::Pause) => O::of((!paused).then_some(true), Open(ChordRole::Pause)),
        (None, ChordRole::Panel) => O::of(None, Open(ChordRole::Panel)),
        (Some(by), ChordRole::Pause) => {
            let now_paused = !paused;
            let close = by == ChordRole::Pause && !now_paused;
            O::of(Some(now_paused), if close { Close } else { Keep })
        }
        (Some(_), ChordRole::Panel) => O::of(paused.then_some(false), Close),
        (opened_by, ChordRole::Pairing) => ChordOutcome {
            pause: None,
            panel: if opened_by.is_some() {
                Keep
            } else {
                Open(ChordRole::Pairing)
            },
            connect: true,
        },
    }
}

// ─── Quick actions ───────────────────────────────────────────────────────────

/// How a quick action is reached from the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Accelerator {
    /// Alt+letter while the panel is open.
    Alt(char),
    /// The global pause chord.
    PauseChord,
    /// Ctrl+− / Ctrl+= step the row.
    CtrlMinusEquals,
}

/// A row promoted to a large header tile. A tile shows only while its row
/// exists, so a quick action never points at nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuickAction {
    pub row: &'static str,
    pub accelerator: Accelerator,
}

impl QuickAction {
    const fn new(row: &'static str, accelerator: Accelerator) -> Self {
        Self { row, accelerator }
    }
}

/// The fixed quick-action set, left to right (spec CP-12). Rows that no
/// section offers yet are skipped.
pub(crate) const QUICK_ACTIONS: &[QuickAction] = &[
    QuickAction::new("visibility.hide_all", Accelerator::Alt('h')),
    QuickAction::new("agents.pause", Accelerator::PauseChord),
    QuickAction::new("appearance.zoom", Accelerator::CtrlMinusEquals),
    QuickAction::new("appearance.theme", Accelerator::Alt('t')),
    QuickAction::new("agents.connect", Accelerator::Alt('c')),
];

// ─── Open state ──────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FieldEdit {
    row: String,
    draft: ComposerDraft,
    changed: bool,
    at_capacity: bool,
    clipboard_error: Option<String>,
}

impl FieldEdit {
    fn begin(row: &str, text: &str, selected: bool) -> Self {
        let cap = if row == connect::NAME {
            connect::NAME_MAX
        } else {
            MAX_DRAFT_BYTES
        };
        let mut draft = ComposerDraft::new(cap);
        let at_capacity = draft.paste(text) == EditOutcome::AtCapacity;
        if selected {
            draft.select_all();
        }
        Self {
            row: row.to_owned(),
            draft,
            changed: false,
            at_capacity,
            clipboard_error: None,
        }
    }

    pub(super) fn same_input(&self, other: &Self) -> bool {
        self.row == other.row
            && self.draft == other.draft
            && self.changed == other.changed
            && self.at_capacity == other.at_capacity
    }

    fn clipboard_error(&mut self, error: String) {
        self.clipboard_error = Some(error);
    }

    fn change(&mut self, change: impl FnOnce(&mut ComposerDraft) -> EditOutcome) {
        self.clipboard_error = None;
        let outcome = change(&mut self.draft);
        match outcome {
            EditOutcome::AtCapacity => self.at_capacity = true,
            EditOutcome::Mutated => self.at_capacity = false,
            EditOutcome::Unchanged | EditOutcome::Suspended => {}
        }
        if matches!(outcome, EditOutcome::Mutated | EditOutcome::AtCapacity) {
            self.changed = true;
        }
    }

    fn caret(&self) -> PanelCaret {
        PanelCaret {
            cursor: self.draft.cursor(),
            anchor: self.draft.selection_anchor(),
        }
    }
}

/// Search text past this many bytes adds nothing; pastes are cut here.
const SEARCH_MAX: usize = 256;

/// Everything the panel remembers while open. Gone when it closes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Open {
    pub opened_by: ChordRole,
    pub location: super::PanelLocation,
    /// The search text, with its own caret and selection.
    search: ComposerDraft,
    pub focus: PanelFocus,
    pub hover: Option<PanelHitTarget>,
    pub scroll: f32,
    /// The action row waiting for a second Enter/click to confirm.
    pub confirming: Option<String>,
    /// The last failed edit: (row id, message), shown on that row.
    pub error: Option<(String, String)>,
    /// Windows refused (or the owner moved) keyboard focus.
    pub focus_refused: bool,
    /// Why the last search clipboard shortcut failed, until the next edit.
    search_notice: Option<String>,
    /// The query just changed: focus the best match on the next build.
    pub focus_first_result: bool,
    /// Ordinary typing still edits the query after automatic result focus.
    /// Explicit navigation or activation gives Space back to the control.
    typing_search: bool,
    /// Connect an agent is showing in place of the sections.
    pub connect: Option<ConnectPage>,
    /// A local field draft. Enter submits it as [`Edit::Text`]; Esc or
    /// moving away drops it. Connect's name remains its existing local form.
    pub editing: Option<FieldEdit>,
    /// The field draft last submitted with Enter, restored if validation fails.
    submitted: Option<FieldEdit>,
    /// Explicit field selection (click or Enter), distinct from search's
    /// automatic result focus and from the replacement text not yet typed.
    selected_field: Option<String>,
    /// A previewing choice showing an option it has not saved: Enter or a
    /// click keeps it; Esc, moving away or closing reverts it.
    pub preview: Option<String>,
    /// Scroll the focused row into view once the compositor has laid it out
    /// (after a jump to a row the current layout does not hold).
    pub reveal: bool,
}

impl Open {
    pub(crate) fn new(opened_by: ChordRole) -> Self {
        Self {
            opened_by,
            location: super::PanelLocation::default(),
            search: ComposerDraft::new(SEARCH_MAX),
            focus: PanelFocus::Search,
            hover: None,
            scroll: 0.0,
            confirming: None,
            error: None,
            focus_refused: false,
            search_notice: None,
            focus_first_result: false,
            typing_search: false,
            connect: None,
            editing: None,
            submitted: None,
            selected_field: None,
            preview: None,
            reveal: false,
        }
    }

    /// The search text typed so far.
    pub(crate) fn query(&self) -> &str {
        self.search.text()
    }

    fn clear_search(&mut self) {
        self.search = ComposerDraft::new(SEARCH_MAX);
    }

    fn clear_edit(&mut self) {
        self.editing = None;
        self.submitted = None;
        self.selected_field = None;
    }

    fn search_caret(&self) -> Option<PanelCaret> {
        search_typing(self).then(|| PanelCaret {
            cursor: self.search.cursor(),
            anchor: self.search.selection_anchor(),
        })
    }

    /// A fresh pairing card starts a new name draft, including when it
    /// replaces another card focused on the same row.
    pub(super) fn show_connect(&mut self, page: ConnectPage) {
        self.connect = Some(page);
        self.clear_edit();
        self.clear_search();
        self.confirming = None;
        self.scroll = 0.0;
        self.focus = PanelFocus::Row(connect::NAME.to_owned());
    }

    /// Record whether the last field submission succeeded; on validation
    /// failure, restore the user's draft selected in place for inline correction.
    pub(crate) fn applied(&mut self, row: &str, ok: bool) {
        if self.submitted.as_ref().is_none_or(|e| e.row != row) {
            return;
        }
        if let Some(mut edit) = self.submitted.take()
            && !ok
            && self.editing.is_none()
            && self.focus == PanelFocus::Row(row.to_owned())
        {
            edit.draft.select_all();
            self.editing = Some(edit);
            self.selected_field = Some(row.to_owned());
        }
    }

    /// The row id behind the focus (a row, or a tile's row).
    fn focused_row<'a>(&'a self, nav: &'a Nav) -> Option<&'a str> {
        match &self.focus {
            PanelFocus::Row(id) => Some(id),
            PanelFocus::Tile(i) => nav.tiles.get(*i).map(String::as_str),
            PanelFocus::Search => None,
        }
    }

    /// The preview to revert because focus left its row, if any.
    pub(crate) fn left_preview(&mut self, nav: &Nav) -> Option<String> {
        let row = self.preview.as_deref()?;
        if self.focused_row(nav) == Some(row) {
            return None;
        }
        self.preview.take()
    }
}

// ─── View ────────────────────────────────────────────────────────────────────

/// One section's current rows.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SectionRows {
    pub id: &'static str,
    pub title: &'static str,
    pub rows: Vec<Row>,
}

/// Facts the view shows that no section owns.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ViewContext {
    pub paused: bool,
    /// The header's state line: each section's summary, joined.
    pub state_line: String,
    /// The pause chord as shown on its tile (e.g. `Ctrl+Shift+F12`).
    pub pause_chord: String,
    /// Connect an agent as it stands, while its page is open.
    pub connect: Option<ConnectView>,
}

/// The focus order the keyboard walks, from the last build.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Nav {
    /// Row id behind each tile.
    pub tiles: Vec<String>,
    /// Each tile's control (its row may be filtered out of `rows` by a
    /// search, but the tile still acts).
    pub tile_controls: Vec<Control>,
    /// Rows in reading order with their controls.
    pub rows: Vec<(String, Control)>,
    /// Index into `rows` where each listed section starts (sections view).
    pub sections: Vec<usize>,
    /// Rows that offer `Reset` (from every section, listed or not).
    pub resettable: Vec<String>,
    /// Choice rows whose keyboard steps preview first.
    pub previews: Vec<String>,
}

impl Nav {
    fn row_index(&self, id: &str) -> Option<usize> {
        self.rows.iter().position(|(r, _)| r == id)
    }

    pub(super) fn control(&self, id: &str) -> Option<&Control> {
        self.rows
            .iter()
            .find(|(r, _)| r == id)
            .map(|(_, c)| c)
            .or_else(|| {
                let i = self.tiles.iter().position(|t| t == id)?;
                self.tile_controls.get(i)
            })
    }
}

fn tile_shortcut(accelerator: Accelerator, ctx: &ViewContext) -> String {
    match accelerator {
        Accelerator::Alt(c) => format!("Alt+{}", c.to_ascii_uppercase()),
        Accelerator::PauseChord => ctx.pause_chord.clone(),
        Accelerator::CtrlMinusEquals => "Ctrl+− / Ctrl+=".to_owned(),
    }
}

fn item_for(row: &Row, open: &Open, context: Option<&str>) -> PanelItem {
    let control = match &row.control {
        Control::ReadOnly { text, mono } => PanelControl::ReadOnly {
            text: text.clone(),
            mono: *mono,
        },
        Control::Toggle(on) | Control::Grant { on, .. } => PanelControl::Toggle(*on),
        Control::Disclosure { open, text } => PanelControl::Value {
            text: format!("{} {text}", if *open { "▾" } else { "▸" }),
            mono: false,
        },
        Control::Choice { options, selected } => {
            PanelControl::Choice(options.get(*selected).cloned().unwrap_or_default())
        }
        Control::Stepper { text } => PanelControl::Stepper(text.clone()),
        Control::Action { .. } => PanelControl::Action,
        Control::Field { text, .. } => match &open.editing {
            Some(edit) if edit.row == row.id => PanelControl::Field {
                text: edit.draft.text().to_owned(),
                caret: Some(edit.caret()),
            },
            _ => PanelControl::Field {
                text: text.clone(),
                caret: (open.selected_field.as_deref() == Some(&row.id)
                    || (row.id == connect::NAME && typing_name(open)))
                .then_some(PanelCaret {
                    cursor: text.len(),
                    anchor: if row.id == connect::NAME
                        && open.connect.as_ref().is_some_and(|p| !p.suggested)
                    {
                        text.len()
                    } else {
                        0
                    },
                }),
            },
        },
    };
    let mut item = PanelItem {
        id: row.id.clone(),
        label: row.label.clone(),
        detail: row.detail.clone(),
        detail_tone: row.detail_tone,
        context: context.map(str::to_owned),
        control,
        badge: row.badge.clone(),
        shortcut: None,
        emphasis: if row.caution {
            PanelTone::Caution
        } else {
            PanelTone::Normal
        },
        status: row.status,
        reset: row.reset,
        indent: row.indent,
        placeholder: row.placeholder.clone(),
    };
    if open.preview.as_deref() == Some(&row.id) {
        item.detail = Some("Preview · Enter keeps it · Esc restores".to_owned());
        item.detail_tone = PanelTone::Normal;
    }
    let field_hint = if open.editing.as_ref().is_some_and(|e| e.row == row.id) {
        Some("Enter saves · Esc cancels")
    } else if open.selected_field.as_deref() == Some(&row.id) {
        Some("Type to replace · Esc cancels")
    } else {
        None
    };
    if let Some(hint) = field_hint.filter(|_| row.id != connect::NAME) {
        item.detail = Some(match &row.detail {
            Some(d) => format!("{hint} · {d}"),
            None => hint.to_owned(),
        });
        item.detail_tone = PanelTone::Normal;
    }
    let err = open
        .editing
        .as_ref()
        .filter(|e| e.row == row.id)
        .and_then(|e| {
            e.clipboard_error.clone().or_else(|| {
                e.at_capacity
                    .then(|| "Text is too long · Shorten it before saving".to_owned())
            })
        })
        .or_else(|| {
            open.error
                .as_ref()
                .filter(|(id, _)| *id == row.id)
                .map(|(_, m)| m.clone())
        });
    if let Some(msg) = err {
        item.detail = Some(msg);
        item.detail_tone = PanelTone::Danger;
    }
    if open.confirming.as_deref() == Some(&row.id)
        && let Some(question) = pending_question(&row.control)
    {
        item.detail = Some(question.to_owned());
        item.detail_tone = PanelTone::Danger;
        item.emphasis = PanelTone::Danger;
        item.badge = Some(PanelBadge {
            text: "Enter to confirm · Esc to cancel".into(),
            tone: PanelTone::Danger,
        });
    }
    item
}

/// The question a row awaiting confirmation shows: what its confirmed edit
/// (activate, switch on, or save a changed field) would ask.
fn pending_question(control: &Control) -> Option<&str> {
    if let Control::Field {
        confirm: Some(question),
        ..
    } = control
    {
        return Some(question);
    }
    [Edit::Activate, Edit::Set(true)]
        .into_iter()
        .find_map(|edit| control.confirm_for(&edit))
}

/// Rows matching `query`, best first (ties keep panel order). Non-overridden
/// raw tokens rank below ordinary settings whenever ordinary rows match.
fn search_results<'a>(query: &str, sections: &'a [SectionRows]) -> Vec<(&'a Row, &'a str)> {
    let mut scored: Vec<(bool, u32, &Row, &str)> = sections
        .iter()
        .flat_map(|s| s.rows.iter().map(move |r| (s.id, r, s.title)))
        .filter_map(|(sid, row, title)| {
            score(query, &Haystack::of(row, title)).map(|n| {
                let raw_default = sid == "tokens" && row.id != "tokens.reset_all" && !row.reset;
                (raw_default, n, row, title)
            })
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    scored
        .into_iter()
        .map(|(_, _, row, title)| (row, title))
        .collect()
}

/// The closed disclosure row a collapsed row `id` sits under: the nearest
/// disclosure above it in its section.
fn collapsed_parent(sections: &[SectionRows], id: &str) -> Option<String> {
    sections.iter().find_map(|s| {
        let at = s.rows.iter().position(|r| r.id == id && r.collapsed)?;
        s.rows[..at]
            .iter()
            .rev()
            .find(|r| matches!(r.control, Control::Disclosure { .. }))
            .map(|r| r.id.clone())
    })
}

/// Build the model the compositor draws, and the focus order, from `open`
/// and the sections' current rows. Repairs focus when its row went away.
pub(crate) fn build(
    open: &mut Open,
    sections: &[SectionRows],
    ctx: &ViewContext,
) -> (ControlPanelModel, Nav) {
    let find = |id: &str| sections.iter().flat_map(|s| &s.rows).find(|r| r.id == id);
    // A refreshed row may disappear/change control, or Connect may take
    // focus outside this core. Neither leaves an editor behind.
    let field = match &open.focus {
        PanelFocus::Row(id) if typing_name(open) => Some(id.as_str()),
        PanelFocus::Row(id)
            if open.connect.is_none()
                && find(id).is_some_and(|r| matches!(r.control, Control::Field { .. })) =>
        {
            Some(id.as_str())
        }
        _ => None,
    };
    if open
        .selected_field
        .as_deref()
        .is_some_and(|id| Some(id) != field)
    {
        open.selected_field = None;
    }
    if open
        .editing
        .as_ref()
        .is_some_and(|edit| Some(edit.row.as_str()) != field)
    {
        open.editing = None;
    }
    let mut nav = Nav::default();
    for row in sections.iter().flat_map(|s| &s.rows) {
        if row.reset {
            nav.resettable.push(row.id.clone());
        }
        if row.previews {
            nav.previews.push(row.id.clone());
        }
    }

    let query = open.search.text().trim();
    if query.is_empty()
        && open.connect.is_some()
        && let Some(view) = &ctx.connect
    {
        return build_connect(open, view, ctx);
    }

    let mut tiles = Vec::new();
    for quick in QUICK_ACTIONS {
        let Some(row) = find(quick.row) else { continue };
        let mut item = item_for(row, open, None);
        item.shortcut = Some(tile_shortcut(quick.accelerator, ctx));
        if matches!(quick.accelerator, Accelerator::CtrlMinusEquals) {
            // Stepper tiles show the keys under the label; the right side
            // holds the − value + buttons.
            item.detail = item.shortcut.take();
        } else if let PanelControl::Choice(choice) = &item.control {
            item.detail = Some(if open.preview.as_deref() == Some(&row.id) {
                format!("{choice} · Enter keeps · Esc restores")
            } else {
                choice.clone()
            });
        }
        nav.tiles.push(row.id.clone());
        nav.tile_controls.push(row.control.clone());
        tiles.push(item);
    }

    let listed: Vec<&SectionRows> = sections.iter().filter(|s| !s.rows.is_empty()).collect();
    let chips: Vec<_> = listed
        .iter()
        .enumerate()
        .filter(|(i, _)| *i < 9)
        .map(|(i, s)| PanelChip {
            title: s.title.to_owned(),
            key: (i + 1).to_string(),
        })
        .collect();

    let body = if query.is_empty() {
        let mut cards = Vec::new();
        for (i, section) in listed.iter().enumerate() {
            // Rows under a closed disclosure stay out of the card (search still finds them).
            let shown = || section.rows.iter().filter(|r| !r.collapsed);
            nav.sections.push(nav.rows.len());
            cards.push(PanelSection {
                id: section.id.to_owned(),
                title: section.title.to_owned(),
                key: (i < 9).then(|| format!("Alt+{}", i + 1)),
                items: shown().map(|r| item_for(r, open, None)).collect(),
            });
            nav.rows
                .extend(shown().map(|r| (r.id.clone(), r.control.clone())));
        }
        PanelBody::Sections(cards)
    } else {
        let results = search_results(query, sections);
        if results.is_empty() {
            PanelBody::Empty(format!(
                "No settings match “{query}”. Esc clears the search."
            ))
        } else {
            nav.sections.push(0);
            nav.rows = results
                .iter()
                .map(|(r, _)| (r.id.clone(), r.control.clone()))
                .collect();
            let n = results.len();
            PanelBody::Results {
                title: format!(
                    "{n} {} for “{query}”",
                    if n == 1 { "result" } else { "results" }
                ),
                items: results
                    .iter()
                    .map(|(row, title)| item_for(row, open, Some(title)))
                    .collect(),
            }
        }
    };

    // Focus repair and query refocus.
    if std::mem::take(&mut open.focus_first_result) {
        open.focus = if query.is_empty() {
            PanelFocus::Search
        } else {
            nav.rows
                .first()
                .map_or(PanelFocus::Search, |(id, _)| PanelFocus::Row(id.clone()))
        };
    }
    match &open.focus {
        // A row that just collapsed (an override reset under a closed
        // disclosure) hands focus to the disclosure it now sits under.
        PanelFocus::Row(id) if nav.row_index(id).is_none() => {
            open.focus = collapsed_parent(sections, id)
                .filter(|parent| nav.row_index(parent).is_some())
                .map_or(PanelFocus::Search, PanelFocus::Row);
        }
        PanelFocus::Tile(i) if *i >= nav.tiles.len() => open.focus = PanelFocus::Search,
        _ => {}
    }
    if open
        .confirming
        .as_ref()
        .is_some_and(|id| open.focus != PanelFocus::Row(id.clone()) && !nav.tiles.contains(id))
    {
        open.confirming = None;
    }

    let enter_hint = if open.editing.is_some() {
        "Enter save"
    } else if open.confirming.is_some() {
        "Enter confirm"
    } else if open.preview.is_some() {
        "Enter keep"
    } else {
        match open.focused_row(&nav).and_then(|id| nav.control(id)) {
            Some(Control::Field { .. }) => "Enter edit",
            Some(Control::Toggle(_) | Control::Grant { .. }) => "Enter toggle",
            Some(Control::Disclosure { open: true, .. }) => "Enter collapse",
            Some(Control::Disclosure { open: false, .. }) => "Enter expand",
            Some(Control::Choice { .. }) => "Enter cycle",
            Some(Control::Action { .. }) => "Enter run",
            _ => "Enter select",
        }
    };
    let mut hints: Vec<String> = [
        if open.editing.is_some() || open.selected_field.is_some() {
            "Type value"
        } else {
            "Type to search"
        },
        "↑↓ move",
        "Tab next section",
        "←→ change",
        enter_hint,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if query.is_empty() && !chips.is_empty() {
        hints.push(if chips.len() == 1 {
            "Alt+1 jump".into()
        } else {
            format!("Alt+1–{} jump", chips.len())
        });
    }
    if !search_typing(open)
        && open.editing.is_none()
        && open.selected_field.is_none()
        && open
            .focused_row(&nav)
            .is_some_and(|id| nav.resettable.iter().any(|r| r == id))
    {
        hints.push("Del reset".into());
    }
    let hint_end = if open.editing.is_some() || open.selected_field.is_some() {
        "Esc cancel edit"
    } else if !query.is_empty() {
        "Esc clear search"
    } else if ctx.paused {
        "Esc close and resume"
    } else {
        "Esc close"
    };
    let model = ControlPanelModel {
        query: open.query().to_owned(),
        search_caret: open.search_caret(),
        placeholder: "Search every HUD setting".into(),
        notice: notice(open),
        tiles,
        chips,
        state_line: header_state_line(ctx),
        body,
        hints,
        hint_end: hint_end.into(),
        focus: open.focus.clone(),
        hover: open.hover.clone(),
        scroll_px: open.scroll,
    };
    (model, nav)
}

fn header_state_line(ctx: &ViewContext) -> String {
    match (ctx.paused, ctx.state_line.is_empty()) {
        (true, true) => "Paused".into(),
        (true, false) => format!("Paused · {}", ctx.state_line),
        (false, _) => ctx.state_line.clone(),
    }
}

/// Connect an agent in place of the sections: the prompt beside its rows.
fn build_connect(
    open: &mut Open,
    view: &ConnectView,
    ctx: &ViewContext,
) -> (ControlPanelModel, Nav) {
    let nav = Nav {
        rows: view
            .rows
            .iter()
            .map(|r| (r.id.clone(), r.control.clone()))
            .collect(),
        sections: vec![0],
        ..Nav::default()
    };
    if matches!(&open.focus, PanelFocus::Row(id) if nav.row_index(id).is_none())
        || matches!(open.focus, PanelFocus::Tile(_))
    {
        open.focus = PanelFocus::Row(connect::NAME.to_owned());
    }
    let mut hints = Vec::new();
    if typing_name(open) {
        hints.push("Type the agent's name".to_owned());
    }
    hints.push("↑↓ move".to_owned());
    let enter = match &open.focus {
        PanelFocus::Row(id) if id == connect::NAME || id == connect::COPY => Some("Enter copy"),
        PanelFocus::Row(id) if id == connect::NEW_CODE => Some("Enter new code"),
        PanelFocus::Row(id)
            if id == connect::NETWORK
                && matches!(nav.control(id), Some(Control::Action { .. })) =>
        {
            Some("Enter open Remote agents")
        }
        _ => None,
    };
    hints.extend(enter.map(str::to_owned));
    let sub = "Paste this into any agent session. It pairs once, then uses the HUD.";
    let model = ControlPanelModel {
        query: open.query().to_owned(),
        search_caret: open.search_caret(),
        placeholder: "Search every HUD setting".into(),
        notice: notice(open),
        tiles: Vec::new(),
        chips: Vec::new(),
        state_line: if ctx.paused {
            header_state_line(ctx)
        } else {
            String::new()
        },
        body: PanelBody::Connect(PanelConnect {
            title: "Connect an agent".into(),
            subtitle: if ctx.paused {
                format!("Paused · {sub}")
            } else {
                sub.into()
            },
            block: view.prompt.clone(),
            items: view.rows.iter().map(|r| item_for(r, open, None)).collect(),
            status: view.status.clone(),
            banners: view.banners.clone(),
        }),
        hints,
        hint_end: "Esc back".into(),
        focus: open.focus.clone(),
        hover: open.hover.clone(),
        scroll_px: open.scroll,
    };
    (model, nav)
}

/// The search field's notice: refused focus outranks a clipboard failure.
fn notice(open: &Open) -> Option<String> {
    if open.focus_refused {
        Some("Click the panel to type · chords still work".to_owned())
    } else {
        open.search_notice.clone()
    }
}

/// Whether typing goes to Connect's agent name rather than the search.
fn typing_name(open: &Open) -> bool {
    open.query().is_empty()
        && open.connect.is_some()
        && open.focus == PanelFocus::Row(connect::NAME.to_owned())
}

// ─── Input ───────────────────────────────────────────────────────────────────

/// A key the panel handles while open (the winit loop translates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelKey {
    Up,
    Down,
    Left,
    Right,
    SelectLeft,
    SelectRight,
    SelectHome,
    SelectEnd,
    SelectAll,
    Find,
    Copy,
    Cut,
    Paste,
    Tab,
    BackTab,
    Enter,
    Space,
    Escape,
    Backspace,
    /// Delete: reset the focused row.
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    /// Alt+1–9: jump to that section.
    Section(u8),
    /// Alt+letter (lowercase): a quick action.
    Alt(char),
    ZoomIn,
    ZoomOut,
}

/// What an input asks the panel task to do besides updating `Open`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    Apply {
        row: String,
        edit: Edit,
    },
    Copy {
        target: ClipTarget,
        text: String,
        cut: bool,
    },
    Paste {
        target: ClipTarget,
    },
    Close,
}

/// Where a clipboard shortcut came from: a field's draft or the search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClipTarget {
    Field(String),
    Search,
}

/// The text a clipboard job started from. Its result lands only while that
/// text is still the one being edited, unchanged.
#[derive(Clone, Debug)]
pub(crate) enum ClipSnapshot {
    Field(FieldEdit),
    Search(ComposerDraft),
}

impl ClipSnapshot {
    pub(crate) fn target(&self) -> ClipTarget {
        match self {
            Self::Field(draft) => ClipTarget::Field(draft.row.clone()),
            Self::Search(_) => ClipTarget::Search,
        }
    }

    pub(crate) fn of(open: &Open, target: &ClipTarget) -> Option<Self> {
        match target {
            ClipTarget::Field(_) => open.editing.clone().map(Self::Field),
            ClipTarget::Search => Some(Self::Search(open.search.clone())),
        }
    }

    pub(crate) fn matches(&self, open: &Open) -> bool {
        match self {
            Self::Field(draft) => {
                open.focus == PanelFocus::Row(draft.row.clone())
                    && open
                        .editing
                        .as_ref()
                        .is_some_and(|edit| edit.same_input(draft))
            }
            Self::Search(draft) => search_typing(open) && open.search == *draft,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gesture {
    Activate,
    Left,
    Right,
}

fn gesture_for(part: PanelPart) -> Gesture {
    match part {
        PanelPart::Body => Gesture::Activate,
        PanelPart::Decrement => Gesture::Left,
        PanelPart::Increment => Gesture::Right,
        // Handled before gestures: a reset is not a step.
        PanelPart::Reset => Gesture::Activate,
    }
}

/// The edit a gesture makes to a control, if any.
fn edit_for(control: &Control, gesture: Gesture) -> Option<Edit> {
    match (control, gesture) {
        (
            Control::Toggle(on) | Control::Grant { on, .. } | Control::Disclosure { open: on, .. },
            Gesture::Activate,
        ) => Some(Edit::Set(!on)),
        (
            Control::Toggle(_) | Control::Grant { .. } | Control::Disclosure { .. },
            Gesture::Left,
        ) => Some(Edit::Set(false)),
        (
            Control::Toggle(_) | Control::Grant { .. } | Control::Disclosure { .. },
            Gesture::Right,
        ) => Some(Edit::Set(true)),
        (Control::Choice { options, selected }, gesture) if !options.is_empty() => {
            let n = options.len();
            Some(Edit::Choose(match gesture {
                Gesture::Left => (selected + n - 1) % n,
                Gesture::Activate | Gesture::Right => (selected + 1) % n,
            }))
        }
        (Control::Stepper { .. }, Gesture::Left) => Some(Edit::Step(-1)),
        (Control::Stepper { .. }, Gesture::Right) => Some(Edit::Step(1)),
        (Control::Action { .. } | Control::Field { .. }, Gesture::Activate) => Some(Edit::Activate),
        _ => None,
    }
}

/// How an input reached the panel: a pointer click keeps a previewing
/// choice at once, a key previews it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    Key,
    Pointer,
}

fn apply_effect(row: impl Into<String>, edit: Edit) -> Vec<Effect> {
    vec![Effect::Apply {
        row: row.into(),
        edit,
    }]
}

/// Run `gesture` on row `id`, asking once first for a confirmed action.
fn act(open: &mut Open, nav: &Nav, id: &str, gesture: Gesture, by: By) -> Vec<Effect> {
    let Some(control) = nav.control(id) else {
        return Vec::new();
    };
    if id == connect::NETWORK && matches!(control, Control::Action { .. }) {
        open_remote_row(open);
        return Vec::new();
    }
    if matches!(control, Control::Field { .. }) && gesture == Gesture::Activate {
        open.selected_field = Some(id.to_owned());
    }
    let previews = nav.previews.iter().any(|r| r == id);
    let Some(edit) = edit_for(control, gesture) else {
        return Vec::new();
    };
    let edit = match edit {
        Edit::Choose(_) if previews && by == By::Key => {
            open.preview = Some(id.to_owned());
            Edit::Preview(if gesture == Gesture::Left { -1 } else { 1 })
        }
        edit => {
            if previews {
                open.preview = None;
            }
            edit
        }
    };
    if control.confirm_for(&edit).is_some() && open.confirming.as_deref() != Some(id) {
        open.confirming = Some(id.to_owned());
        return Vec::new();
    }
    open.confirming = None;
    open.error = None;
    apply_effect(id, edit)
}

fn focus_row(open: &mut Open, nav: &Nav, index: usize, geometry: Option<&ControlPanelGeometry>) {
    let Some((id, _)) = nav.rows.get(index) else {
        return;
    };
    open.typing_search = false;
    open.focus = PanelFocus::Row(id.clone());
    if let Some(g) = geometry
        && let Some(span) = g.rows.iter().find(|s| s.id == *id)
    {
        open.scroll = g.reveal(span, open.scroll);
    }
}

fn jump_to_section(open: &mut Open, nav: &Nav, n: usize, geometry: Option<&ControlPanelGeometry>) {
    let Some(&start) = nav.sections.get(n) else {
        return;
    };
    focus_row(open, nav, start, geometry);
    if let Some(g) = geometry
        && let Some(span) = g.sections.get(n)
    {
        open.scroll = span.top.clamp(0.0, g.max_scroll);
    }
}

/// The section index the focused row is in.
fn current_section(nav: &Nav, index: usize) -> usize {
    nav.sections
        .iter()
        .rposition(|&start| start <= index)
        .unwrap_or(0)
}

/// Handle one key. Typing goes through [`on_text`]; chords through
/// [`on_chord`].
pub(crate) fn on_key(
    open: &mut Open,
    nav: &Nav,
    key: PanelKey,
    geometry: Option<&ControlPanelGeometry>,
) -> Vec<Effect> {
    use PanelKey::*;
    let row_index = match &open.focus {
        PanelFocus::Row(id) => nav.row_index(id),
        _ => None,
    };
    if key == Find {
        open.clear_edit();
        open.confirming = None;
        open.typing_search = false;
        open.focus = PanelFocus::Search;
        open.search.select_all();
        return Vec::new();
    }
    if !matches!(key, Enter | Space | Escape) {
        open.confirming = None;
    }
    if let Some(effects) = field_key(open, nav, key) {
        return effects;
    }
    if let Some(effects) = search_key(open, key) {
        return effects;
    }
    let key = match key {
        SelectLeft => Left,
        SelectRight => Right,
        SelectHome => Home,
        SelectEnd => End,
        SelectAll | Copy | Cut | Paste => return Vec::new(),
        key => key,
    };
    if (key == Escape && typing_name(open))
        || !matches!(key, Enter | Space | Backspace | Delete | Escape)
    {
        open.editing = None;
        open.selected_field = None;
    }
    // Zoom and unhandled accelerators leave focus alone; they must not turn
    // an automatic result into an explicitly selected control.
    if matches!(
        key,
        Enter | Up | Down | Left | Right | Tab | BackTab | Home | End | PageUp | PageDown
    ) {
        open.typing_search = false;
    }
    match key {
        PanelKey::Escape => {
            let selected = open.selected_field.take().is_some();
            open.submitted = None;
            if open.editing.take().is_some() || selected {
                // Cancelling the edit cancels its confirmation and error too.
                open.confirming = None;
                open.error = None;
            } else if !open.query().is_empty() {
                open.clear_search();
                // On Connect, back to the name the card asks for.
                open.focus = if open.connect.is_some() {
                    PanelFocus::Row(connect::NAME.to_owned())
                } else {
                    PanelFocus::Search
                };
                open.scroll = 0.0;
            } else if open.confirming.take().is_some() {
            } else if let Some(row) = open.preview.take() {
                return apply_effect(row, Edit::Revert);
            } else if open.connect.take().is_some() {
                // Back to the sections, at the row that opened Connect.
                open.focus = PanelFocus::Row(connect::OPEN.to_owned());
                open.scroll = 0.0;
            } else {
                return vec![Effect::Close];
            }
        }
        PanelKey::Down => match (&open.focus, row_index) {
            (PanelFocus::Search, _) if nav.tiles.is_empty() || !open.query().is_empty() => {
                focus_row(open, nav, 0, geometry)
            }
            (PanelFocus::Search, _) => open.focus = PanelFocus::Tile(0),
            (PanelFocus::Tile(_), _) => focus_row(open, nav, 0, geometry),
            (PanelFocus::Row(_), Some(i)) => focus_row(open, nav, i + 1, geometry),
            (PanelFocus::Row(_), None) => {}
        },
        PanelKey::Up => match (&open.focus, row_index) {
            (PanelFocus::Row(_), Some(0)) if nav.tiles.is_empty() || !open.query().is_empty() => {
                open.focus = PanelFocus::Search
            }
            (PanelFocus::Row(_), Some(0)) => open.focus = PanelFocus::Tile(0),
            (PanelFocus::Row(_), Some(i)) => focus_row(open, nav, i - 1, geometry),
            (PanelFocus::Tile(_), _) => open.focus = PanelFocus::Search,
            _ => {}
        },
        PanelKey::Left | PanelKey::Right => {
            let gesture = if key == PanelKey::Left {
                Gesture::Left
            } else {
                Gesture::Right
            };
            match open.focus.clone() {
                PanelFocus::Tile(i) => {
                    let last = nav.tiles.len().saturating_sub(1);
                    open.focus = PanelFocus::Tile(if gesture == Gesture::Left {
                        i.saturating_sub(1)
                    } else {
                        (i + 1).min(last)
                    });
                }
                PanelFocus::Row(id) => return act(open, nav, &id, gesture, By::Key),
                PanelFocus::Search => {}
            }
        }
        PanelKey::Tab | PanelKey::BackTab => {
            // Groups: search, tiles, then each section.
            let forward = key == PanelKey::Tab;
            let group = match &open.focus {
                PanelFocus::Search => 0,
                PanelFocus::Tile(_) => 1,
                PanelFocus::Row(_) => 2 + row_index.map_or(0, |i| current_section(nav, i)),
            };
            let groups = 2 + nav.sections.len();
            let mut next = group;
            loop {
                next = if forward {
                    (next + 1) % groups
                } else {
                    (next + groups - 1) % groups
                };
                if next != 1 || !nav.tiles.is_empty() {
                    break;
                }
            }
            match next {
                0 => open.focus = PanelFocus::Search,
                1 => open.focus = PanelFocus::Tile(0),
                n => jump_to_section(open, nav, n - 2, geometry),
            }
        }
        PanelKey::Section(n) => {
            jump_to_section(open, nav, usize::from(n).saturating_sub(1), geometry)
        }
        PanelKey::Home => focus_row(open, nav, 0, geometry),
        PanelKey::End => focus_row(open, nav, nav.rows.len().saturating_sub(1), geometry),
        PanelKey::PageUp | PanelKey::PageDown => {
            let down = key == PanelKey::PageDown;
            let page = geometry.map_or(0.0, |g| g.viewport_height);
            let from = row_index.unwrap_or(0);
            let top_of = |i: usize| {
                geometry
                    .zip(nav.rows.get(i))
                    .and_then(|(g, (id, _))| g.rows.iter().find(|s| s.id == *id))
                    .map(|s| s.top)
            };
            let target = match top_of(from) {
                Some(start) if page > 0.0 => {
                    let goal = if down { start + page } else { start - page };
                    let cmp = |a: &usize, b: &usize| {
                        top_of(*a)
                            .unwrap_or(0.0)
                            .total_cmp(&top_of(*b).unwrap_or(0.0))
                    };
                    if down {
                        (0..nav.rows.len())
                            .filter(|&i| top_of(i).is_some_and(|t| t >= goal))
                            .min_by(cmp)
                            .unwrap_or(nav.rows.len().saturating_sub(1))
                    } else {
                        (0..nav.rows.len())
                            .filter(|&i| top_of(i).is_some_and(|t| t <= goal))
                            .max_by(cmp)
                            .unwrap_or(0)
                    }
                }
                _ if down => (from + 8).min(nav.rows.len().saturating_sub(1)),
                _ => from.saturating_sub(8),
            };
            focus_row(open, nav, target, geometry);
        }
        PanelKey::Enter | PanelKey::Space => match open.focus.clone() {
            _ if key == PanelKey::Space && open.typing_search && !open.query().is_empty() => {
                return on_text(open, nav, " ");
            }
            PanelFocus::Search if key == PanelKey::Space => return on_text(open, nav, " "),
            PanelFocus::Row(_) if key == PanelKey::Space && typing_name(open) => {
                return on_text(open, nav, " ");
            }
            PanelFocus::Row(id)
                if key == PanelKey::Space && open.editing.as_ref().is_some_and(|e| e.row == id) =>
            {
                return on_text(open, nav, " ");
            }
            PanelFocus::Search => {
                if !open.query().is_empty()
                    && let Some((id, _)) = nav.rows.first()
                {
                    let id = id.clone();
                    open.focus = PanelFocus::Row(id.clone());
                    return act(open, nav, &id, Gesture::Activate, By::Key);
                }
            }
            PanelFocus::Tile(i) => {
                let id = nav.tiles[i].clone();
                if let Some(keep) = keep_preview(open, &id) {
                    return keep;
                }
                let gesture = if matches!(nav.control(&id), Some(Control::Stepper { .. })) {
                    Gesture::Right
                } else {
                    Gesture::Activate
                };
                return act(open, nav, &id, gesture, By::Key);
            }
            PanelFocus::Row(id) => {
                if let Some(editing) = open.editing.take() {
                    if editing.at_capacity {
                        open.editing = Some(editing);
                        return Vec::new();
                    }
                    if editing.row == id && editing.changed && !typing_name(open) {
                        let text = editing.draft.text().to_owned();
                        let asks = nav
                            .control(&id)
                            .and_then(|c| c.confirm_for(&Edit::Text(text.clone())))
                            .is_some();
                        if asks && open.confirming.as_deref() != Some(id.as_str()) {
                            // Keep the typed value; the next Enter saves it.
                            open.editing = Some(editing);
                            open.confirming = Some(id);
                            return Vec::new();
                        }
                        open.submitted = Some(editing);
                        open.confirming = None;
                        open.selected_field = None;
                        open.error = None;
                        return apply_effect(id, Edit::Text(text));
                    }
                }
                if let Some(keep) = keep_preview(open, &id) {
                    return keep;
                }
                return act(open, nav, &id, Gesture::Activate, By::Key);
            }
        },
        PanelKey::Backspace => {
            // From an explicitly chosen row, Backspace trims the query's end.
            open.search.move_to_end();
            edit_search(open, ComposerDraft::backspace);
        }
        PanelKey::Delete => {
            // Not while typing (a field or the search): Delete there must
            // never reset a row the owner did not pick.
            if open.editing.is_none()
                && open.selected_field.is_none()
                && !search_typing(open)
                && let Some(id) = open.focused_row(nav).map(str::to_owned)
            {
                return reset(open, nav, &id);
            }
        }
        PanelKey::Alt(c) => {
            let quick = QUICK_ACTIONS
                .iter()
                .find(|q| q.accelerator == Accelerator::Alt(c));
            if let Some(quick) = quick
                && nav.control(quick.row).is_some()
            {
                open.typing_search = false;
                if let Some(i) = nav.tiles.iter().position(|t| t == quick.row) {
                    open.focus = PanelFocus::Tile(i);
                }
                return act(open, nav, quick.row, Gesture::Activate, By::Key);
            }
        }
        SelectLeft | SelectRight | SelectHome | SelectEnd | SelectAll | Find | Copy | Cut
        | Paste => {}
        PanelKey::ZoomIn | PanelKey::ZoomOut => {
            let quick = QUICK_ACTIONS
                .iter()
                .find(|q| q.accelerator == Accelerator::CtrlMinusEquals);
            if let Some(quick) = quick {
                let gesture = if key == PanelKey::ZoomIn {
                    Gesture::Right
                } else {
                    Gesture::Left
                };
                return act(open, nav, quick.row, gesture, By::Key);
            }
        }
    }
    Vec::new()
}

/// Leave Connect for Network › Remote agents, which controls tailnet
/// listening; it scrolls into view once laid out.
fn open_remote_row(open: &mut Open) {
    open.connect = None;
    open.clear_search();
    open.confirming = None;
    open.focus = PanelFocus::Row(NetworkSection::REMOTE.to_owned());
    open.reveal = true;
}

/// Scroll the focused row into view if `geometry` has laid it out; `true`
/// once done (the pending reveal is then cleared).
pub(crate) fn reveal_focus(open: &mut Open, geometry: &ControlPanelGeometry) -> bool {
    let PanelFocus::Row(id) = &open.focus else {
        open.reveal = false;
        return false;
    };
    let Some(span) = geometry.rows.iter().find(|s| s.id == *id) else {
        return false;
    };
    open.scroll = geometry.reveal(span, open.scroll);
    open.reveal = false;
    true
}

/// Enter on a row showing a preview keeps the shown option (the section
/// knows which: the row may not show it yet while it restyles).
fn keep_preview(open: &mut Open, id: &str) -> Option<Vec<Effect>> {
    if open.preview.as_deref() != Some(id) {
        return None;
    }
    open.preview = None;
    Some(apply_effect(id, Edit::Keep))
}

/// Reset row `id` to its default, if it offers that.
fn reset(open: &mut Open, nav: &Nav, id: &str) -> Vec<Effect> {
    if !nav.resettable.iter().any(|r| r == id) {
        return Vec::new();
    }
    open.confirming = None;
    open.clear_edit();
    open.error = None;
    if open.preview.as_deref() == Some(id) {
        open.preview = None;
    }
    apply_effect(id, Edit::Reset)
}

/// Unfiltered fields take typing directly. Search results need explicit
/// selection; merely focusing the first match must keep type-to-search.
fn editing_field(open: &Open, nav: &Nav, id: &str) -> bool {
    (open.query().is_empty()
        || open.selected_field.as_deref() == Some(id)
        || open.editing.as_ref().is_some_and(|e| e.row == id))
        && matches!(nav.control(id), Some(Control::Field { .. }))
}

/// The eligible field's local draft, created only on an editing gesture.
fn field_edit<'a>(open: &'a mut Open, nav: &Nav) -> Option<&'a mut FieldEdit> {
    let PanelFocus::Row(id) = &open.focus else {
        return None;
    };
    let (text, selected) = if typing_name(open) {
        let page = open.connect.as_ref()?;
        (page.name.as_str(), page.suggested)
    } else if open.connect.is_none() && editing_field(open, nav, id) {
        let Control::Field { text, .. } = nav.control(id)? else {
            return None;
        };
        (text.as_str(), true)
    } else {
        return None;
    };
    if open.editing.as_ref().is_none_or(|edit| edit.row != *id) {
        open.editing = Some(FieldEdit::begin(id, text, selected));
    }
    open.editing.as_mut()
}

fn sync_name(open: &mut Open) {
    if let Some(edit) = &open.editing
        && edit.row == connect::NAME
        && edit.changed
        && let Some(page) = &mut open.connect
    {
        page.name = edit.draft.text().to_owned();
        page.suggested = false;
    }
}

/// Handle editor keys before ordinary row navigation. Home/End and Delete
/// keep their existing row meaning until a field was explicitly selected.
fn field_key(open: &mut Open, nav: &Nav, key: PanelKey) -> Option<Vec<Effect>> {
    use PanelKey::*;
    let active = open.editing.is_some() || open.selected_field.is_some() || typing_name(open);
    if !active
        && matches!(
            key,
            Home | End | SelectHome | SelectEnd | Delete | Backspace
        )
    {
        return None;
    }
    if !matches!(
        key,
        Left | Right
            | SelectLeft
            | SelectRight
            | Home
            | End
            | SelectHome
            | SelectEnd
            | Backspace
            | Delete
            | SelectAll
            | Copy
            | Cut
            | Paste
    ) {
        return None;
    }
    let edit = field_edit(open, nav)?;
    edit.clipboard_error = None;
    if caret_key(&mut edit.draft, key) {
        return Some(Vec::new());
    }
    let effects = match key {
        Backspace | Delete => {
            edit.change(if key == Backspace {
                ComposerDraft::backspace
            } else {
                ComposerDraft::delete_forward
            });
            open.error = None;
            Vec::new()
        }
        _ => clip_effect(&edit.draft, ClipTarget::Field(edit.row.clone()), key),
    };
    sync_name(open);
    Some(effects)
}

fn clip_effect(draft: &ComposerDraft, target: ClipTarget, key: PanelKey) -> Vec<Effect> {
    match key {
        PanelKey::Copy | PanelKey::Cut => {
            let text = draft.selected_text().to_owned();
            (!text.is_empty())
                .then(|| Effect::Copy {
                    target,
                    text,
                    cut: key == PanelKey::Cut,
                })
                .into_iter()
                .collect()
        }
        PanelKey::Paste => vec![Effect::Paste { target }],
        _ => Vec::new(),
    }
}

/// Move the caret or extend the selection in `draft`; `false` for a key
/// that is not a caret key.
fn caret_key(draft: &mut ComposerDraft, key: PanelKey) -> bool {
    use PanelKey::*;
    match key {
        Left => draft.move_left(),
        Right => draft.move_right(),
        Home => draft.move_to_start(),
        End => draft.move_to_end(),
        SelectLeft => draft.select_left(),
        SelectRight => draft.select_right(),
        SelectHome => draft.select_to_start(),
        SelectEnd => draft.select_to_end(),
        SelectAll => draft.select_all(),
        _ => return false,
    };
    true
}

/// Complete a successful copy before cutting. Failed writes leave the text
/// selected and intact; a stale target cannot mutate a different field.
pub(crate) fn copied(open: &mut Open, target: &ClipTarget, text: &str, cut: bool) {
    let row = match target {
        ClipTarget::Field(row) => row,
        ClipTarget::Search => {
            if cut && search_typing(open) && open.search.selected_text() == text {
                edit_search(open, ComposerDraft::cut);
            }
            return;
        }
    };
    if cut
        && open.focus == PanelFocus::Row(row.to_owned())
        && let Some(edit) = &mut open.editing
        && edit.row == *row
        && edit.draft.selected_text() == text
    {
        edit.change(ComposerDraft::cut);
        sync_name(open);
    }
}

/// Show a failed clipboard operation where it was asked for.
pub(crate) fn clipboard_failed(open: &mut Open, target: &ClipTarget, error: String) {
    match target {
        ClipTarget::Field(_) => {
            if let Some(edit) = &mut open.editing {
                edit.clipboard_error(error);
            }
        }
        ClipTarget::Search => open.search_notice = Some(error),
    }
}

pub(crate) fn on_paste(open: &mut Open, nav: &Nav, target: &ClipTarget, text: &str) {
    let lands = match target {
        ClipTarget::Field(row) => {
            open.focus == PanelFocus::Row(row.to_owned()) && field_edit(open, nav).is_some()
        }
        ClipTarget::Search => search_typing(open),
    };
    if lands {
        on_text(open, nav, text);
    }
}

/// Typed text goes to a stepper tile's −/+, an eligible local field, else the search query.
pub(crate) fn on_text(open: &mut Open, nav: &Nav, text: &str) -> Vec<Effect> {
    if let PanelFocus::Tile(i) = open.focus
        && let Some(id) = nav.tiles.get(i).cloned()
        && matches!(nav.control(&id), Some(Control::Stepper { .. }))
    {
        match text {
            "-" | "−" => return act(open, nav, &id, Gesture::Left, By::Key),
            "+" | "=" => return act(open, nav, &id, Gesture::Right, By::Key),
            _ => {}
        }
    }
    let typed: String = if typing_name(open) {
        text.chars().filter_map(connect::name_character).collect()
    } else {
        // Pasted lines and tabs become spaces, in a field or the search.
        text.replace("\r\n", "\n")
            .chars()
            .filter_map(|c| match c {
                '\n' | '\r' | '\t' => Some(' '),
                c if !c.is_control() => Some(c),
                _ => None,
            })
            .collect()
    };
    if typed.is_empty() {
        return Vec::new();
    }
    if let Some(edit) = field_edit(open, nav) {
        edit.change(|draft| draft.insert(&typed));
        open.confirming = None;
        open.error = None;
        sync_name(open);
        return Vec::new();
    }
    if open.query().is_empty() && typed.trim().is_empty() {
        return Vec::new();
    }
    if !search_typing(open) {
        // Typing from an explicitly chosen row appends, whatever the search
        // last had selected.
        open.search.move_to_end();
    }
    open.editing = None;
    open.selected_field = None;
    edit_search(open, |draft| draft.insert(&typed));
    Vec::new()
}

/// Whether typing and the search's editing keys go to the search text: its
/// field is focused, or the query is still being typed onto an automatic
/// result. A field being edited, or Connect's name, takes them instead.
fn search_typing(open: &Open) -> bool {
    open.editing.is_none()
        && open.selected_field.is_none()
        && !typing_name(open)
        && (open.focus == PanelFocus::Search || open.typing_search && !open.query().is_empty())
}

/// Change the search text; a changed query refocuses its best match. Text
/// that is only spaces searches nothing, so it clears: no blank query may
/// leave the sections showing while Enter and Esc act as if searching.
fn edit_search(open: &mut Open, change: impl FnOnce(&mut ComposerDraft) -> EditOutcome) {
    let before = open.query().to_owned();
    change(&mut open.search);
    if open.query().trim().is_empty() {
        open.clear_search();
    }
    open.search_notice = None;
    if open.query() != before {
        open.scroll = 0.0;
        open.confirming = None;
        open.focus_first_result = true;
        open.typing_search = true;
    }
}

/// Caret, selection and clipboard keys for the search text. Plain caret keys
/// act on the text only in the focused search field: on an automatic result
/// ←→ still change it and Home/End still jump, as the hints say.
fn search_key(open: &mut Open, key: PanelKey) -> Option<Vec<Effect>> {
    use PanelKey::*;
    if !search_typing(open) {
        return None;
    }
    let in_field = open.focus == PanelFocus::Search;
    let has_text = !open.query().is_empty();
    match key {
        Left | Right if in_field => {}
        // In an empty field Home/End (Shift or not) still jump to the rows.
        Home | End if in_field && has_text => {}
        SelectHome | SelectEnd if has_text => {}
        SelectLeft | SelectRight | SelectAll | Copy | Cut | Paste | Backspace | Delete => {}
        _ => return None,
    }
    open.search_notice = None;
    if caret_key(&mut open.search, key) {
        return Some(Vec::new());
    }
    match key {
        Backspace => edit_search(open, ComposerDraft::backspace),
        Delete => edit_search(open, ComposerDraft::delete_forward),
        _ => return Some(clip_effect(&open.search, ClipTarget::Search, key)),
    }
    Some(Vec::new())
}

/// A click (press and release on the same target).
pub(crate) fn on_click(
    open: &mut Open,
    nav: &Nav,
    target: &PanelHitTarget,
    geometry: Option<&ControlPanelGeometry>,
) -> Vec<Effect> {
    if !matches!(target, PanelHitTarget::Panel) {
        // Clicks are explicit focus choices, including when a query update
        // has a pending automatic first-result focus.
        open.focus_first_result = false;
        open.typing_search = false;
        let same_field = matches!(target, PanelHitTarget::Row(id, _)
            if open.focus == PanelFocus::Row(id.clone()));
        if !same_field {
            open.editing = None;
            open.selected_field = None;
        }
    }
    match target {
        PanelHitTarget::Search => {
            open.confirming = None;
            open.focus = PanelFocus::Search;
            Vec::new()
        }
        PanelHitTarget::Chip(i) => {
            open.confirming = None;
            jump_to_section(open, nav, *i, geometry);
            Vec::new()
        }
        PanelHitTarget::Tile(i, part) => {
            let Some(id) = nav.tiles.get(*i).cloned() else {
                return Vec::new();
            };
            if open.confirming.as_deref() != Some(id.as_str()) {
                open.confirming = None;
            }
            open.focus = PanelFocus::Tile(*i);
            act(open, nav, &id, gesture_for(*part), By::Pointer)
        }
        PanelHitTarget::Row(id, part) => {
            if open.confirming.as_deref() != Some(id.as_str()) {
                open.confirming = None;
            }
            if let Some(i) = nav.row_index(id) {
                focus_row(open, nav, i, geometry);
            }
            if *part == PanelPart::Reset {
                return reset(open, nav, id);
            }
            // Clicking a field edits it; only Enter acts on it.
            if matches!(nav.control(id), Some(Control::Field { .. })) {
                open.selected_field = Some(id.clone());
                return Vec::new();
            }
            act(open, nav, id, gesture_for(*part), By::Pointer)
        }
        PanelHitTarget::Panel => Vec::new(),
    }
}

/// Wheel scrolling (`dy` > 0 scrolls the body down).
pub(crate) fn on_scroll(open: &mut Open, dy: f32, geometry: Option<&ControlPanelGeometry>) {
    let max = geometry.map_or(f32::MAX, |g| g.max_scroll);
    if dy.is_finite() {
        open.scroll = (open.scroll + dy).clamp(0.0, max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tze_hud_compositor::PanelSpan;

    const PAUSE: ChordRole = ChordRole::Pause;
    const PANEL: ChordRole = ChordRole::Panel;
    const PAIR: ChordRole = ChordRole::Pairing;

    fn outcome(pause: Option<bool>, panel: PanelChange, connect: bool) -> ChordOutcome {
        ChordOutcome {
            pause,
            panel,
            connect,
        }
    }

    /// Every CP-1 transition of the chord state machine.
    #[test]
    fn chord_state_machine_matches_the_spec() {
        use PanelChange::*;
        for by in [None, Some(PAUSE), Some(PANEL), Some(PAIR)] {
            for paused in [false, true] {
                assert_eq!(
                    on_chord(by, paused, ChordRole::Answer),
                    outcome(
                        None,
                        if by.is_some() && !paused { Close } else { Keep },
                        false
                    )
                );
            }
        }
        // The hide chord never opens, closes, pauses or resumes (R5.1 S4: the
        // panel stays as it was; the task flips Hide all itself).
        for by in [None, Some(PAUSE), Some(PANEL), Some(PAIR)] {
            for paused in [false, true] {
                assert_eq!(
                    on_chord(by, paused, ChordRole::Hide),
                    outcome(None, Keep, false)
                );
            }
        }
        for (by, paused, chord, want) in [
            (None, false, PAUSE, outcome(Some(true), Open(PAUSE), false)),
            (None, false, PANEL, outcome(None, Open(PANEL), false)),
            (None, false, PAIR, outcome(None, Open(PAIR), true)),
            (Some(PAUSE), true, PAUSE, outcome(Some(false), Close, false)),
            (Some(PAUSE), false, PAUSE, outcome(Some(true), Keep, false)),
            (Some(PANEL), false, PAUSE, outcome(Some(true), Keep, false)),
            (Some(PANEL), true, PAUSE, outcome(Some(false), Keep, false)),
            (Some(PANEL), true, PANEL, outcome(Some(false), Close, false)),
            (Some(PAUSE), true, PANEL, outcome(Some(false), Close, false)),
            (Some(PANEL), false, PANEL, outcome(None, Close, false)),
            (Some(PAUSE), true, PAIR, outcome(None, Keep, true)),
            (Some(PAIR), false, PAUSE, outcome(Some(true), Keep, false)),
        ] {
            assert_eq!(on_chord(by, paused, chord), want);
        }
    }

    fn toggle(id: &str, on: bool) -> Row {
        Row::new(id, id, Control::Toggle(on))
    }

    fn sec(id: &'static str, title: &'static str, rows: Vec<Row>) -> SectionRows {
        SectionRows { id, title, rows }
    }

    fn press(open: &mut Open, nav: &Nav, key: PanelKey) -> Vec<Effect> {
        on_key(open, nav, key, None)
    }

    fn click_row(open: &mut Open, nav: &Nav, id: &str) -> Vec<Effect> {
        on_click(
            open,
            nav,
            &PanelHitTarget::Row(id.into(), PanelPart::Body),
            None,
        )
    }

    fn ctx(connect: Option<ConnectView>) -> ViewContext {
        ViewContext {
            connect,
            pause_chord: "Ctrl+Shift+F12".into(),
            ..ViewContext::default()
        }
    }

    fn sections() -> Vec<SectionRows> {
        vec![
            sec(
                "agents",
                "Agents",
                vec![
                    Row::new("agents.pause", "Pause agents", Control::Toggle(false))
                        .keywords(&["safe mode"]),
                    Row::new(
                        "agents.clear",
                        "Clear all",
                        Control::action(Some("Clear every agent?".into())),
                    ),
                ],
            ),
            sec("empty", "Empty", vec![]),
            sec(
                "input",
                "Input",
                vec![
                    Row::new(
                        "input.pause_chord",
                        "Pause chord",
                        Control::read_only("Ctrl+Shift+F12", true),
                    ),
                    Row::new(
                        "input.theme",
                        "Theme",
                        Control::choice(vec!["a".into(), "b".into(), "c".into()], 0),
                    ),
                    Row::new(
                        "input.zoom",
                        "Zoom",
                        Control::Stepper {
                            text: "100%".into(),
                        },
                    ),
                    toggle("input.extra", true),
                ],
            ),
        ]
    }

    fn built(open: &mut Open) -> (ControlPanelModel, Nav) {
        build(open, &sections(), &ctx(None))
    }

    fn apply(row: &str, edit: Edit) -> Vec<Effect> {
        apply_effect(row, edit)
    }

    /// A field with a question (the MCP port) asks it before saving a changed
    /// value: the first Enter shows it and keeps the typed text, the second
    /// saves; Esc cancels both; the same value saves at once.
    #[test]
    fn a_confirmed_field_asks_once_before_saving_a_change() {
        use PanelKey::*;
        let rows = vec![sec(
            "network",
            "Network",
            vec![Row::new(
                "network.mcp_port",
                "MCP port",
                Control::field("9090", Some("Change the MCP port?".into())),
            )],
        )];
        let c = ctx(None);
        let shown = |open: &mut Open| {
            let (model, nav) = build(open, &rows, &c);
            let item = match &model.body {
                PanelBody::Sections(s) => &s[0].items[0],
                PanelBody::Results { items, .. } => &items[0],
                _ => panic!("field expected"),
            };
            (item.clone(), nav)
        };
        let mut open = Open::new(PANEL);
        open.focus = PanelFocus::Row("network.mcp_port".into());
        let (_, nav) = shown(&mut open);

        on_text(&mut open, &nav, "9191");
        assert!(press(&mut open, &nav, Enter).is_empty());
        let (item, nav) = shown(&mut open);
        assert!(
            item.detail.as_deref() == Some("Change the MCP port?")
                && item.detail_tone == PanelTone::Danger
        );
        assert!(
            press(&mut open, &nav, Enter) == apply("network.mcp_port", Edit::Text("9191".into()))
                && open.confirming.is_none()
        );

        on_text(&mut open, &nav, "9292");
        assert!(
            press(&mut open, &nav, Enter).is_empty()
                && press(&mut open, &nav, Escape).is_empty()
                && open.editing.is_none()
                && open.confirming.is_none()
        );

        on_text(&mut open, &nav, "9090");
        assert_eq!(
            press(&mut open, &nav, Enter),
            apply("network.mcp_port", Edit::Text("9090".into()))
        );

        let mut open = Open::new(PANEL);
        let (_, nav) = shown(&mut open);
        on_text(&mut open, &nav, "MCP");
        let (_, nav) = shown(&mut open);
        click_row(&mut open, &nav, "network.mcp_port");
        on_text(&mut open, &nav, "9191");
        assert!(press(&mut open, &nav, Enter).is_empty());
        let (item, _) = shown(&mut open);
        assert!(item.detail_tone == PanelTone::Danger && item.badge.is_some());
        assert!(
            press(&mut open, &nav, Enter) == apply("network.mcp_port", Edit::Text("9191".into()))
                && open.query() == "MCP"
        );
        click_row(&mut open, &nav, "network.mcp_port");
        on_text(&mut open, &nav, "9292");
        assert!(
            press(&mut open, &nav, Enter).is_empty()
                && press(&mut open, &nav, Escape).is_empty()
                && open.editing.is_none()
                && open.confirming.is_none()
                && open.query() == "MCP"
        );
    }

    /// A field row takes typing while focused: the first key replaces the
    /// value, Backspace edits, Enter submits the text, Esc or moving away
    /// drops it and the row shows its value again; with nothing typed,
    /// Enter just activates.
    #[test]
    fn field_rows_take_typing_and_submit_on_enter() {
        let rows = vec![sec(
            "network",
            "Network",
            vec![
                Row::new("network.mcp_port", "MCP port", Control::field("9090", None)),
                Row::new("network.remote", "Remote agents", Control::Toggle(false)),
            ],
        )];
        let c = ctx(None);
        let shown = |open: &mut Open| {
            let (model, nav) = build(open, &rows, &c);
            let items: Vec<_> = match &model.body {
                PanelBody::Sections(s) => s.iter().flat_map(|s| &s.items).collect(),
                PanelBody::Results { items, .. } => items.iter().collect(),
                _ => panic!("field rows expected"),
            };
            (
                items
                    .into_iter()
                    .find(|i| i.id == "network.mcp_port")
                    .unwrap()
                    .clone(),
                nav,
            )
        };
        let mut open = Open::new(PANEL);
        open.focus = PanelFocus::Row("network.mcp_port".into());
        let (_, nav) = shown(&mut open);
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply("network.mcp_port", Edit::Activate)
        );

        on_text(&mut open, &nav, "92");
        press(&mut open, &nav, PanelKey::Space);
        on_text(&mut open, &nav, "99");
        press(&mut open, &nav, PanelKey::Backspace);
        let (item, nav) = shown(&mut open);
        assert_eq!(
            item.control,
            PanelControl::Field {
                text: "92 9".into(),
                caret: Some(PanelCaret {
                    cursor: 4,
                    anchor: 4
                })
            }
        );
        assert_eq!(item.detail.as_deref(), Some("Enter saves · Esc cancels"));
        assert!(
            open.query().is_empty(),
            "typing into a field is not a search"
        );
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply("network.mcp_port", Edit::Text("92 9".into()))
        );
        assert_eq!(open.editing, None);

        on_text(&mut open, &nav, "1");
        assert!(press(&mut open, &nav, PanelKey::Escape).is_empty());
        assert_eq!(open.editing, None, "Esc drops the edit");
        assert!(
            matches!(&shown(&mut open).0.control, PanelControl::Field { text, .. } if text == "9090")
        );
        assert!(press(&mut open, &nav, PanelKey::Escape) == vec![Effect::Close]);

        on_text(&mut open, &nav, "1");
        press(&mut open, &nav, PanelKey::Down);
        assert_eq!(open.editing, None, "moving away drops the edit");

        // Search auto-focus is not editing intent. Either a click or Enter
        // explicitly selects the field, without throwing away the query.
        for pointer in [true, false] {
            let mut open = Open::new(PANEL);
            let (_, nav) = shown(&mut open);
            on_text(&mut open, &nav, "MCP");
            let (_, nav) = shown(&mut open);
            on_text(&mut open, &nav, " port");
            let (_, nav) = shown(&mut open);
            assert_eq!(open.query(), "MCP port");
            if pointer {
                assert!(click_row(&mut open, &nav, "network.mcp_port").is_empty());
            } else {
                assert_eq!(
                    press(&mut open, &nav, PanelKey::Enter),
                    apply("network.mcp_port", Edit::Activate)
                );
            }
            on_text(&mut open, &nav, "9191");
            assert_eq!(
                open.query(),
                "MCP port",
                "explicit selection routes typing to the field"
            );
            let (item, nav) = shown(&mut open);
            assert!(
                matches!(item.control, PanelControl::Field { ref text, caret: Some(_) } if text == "9191")
            );
            assert_eq!(item.detail.as_deref(), Some("Enter saves · Esc cancels"));
            assert!(click_row(&mut open, &nav, "network.mcp_port").is_empty());
            assert_eq!(
                press(&mut open, &nav, PanelKey::Enter),
                apply("network.mcp_port", Edit::Text("9191".into()))
            );
            assert_eq!(open.query(), "MCP port");
            // Unrelated async completion must not drop pending submitted draft.
            open.applied("network.remote", true);
            open.applied("network.mcp_port", false);
            open.error = Some(("network.mcp_port".into(), "Invalid port".into()));
            let (item, nav) = shown(&mut open);
            assert!(
                item.detail_tone == PanelTone::Danger
                    && item.detail.as_deref() == Some("Invalid port")
                    && open.editing.as_ref().map(|e| e.draft.text()) == Some("9191")
            );
            // Inline edit on restored draft works while search query is active.
            on_text(&mut open, &nav, "9292");
            assert_eq!(open.query(), "MCP port");
            assert_eq!(
                press(&mut open, &nav, PanelKey::Enter),
                apply("network.mcp_port", Edit::Text("9292".into()))
            );
            open.applied("network.mcp_port", true);

            // No new selection after save: typing resumes searching.
            on_text(&mut open, &nav, "x");
            assert_eq!(open.query(), "MCP portx");
            press(&mut open, &nav, PanelKey::Backspace);
            let (_, nav) = shown(&mut open);
            click_row(&mut open, &nav, "network.mcp_port");
            let (item, _) = shown(&mut open);
            assert!(
                matches!(item.control, PanelControl::Field { ref text, caret: Some(PanelCaret { cursor: 4, anchor: 0 }) } if text == "9090"),
                "selection is visible before typing"
            );
            assert!(
                press(&mut open, &nav, PanelKey::Backspace).is_empty()
                    && open.query() == "MCP port"
            );
            assert_eq!(
                open.editing
                    .as_ref()
                    .map(|e| (e.row.as_str(), e.draft.text())),
                Some(("network.mcp_port", ""))
            );
            assert!(
                press(&mut open, &nav, PanelKey::Escape).is_empty() && open.query() == "MCP port"
            );
            click_row(&mut open, &nav, "network.mcp_port");
            assert!(
                press(&mut open, &nav, PanelKey::Escape).is_empty() && open.query() == "MCP port"
            );
            click_row(&mut open, &nav, "network.mcp_port");
            on_text(&mut open, &nav, "9292");
            assert!(
                press(&mut open, &nav, PanelKey::Escape).is_empty()
                    && open.query() == "MCP port"
                    && open.editing.is_none()
            );
            assert!(
                matches!(shown(&mut open).0.control, PanelControl::Field { ref text, .. } if text == "9090")
            );

            // Moving or clicking away drops the draft, and search regains text.
            click_row(&mut open, &nav, "network.mcp_port");
            on_text(&mut open, &nav, "9393");
            press(&mut open, &nav, PanelKey::Up);
            assert!(open.focus == PanelFocus::Search && open.editing.is_none());
            click_row(&mut open, &nav, "network.mcp_port");
            on_text(&mut open, &nav, "9494");
            on_click(&mut open, &nav, &PanelHitTarget::Search, None);
            on_text(&mut open, &nav, "x");
            assert!(open.query() == "MCP portx" && open.editing.is_none());
        }

        use PanelKey::*;
        let mut open = Open::new(PANEL);
        let (_, nav) = shown(&mut open);
        on_text(&mut open, &nav, "MCP");
        let (_, nav) = shown(&mut open);
        assert!(press(&mut open, &nav, Space).is_empty());
        on_text(&mut open, &nav, "port");
        assert_eq!(open.query(), "MCP port");

        let mut saved = Vec::new();
        for (value, keys) in [
            ("abcd", vec![Left]),
            ("abcd", vec![Home]),
            ("abcd", vec![Left, Delete]),
            ("a👩‍💻e\u{301}z", vec![Left]),
        ] {
            let mut open = Open::new(PANEL);
            let (_, nav) = shown(&mut open);
            click_row(&mut open, &nav, "network.mcp_port");
            on_text(&mut open, &nav, value);
            for key in keys {
                assert!(press(&mut open, &nav, key).is_empty());
            }
            on_text(&mut open, &nav, "X");
            saved.push(press(&mut open, &nav, Enter));
        }
        assert_eq!(
            saved,
            ["abcXd", "Xabcd", "abcX", "a👩‍💻e\u{301}Xz"]
                .map(|t| apply("network.mcp_port", Edit::Text(t.into())))
        );
        let mut open = Open::new(PANEL);
        let (_, nav) = shown(&mut open);
        click_row(&mut open, &nav, "network.mcp_port");
        on_text(&mut open, &nav, &"x".repeat(MAX_DRAFT_BYTES + 1));
        assert_eq!(shown(&mut open).0.detail_tone, PanelTone::Danger);
        for k in [End, Delete] {
            press(&mut open, &nav, k);
        }
        assert!(press(&mut open, &nav, Enter).is_empty());
        press(&mut open, &nav, Backspace);
        assert_eq!(
            press(&mut open, &nav, Enter),
            apply(
                "network.mcp_port",
                Edit::Text("x".repeat(MAX_DRAFT_BYTES - 1))
            )
        );
        let hint_secs = vec![sec(
            "network",
            "Network",
            vec![
                Row::new("network.mcp_port", "MCP port", Control::field("9090", None))
                    .detail("0–65535"),
            ],
        )];
        let first = |o: &mut Open| {
            let (m, nav) = built_with(o, &hint_secs);
            let PanelBody::Sections(c) = m.body else {
                unreachable!()
            };
            (c[0].items[0].clone(), nav)
        };
        let mut open = Open::new(PANEL);
        open.focus = PanelFocus::Row("network.mcp_port".into());
        let (_, nav) = first(&mut open);
        assert!(
            press(&mut open, &nav, Space) == apply("network.mcp_port", Edit::Activate)
                && open.editing.is_none()
                && open.selected_field.as_deref() == Some("network.mcp_port")
        );
        on_text(&mut open, &nav, "bad");
        let (it, nav) = first(&mut open);
        assert!(
            it.detail.as_deref() == Some("Enter saves · Esc cancels · 0–65535")
                && press(&mut open, &nav, Enter)
                    == apply("network.mcp_port", Edit::Text("bad".into()))
        );
        open.error = Some(("network.mcp_port".into(), "Invalid port".into()));
        open.applied("network.mcp_port", false);
        let (it, nav) = first(&mut open);
        assert!(
            matches!(&it.control, PanelControl::Field { text, caret: Some(_) } if text == "bad")
                && it.detail.as_deref() == Some("Invalid port")
                && press(&mut open, &nav, Find).is_empty()
                && open.focus == PanelFocus::Search
        );
    }

    /// hud-nyotu.15: rows under a closed disclosure stay out of the section
    /// card and the focus order, yet search still finds them; Enter and
    /// Space on the focused disclosure open it.
    #[test]
    fn collapsed_rows_hide_from_the_card_but_search_finds_them() {
        use PanelKey::*;
        let tokens = |open: bool| {
            vec![sec(
                "tokens",
                "Advanced tokens",
                vec![
                    Row::new(
                        "tokens.reset_all",
                        "Reset all overrides",
                        Control::action(None),
                    ),
                    Row::new(
                        "tokens.color.primary",
                        "color.primary",
                        Control::field("#123", None),
                    )
                    .resettable(true),
                    Row::new(
                        "tokens.all",
                        "Other tokens (1)",
                        Control::Disclosure {
                            open,
                            text: "Show".into(),
                        },
                    ),
                    Row::new("tokens.shape.s", "shape.s", Control::field("6", None))
                        .indented()
                        .collapsed(!open),
                ],
            )]
        };
        let ids = |model: &ControlPanelModel| match &model.body {
            PanelBody::Sections(cards) => cards[0].items.iter().map(|i| i.id.clone()).collect(),
            PanelBody::Results { items, .. } => items.iter().map(|i| i.id.clone()).collect(),
            _ => Vec::<String>::new(),
        };
        let c = ctx(None);
        let mut open = Open::new(PANEL);
        let closed = tokens(false);
        let (model, nav) = build(&mut open, &closed, &c);
        assert_eq!(
            ids(&model),
            ["tokens.reset_all", "tokens.color.primary", "tokens.all"]
        );
        assert!(
            nav.row_index("tokens.shape.s").is_none(),
            "not in the focus order"
        );

        open.focus = PanelFocus::Row("tokens.all".into());
        let (model, nav) = build(&mut open, &closed, &c);
        assert_eq!(
            model.focus,
            PanelFocus::Row("tokens.all".into()),
            "focus shows on it"
        );
        assert!(model.hints.contains(&"Enter expand".to_owned()));
        assert_eq!(
            press(&mut open, &nav, Enter),
            apply("tokens.all", Edit::Set(true))
        );
        assert_eq!(
            press(&mut open, &nav, Space),
            apply("tokens.all", Edit::Set(true))
        );

        let opened = tokens(true);
        let (model, nav) = build(&mut open, &opened, &c);
        assert_eq!(
            ids(&model).last().map(String::as_str),
            Some("tokens.shape.s")
        );
        assert!(nav.row_index("tokens.shape.s").is_some());
        assert_eq!(
            press(&mut open, &nav, Enter),
            apply("tokens.all", Edit::Set(false))
        );

        let mut open = Open::new(PANEL);
        let (_, nav) = build(&mut open, &closed, &c);
        on_text(&mut open, &nav, "shape");
        let (model, nav) = build(&mut open, &closed, &c);
        assert_eq!(
            ids(&model),
            ["tokens.shape.s"],
            "search reaches a collapsed token"
        );
        assert!(nav.row_index("tokens.shape.s").is_some());
    }

    /// hud-nyotu.15 review M1: resetting an override (Delete or its Reset
    /// link) while "Other tokens" is closed collapses the row; focus moves to
    /// that disclosure rather than back to the search field.
    #[test]
    fn a_row_that_collapses_hands_focus_to_its_disclosure() {
        let tokens = |overridden: bool| {
            let shape = Row::new("tokens.shape.s", "shape.s", Control::field("6", None));
            let disclosure = Row::new(
                "tokens.all",
                "Other tokens (1)",
                Control::Disclosure {
                    open: false,
                    text: "Show".into(),
                },
            );
            let rows = if overridden {
                vec![shape.resettable(true), disclosure]
            } else {
                vec![disclosure, shape.indented().collapsed(true)]
            };
            vec![sec("tokens", "Advanced tokens", rows)]
        };
        let c = ctx(None);
        for by_click in [false, true] {
            let mut open = Open::new(PANEL);
            open.focus = PanelFocus::Row("tokens.shape.s".into());
            let (_, nav) = build(&mut open, &tokens(true), &c);
            let effects = if by_click {
                let link = PanelHitTarget::Row("tokens.shape.s".into(), PanelPart::Reset);
                on_click(&mut open, &nav, &link, None)
            } else {
                press(&mut open, &nav, PanelKey::Delete)
            };
            assert_eq!(effects, apply("tokens.shape.s", Edit::Reset));
            let (model, _) = build(&mut open, &tokens(false), &c);
            assert_eq!(
                model.focus,
                PanelFocus::Row("tokens.all".into()),
                "click={by_click}"
            );
        }
    }

    /// Empty sections are not listed; chips and Alt keys follow the listed
    /// order; the pause row becomes a tile with the chord as its shortcut.
    #[test]
    fn build_lists_sections_tiles_and_chips() {
        let mut open = Open::new(PANEL);
        let (model, nav) = built(&mut open);
        let PanelBody::Sections(cards) = &model.body else {
            panic!("sections expected")
        };
        assert_eq!(
            cards.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["agents", "input"]
        );
        assert_eq!(cards[1].key.as_deref(), Some("Alt+2"));
        assert_eq!(model.chips[1].key, "2");
        assert_eq!(nav.tiles, ["agents.pause"]);
        assert_eq!(model.tiles[0].shortcut.as_deref(), Some("Ctrl+Shift+F12"));
        assert_eq!(nav.sections, [0, 2]);
        assert!(model.hints.contains(&"Alt+1–2 jump".to_owned()));
        assert!(!model.hints.contains(&"Enter act".to_owned()));
        assert_eq!(model.hint_end, "Esc close");

        // All 5 quick tiles traverse with Left/Right past Zoom; -/+/Enter step Zoom; Theme tile shows theme name.
        let five = vec![
            sec(
                "visibility",
                "Visibility",
                vec![toggle("visibility.hide_all", false)],
            ),
            sec(
                "agents",
                "Agents",
                vec![
                    toggle("agents.pause", false),
                    Row::new("agents.connect", "Connect an agent", Control::action(None)),
                ],
            ),
            sec(
                "appearance",
                "Appearance",
                vec![
                    Row::new(
                        "appearance.zoom",
                        "Zoom",
                        Control::Stepper {
                            text: "100%".into(),
                        },
                    ),
                    Row::new(
                        "appearance.theme",
                        "Theme",
                        Control::choice(vec!["Tonal Glass".into(), "Blueprint".into()], 0),
                    )
                    .previews(),
                ],
            ),
        ];
        let mut o = Open::new(PANEL);
        let (m, n) = built_with(&mut o, &five);
        assert!(m.tiles.len() == 5 && m.tiles[3].detail.as_deref() == Some("Tonal Glass"));
        o.focus = PanelFocus::Tile(0);
        for i in 1..5 {
            assert!(
                press(&mut o, &n, PanelKey::Right).is_empty() && o.focus == PanelFocus::Tile(i)
            );
        }
        o.focus = PanelFocus::Tile(2);
        assert_eq!(
            on_text(&mut o, &n, "-"),
            apply("appearance.zoom", Edit::Step(-1))
        );
        assert_eq!(
            on_text(&mut o, &n, "+"),
            apply("appearance.zoom", Edit::Step(1))
        );
        assert_eq!(
            press(&mut o, &n, PanelKey::Enter),
            apply("appearance.zoom", Edit::Step(1))
        );
        assert_eq!(
            press(&mut o, &n, PanelKey::Alt('t')),
            apply("appearance.theme", Edit::Preview(1))
        );
        let mut five_bp = five.clone();
        five_bp[2].rows[1].control =
            Control::choice(vec!["Tonal Glass".into(), "Blueprint".into()], 1);
        assert_eq!(
            built_with(&mut o, &five_bp).0.tiles[3].detail.as_deref(),
            Some("Blueprint · Enter keeps · Esc restores")
        );
    }

    /// The keyboard walks search → tiles → rows in reading order and back.
    #[test]
    fn arrow_keys_walk_search_tiles_and_rows() {
        use PanelKey::*;
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        for (k, want) in [
            (Down, PanelFocus::Tile(0)),
            (Down, PanelFocus::Row("agents.pause".into())),
            (Down, PanelFocus::Row("agents.clear".into())),
            (Down, PanelFocus::Row("input.pause_chord".into())),
            (End, PanelFocus::Row("input.extra".into())),
            (Down, PanelFocus::Row("input.extra".into())),
            (Home, PanelFocus::Row("agents.pause".into())),
            (Up, PanelFocus::Tile(0)),
            (Up, PanelFocus::Search),
        ] {
            press(&mut open, &nav, k);
            assert_eq!(open.focus, want);
        }
    }

    /// Tab cycles groups; Alt+N jumps to a section and scrolls it into view.
    #[test]
    fn tab_and_alt_digits_jump_between_sections() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        for (k, want) in [
            (PanelKey::Tab, PanelFocus::Tile(0)),
            (PanelKey::Tab, PanelFocus::Row("agents.pause".into())),
            (PanelKey::Tab, PanelFocus::Row("input.pause_chord".into())),
            (PanelKey::Tab, PanelFocus::Search),
            (
                PanelKey::BackTab,
                PanelFocus::Row("input.pause_chord".into()),
            ),
        ] {
            press(&mut open, &nav, k);
            assert_eq!(open.focus, want);
        }

        let geometry = ControlPanelGeometry {
            viewport_height: 100.0,
            max_scroll: 500.0,
            rows: vec![],
            sections: vec![
                PanelSpan {
                    id: "agents".into(),
                    top: 16.0,
                    bottom: 150.0,
                },
                PanelSpan {
                    id: "input".into(),
                    top: 300.0,
                    bottom: 500.0,
                },
            ],
            ..Default::default()
        };
        on_key(&mut open, &nav, PanelKey::Section(1), Some(&geometry));
        assert_eq!(open.focus, PanelFocus::Row("agents.pause".into()));
        on_key(&mut open, &nav, PanelKey::Section(2), Some(&geometry));
        assert!(open.focus == PanelFocus::Row("input.pause_chord".into()) && open.scroll == 300.0);
        on_key(&mut open, &nav, PanelKey::Section(9), Some(&geometry));
        assert_eq!(
            open.focus,
            PanelFocus::Row("input.pause_chord".into()),
            "no such section"
        );
    }

    /// Enter/Left/Right map to each control's edit; read-only rows do nothing.
    #[test]
    fn keys_edit_controls() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        let focus = |open: &mut Open, id: &str| open.focus = PanelFocus::Row(id.into());
        focus(&mut open, "agents.pause");
        assert!(
            press(&mut open, &nav, PanelKey::Enter) == apply("agents.pause", Edit::Set(true))
                && press(&mut open, &nav, PanelKey::Left)
                    == apply("agents.pause", Edit::Set(false))
        );
        focus(&mut open, "input.theme");
        assert!(
            press(&mut open, &nav, PanelKey::Left) == apply("input.theme", Edit::Choose(2))
                && press(&mut open, &nav, PanelKey::Space) == apply("input.theme", Edit::Choose(1))
        );
        focus(&mut open, "input.zoom");
        assert!(
            press(&mut open, &nav, PanelKey::Right) == apply("input.zoom", Edit::Step(1))
                && press(&mut open, &nav, PanelKey::Enter).is_empty()
        );
        focus(&mut open, "input.pause_chord");
        assert!(
            press(&mut open, &nav, PanelKey::Enter).is_empty()
                && press(&mut open, &nav, PanelKey::Alt('t')).is_empty()
        );
    }

    /// A confirmed action asks first; Esc or moving away cancels.
    #[test]
    fn confirmed_actions_ask_once_and_cancel_on_escape() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        open.focus = PanelFocus::Row("agents.clear".into());
        assert!(press(&mut open, &nav, PanelKey::Enter).is_empty());
        assert_eq!(open.confirming.as_deref(), Some("agents.clear"));
        let (model, _) = built(&mut open);
        let PanelBody::Sections(cards) = &model.body else {
            panic!()
        };
        let row = &cards[0].items[1];
        assert!(
            row.detail.as_deref() == Some("Clear every agent?")
                && row.emphasis == PanelTone::Danger
        );
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply("agents.clear", Edit::Activate)
        );
        assert_eq!(open.confirming, None);

        press(&mut open, &nav, PanelKey::Enter);
        assert!(press(&mut open, &nav, PanelKey::Escape).is_empty() && open.confirming.is_none());
        press(&mut open, &nav, PanelKey::Enter);
        press(&mut open, &nav, PanelKey::Up);
        assert_eq!(open.confirming, None, "moving away cancels");
        assert!(click_row(&mut open, &nav, "agents.clear").is_empty());
        assert_eq!(
            click_row(&mut open, &nav, "agents.clear"),
            apply("agents.clear", Edit::Activate)
        );
    }

    /// Connect an agent (CP-13) replaces the sections: typing names the agent
    /// (as `POST /pair` takes names), Enter copies, a search still works and
    /// returns to the card when cleared, and Esc goes back to the sections
    /// before it closes.
    #[test]
    fn connect_page_takes_the_name_and_escape_goes_back() {
        let view = ConnectView {
            prompt: vec!["Connect to my tze_hud HUD".into()],
            rows: vec![
                Row::new(connect::NAME, "Agent name", Control::field("", None))
                    .detail("Lower case, digits and dashes."),
                Row::new(connect::COPY, "Copy prompt · Enter", Control::action(None)),
                Row::new(connect::NEW_CODE, "New code", Control::action(None)),
                Row::new(
                    connect::CODE,
                    "One-time code",
                    Control::read_only("123 456", true),
                ),
            ],
            status: None,
            banners: vec![],
        };
        let built_connect = |open: &mut Open| build(open, &sections(), &ctx(Some(view.clone())));
        let mut open = Open::new(PAIR);
        open.connect = Some(ConnectPage::default());
        open.focus = PanelFocus::Row(connect::NAME.into());
        let (model, _) = built_connect(&mut open);
        let PanelBody::Connect(card) = &model.body else {
            panic!("connect expected")
        };
        assert!(card.block == view.prompt && model.tiles.is_empty() && model.chips.is_empty());
        assert!(
            open.focus == PanelFocus::Row(connect::NAME.into()) && model.hint_end == "Esc back"
        );
        assert!(model.hints.contains(&"Enter copy".to_owned()));
        open.focus = PanelFocus::Row(connect::NEW_CODE.into());
        assert!(
            built_connect(&mut open)
                .0
                .hints
                .contains(&"Enter new code".to_owned())
        );
        open.focus = PanelFocus::Row(connect::CODE.into());
        assert!(
            !built_connect(&mut open)
                .0
                .hints
                .iter()
                .any(|h| h.starts_with("Enter"))
        );
        open.focus = PanelFocus::Row(connect::NAME.into());
        let (_, nav) = built_connect(&mut open);

        on_text(&mut open, &nav, "Claude");
        press(&mut open, &nav, PanelKey::Space);
        on_text(&mut open, &nav, "pc");
        press(&mut open, &nav, PanelKey::Backspace);
        assert_eq!(open.connect.as_ref().unwrap().name, "claude-p");
        let (after_type, _) = built_connect(&mut open);
        let PanelBody::Connect(after_card) = &after_type.body else {
            panic!("connect expected")
        };
        assert_eq!(
            after_card.items[0].detail.as_deref(),
            Some("Lower case, digits and dashes.")
        );
        let mut paused_ctx = ctx(Some(view.clone()));
        paused_ctx.paused = true;
        paused_ctx.state_line = "1 agent".into();
        let (pc_model, _) = build(&mut open, &sections(), &paused_ctx);
        let PanelBody::Connect(pc) = &pc_model.body else {
            panic!("connect")
        };
        assert!(pc_model.state_line == "Paused · 1 agent" && pc.subtitle.starts_with("Paused · "));
        let mut main = Open::new(PAIR);
        assert_eq!(
            build(&mut main, &sections(), &paused_ctx).0.state_line,
            "Paused · 1 agent"
        );
        paused_ctx.state_line.clear();
        assert_eq!(
            build(&mut main, &sections(), &paused_ctx).0.state_line,
            "Paused"
        );
        // Non-overridden raw tokens down-rank behind ordinary matching rows, and Disclosures draw ▸/▾.
        let mut ranked = sections();
        ranked.push(sec(
            "tokens",
            "Advanced tokens",
            vec![Row::new("tokens.pause", "pause", Control::field("1", None))],
        ));
        assert_eq!(search_results("pause", &ranked)[0].0.id, "agents.pause");
        let disc = item_for(
            &Row::new(
                "a.m",
                "a",
                Control::Disclosure {
                    open: true,
                    text: "Done".into(),
                },
            ),
            &open,
            None,
        );
        assert_eq!(
            disc.control,
            PanelControl::Value {
                text: "▾ Done".into(),
                mono: false
            }
        );
        assert!(open.query().is_empty(), "the name is not a search");
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply(connect::NAME, Edit::Activate)
        );
        press(&mut open, &nav, PanelKey::Down);
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply(connect::COPY, Edit::Activate)
        );

        // Clicking the name focuses it to edit; it does not copy.
        assert!(click_row(&mut open, &nav, connect::NAME).is_empty());
        assert_eq!(open.focus, PanelFocus::Row(connect::NAME.into()));
        press(&mut open, &nav, PanelKey::Down);

        // Typing elsewhere searches; clearing it shows the card again, with typing back on the name.
        on_text(&mut open, &nav, "pa");
        let (model, nav) = built_connect(&mut open);
        assert!(matches!(model.body, PanelBody::Results { .. }));
        assert!(press(&mut open, &nav, PanelKey::Escape).is_empty());
        let (model, nav) = built_connect(&mut open);
        assert!(matches!(model.body, PanelBody::Connect(_)));
        on_text(&mut open, &nav, "x");
        assert!(open.connect.as_ref().unwrap().name == "claude-px" && open.query().is_empty());

        assert!(press(&mut open, &nav, PanelKey::Escape).is_empty());
        assert!(open.connect.is_none() && open.focus == PanelFocus::Row(connect::OPEN.into()));
        let (model, nav) = built_connect(&mut open);
        assert!(matches!(model.body, PanelBody::Sections(_)));
        assert_eq!(
            press(&mut open, &nav, PanelKey::Escape),
            vec![Effect::Close]
        );
    }

    /// Typing searches across sections; Enter acts on the best match; with no
    /// match the body says so and Esc clears before it closes.
    #[test]
    fn typing_searches_and_escape_clears_then_closes() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        press(&mut open, &nav, PanelKey::Down);
        on_text(&mut open, &nav, "pa");
        let (model, nav) = built(&mut open);
        let PanelBody::Results { title, items } = &model.body else {
            panic!("results expected")
        };
        assert!(items[0].id == "agents.pause" && items[0].context.as_deref() == Some("Agents"));
        assert!(title.starts_with(&format!("{} results", items.len())));
        assert!(
            open.focus == PanelFocus::Row("agents.pause".into())
                && model.hint_end == "Esc clear search"
        );
        open.focus = PanelFocus::Search;
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply("agents.pause", Edit::Set(true))
        );

        on_text(&mut open, &nav, "zzz");
        let (model, _) = built(&mut open);
        assert_eq!(
            model.body,
            PanelBody::Empty("No settings match “pazzz”. Esc clears the search.".into())
        );
        assert_eq!(open.focus, PanelFocus::Search);
        press(&mut open, &nav, PanelKey::Backspace);
        assert_eq!(open.query(), "pazz");
        assert!(press(&mut open, &nav, PanelKey::Escape).is_empty() && open.query().is_empty());
        assert_eq!(
            press(&mut open, &nav, PanelKey::Escape),
            vec![Effect::Close]
        );
        on_text(&mut open, &nav, " \u{8}");
        assert_eq!(open.query(), "");

        // An automatically focused result still belongs to the query being typed.
        for (first, rest, row) in [
            ("pause", "agents", "agents.pause"),
            ("input", "theme", "input.theme"),
            ("clear", "all", "agents.clear"),
        ] {
            let mut open = Open::new(PANEL);
            let (_, nav) = built(&mut open);
            on_text(&mut open, &nav, first);
            let (_, nav) = built(&mut open);
            assert!(matches!(open.focus, PanelFocus::Row(_)));
            for key in [PanelKey::ZoomIn, PanelKey::ZoomOut, PanelKey::Alt('z')] {
                let focus = open.focus.clone();
                press(&mut open, &nav, key);
                assert_eq!(open.focus, focus);
            }
            assert!(press(&mut open, &nav, PanelKey::Space).is_empty());
            assert!(open.confirming.is_none() && open.preview.is_none());
            on_text(&mut open, &nav, rest);
            let (_, nav) = built(&mut open);
            assert!(
                open.query() == format!("{first} {rest}")
                    && open.focus == PanelFocus::Row(row.into())
            );

            press(&mut open, &nav, PanelKey::Up);
            press(&mut open, &nav, PanelKey::Down);
            let effects = press(&mut open, &nav, PanelKey::Space);
            assert_eq!(open.query(), format!("{first} {rest}"));
            if row == "agents.clear" {
                assert!(effects.is_empty() && open.confirming.as_deref() == Some(row));
            } else {
                assert!(!effects.is_empty());
            }
        }
    }

    /// The search text selects and edits like a field: Ctrl+A and Shift+
    /// arrows select, typing or Backspace replaces the selection, and the
    /// clipboard keys work, without acting on the automatic result.
    #[test]
    fn search_text_selects_and_edits_at_its_caret() {
        use PanelKey::*;
        let caret = |cursor, anchor| Some(PanelCaret { cursor, anchor });
        let mut open = Open::new(PANEL);
        let (model, nav) = built(&mut open);
        assert_eq!(model.search_caret, caret(0, 0));
        on_text(&mut open, &nav, "pause");
        let (model, nav) = built(&mut open);
        let result = open.focus.clone();
        assert!(matches!(result, PanelFocus::Row(_)) && model.search_caret == caret(5, 5));

        assert!(press(&mut open, &nav, SelectAll).is_empty());
        assert_eq!(built(&mut open).0.search_caret, caret(5, 0));
        for key in [SelectLeft, SelectRight, SelectHome] {
            assert!(press(&mut open, &nav, key).is_empty() && open.focus == result);
        }
        for k in [SelectEnd, SelectLeft, SelectLeft] {
            press(&mut open, &nav, k);
        }
        assert_eq!(built(&mut open).0.search_caret, caret(3, 0));

        on_text(&mut open, &nav, "PAU");
        assert_eq!(open.query(), "PAUse");
        press(&mut open, &nav, SelectAll);
        on_text(&mut open, &nav, "theme");
        let (_, nav) = built(&mut open);
        assert!(open.query() == "theme" && open.focus == PanelFocus::Row("input.theme".into()));
        press(&mut open, &nav, SelectAll);
        assert!(press(&mut open, &nav, Backspace).is_empty());
        let (model, nav) = built(&mut open);
        assert!(
            open.query().is_empty()
                && open.focus == PanelFocus::Search
                && model.search_caret == caret(0, 0)
        );

        on_text(&mut open, &nav, "pase");
        open.focus = PanelFocus::Search;
        for k in [Left, Left] {
            press(&mut open, &nav, k);
        }
        on_text(&mut open, &nav, "u");
        assert_eq!(open.query(), "pause");
        open.focus = PanelFocus::Search;
        for k in [Home, Delete] {
            press(&mut open, &nav, k);
        }
        assert_eq!(open.query(), "ause");
        open.focus = PanelFocus::Search;
        press(&mut open, &nav, End);
        assert_eq!(built(&mut open).0.search_caret, caret(4, 4));

        press(&mut open, &nav, SelectAll);
        let clip_copy = |cut| {
            vec![Effect::Copy {
                target: ClipTarget::Search,
                text: "ause".into(),
                cut,
            }]
        };
        assert!(
            press(&mut open, &nav, Copy) == clip_copy(false)
                && press(&mut open, &nav, Cut) == clip_copy(true)
        );
        let from = ClipSnapshot::of(&open, &ClipTarget::Search).unwrap();
        assert!(from.matches(&open));
        copied(&mut open, &ClipTarget::Search, "ause", true);
        assert!(open.query().is_empty() && !from.matches(&open));
        let (_, nav) = built(&mut open);
        assert_eq!(
            press(&mut open, &nav, Paste),
            vec![Effect::Paste {
                target: ClipTarget::Search
            }]
        );
        on_paste(&mut open, &nav, &ClipTarget::Search, "pause\nagents");
        assert_eq!(open.query(), "pause agents");

        clipboard_failed(&mut open, &ClipTarget::Search, "Clipboard is busy".into());
        assert_eq!(
            built(&mut open).0.notice.as_deref(),
            Some("Clipboard is busy")
        );
        let (_, nav) = built(&mut open);
        press(&mut open, &nav, SelectAll);
        assert_eq!(built(&mut open).0.notice, None);

        let (_, nav) = built(&mut open);
        for k in [SelectHome, Down] {
            press(&mut open, &nav, k);
        }
        assert!(
            open.focus == PanelFocus::Row("agents.pause".into())
                && !open.typing_search
                && built(&mut open).0.search_caret.is_none()
        );
        on_text(&mut open, &nav, "!");
        assert_eq!(open.query(), "pause agents!");
    }

    /// Search text that is only spaces clears: it must not show the
    /// sections while Enter still acts on the first row as a match.
    #[test]
    fn blank_search_text_clears_and_enter_acts_on_nothing() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        on_text(&mut open, &nav, "pa");
        let (_, nav) = built(&mut open);
        press(&mut open, &nav, PanelKey::SelectAll);
        assert!(press(&mut open, &nav, PanelKey::Space).is_empty() && open.query().is_empty());
        let (model, nav) = built(&mut open);
        assert!(open.focus == PanelFocus::Search && model.hint_end == "Esc close");
        assert!(press(&mut open, &nav, PanelKey::Enter).is_empty());

        on_text(&mut open, &nav, "pa");
        open.focus = PanelFocus::Search;
        press(&mut open, &nav, PanelKey::Home);
        press(&mut open, &nav, PanelKey::Space);
        assert_eq!(open.query(), " pa");
        open.focus = PanelFocus::Search;
        for k in [PanelKey::End, PanelKey::Backspace, PanelKey::Backspace] {
            press(&mut open, &nav, k);
        }
        assert_eq!(open.query(), "");
        let (_, nav) = built(&mut open);
        assert!(press(&mut open, &nav, PanelKey::Enter).is_empty());
    }

    /// Focus survives a rebuild when its row is still there and falls back to
    /// search when it is gone.
    #[test]
    fn focus_is_repaired_when_its_row_disappears() {
        let mut open = Open::new(PANEL);
        open.focus = PanelFocus::Row("agents.gone".into());
        built(&mut open);
        assert_eq!(open.focus, PanelFocus::Search);
        open.focus = PanelFocus::Tile(7);
        built(&mut open);
        assert_eq!(open.focus, PanelFocus::Search);

        let mut rows = sections();
        rows[0].rows.push(Row::new(
            "agents.name",
            "Name",
            Control::field("Agent", None),
        ));
        let (_, nav) = built_with(&mut open, &rows);
        click_row(&mut open, &nav, "agents.name");
        on_text(&mut open, &nav, "Replacement");
        let (_, nav) = built(&mut open);
        assert!(open.focus == PanelFocus::Search && open.editing.is_none());
        on_text(&mut open, &nav, "pause");
        assert_eq!(open.query(), "pause");
        assert!(press(&mut open, &nav, PanelKey::Escape).is_empty() && open.query().is_empty());
    }

    /// Clicks on parts step and cycle; the wheel scrolls within bounds; a
    /// failed edit shows on its row.
    #[test]
    fn clicks_wheel_and_errors() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        let click = |open: &mut Open, id: &str, part| {
            on_click(open, &nav, &PanelHitTarget::Row(id.into(), part), None)
        };
        assert_eq!(
            click(&mut open, "input.zoom", PanelPart::Decrement),
            apply("input.zoom", Edit::Step(-1))
        );
        assert_eq!(
            click(&mut open, "input.theme", PanelPart::Body),
            apply("input.theme", Edit::Choose(1))
        );
        assert_eq!(open.focus, PanelFocus::Row("input.theme".into()));
        assert_eq!(
            on_click(
                &mut open,
                &nav,
                &PanelHitTarget::Tile(0, PanelPart::Body),
                None
            ),
            apply("agents.pause", Edit::Set(true))
        );
        let g = ControlPanelGeometry {
            max_scroll: 50.0,
            ..Default::default()
        };
        on_scroll(&mut open, 80.0, Some(&g));
        assert_eq!(open.scroll, 50.0);
        on_scroll(&mut open, -500.0, Some(&g));
        assert_eq!(open.scroll, 0.0);

        open.error = Some(("input.theme".into(), "config.toml is read-only".into()));
        let (model, _) = built(&mut open);
        let PanelBody::Sections(cards) = &model.body else {
            panic!()
        };
        let theme = cards[1]
            .items
            .iter()
            .find(|i| i.id == "input.theme")
            .unwrap();
        assert!(
            theme.detail.as_deref() == Some("config.toml is read-only")
                && theme.detail_tone == PanelTone::Danger
        );
    }

    /// A search that matches nothing leaves no rows, but the quick tiles
    /// still act, and paging against the previous frame's geometry (which
    /// still lists rows) is a no-op rather than an out-of-range index.
    #[test]
    fn tiles_act_and_paging_is_safe_while_a_search_matches_nothing() {
        let mut open = Open::new(PANEL);
        let (_, nav) = built(&mut open);
        on_text(&mut open, &nav, "zzz");
        let (model, nav) = built(&mut open);
        assert!(matches!(model.body, PanelBody::Empty(_)) && nav.rows.is_empty());
        let tile = PanelHitTarget::Tile(0, PanelPart::Body);
        assert_eq!(
            on_click(&mut open, &nav, &tile, None),
            apply("agents.pause", Edit::Set(true))
        );
        let stale = ControlPanelGeometry {
            viewport_height: 400.0,
            rows: vec![PanelSpan {
                id: "agents.pause".into(),
                top: 0.0,
                bottom: 48.0,
            }],
            ..Default::default()
        };
        for key in [
            PanelKey::PageDown,
            PanelKey::PageUp,
            PanelKey::End,
            PanelKey::Home,
        ] {
            assert!(on_key(&mut open, &nav, key, Some(&stale)).is_empty());
        }
    }

    fn preview_sections(theme: usize) -> Vec<SectionRows> {
        vec![sec(
            "look",
            "Look",
            vec![
                Row::new(
                    "look.theme",
                    "Theme",
                    Control::choice(vec!["a".into(), "b".into(), "c".into()], theme),
                )
                .previews(),
                Row::new(
                    "look.zoom",
                    "Zoom",
                    Control::Stepper {
                        text: "120%".into(),
                    },
                )
                .resettable(true),
                toggle("look.plain", true),
            ],
        )]
    }

    fn built_with(open: &mut Open, sections: &[SectionRows]) -> (ControlPanelModel, Nav) {
        build(open, sections, &ctx(None))
    }

    /// Theme preview (G4): a key shows an option without saving it; Enter
    /// keeps what shows, Esc or moving away restores the saved option, and
    /// a click keeps at once.
    #[test]
    fn keys_preview_a_choice_and_enter_keeps_it() {
        let mut open = Open::new(PAUSE);
        open.focus = PanelFocus::Row("look.theme".into());
        let (_, nav) = built_with(&mut open, &preview_sections(0));
        assert_eq!(
            press(&mut open, &nav, PanelKey::Right),
            apply("look.theme", Edit::Preview(1))
        );
        let (model, nav) = built_with(&mut open, &preview_sections(1));
        let PanelBody::Sections(cards) = &model.body else {
            panic!("sections expected")
        };
        assert_eq!(
            cards[0].items[0].detail.as_deref(),
            Some("Preview · Enter keeps it · Esc restores")
        );
        assert_eq!(open.left_preview(&nav), None, "still on the row");
        assert_eq!(
            press(&mut open, &nav, PanelKey::Enter),
            apply("look.theme", Edit::Keep)
        );
        assert_eq!(open.preview, None);

        assert_eq!(
            press(&mut open, &nav, PanelKey::Left),
            apply("look.theme", Edit::Preview(-1))
        );
        assert_eq!(
            press(&mut open, &nav, PanelKey::Escape),
            apply("look.theme", Edit::Revert)
        );
        assert!(open.preview.is_none());

        press(&mut open, &nav, PanelKey::Right);
        press(&mut open, &nav, PanelKey::Down);
        assert_eq!(open.left_preview(&nav).as_deref(), Some("look.theme"));
        assert_eq!(open.left_preview(&nav), None, "reverted once");

        let click = PanelHitTarget::Row("look.theme".into(), PanelPart::Increment);
        assert_eq!(
            on_click(&mut open, &nav, &click, None),
            apply("look.theme", Edit::Choose(2))
        );
        assert!(open.preview.is_none());
    }

    /// Changed rows offer Reset (G4): Delete or the row's link resets it;
    /// an unchanged row has neither.
    #[test]
    fn changed_rows_reset_with_delete_or_their_link() {
        let mut open = Open::new(PAUSE);
        open.focus = PanelFocus::Row("look.zoom".into());
        let (model, nav) = built_with(&mut open, &preview_sections(0));
        let PanelBody::Sections(cards) = &model.body else {
            panic!("sections expected")
        };
        assert_eq!(
            cards[0].items.iter().map(|i| i.reset).collect::<Vec<_>>(),
            [false, true, false]
        );
        assert!(model.hints.iter().any(|h| h == "Del reset"));
        assert_eq!(
            press(&mut open, &nav, PanelKey::Delete),
            apply("look.zoom", Edit::Reset)
        );
        let link = PanelHitTarget::Row("look.zoom".into(), PanelPart::Reset);
        assert_eq!(
            on_click(&mut open, &nav, &link, None),
            apply("look.zoom", Edit::Reset)
        );
        open.focus = PanelFocus::Row("look.plain".into());
        let (model, nav) = built_with(&mut open, &preview_sections(0));
        assert!(
            !model.hints.iter().any(|h| h == "Del reset")
                && press(&mut open, &nav, PanelKey::Delete).is_empty()
        );

        let mut field_sections = preview_sections(0);
        field_sections[0]
            .rows
            .push(Row::new("look.font", "Font", Control::field("Plex", None)).resettable(true));
        open.focus = PanelFocus::Row("look.font".into());
        let (_, nav) = built_with(&mut open, &field_sections);
        on_text(&mut open, &nav, "Seg");
        let (model, _) = built_with(&mut open, &field_sections);
        assert!(
            !model.hints.iter().any(|h| h == "Del reset")
                && press(&mut open, &nav, PanelKey::Delete).is_empty()
        );
        assert_eq!(
            open.editing
                .as_ref()
                .map(|e| (e.row.as_str(), e.draft.text())),
            Some(("look.font", "Seg"))
        );
        open.editing = None;
        open.focus = PanelFocus::Search;
        on_text(&mut open, &nav, "zoom");
        let (_, nav) = built_with(&mut open, &field_sections);
        assert!(
            open.focus == PanelFocus::Row("look.zoom".into())
                && press(&mut open, &nav, PanelKey::Delete).is_empty()
        );
        open.focus = PanelFocus::Search;
        press(&mut open, &nav, PanelKey::Down);
        assert_eq!(
            press(&mut open, &nav, PanelKey::Delete),
            apply("look.zoom", Edit::Reset)
        );

        for query in ["", "font"] {
            let mut open = Open::new(PANEL);
            let (_, nav) = built_with(&mut open, &field_sections);
            if !query.is_empty() {
                on_text(&mut open, &nav, query);
            }
            let (_, nav) = built_with(&mut open, &field_sections);
            click_row(&mut open, &nav, "look.font");
            let (model, _) = built_with(&mut open, &field_sections);
            assert!(
                !model.hints.iter().any(|h| h == "Del reset")
                    && press(&mut open, &nav, PanelKey::Delete).is_empty()
            );
            on_text(&mut open, &nav, "Seg");
            assert!(press(&mut open, &nav, PanelKey::Delete).is_empty() && open.query() == query);
            assert_eq!(
                open.editing
                    .as_ref()
                    .map(|e| (e.row.as_str(), e.draft.text())),
                Some(("look.font", "Seg"))
            );
            let reset = PanelHitTarget::Row("look.font".into(), PanelPart::Reset);
            assert_eq!(
                on_click(&mut open, &nav, &reset, None),
                apply("look.font", Edit::Reset)
            );
            assert!(open.editing.is_none() && open.query() == query);
        }
    }

    /// On Connect, a firewall that blocks tailnet agents links to Network ›
    /// Remote agents (CP-13): Enter leaves Connect, focuses that row and
    /// scrolls it into view once laid out.
    #[test]
    fn the_firewall_link_jumps_to_remote_agents() {
        let view = ConnectView {
            prompt: vec!["Connect to my tze_hud HUD".into()],
            rows: vec![Row::new(connect::NETWORK, "Network", Control::action(None))],
            status: None,
            banners: vec![],
        };
        let mut sections = sections();
        sections.push(sec(
            "network",
            "Network",
            vec![toggle(NetworkSection::REMOTE, false)],
        ));
        let mut open = Open::new(PAIR);
        open.connect = Some(ConnectPage::default());
        open.focus = PanelFocus::Row(connect::NETWORK.into());
        let (_, nav) = build(&mut open, &sections, &ctx(Some(view)));
        assert!(press(&mut open, &nav, PanelKey::Enter).is_empty());
        assert!(
            open.connect.is_none()
                && open.focus == PanelFocus::Row(NetworkSection::REMOTE.into())
                && open.reveal
        );

        let row = |id: &str, top: f32| PanelSpan {
            id: id.into(),
            top,
            bottom: top + 40.0,
        };
        let mut geometry = ControlPanelGeometry {
            viewport_height: 400.0,
            max_scroll: 1000.0,
            rows: vec![row(connect::NETWORK, 0.0)],
            ..ControlPanelGeometry::default()
        };
        assert!(!reveal_focus(&mut open, &geometry) && open.reveal);
        geometry.rows = vec![row("agents.pause", 0.0), row(NetworkSection::REMOTE, 900.0)];
        assert!(reveal_focus(&mut open, &geometry) && !open.reveal && open.scroll == 540.0);
    }
}
