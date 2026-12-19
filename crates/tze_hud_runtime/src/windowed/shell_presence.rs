//! Windows desktop presence. The existing display-watcher window owns native
//! resources; the network-runtime panel task owns every command's effects.

use serde::Serialize;
use tze_hud_config::tokens::DesignTokenMap;
use tze_hud_scene::SceneGraph;
use tze_hud_scene::graph::SurfaceClasses;

#[cfg(any(target_os = "windows", test))]
use crate::shell::control_panel::TrayFocusOrigin;

#[cfg(target_os = "windows")]
pub(super) mod native;
#[cfg(target_os = "windows")]
pub(crate) use native::{owner_away_status, session_locked, status as tray_status};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GlyphState {
    Normal,
    Waiting,
    Hidden,
    Paused,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Inputs {
    pub paused: bool,
    pub dev_lag: bool,
    pub hidden: SurfaceClasses,
    pub visible_questions: usize,
    /// Unanswered questions held unpresented while the owner is away.
    pub held_questions: usize,
    /// The panel header's connected-or-showing set, already sorted by id.
    pub agents: Vec<String>,
}

/// Count unanswered cards once, regardless of how many callback buttons each
/// card contains. Hidden cards still wait for an answer; URL-only cards do not.
fn question_count(scene: &SceneGraph) -> usize {
    scene
        .zone_registry
        .active_publishes
        .values()
        .flatten()
        .filter(|record| scene.is_unanswered_question(record))
        .count()
}

/// What a left click on the icon does now (`/admin/status` `tray.click`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrayClick {
    /// Focus the newest question, as the answer chord does.
    Answer,
    /// Open or close the control panel.
    Panel,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Presentation {
    pub glyph: GlyphState,
    pub tooltip: String,
    pub all_hidden: bool,
    pub click: TrayClick,
}

impl From<&Inputs> for Presentation {
    fn from(input: &Inputs) -> Self {
        let waiting = input.visible_questions.saturating_add(input.held_questions);
        let any_hidden = input.hidden.portals || input.hidden.zones || input.hidden.widgets;
        let all_hidden = input.hidden.portals && input.hidden.zones && input.hidden.widgets;
        let glyph = if input.paused {
            GlyphState::Paused
        } else if any_hidden {
            GlyphState::Hidden
        } else if waiting > 0 {
            GlyphState::Waiting
        } else {
            GlyphState::Normal
        };
        // A shown question card with agents running: the chord's target.
        // A question that goes before the click lands opens the panel.
        let click = if !input.paused && !input.hidden.zones && input.visible_questions > 0 {
            TrayClick::Answer
        } else {
            TrayClick::Panel
        };
        let state = if input.paused {
            "Paused".to_owned()
        } else if all_hidden {
            "Everything hidden".to_owned()
        } else {
            let count = match waiting {
                0 => "No questions".to_owned(),
                1 => "1 question waiting".to_owned(),
                n => format!("{n} questions waiting"),
            };
            let q = if click == TrayClick::Answer {
                format!("{count} · click to answer")
            } else {
                count
            };
            if !any_hidden {
                q
            } else {
                let h = format!(
                    "{} hidden",
                    crate::shell::control_panel::hidden_names(input.hidden)
                );
                if waiting == 0 {
                    h
                } else {
                    format!("{h} · {q}")
                }
            }
        };
        let mut agents = if input.agents.is_empty() {
            "No agents".to_owned()
        } else {
            // A namespace cannot introduce a third tooltip line or a NUL.
            input.agents.join(", ").replace(['\r', '\n', '\0'], " ")
        };
        if input.dev_lag {
            agents.insert_str(0, "Dev update available · ");
        }
        Self {
            glyph,
            tooltip: ellipsize(format!("{state}\n{agents}"), 127),
            all_hidden,
            click,
        }
    }
}

/// Preserve complete Unicode scalars at the shell's UTF-16 limit, reserving
/// space for the ellipsis itself. szTip's final NUL is the 128th unit.
fn ellipsize(text: String, units: usize) -> String {
    if text.encode_utf16().count() <= units {
        return text;
    }
    let mut remaining = units.saturating_sub(1);
    let mut result = String::new();
    for c in text.chars() {
        if c.len_utf16() > remaining {
            break;
        }
        result.push(c);
        remaining -= c.len_utf16();
    }
    if units > 0 {
        result.push('…');
    }
    result
}

#[cfg(any(target_os = "windows", test))]
use crate::shell::control_panel::TrayCommand;

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuEntry {
    Item(TrayCommand, String),
    Separator,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn menu_items(
    view: &Presentation,
    panel_open: bool,
    hotkey: impl Fn(tze_hud_scene::config::ChordRole) -> crate::operator::status::HotkeyStatus,
) -> Vec<MenuEntry> {
    use tze_hud_scene::config::ChordRole;
    let item = |cmd, text: &str, role: Option<ChordRole>| {
        let label = match role.map(&hotkey) {
            Some(crate::operator::status::HotkeyStatus::Registered { chord }) => {
                format!("{text}\t{chord}")
            }
            _ => text.to_owned(),
        };
        MenuEntry::Item(cmd, label)
    };
    let mut out = Vec::with_capacity(6);
    if view.click == TrayClick::Answer {
        out.push(item(
            TrayCommand::AnswerNext,
            "&Answer next question",
            Some(ChordRole::Answer),
        ));
    }
    let panel = if panel_open {
        (TrayCommand::ClosePanel, "&Close panel")
    } else {
        (TrayCommand::OpenPanel, "&Open panel")
    };
    let agents = if view.glyph == GlyphState::Paused {
        (TrayCommand::Resume, "&Resume agents")
    } else {
        (TrayCommand::Pause, "&Pause agents")
    };
    let vis = if view.all_hidden {
        (TrayCommand::ShowAll, "&Show all")
    } else {
        (TrayCommand::HideAll, "&Hide all")
    };
    out.extend([
        item(panel.0, panel.1, Some(ChordRole::Panel)),
        item(agents.0, agents.1, Some(ChordRole::Pause)),
        item(vis.0, vis.1, Some(ChordRole::Hide)),
        MenuEntry::Separator,
        item(TrayCommand::Quit, "&Quit", None),
    ]);
    out
}

/// Anchor the popup menu at the cursor when it sits inside the tray icon rect;
/// otherwise center on the icon rect (keyboard Win+B -> Shift+F10).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn menu_anchor(cursor: (i32, i32), icon: Option<(i32, i32, i32, i32)>) -> (i32, i32) {
    match icon {
        Some((l, t, r, b))
            if r > l && b > t && !((l..=r).contains(&cursor.0) && (t..=b).contains(&cursor.1)) =>
        {
            (l + (r - l) / 2, t + (b - t) / 2)
        }
        _ => cursor,
    }
}

/// One top-level window as the tray click saw it.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, Default)]
pub(crate) struct WindowFacts {
    pub hwnd: isize,
    pub visible: bool,
    pub minimized: bool,
    pub cloaked: bool,
    pub topmost: bool,
    pub tool: bool,
    pub owned: bool,
    pub hud: bool,
    pub class: String,
}

#[cfg(any(target_os = "windows", test))]
fn is_tray_shell_window(class: &str) -> bool {
    matches!(
        class,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Progman"
            | "WorkerW"
    )
}

#[cfg(any(target_os = "windows", test))]
fn tray_focus_origin(
    fg: Option<WindowFacts>,
    fallback: impl FnOnce() -> Option<isize>,
) -> TrayFocusOrigin {
    match fg {
        Some(w) if w.hud => TrayFocusOrigin::Preserve,
        Some(w) if is_tray_shell_window(&w.class) => TrayFocusOrigin::Replace(fallback()),
        Some(w) => TrayFocusOrigin::Replace(Some(w.hwnd)),
        None => TrayFocusOrigin::Replace(None),
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn return_window(windows: impl IntoIterator<Item = WindowFacts>) -> Option<isize> {
    windows
        .into_iter()
        .find(|w| {
            w.visible
                && !w.minimized
                && !w.cloaked
                && !w.topmost
                && !w.tool
                && !w.owned
                && !w.hud
                && !is_tray_shell_window(&w.class)
        })
        .map(|w| w.hwnd)
}

/// The four shell operations form the native I/O seam. Keeping registration
/// transitions here lets failure/restart/teardown run against the same logic
/// on headless hosts, without pretending that a fake proves Explorer behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShellOperation {
    Add,
    Version4,
    Modify,
    Delete,
}

pub(super) trait ShellIcon {
    fn call(&mut self, operation: ShellOperation) -> bool;
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Registration {
    pub registered: bool,
    attempted: bool,
    stopped: bool,
}

impl Registration {
    pub(super) fn apply(
        &mut self,
        restart: bool,
        changed: bool,
        shell: &mut impl ShellIcon,
    ) -> bool {
        if self.stopped {
            return false;
        }
        if restart || !self.attempted {
            self.attempted = true;
            self.registered = shell.call(ShellOperation::Add);
            if self.registered && !shell.call(ShellOperation::Version4) {
                shell.call(ShellOperation::Delete);
                self.registered = false;
            }
        } else if self.registered && changed {
            self.registered = shell.call(ShellOperation::Modify);
        }
        self.registered
    }

    pub(super) fn stop(&mut self, shell: &mut impl ShellIcon) {
        if !self.stopped {
            self.stopped = true;
            if self.attempted {
                shell.call(ShellOperation::Delete);
            }
            self.registered = false;
        }
    }
}

/// Console display power state from `GUID_CONSOLE_DISPLAY_STATE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DisplayState {
    Off,
    #[default]
    On,
    Dimmed,
}

/// Independent Windows away inputs: lock, WTS connection, remote session,
/// console display power state, and system suspend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AwayInputs {
    pub locked: bool,
    pub connected: bool,
    pub remote: bool,
    pub display: DisplayState,
    pub suspended: bool,
}

impl Default for AwayInputs {
    fn default() -> Self {
        Self {
            locked: false,
            connected: true,
            remote: false,
            display: DisplayState::On,
            suspended: false,
        }
    }
}

impl AwayInputs {
    /// Owner is away when locked, disconnected, suspended, or on the console
    /// with the console display off (dimmed counts as on; remote ignores it).
    pub(crate) fn away(self) -> bool {
        self.locked
            || !self.connected
            || (!self.remote && self.display == DisplayState::Off)
            || self.suspended
    }

    /// Legacy `session_locked` meaning: locked or disconnected.
    pub(crate) fn session_locked(self) -> bool {
        self.locked || !self.connected
    }

    pub(crate) fn status_json(self) -> serde_json::Value {
        serde_json::json!({
            "away": self.away(),
            "locked": self.locked,
            "remote": self.remote,
            "display": self.display,
        })
    }

    pub(crate) fn to_u8(self) -> u8 {
        u8::from(self.locked)
            | (u8::from(self.connected) << 1)
            | (u8::from(self.remote) << 2)
            | ((self.display as u8) << 3)
            | (u8::from(self.suspended) << 5)
    }

    pub(crate) fn from_u8(bits: u8) -> Self {
        let display = match (bits >> 3) & 0b11 {
            0 => DisplayState::Off,
            2 => DisplayState::Dimmed,
            _ => DisplayState::On,
        };
        Self {
            locked: (bits & 1) != 0,
            connected: (bits & (1 << 1)) != 0,
            remote: (bits & (1 << 2)) != 0,
            display,
            suspended: (bits & (1 << 5)) != 0,
        }
    }

    pub(crate) fn wts_event(&mut self, code: u32) -> bool {
        let before = self.away();
        match code {
            1 => (self.connected, self.remote) = (true, false),
            2 | 4 => self.connected = false,
            3 => (self.connected, self.remote) = (true, true),
            7 => self.locked = true,
            8 => self.locked = false,
            _ => {}
        }
        before != self.away()
    }

    pub(super) fn power_event(&mut self, event: super::displays::PowerEvent) -> bool {
        let before = self.away();
        match event {
            super::displays::PowerEvent::Suspend => self.suspended = true,
            super::displays::PowerEvent::Resume => self.suspended = false,
            super::displays::PowerEvent::ConsoleDisplay(state) => self.display = state,
        }
        before != self.away()
    }
}

/// Lock-free single source of truth for `AwayInputs` shared between the
/// watcher thread (WTS + power broadcasts) and the main thread (blur latch).
pub(crate) struct AtomicAwayInputs(std::sync::atomic::AtomicU8);

impl Default for AtomicAwayInputs {
    fn default() -> Self {
        Self::new(AwayInputs::default())
    }
}

impl AtomicAwayInputs {
    pub(crate) fn new(inputs: AwayInputs) -> Self {
        Self(std::sync::atomic::AtomicU8::new(inputs.to_u8()))
    }

    pub(crate) fn load(&self) -> AwayInputs {
        AwayInputs::from_u8(self.0.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(crate) fn store(&self, inputs: AwayInputs) {
        self.0
            .store(inputs.to_u8(), std::sync::atomic::Ordering::Release);
    }

    /// Atomically transform the stored inputs and report whether `away()` flipped.
    pub(crate) fn update(&self, mut f: impl FnMut(&mut AwayInputs)) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mut flipped = false;
        let _ = self.0.fetch_update(AcqRel, Acquire, |bits| {
            let before = AwayInputs::from_u8(bits);
            let mut after = before;
            f(&mut after);
            flipped = before.away() != after.away();
            Some(after.to_u8())
        });
        flipped
    }
}

/// Taskbar-aware state colors (>= 4.5:1 on both #EEEEEE light and #202020 dark
/// Windows taskbars, independent of the HUD theme).
const WAITING_ON_LIGHT: &str = "#005FB8";
const WAITING_ON_DARK: &str = "#7AB8FF";
const PAUSED_ON_LIGHT: &str = "#8F5300";
const PAUSED_ON_DARK: &str = "#F2C14E";
const HIDDEN_ON_LIGHT: &str = "#5C6470";
const HIDDEN_ON_DARK: &str = "#9AA4B4";

/// Only these resolved canonical tokens affect the tray. HUD scale, opacity,
/// font or unrelated token changes do not trigger another rasterization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GlyphColors {
    on_light: String,
    on_dark: String,
}

impl GlyphColors {
    pub(crate) fn from_tokens(tokens: &DesignTokenMap) -> Self {
        let color = |key: &str| tokens.get(key).expect("resolved canonical token").clone();
        Self {
            on_light: color("tray.glyph.on_light"),
            on_dark: color("tray.glyph.on_dark"),
        }
    }

    pub(crate) fn svg(&self, state: GlyphState, light_taskbar: bool) -> String {
        let (base, waiting, paused, hidden) = if light_taskbar {
            (
                &self.on_light,
                WAITING_ON_LIGHT,
                PAUSED_ON_LIGHT,
                HIDDEN_ON_LIGHT,
            )
        } else {
            (
                &self.on_dark,
                WAITING_ON_DARK,
                PAUSED_ON_DARK,
                HIDDEN_ON_DARK,
            )
        };
        let (glyph, cutout, mark) = match state {
            GlyphState::Normal => (base.as_str(), "", String::new()),
            GlyphState::Hidden => (
                hidden,
                r##"<path d="M4 20L20 4" stroke="#000" stroke-width="5.5" stroke-linecap="round"/>"##,
                format!(
                    r##"<path d="M4 20L20 4" stroke="{hidden}" stroke-width="2.5" stroke-linecap="round"/>"##
                ),
            ),
            GlyphState::Waiting => (
                base.as_str(),
                r##"<circle cx="19" cy="18" r="6" fill="#000"/>"##,
                format!(r##"<circle cx="19" cy="18" r="4" fill="{waiting}"/>"##),
            ),
            GlyphState::Paused => (
                base.as_str(),
                r##"<rect x="12" y="11" width="12" height="13" rx="2" fill="#000"/>"##,
                format!(r##"<path d="M14 13h3v9h-3zm5 0h3v9h-3z" fill="{paused}"/>"##),
            ),
        };
        include_str!("../../../../assets/tray.svg")
            .replace("{{glyph}}", glyph)
            .replace("{{cutout}}", cutout)
            .replace("{{mark}}", &mark)
    }
}

fn rasterize(svg: &str, size: u32) -> Result<resvg::tiny_skia::Pixmap, String> {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default())
        .map_err(|e| e.to_string())?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).ok_or("tray pixmap allocation")?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(
            size as f32 / tree.size().width(),
            size as f32 / tree.size().height(),
        ),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::status::HotkeyStatus;
    use tze_hud_scene::ZoneContent;

    #[test]
    fn tray_presentation_and_session_transitions() {
        use std::sync::Arc;
        use tze_hud_scene::clock::TestClock;
        use tze_hud_scene::{NotificationAction, NotificationPayload};

        let clock = Arc::new(TestClock::new(100));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        scene.register_zone(crate::windowed::test_support::make_test_zone("questions"));
        let callback = NotificationAction {
            label: "Answer".into(),
            callback_id: Some("answer".into()),
            ..Default::default()
        };
        let link = NotificationAction {
            label: "Open link".into(),
            url: Some("https://example.com".into()),
            ..Default::default()
        };
        for actions in [
            vec![callback.clone(), callback.clone()],
            vec![callback],
            vec![link],
        ] {
            let n = NotificationPayload {
                text: "A question".into(),
                actions,
                ..Default::default()
            };
            scene
                .publish_to_zone(
                    "questions",
                    ZoneContent::Notification(n),
                    "agent",
                    None,
                    Some(200_000),
                    None,
                )
                .unwrap();
        }
        assert_eq!(
            question_count(&scene),
            2,
            "count cards, not buttons or links"
        );
        let answered = scene.zone_registry.active_publishes["questions"][0].publication_id;
        scene
            .overlay
            .notification_choices
            .insert(answered, "answer".into());
        assert_eq!(question_count(&scene), 1, "chosen feedback is not waiting");
        clock.set(200);
        assert_eq!(
            question_count(&scene),
            0,
            "expiry precedes physical reaping"
        );

        let mut input = Inputs::default();
        let idle = Presentation::from(&input);
        assert_eq!(
            (idle.glyph, idle.tooltip.as_str()),
            (GlyphState::Normal, "No questions\nNo agents")
        );
        input.visible_questions = 1;
        input.held_questions = 1;
        input.agents = vec!["connected".into(), "showing".into()];
        let view = Presentation::from(&input);
        assert_eq!(
            (view.glyph, view.tooltip.as_str()),
            (
                GlyphState::Waiting,
                "2 questions waiting · click to answer\nconnected, showing"
            )
        );
        input.hidden = SurfaceClasses::ALL;
        assert_eq!(
            (
                Presentation::from(&input).glyph,
                Presentation::from(&input).all_hidden
            ),
            (GlyphState::Hidden, true)
        );
        input.paused = true;
        input.agents = vec!["🦀".repeat(100)];
        let view = Presentation::from(&input);
        let units: Vec<_> = view.tooltip.encode_utf16().collect();
        assert!(
            view.glyph == GlyphState::Paused
                && view.tooltip.starts_with("Paused\n")
                && view.tooltip.ends_with('…')
                && units.len() <= 127
                && String::from_utf16(&units).is_ok()
        );

        struct Shell {
            calls: Vec<ShellOperation>,
            succeeds: bool,
        }
        impl ShellIcon for Shell {
            fn call(&mut self, op: ShellOperation) -> bool {
                self.calls.push(op);
                self.succeeds
            }
        }
        use ShellOperation::{Add, Delete, Modify, Version4};
        let mut shell = Shell {
            calls: Vec::new(),
            succeeds: true,
        };
        let mut reg = Registration::default();
        assert!(reg.apply(false, false, &mut shell) && reg.apply(false, false, &mut shell));
        assert_eq!(
            shell.calls,
            [Add, Version4],
            "one icon, VERSION_4, no idle shell work"
        );
        assert!(reg.apply(false, true, &mut shell) && shell.calls.last() == Some(&Modify));
        shell.succeeds = false;
        assert!(!reg.apply(true, false, &mut shell));
        let failed = shell.calls.len();
        shell.succeeds = true;
        assert!(!reg.apply(false, true, &mut shell) && shell.calls.len() == failed);
        assert!(reg.apply(true, false, &mut shell));
        assert_eq!(&shell.calls[shell.calls.len() - 2..], &[Add, Version4]);
        reg.stop(&mut shell);
        let stopped = shell.calls.len();
        reg.stop(&mut shell);
        assert!(
            !reg.apply(true, true, &mut shell)
                && shell.calls.last() == Some(&Delete)
                && shell.calls.len() == stopped
        );

        let mut session = AwayInputs::default();
        for (code, held) in [
            (7, true),
            (2, true),
            (8, true),
            (1, false),
            (4, true),
            (3, false),
        ] {
            session.wts_event(code);
            assert_eq!(session.session_locked(), held, "WTS code {code}");
        }
        assert!(!session.wts_event(99));
        for entry in menu_items(&view, false, |_| HotkeyStatus::NotApplicable) {
            if let MenuEntry::Item(command, _) = entry {
                let id = u32::try_from(command.menu_id()).unwrap();
                assert!(id != 0 && TrayCommand::from_menu_id(id) == Some(command));
            }
        }
        assert_eq!(
            (
                TrayCommand::from_menu_id(0),
                TrayCommand::from_menu_id(9),
                TrayCommand::TogglePanel.menu_id()
            ),
            (None, None, 0)
        );
    }

    /// A click answers only a shown question with agents
    /// running; the tooltip says so within the shell's limit.
    #[test]
    fn tray_click_answers_only_a_shown_question_with_agents_running() {
        let question = Inputs {
            visible_questions: 2,
            agents: vec!["ops".into()],
            ..Default::default()
        };
        let view = Presentation::from(&question);
        assert_eq!(view.click, TrayClick::Answer);
        assert_eq!(view.tooltip, "2 questions waiting · click to answer\nops");
        assert_eq!(
            serde_json::to_value(view.click).unwrap(),
            serde_json::json!("answer")
        );
        let cases = [
            ("no question", Inputs::default()),
            (
                "paused",
                Inputs {
                    paused: true,
                    ..question.clone()
                },
            ),
            (
                "zones hidden, question still counted",
                Inputs {
                    hidden: SurfaceClasses {
                        zones: true,
                        ..Default::default()
                    },
                    ..question.clone()
                },
            ),
            (
                "only a lock-held question",
                Inputs {
                    visible_questions: 0,
                    held_questions: 1,
                    ..question.clone()
                },
            ),
        ];
        for (case, input) in cases {
            let view = Presentation::from(&input);
            assert_eq!(view.click, TrayClick::Panel, "{case}");
            assert!(!view.tooltip.contains("click to answer"), "{case}");
            assert_eq!(
                serde_json::to_value(view.click).unwrap(),
                serde_json::json!("panel")
            );
        }
        let sc = |portals, zones, widgets| SurfaceClasses {
            portals,
            zones,
            widgets,
            ..Default::default()
        };
        for (hidden, base, click, want) in [
            (
                sc(true, false, true),
                question.clone(),
                TrayClick::Answer,
                "Portals and widgets hidden · 2 questions waiting · click to answer\nops",
            ),
            (
                sc(false, false, true),
                Inputs::default(),
                TrayClick::Panel,
                "Widgets hidden\nNo agents",
            ),
            (
                sc(false, true, false),
                question.clone(),
                TrayClick::Panel,
                "Zones hidden · 2 questions waiting\nops",
            ),
        ] {
            let v = Presentation::from(&Inputs { hidden, ..base });
            assert_eq!(
                (v.glyph, v.click, v.tooltip.as_str()),
                (GlyphState::Hidden, click, want)
            );
        }

        // The suffix counts toward the 127-unit limit; names give way.
        let long = Inputs {
            visible_questions: 12,
            dev_lag: true,
            agents: vec!["🦀".repeat(100)],
            ..Default::default()
        };
        let view = Presentation::from(&long);
        assert_eq!(view.click, TrayClick::Answer);
        assert_eq!(view.glyph, GlyphState::Waiting);
        let units: Vec<_> = view.tooltip.encode_utf16().collect();
        assert!(units.len() <= 127, "{} units", units.len());
        assert!(String::from_utf16(&units).is_ok());
        assert!(
            view.tooltip
                .starts_with("12 questions waiting · click to answer\nDev update available · 🦀")
        );
        assert!(view.tooltip.ends_with('…'));
        // Nothing changes, nothing differs: the bridge posts no refresh.
        assert_eq!(Presentation::from(&long), view);
    }

    /// Each item shows its registered chord after a tab.
    #[test]
    fn tray_menu_labels_show_registered_chords() {
        use tze_hud_scene::config::ChordRole;
        let defaults = |role: ChordRole| HotkeyStatus::Registered {
            chord: match role {
                ChordRole::Pause => "Ctrl+Shift+F12",
                ChordRole::Panel => "Ctrl+Shift+F11",
                ChordRole::Pairing => "Ctrl+Shift+F10",
                ChordRole::Answer => "Ctrl+Shift+F9",
                ChordRole::Hide => "Ctrl+Shift+F8",
            }
            .into(),
        };
        use MenuEntry::{Item as E, Separator as Sep};
        let labels = |input: &Inputs, open: bool, hk: &dyn Fn(ChordRole) -> HotkeyStatus| {
            menu_items(&Presentation::from(input), open, hk)
        };
        let item = |cmd, s: &str| E(cmd, s.into());
        let idle = Inputs::default();
        assert_eq!(
            labels(&idle, false, &defaults),
            [
                item(TrayCommand::OpenPanel, "&Open panel\tCtrl+Shift+F11"),
                item(TrayCommand::Pause, "&Pause agents\tCtrl+Shift+F12"),
                item(TrayCommand::HideAll, "&Hide all\tCtrl+Shift+F8"),
                Sep,
                item(TrayCommand::Quit, "&Quit"),
            ]
        );
        assert_eq!(
            labels(&idle, true, &defaults)[0],
            item(TrayCommand::ClosePanel, "&Close panel\tCtrl+Shift+F11")
        );
        let icon = Some((1800, 1040, 1824, 1080));
        assert_eq!(
            (
                menu_anchor((1810, 1060), icon),
                menu_anchor((400, 300), icon),
                menu_anchor((400, 300), None)
            ),
            ((1810, 1060), (1812, 1060), (400, 300))
        );
        let question = Inputs {
            visible_questions: 1,
            ..Default::default()
        };
        let items = labels(&question, false, &defaults);
        assert_eq!(
            items[0],
            item(
                TrayCommand::AnswerNext,
                "&Answer next question\tCtrl+Shift+F9"
            )
        );
        assert_eq!(items.len(), 6);
        let flipped = Inputs {
            paused: true,
            hidden: SurfaceClasses::ALL,
            ..Default::default()
        };
        assert_eq!(
            labels(&flipped, false, &defaults)[1..3],
            [
                item(TrayCommand::Resume, "&Resume agents\tCtrl+Shift+F12"),
                item(TrayCommand::ShowAll, "&Show all\tCtrl+Shift+F8")
            ]
        );
        let rebound = |role| match role {
            ChordRole::Answer => HotkeyStatus::Registered {
                chord: "Ctrl+Alt+F7".into(),
            },
            role => defaults(role),
        };
        assert_eq!(
            labels(&question, false, &rebound)[0],
            item(
                TrayCommand::AnswerNext,
                "&Answer next question\tCtrl+Alt+F7"
            )
        );
        let unregistered = |role| match role {
            ChordRole::Answer => HotkeyStatus::Pending {
                chord: "Ctrl+Shift+F9".into(),
            },
            ChordRole::Pause => HotkeyStatus::Failed {
                chord: "Ctrl+Shift+F12".into(),
                reason: "in use".into(),
            },
            ChordRole::Hide => HotkeyStatus::NotApplicable,
            role => defaults(role),
        };
        let bare: Vec<_> = labels(&question, false, &unregistered)
            .into_iter()
            .map(|e| match e {
                Sep => "---".into(),
                E(_, l) => l,
            })
            .collect();
        assert_eq!(
            bare,
            [
                "&Answer next question",
                "&Open panel\tCtrl+Shift+F11",
                "&Pause agents",
                "&Hide all",
                "---",
                "&Quit"
            ]
        );
        for open in [false, true] {
            let list = labels(&question, open, &defaults);
            let cmds: Vec<_> = list
                .iter()
                .filter_map(|e| match e {
                    E(_, l) => Some(l.as_str()),
                    Sep => None,
                })
                .collect();
            let mnemonics: std::collections::BTreeSet<_> = cmds
                .iter()
                .map(|l| {
                    l.split_once('\t')
                        .unwrap_or((l, ""))
                        .0
                        .split_once('&')
                        .unwrap()
                        .1
                        .chars()
                        .next()
                        .unwrap()
                })
                .collect();
            assert_eq!(mnemonics.len(), cmds.len());
        }
    }

    /// The window-order pick, one exclusion each.
    #[test]
    fn tray_visit_returns_to_the_first_application_window() {
        let app = |hwnd| WindowFacts {
            hwnd,
            visible: true,
            class: "Notepad".into(),
            ..Default::default()
        };
        assert_eq!(return_window([app(1), app(2)]), Some(1), "top of z-order");
        type Exclude = (&'static str, fn(&mut WindowFacts));
        let exclusions: [Exclude; 7] = [
            ("hidden", |w| w.visible = false),
            ("minimised", |w| w.minimized = true),
            ("cloaked", |w| w.cloaked = true),
            ("topmost", |w| w.topmost = true),
            ("tool window", |w| w.tool = true),
            ("owned", |w| w.owned = true),
            ("HUD process", |w| w.hud = true),
        ];
        for (case, exclude) in exclusions {
            let mut first = app(1);
            exclude(&mut first);
            assert_eq!(return_window([first.clone(), app(2)]), Some(2), "{case}");
            assert_eq!(return_window([first]), None, "{case}: nothing raised");
        }
        for class in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "NotifyIconOverflowWindow",
            "TopLevelWindowForOverflowXamlIsland",
            "Progman",
            "WorkerW",
        ] {
            let first = WindowFacts {
                class: class.into(),
                ..app(1)
            };
            assert_eq!(return_window([first.clone(), app(2)]), Some(2), "{class}");
            assert_eq!(return_window([first]), None, "{class}: nothing raised");
        }
        assert_eq!(return_window([]), None);

        let modal = WindowFacts {
            topmost: true,
            tool: true,
            owned: true,
            ..app(1)
        };
        assert_eq!(
            tray_focus_origin(Some(modal), || panic!("foreground was available")),
            TrayFocusOrigin::Replace(Some(1))
        );
        for class in [
            "Shell_SecondaryTrayWnd",
            "NotifyIconOverflowWindow",
            "TopLevelWindowForOverflowXamlIsland",
        ] {
            let shell = WindowFacts {
                class: class.into(),
                ..app(1)
            };
            assert_eq!(
                tray_focus_origin(Some(shell), || return_window([app(2)])),
                TrayFocusOrigin::Replace(Some(2)),
                "{class}"
            );
        }
        let hud = WindowFacts {
            hud: true,
            ..app(3)
        };
        assert_eq!(
            tray_focus_origin(Some(hud), || panic!("preserve the existing HUD origin")),
            TrayFocusOrigin::Preserve
        );
        assert_eq!(
            tray_focus_origin(None, || panic!("no known shell foreground")),
            TrayFocusOrigin::Replace(None)
        );
    }

    #[test]
    fn tray_svg_uses_taskbar_contrast_and_semantic_state_tokens() {
        let tokens =
            tze_hud_config::tokens::resolve_tokens(&DesignTokenMap::new(), &DesignTokenMap::new());
        let colors = GlyphColors::from_tokens(&tokens);
        let ch = |hex: &str, i| {
            let s = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        let contrast = |fg: &str, bg: &str| {
            let lum = |h: &str| {
                0.2126 * ch(&h[1..], 0) + 0.7152 * ch(&h[1..], 2) + 0.0722 * ch(&h[1..], 4)
            };
            let (a, b) = (lum(fg), lum(bg));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for (light, bg) in [(true, "#EEEEEE"), (false, "#202020")] {
            let expected = if light {
                [
                    (
                        GlyphState::Normal,
                        tokens["tray.glyph.on_light"].as_str(),
                        3.0,
                    ),
                    (GlyphState::Hidden, HIDDEN_ON_LIGHT, 3.0),
                    (GlyphState::Waiting, WAITING_ON_LIGHT, 4.5),
                    (GlyphState::Paused, PAUSED_ON_LIGHT, 4.5),
                ]
            } else {
                [
                    (
                        GlyphState::Normal,
                        tokens["tray.glyph.on_dark"].as_str(),
                        3.0,
                    ),
                    (GlyphState::Hidden, HIDDEN_ON_DARK, 3.0),
                    (GlyphState::Waiting, WAITING_ON_DARK, 4.5),
                    (GlyphState::Paused, PAUSED_ON_DARK, 4.5),
                ]
            };
            let normal16 = rasterize(&colors.svg(GlyphState::Normal, light), 16).unwrap();
            let normal_alpha: Vec<u8> = normal16.pixels().iter().map(|p| p.alpha()).collect();
            for (state, hex, min_cr) in expected {
                let svg = colors.svg(state, light);
                assert!(
                    svg.contains(hex) && !svg.contains("{{") && contrast(hex, bg) >= min_cr,
                    "{state:?} {hex} on {bg}"
                );
                let px16 = rasterize(&svg, 16).unwrap();
                let alpha: Vec<u8> = px16.pixels().iter().map(|p| p.alpha()).collect();
                assert!(alpha.iter().any(|&a| a > 0));
                if state != GlyphState::Normal {
                    assert!(
                        px16.data() != normal16.data() && alpha != normal_alpha,
                        "{state:?}"
                    );
                    if state != GlyphState::Hidden {
                        assert!(
                            normal_alpha
                                .iter()
                                .zip(&alpha)
                                .any(|(&b, &a)| b > 200 && a < 64),
                            "{state:?}"
                        );
                    }
                }
            }
        }
    }

    /// R12.4 S12-S16, S19: pure `away()` truth table, bit-packed round-trip,
    /// `/admin/status` `owner_away` JSON shape, and overlapping-cause transitions.
    #[test]
    fn owner_away_truth_table_and_overlapping_causes() {
        use super::super::displays::PowerEvent;

        for locked in [false, true] {
            for connected in [false, true] {
                for remote in [false, true] {
                    for display in [DisplayState::Off, DisplayState::On, DisplayState::Dimmed] {
                        for suspended in [false, true] {
                            let inputs = AwayInputs {
                                locked,
                                connected,
                                remote,
                                display,
                                suspended,
                            };
                            assert_eq!(AwayInputs::from_u8(inputs.to_u8()), inputs);
                            let expected = locked
                                || !connected
                                || (!remote && display == DisplayState::Off)
                                || suspended;
                            assert_eq!(inputs.away(), expected, "{inputs:?}");
                            assert_eq!(inputs.session_locked(), locked || !connected, "{inputs:?}");
                        }
                    }
                }
            }
        }

        let state_check = |s: &AwayInputs, away, locked, disp| {
            assert_eq!(
                (
                    s.away(),
                    s.session_locked(),
                    s.status_json()["display"].clone()
                ),
                (away, locked, serde_json::json!(disp))
            );
        };
        let default = AwayInputs::default();
        assert_eq!(
            default.status_json(),
            serde_json::json!({"away": false, "locked": false, "remote": false, "display": "on"})
        );
        let mut s = default;
        assert!(!s.power_event(PowerEvent::ConsoleDisplay(DisplayState::Dimmed)));
        state_check(&s, false, false, "dimmed");
        assert!(s.power_event(PowerEvent::ConsoleDisplay(DisplayState::Off)));
        state_check(&s, true, false, "off");
        assert!(s.wts_event(3)); // WTS_REMOTE_CONNECT ignores console display off
        assert_eq!(
            s.status_json(),
            serde_json::json!({"away": false, "locked": false, "remote": true, "display": "off"})
        );
        assert!(s.wts_event(4)); // REMOTE_DISCONNECT
        state_check(&s, true, true, "off");
        assert!(!s.wts_event(1)); // CONSOLE_CONNECT while display off
        state_check(&s, true, false, "off");
        assert!(s.power_event(PowerEvent::ConsoleDisplay(DisplayState::On)) && !s.away());
        assert!(s.power_event(PowerEvent::Suspend) && s.away());
        assert!(s.power_event(PowerEvent::Resume) && !s.away());
        assert!(
            s.power_event(PowerEvent::Suspend)
                && !s.wts_event(7)
                && !s.power_event(PowerEvent::Resume)
                && s.away()
        );
        assert!(s.wts_event(8) && !s.away());
        assert!(s.power_event(PowerEvent::ConsoleDisplay(DisplayState::Off)) && !s.wts_event(7));
        assert!(!s.power_event(PowerEvent::ConsoleDisplay(DisplayState::On)) && s.away());
        assert!(s.wts_event(8) && !s.away());

        let atomic = AtomicAwayInputs::default();
        assert!(atomic.update(|i| (i.locked, i.connected) = (true, true)) && atomic.load().away());
        for d in [DisplayState::Dimmed, DisplayState::Off, DisplayState::On] {
            assert!(
                !atomic.update(|i| {
                    i.power_event(PowerEvent::ConsoleDisplay(d));
                }) && atomic.load().locked
                    && atomic.load().away()
            );
        }
        assert!(
            !atomic.update(|i| {
                i.wts_event(7);
            }) && atomic.update(|i| {
                i.wts_event(8);
            }) && !atomic.load().away()
        );
        atomic.store(AwayInputs::default());
        assert_eq!(atomic.load(), AwayInputs::default());
    }

    /// R12.4 S7, S10-S16, S18: WTS and power events drive `AwayInputs` and the
    /// scene's away-aware answer windows (parameterised over cause) via TestClock.
    #[test]
    fn wts_six_codes_drive_session_lock_and_scene_answer_window() {
        use super::super::displays::PowerEvent::{ConsoleDisplay, Resume, Suspend};
        use std::sync::Arc;
        use tze_hud_scene::{Clock, NotificationAction, NotificationPayload, clock::TestClock};

        let mut session = AwayInputs::default();
        for (code, flip, away) in [
            (7, true, true),
            (2, false, true),
            (8, false, true),
            (1, true, false),
            (2, true, true),
            (7, false, true),
            (1, false, true),
            (8, true, false),
            (4, true, true),
            (3, true, false),
        ] {
            assert_eq!((session.wts_event(code), session.away()), (flip, away));
        }

        #[derive(Clone, Copy)]
        enum Cause {
            ConsoleDisconnect,
            DisplayOff,
            SuspendUnlocked,
            SuspendSignInOnWake,
            OverlapDisplayOffAndLock,
        }
        let publish_q = |scene: &mut SceneGraph, lease, text: &str, exp_us, aw| {
            let n = NotificationPayload {
                text: text.into(),
                actions: vec![NotificationAction {
                    label: "OK".into(),
                    callback_id: Some("ok".into()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            scene
                .publish_notification_until_with_id(
                    "notification-area",
                    ZoneContent::Notification(n),
                    "agent",
                    lease,
                    None,
                    Some(exp_us),
                    tze_hud_scene::SceneId::new(),
                    aw,
                )
                .unwrap();
        };
        for (cause, label, away_ms) in [
            (
                Cause::ConsoleDisconnect,
                "S7 console disconnect",
                600_000u64,
            ),
            (
                Cause::DisplayOff,
                "S10/S11/S18 display off 30 min",
                1_800_000,
            ),
            (
                Cause::SuspendUnlocked,
                "S15 suspend 8 h unlocked",
                28_800_000,
            ),
            (
                Cause::SuspendSignInOnWake,
                "S15 suspend 8 h sign-in",
                28_800_000,
            ),
            (
                Cause::OverlapDisplayOffAndLock,
                "S16 overlap display off + lock",
                1_800_000,
            ),
        ] {
            let mut away = AwayInputs::default();
            let clock = Arc::new(TestClock::new(1_000));
            let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
            scene.register_zone(crate::windowed::test_support::make_test_zone(
                "notification-area",
            ));
            let lease = scene.grant_lease("agent", 86_400_000);
            publish_q(
                &mut scene,
                lease,
                "visible",
                clock.now_us() + 60_000_000,
                true,
            );
            publish_q(
                &mut scene,
                lease,
                "explicit-8s",
                clock.now_us() + 48_000_000,
                false,
            );
            clock.advance(40_000);

            match cause {
                Cause::ConsoleDisconnect => assert!(away.wts_event(2)),
                Cause::DisplayOff => assert!(away.power_event(ConsoleDisplay(DisplayState::Off))),
                Cause::SuspendUnlocked => assert!(away.power_event(Suspend)),
                Cause::SuspendSignInOnWake => {
                    assert!(away.power_event(Suspend) && !away.wts_event(7))
                }
                Cause::OverlapDisplayOffAndLock => {
                    assert!(
                        away.power_event(ConsoleDisplay(DisplayState::Off)) && !away.wts_event(7)
                    );
                }
            }
            assert!(scene.set_owner_away(away.away()), "{label}");

            publish_q(
                &mut scene,
                lease,
                "during-away",
                clock.now_us() + 60_000_000,
                true,
            );
            assert_eq!(
                scene
                    .zone_registry
                    .active_for_zone("notification-area")
                    .len(),
                2,
                "{label}"
            );
            assert_eq!(scene.away_held_question_count(), 1, "{label}");

            clock.advance(away_ms);
            assert_eq!(scene.drain_expired_zone_publications(), 1, "{label}");
            assert!(scene.apply_due_publications().is_empty(), "{label}");

            match cause {
                Cause::SuspendSignInOnWake | Cause::OverlapDisplayOffAndLock => {
                    let ev = if matches!(cause, Cause::SuspendSignInOnWake) {
                        Resume
                    } else {
                        ConsoleDisplay(DisplayState::On)
                    };
                    assert!(
                        !away.power_event(ev)
                            && !scene.set_owner_away(away.away())
                            && scene.apply_due_publications().is_empty()
                            && scene.drain_expired_zone_publications() == 0
                            && away.wts_event(8)
                    );
                }
                Cause::ConsoleDisconnect => assert!(away.wts_event(1)),
                Cause::DisplayOff => assert!(away.power_event(ConsoleDisplay(DisplayState::On))),
                Cause::SuspendUnlocked => assert!(away.power_event(Resume)),
            }

            assert!(scene.set_owner_away(away.away()), "{label}");
            let return_us = clock.now_us();
            let due = scene.apply_due_publications();
            let active = scene.zone_registry.active_for_zone("notification-area");
            assert!(
                due.len() == 1
                    && due[0].result.is_ok()
                    && scene.away_held_question_count() == 0
                    && active.len() == 2
                    && active[0].expires_at_wall_us == Some(return_us + 20_000_000)
                    && active[1].expires_at_wall_us == Some(return_us + 60_000_000),
                "{label}"
            );
        }
    }
}
