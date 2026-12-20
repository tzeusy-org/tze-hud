//! HUD control panel (T11): one scrollable pane of glass for every
//! HUD setting, opened by a global chord.
//!
//! ## Shape
//!
//! - **Sections** ([`Section`], `sections/`) read live facts into [`Row`]s and
//!   apply [`Edit`]s. They are the only place that knows what a setting means.
//! - **The core** (`state.rs`) is pure: the chord state machine, the view model,
//!   search, focus, confirmation and keyboard/pointer handling.
//! - **The task** (this file) owns the open state on the network runtime. It
//!   receives [`PanelEvent`]s (chords from the hotkey thread; keys, text,
//!   clicks and wheel from the winit loop), runs the resulting edits, rebuilds
//!   the model from the sections, and publishes it through the
//!   [`ControlPanelHandle`]. A chord therefore never waits on the winit loop or
//!   an agent (docs/invariants.md §3).
//! - **The compositor** lays the model out from theme tokens and draws it in the
//!   final chrome pass; the geometry it drew comes back through the handle for
//!   pointer hits and scrolling.
//!
//! The panel lives outside the scene graph like the system card: no agent API
//! can observe it, and `/admin/screenshot` leaves it out.
//!
//! ## Extending
//!
//! - A new setting: add a [`Row`] to the section that owns the area and handle
//!   its [`Edit`] in that section's `apply`. Search, keyboard, pointer, focus,
//!   confirmation and error display come for free.
//! - A new area: implement [`Section`] and add it to [`default_sections`].
//! - Data-driven rows (one per theme, widget, agent...) are built in `rows`
//!   from the registry that owns them, so adding a theme or widget adds its
//!   row with no panel change.
//! - A quick tile: add the row id to `state::QUICK_ACTIONS`.
//!
//! Cost: nothing runs while the panel is closed except the chord wait; while
//! open and idle nothing redraws (the model is republished only when it
//! changes).

pub(crate) mod agents;
pub(crate) mod chords;
pub(crate) mod connect;
mod displays;
mod pause;
pub(crate) mod row;
pub(crate) mod runtime;
mod search;
mod sections;
mod state;

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::mpsc;
use tze_hud_compositor::{ControlPanelGeometry, ControlPanelModel, PanelHitTarget, PanelNotice};
use tze_hud_scene::config::{ChordRole, HudChords};
use tze_hud_scene::render_wake::RenderWakeNotifier;

pub(crate) use agents::AgentControl;
pub(crate) use connect::ConnectControl;
pub(crate) use displays::MonitorChoice;
pub(crate) use pause::PauseControl;
pub(crate) use row::Section;
pub(crate) use runtime::RuntimeControl;
#[cfg(test)]
pub(crate) use sections::InputSection;
#[cfg(any(target_os = "windows", test))]
pub(crate) use sections::hidden_names;
pub(crate) use state::PanelKey;

use crate::threads::ShutdownToken;
use row::{Edit, Row};
use state::{Effect, Nav, Open, PanelChange, SectionRows, ViewContext};

/// Input to the panel task.
#[cfg(any(target_os = "windows", test, feature = "test-harness"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayCommand {
    TogglePanel,
    /// Focus the newest question as the answer chord does; with none left,
    /// open the panel.
    AnswerNext,
    OpenPanel,
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    ClosePanel,
    Pause,
    Resume,
    HideAll,
    ShowAll,
    Quit,
}

/// Runs the answer chord's main-thread handoff for a tray visit.
#[cfg(any(target_os = "windows", test, feature = "test-harness"))]
pub(crate) type AnswerHook = Arc<dyn Fn(TrayVisit) + Send + Sync>;

/// Captured before the tray's native menu takes the foreground.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrayVisit {
    pub display: Option<String>,
    pub origin: TrayFocusOrigin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TrayFocusOrigin {
    /// The tray was invoked during an existing HUD focus visit.
    #[default]
    Preserve,
    /// The pre-tray external window, if available.
    #[cfg(any(target_os = "windows", test))]
    Replace(Option<isize>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PanelLocation {
    pub display: Option<String>,
    pub tray: Option<TrayVisit>,
}

#[cfg(any(target_os = "windows", test))]
impl TrayCommand {
    /// Menu ids name commands, not positions; 0 is "dismissed".
    const MENU: [Self; 8] = [
        Self::AnswerNext,
        Self::OpenPanel,
        Self::ClosePanel,
        Self::Pause,
        Self::Resume,
        Self::HideAll,
        Self::ShowAll,
        Self::Quit,
    ];

    pub(crate) fn menu_id(self) -> usize {
        Self::MENU
            .iter()
            .position(|c| *c == self)
            .map_or(0, |i| i + 1)
    }

    pub(crate) fn from_menu_id(id: u32) -> Option<Self> {
        Self::MENU.get((id as usize).checked_sub(1)?).copied()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PanelEvent {
    /// Native tray input is handled even while the panel is closed.
    #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
    Tray(TrayCommand, TrayVisit),
    /// A native global chord or main-thread answer handoff was requested.
    Chord(ChordRole),
    Key(PanelKey),
    /// Typed text (search).
    Text(String),
    /// Press and release on the same target.
    Click(PanelHitTarget),
    Hover(Option<PanelHitTarget>),
    /// Wheel, in px (> 0 scrolls down).
    Scroll(f32),
    /// The panel window gained (`true`) or lost keyboard focus.
    WindowFocus(bool),
    /// Re-read the sections (sent once a second while open, so facts that
    /// change outside the panel, like an agent connecting, show up).
    Refresh,
    /// The compositor laid out a row the panel asked to scroll into view.
    Geometry,
    /// A local clipboard operation finished without holding the input task.
    Clipboard {
        id: u64,
        result: Result<Option<String>, String>,
    },
    /// A slow edit finished (sent by the panel task itself).
    Applied {
        row: String,
        result: Result<(), String>,
    },
}

struct Shared {
    /// What the compositor draws (`None`: closed), with a version that changes
    /// on every publish.
    model: RwLock<PublishedModel>,
    /// The notice the compositor draws while the panel is closed, versioned
    /// like `model`.
    closed_notice: RwLock<(u64, Option<PanelNotice>)>,
    /// The model generation of the current opening, or zero when closed.
    visit: AtomicU64,
    /// The geometry the compositor last drew, scoped to the opening it used.
    geometry: RwLock<Option<PublishedGeometry>>,
    /// The panel waits for new geometry to scroll a row into view.
    wants_geometry: AtomicBool,
    events: mpsc::UnboundedSender<(Option<NonZeroU64>, PanelEvent)>,
    clipboard_sequence: AtomicU64,
    #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
    quit: RwLock<Option<crate::operator::handoff::Quit>>,
    #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
    answer: RwLock<Option<AnswerHook>>,
    render_wake: RenderWakeNotifier,
    /// Wakes the winit loop when new geometry arrives, so the overlay's
    /// click-through state follows the panel's drawn rect.
    main_wake: RenderWakeNotifier,
    #[cfg(test)]
    updates: tokio::sync::watch::Sender<test_progress::Updates>,
}

#[derive(Default)]
struct PublishedModel {
    generation: u64,
    model: Option<ControlPanelModel>,
    fields: std::collections::HashSet<String>,
    location: Option<PanelLocation>,
}

pub(crate) struct PanelFrameModel {
    pub visit: NonZeroU64,
    pub model: ControlPanelModel,
    pub display: Option<String>,
}

struct PublishedGeometry {
    visit: NonZeroU64,
    generation: u64,
    geometry: ControlPanelGeometry,
}

/// Cheap, cloneable access to the panel from every thread.
#[derive(Clone)]
pub(crate) struct ControlPanelHandle {
    shared: Arc<Shared>,
    pub(crate) displays: Option<displays::DisplayControl>,
}

fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

impl ControlPanelHandle {
    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn set_quit(&self, quit: crate::operator::handoff::Quit) {
        *write(&self.shared.quit) = Some(quit);
    }

    #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
    pub(crate) fn set_answer(&self, answer: AnswerHook) {
        *write(&self.shared.answer) = Some(answer);
    }

    /// Only actual fields/search take native focus on a pointer press.
    /// Disclosure rows also draw as Value, so use the core's control metadata.
    pub(crate) fn accepts_text(&self, visit: NonZeroU64, target: &PanelHitTarget) -> bool {
        use tze_hud_compositor::PanelPart;
        let guard = read(&self.shared.model);
        if self.open_visit() != Some(visit) {
            return false;
        }
        match target {
            PanelHitTarget::Search => true,
            PanelHitTarget::Row(id, PanelPart::Body) => guard.fields.contains(id),
            _ => false,
        }
    }

    /// Queue an event for the panel task; false once the task has stopped.
    pub(crate) fn send(&self, event: PanelEvent) -> bool {
        self.shared.events.send((None, event)).is_ok()
    }

    pub(crate) fn send_for_visit(&self, visit: NonZeroU64, event: PanelEvent) -> bool {
        self.shared.events.send((Some(visit), event)).is_ok()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open_visit().is_some()
    }

    pub(crate) fn open_visit(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.shared.visit.load(Ordering::Acquire))
    }

    /// For the compositor thread: the model when it changed since `seen`
    /// (updating `seen`), else `None`.
    pub(crate) fn model_if_changed(&self, seen: &mut u64) -> Option<Option<PanelFrameModel>> {
        let guard = read(&self.shared.model);
        if guard.generation == *seen {
            return None;
        }
        *seen = guard.generation;
        Some(
            guard
                .model
                .clone()
                .zip(self.open_visit())
                .map(|(model, visit)| {
                    let display = guard.location.as_ref().and_then(|l| l.display.clone());
                    PanelFrameModel {
                        visit,
                        model,
                        display,
                    }
                }),
        )
    }

    pub(crate) fn opening(&self) -> Option<(NonZeroU64, PanelLocation)> {
        let guard = read(&self.shared.model);
        self.open_visit().zip(guard.location.clone())
    }

    /// For the compositor thread: the closed-panel notice when it changed since
    /// `seen` (updating `seen`), else `None`.
    pub(crate) fn closed_notice_if_changed(&self, seen: &mut u64) -> Option<Option<PanelNotice>> {
        let guard = read(&self.shared.closed_notice);
        if guard.0 == *seen {
            return None;
        }
        *seen = guard.0;
        Some(guard.1.clone())
    }

    /// The closed-panel notice last published.
    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn current_closed_notice(&self) -> Option<PanelNotice> {
        read(&self.shared.closed_notice).1.clone()
    }

    fn publish_closed_notice(&self, notice: Option<PanelNotice>) {
        {
            let mut guard = write(&self.shared.closed_notice);
            if guard.1 == notice {
                return;
            }
            guard.0 += 1;
            guard.1 = notice;
        }
        self.shared.render_wake.notify();
    }

    /// Record the geometry drawn for this opening. The compositor can reuse
    /// the same layout on a new visit, but an older visit can no longer hit.
    pub(crate) fn set_geometry(
        &self,
        visit: NonZeroU64,
        generation: u64,
        geometry: impl FnOnce() -> ControlPanelGeometry,
    ) {
        let wants_geometry = {
            let mut current = write(&self.shared.geometry);
            if self.open_visit() != Some(visit)
                || current
                    .as_ref()
                    .is_some_and(|g| g.visit == visit && g.generation == generation)
            {
                return;
            }
            *current = Some(PublishedGeometry {
                visit,
                generation,
                geometry: geometry(),
            });
            self.shared.wants_geometry.swap(false, Ordering::AcqRel)
        };
        self.shared.main_wake.notify();
        if wants_geometry {
            self.send_for_visit(visit, PanelEvent::Geometry);
        }
    }

    fn with_geometry<T>(
        &self,
        visit: NonZeroU64,
        read_fn: impl FnOnce(&ControlPanelGeometry) -> T,
    ) -> Option<T> {
        let geometry = read(&self.shared.geometry);
        let geometry = geometry.as_ref().filter(|g| g.visit == visit)?;
        (self.open_visit() == Some(visit)).then(|| read_fn(&geometry.geometry))
    }

    fn geometry(&self) -> Option<ControlPanelGeometry> {
        self.with_geometry(self.open_visit()?, Clone::clone)
    }

    /// What this opening has at display-local `(x, y)`. Stale geometry and
    /// points outside the panel both pass through.
    pub(crate) fn hit_for_visit(
        &self,
        visit: NonZeroU64,
        x: f32,
        y: f32,
    ) -> Option<PanelHitTarget> {
        self.with_geometry(visit, |geometry| geometry.hit(x, y))
            .flatten()
    }

    #[cfg(test)]
    pub(crate) fn hit(&self, x: f32, y: f32) -> Option<PanelHitTarget> {
        self.hit_for_visit(self.open_visit()?, x, y)
    }

    /// The model last published (`None`: closed).
    #[cfg(any(test, feature = "test-harness"))]
    pub(crate) fn current_model(&self) -> Option<ControlPanelModel> {
        read(&self.shared.model).model.clone()
    }

    fn publish(
        &self,
        model: Option<ControlPanelModel>,
        nav: &Nav,
        location: Option<PanelLocation>,
    ) {
        let open = model.is_some();
        let fields = nav
            .rows
            .iter()
            .filter_map(|(id, control)| {
                matches!(control, row::Control::Field { .. }).then(|| id.clone())
            })
            .collect();
        {
            let mut guard = write(&self.shared.model);
            if guard.model == model && guard.fields == fields && guard.location == location {
                return;
            }
            guard.generation += 1;
            let first_model = open && guard.model.is_none();
            guard.model = model;
            guard.fields = fields;
            guard.location = location;
            if first_model {
                self.shared.visit.store(guard.generation, Ordering::Release);
            } else if !open {
                self.shared.visit.store(0, Ordering::Release);
            }
        }
        if !open {
            *write(&self.shared.geometry) = None;
        }
        self.shared.render_wake.notify();
    }
}

/// What the panel task needs besides its sections.
#[derive(Clone)]
pub(crate) struct ControlPanelDeps {
    pub clipboard: crate::clipboard::Clipboard,
    pub pause: PauseControl,
    /// The scene, for the visibility rows (its runtime-only overlay state).
    pub scene: Arc<tokio::sync::Mutex<tze_hud_scene::graph::SceneGraph>>,
    pub chords: chords::ChordControl,
    /// Shared with the question placer. A panel reads it once on opening.
    pub display_probe: Arc<dyn crate::question_placement::DisplayProbe>,
    pub display_layout: Arc<std::sync::Mutex<tze_hud_compositor::DisplayLayout>>,
    /// Shows the pairing card (`None` when the MCP port is disabled).
    pub pairing: Option<Arc<crate::pairing::Pairing>>,
    /// The Agents section's roster and actions (`None`: pause only).
    pub agents: Option<AgentControl>,
    /// Connect an agent (`None` when the MCP port is disabled).
    pub connect: Option<ConnectControl>,
    /// Launch settings, restart, update and the rest of Network,
    /// Diagnostics and System (`None`: those show only the version).
    pub runtime: Option<RuntimeControl>,
    /// Live theme, fonts and tokens (`None`: no Appearance or Advanced
    /// tokens cards).
    pub appearance: Option<Arc<crate::appearance::Appearance>>,
    /// Wakes the compositor (and the winit loop) after a publish.
    pub render_wake: RenderWakeNotifier,
    /// Wakes only the winit loop (new geometry changes pointer capture).
    pub main_wake: RenderWakeNotifier,
}

/// The sections every HUD shows, in display order.
pub(crate) fn default_sections(deps: &ControlPanelDeps) -> Vec<Box<dyn Section>> {
    let rt = &deps.runtime;
    let write_tokens = rt.as_ref().and_then(|r| r.write_tokens.clone());
    let mut sections: Vec<Box<dyn Section>> = vec![
        Box::new(sections::AgentsSection::new(
            deps.pause.clone(),
            deps.agents.clone(),
            deps.connect.is_some(),
            rt.clone(),
        )),
        Box::new(
            sections::VisibilitySection::new(Arc::clone(&deps.scene), deps.render_wake.clone())
                .with_capture(rt.clone()),
        ),
    ];
    if let Some(app) = &deps.appearance {
        sections.push(Box::new(sections::AppearanceSection::new(
            Arc::clone(app),
            write_tokens.clone(),
        )));
    }
    sections.extend::<[Box<dyn Section>; 2]>([
        Box::new(
            sections::LayoutSection::new(
                Arc::clone(&deps.scene),
                deps.render_wake.clone(),
                rt.as_ref().and_then(|r| r.write_widget.clone()),
                rt.as_ref().map(|r| r.displays.clone()),
                rt.as_ref().and_then(|r| r.write_display.clone()),
                deps.main_wake.clone(),
            )
            .with_runtime(rt.clone())
            .with_appearance(deps.appearance.clone()),
        ),
        Box::new(sections::InputSection::new(
            deps.chords.clone(),
            deps.pairing.is_some(),
            rt.as_ref()
                .filter(|r| r.config_path.is_some())
                .map(|r| r.write.clone()),
        )),
    ]);
    if let Some(rt) = rt {
        sections.push(Box::new(sections::NetworkSection::new(rt.clone())));
        sections.push(Box::new(sections::DiagnosticsSection::new(rt.clone())));
    }
    sections.push(Box::new(sections::SystemSection::new(rt.clone())));
    if let Some(app) = &deps.appearance {
        sections.push(Box::new(sections::TokensSection::new(
            Arc::clone(app),
            write_tokens,
        )));
    }
    sections
}

/// Start the panel task on `runtime` and return its handle.
///
/// The panel carries the human override, so a bug in one event handler (a
/// section's `rows` or `apply`, or the core) must not wedge it: each event
/// runs in its own task, and a panic closes the panel, resumes agents and
/// starts over from a fresh state. Events arrive at human speed, so a spawn
/// per event costs nothing that matters.
pub(crate) fn spawn_control_panel(
    runtime: &tokio::runtime::Handle,
    deps: ControlPanelDeps,
    sections: Vec<Box<dyn Section>>,
    shutdown: ShutdownToken,
) -> ControlPanelHandle {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = ControlPanelHandle {
        displays: deps
            .runtime
            .as_ref()
            .map(|runtime| runtime.displays.clone()),
        shared: Arc::new(Shared {
            model: RwLock::new(PublishedModel::default()),
            closed_notice: RwLock::new((0, None)),
            visit: AtomicU64::new(0),
            geometry: RwLock::new(None),
            wants_geometry: AtomicBool::new(false),
            events: tx,
            clipboard_sequence: AtomicU64::new(0),
            #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
            quit: RwLock::new(None),
            #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
            answer: RwLock::new(None),
            render_wake: deps.render_wake.clone(),
            main_wake: deps.main_wake.clone(),
            #[cfg(test)]
            updates: tokio::sync::watch::Sender::new(Default::default()),
        }),
    };
    let sections: Arc<[Box<dyn Section>]> = sections.into();
    let fresh = {
        let (handle, deps) = (handle.clone(), deps.clone());
        move || PanelTask {
            handle: handle.clone(),
            deps: deps.clone(),
            sections: Arc::clone(&sections),
            open: None,
            nav: Nav::default(),
            published: None,
            busy: std::collections::HashSet::new(),
            after_busy: std::collections::HashMap::new(),
            changes: std::collections::HashMap::new(),
            closed_failure: None,
            clipboard: None,
        }
    };
    let recover = handle.clone();
    let open = handle.clone();
    runtime.spawn(async move {
        let mut shutdown_rx = shutdown.subscribe();
        let mut task = Some(fresh());
        let mut refresh = tokio::time::interval(REFRESH_INTERVAL);
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = rx.recv() => {
                    let Some((visit, event)) = event else { break };
                    if visit.is_some() && visit != open.open_visit() {
                        continue;
                    }
                    let mut current = task.take().unwrap_or_else(&fresh);
                    let run = tokio::spawn(async move {
                        current.handle(event).await;
                        current
                    });
                    task = match run.await {
                        Ok(current) => Some(current),
                        // Runtime shutdown cancels the task: nothing to recover.
                        Err(error) if error.is_cancelled() => break,
                        Err(error) => {
                            tracing::error!(
                                %error,
                                "control panel: event handler failed; closing the panel and resuming agents"
                            );
                            recover.publish(None, &Nav::default(), None);
                            deps.pause.set(false).await;
                            None
                        }
                    };
                    // Even a no-op event can complete a test's round trip.
                    #[cfg(test)]
                    open.shared.updates.send_modify(|_| {});
                }
                // While open only: a closed panel costs nothing.
                _ = refresh.tick(), if open.is_open() => {
                    open.send(PanelEvent::Refresh);
                }
                _ = shutdown_rx.recv() => break,
            }
        }
    });
    handle
}

/// How often an open panel re-reads its sections. The model is republished
/// (and redrawn) only when something changed.
const REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// How long an edit may run before the panel stops waiting for it. A slower
/// one (an administrator prompt, an update download) finishes in the
/// background with its row marked busy, so keys, chords and Esc (which
/// resumes agents) never wait on it.
const APPLY_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

struct PanelTask {
    handle: ControlPanelHandle,
    deps: ControlPanelDeps,
    sections: Arc<[Box<dyn Section>]>,
    open: Option<Open>,
    nav: Nav,
    published: Option<ControlPanelModel>,
    /// Rows whose edit is still running in the background. Kept across
    /// close and reopen so a second edit cannot start beside the first.
    busy: std::collections::HashSet<String>,
    /// A previewing row's edits (more steps, keep, revert) sent while its
    /// last one still runs, in order: dropping one would leave an unsaved
    /// theme on screen or lose the one kept.
    after_busy: std::collections::HashMap<String, std::collections::VecDeque<Edit>>,
    /// Each running edit's (old, new) value, for its outcome's log line.
    changes: std::collections::HashMap<String, (String, String)>,
    /// A background edit that failed while the panel was closed, shown on
    /// its row when the panel next opens.
    closed_failure: Option<(String, String)>,
    /// At most one OS operation, retained across close/reopen until completion.
    clipboard: Option<PendingClipboard>,
}

struct PendingClipboard {
    id: u64,
    from: state::ClipSnapshot,
    copy: Option<(String, bool)>,
    cancelled: bool,
}

impl PendingClipboard {
    fn matches(&self, open: Option<&Open>) -> bool {
        !self.cancelled && open.is_some_and(|open| self.from.matches(open))
    }
}

impl PanelTask {
    fn handle_open(&mut self, event: PanelEvent) -> Vec<Effect> {
        let Some(open) = self.open.as_mut() else {
            return Vec::new();
        };
        let g = self.handle.geometry();
        match event {
            PanelEvent::Key(key) => state::on_key(open, &self.nav, key, g.as_ref()),
            PanelEvent::Text(text) => state::on_text(open, &self.nav, &text),
            PanelEvent::Click(target) => state::on_click(open, &self.nav, &target, g.as_ref()),
            PanelEvent::Hover(target) => {
                open.hover = target;
                Vec::new()
            }
            PanelEvent::Scroll(dy) => {
                state::on_scroll(open, dy, g.as_ref());
                Vec::new()
            }
            PanelEvent::WindowFocus(focused) => {
                open.focus_refused = !focused;
                Vec::new()
            }
            PanelEvent::Geometry => {
                if let Some(g) = g.filter(|_| open.reveal) {
                    state::reveal_focus(open, &g);
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    async fn handle(&mut self, event: PanelEvent) {
        let mut effects = Vec::new();
        match event {
            PanelEvent::Clipboard { id, result } => {
                self.finish_clipboard(id, result);
                #[cfg(test)]
                self.handle.shared.updates.send_modify(|u| u.clipboard += 1);
            }
            PanelEvent::Applied { row, result } => {
                self.busy.remove(&row);
                self.applied(&row, result);
                let next = self.after_busy.get_mut(&row).and_then(|q| q.pop_front());
                if self.after_busy.get(&row).is_some_and(|q| q.is_empty()) {
                    self.after_busy.remove(&row);
                }
                if let Some(edit) = next {
                    effects.push(Effect::Apply { row, edit });
                }
            }
            #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
            PanelEvent::Tray(command, visit) => self.on_tray(command, visit).await,
            PanelEvent::Chord(role) => self.on_chord(role, None).await,
            _ if self.open.is_none() => return,
            PanelEvent::Refresh => self.refresh().await,
            event => effects = self.handle_open(event),
        }
        for effect in effects {
            match effect {
                Effect::Close => self.close().await,
                Effect::Apply { row, edit } => self.apply(&row, edit).await,
                Effect::Copy { target, text, cut } => {
                    self.start_clipboard(target, Some((text, cut)))
                }
                Effect::Paste { target } => self.start_clipboard(target, None),
            }
        }
        if let Some(pending) = &mut self.clipboard
            && !pending.matches(self.open.as_ref())
        {
            pending.cancelled = true;
        }
        self.rebuild().await;
        // Focus left a previewing row (a key, a click, or a search moved
        // it): back to the saved option.
        if let Some(row) = self
            .open
            .as_mut()
            .and_then(|open| open.left_preview(&self.nav))
        {
            self.apply(&row, Edit::Revert).await;
            self.rebuild().await;
        }
        if self.open.as_ref().is_some_and(|open| open.reveal) {
            // Ask first, then look: geometry drawn in between still wakes us.
            let wants = &self.handle.shared.wants_geometry;
            wants.store(true, Ordering::Release);
            if let (Some(open), Some(g)) = (self.open.as_mut(), self.handle.geometry())
                && state::reveal_focus(open, &g)
            {
                wants.store(false, Ordering::Release);
                self.rebuild().await;
            }
        }
    }

    fn start_clipboard(&mut self, target: state::ClipTarget, copy: Option<(String, bool)>) {
        // Keep one in-flight job even after close/reopen. Repeated shortcuts
        // cannot accumulate blocking OS calls or delayed edits.
        if self.clipboard.is_some() {
            return;
        }
        let Some(from) = self
            .open
            .as_ref()
            .and_then(|open| state::ClipSnapshot::of(open, &target))
        else {
            return;
        };
        let Ok(previous) = self.handle.shared.clipboard_sequence.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |id| id.checked_add(1),
        ) else {
            return;
        };
        let id = previous + 1;
        let io = self.deps.clipboard.clone();
        let action = copy.clone();
        let handle = self.handle.clone();
        self.clipboard = Some(PendingClipboard {
            id,
            from,
            copy,
            cancelled: false,
        });
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || match action {
                Some((text, _)) => (io.write)(&text).map(|()| None),
                None => (io.read)(),
            })
            .await
            .unwrap_or_else(|_| Err("Clipboard operation failed".to_owned()));
            handle.send(PanelEvent::Clipboard { id, result });
        });
    }

    fn finish_clipboard(&mut self, id: u64, result: Result<Option<String>, String>) {
        if self
            .clipboard
            .as_ref()
            .is_none_or(|pending| pending.id != id)
        {
            return;
        }
        let pending = self.clipboard.take().expect("matching clipboard operation");
        if !pending.matches(self.open.as_ref()) {
            return;
        }
        let open = self.open.as_mut().expect("matching open field");
        let target = pending.from.target();
        match result {
            Ok(text) => match pending.copy {
                Some((text, cut)) => state::copied(open, &target, &text, cut),
                None => {
                    if let Some(text) = text {
                        state::on_paste(open, &self.nav, &target, &text);
                    }
                }
            },
            Err(error) => {
                tracing::warn!(?target, %error, "control panel: clipboard failed");
                state::clipboard_failed(open, &target, error);
            }
        }
    }

    #[cfg(any(target_os = "windows", test, feature = "test-harness"))]
    async fn on_tray(&mut self, command: TrayCommand, visit: TrayVisit) {
        match command {
            TrayCommand::TogglePanel => self.on_chord(ChordRole::Panel, Some(visit)).await,
            TrayCommand::AnswerNext => {
                let answer = read(&self.handle.shared.answer).clone();
                match answer {
                    Some(answer) => answer(visit),
                    None if self.open.is_none() => {
                        self.on_chord(ChordRole::Panel, Some(visit)).await
                    }
                    None => {}
                }
            }
            TrayCommand::OpenPanel => {
                if self.open.is_none() {
                    self.on_chord(ChordRole::Panel, Some(visit)).await;
                }
            }
            TrayCommand::ClosePanel => {
                if self.open.is_some() {
                    self.close().await;
                }
            }
            TrayCommand::Pause => {
                // Explicit intent: a concurrent chord must not invert a menu
                // choice made from an older snapshot.
                self.deps.pause.set(true).await;
                if self.open.is_none() {
                    self.begin_open(ChordRole::Pause, Some(visit)).await;
                }
            }
            TrayCommand::Resume => self.close().await,
            TrayCommand::HideAll | TrayCommand::ShowAll => {
                let hide = command == TrayCommand::HideAll;
                self.apply(sections::VisibilitySection::HIDE_ALL, Edit::Set(hide))
                    .await;
            }
            TrayCommand::Quit => {
                if let Some(quit) = read(&self.handle.shared.quit).clone() {
                    quit();
                }
            }
        }
    }

    async fn on_chord(&mut self, role: ChordRole, tray: Option<TrayVisit>) {
        if role == ChordRole::Hide {
            // Exactly the Hide all tile's edit: hide everything unless it all
            // is hidden, then show everything. Panel and pause stay as they are.
            self.toggle(sections::VisibilitySection::HIDE_ALL).await;
            return;
        }
        let paused = self.deps.pause.is_paused();
        let outcome = state::on_chord(self.open.as_ref().map(|o| o.opened_by), paused, role);
        tracing::info!(chord = role.config_key(), ?outcome, "control panel: chord");
        if let Some(pause) = outcome.pause {
            self.deps.pause.set(pause).await;
        }
        match outcome.panel {
            PanelChange::Open(by) => {
                self.begin_open(by, tray).await;
            }
            PanelChange::Close => self.end_preview().await,
            PanelChange::Keep => {}
        }
        if outcome.connect {
            self.open_connect();
        }
    }

    async fn begin_open(&mut self, by: ChordRole, tray: Option<TrayVisit>) {
        let sampled = match &tray {
            Some(visit) => visit.display.clone(),
            None => {
                crate::question_placement::active_panel_display(self.deps.display_probe.as_ref())
            }
        };
        let display = crate::question_placement::panel_display(
            &self
                .deps
                .display_layout
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            sampled,
        );
        let mut open = Open::new(by);
        open.location = PanelLocation { display, tray };
        open.error = self.closed_failure.take();
        self.open = Some(open);
        for section in self.sections.iter() {
            section.opened();
        }
        self.refresh().await;
    }

    /// Flip a toggle row the way pressing it does (`Set(!on)` from the row's
    /// current state), whether or not the panel is open.
    async fn toggle(&mut self, row: &str) {
        let section_id = row.split('.').next().unwrap_or_default();
        let Some(section) = self.sections.iter().find(|s| s.id() == section_id) else {
            tracing::warn!(row, "control panel: no section owns this row");
            return;
        };
        let current = section.rows().await.into_iter().find(|r| r.id == row);
        match current.map(|r| r.control) {
            Some(row::Control::Toggle(on)) => self.apply(row, Edit::Set(!on)).await,
            other => tracing::warn!(row, ?other, "control panel: not a toggle row"),
        }
    }

    /// Show Connect an agent with a fresh one-time code. Without the
    /// panel's Connect (no network runtime), the pairing card shows instead.
    fn open_connect(&mut self) {
        match (&self.deps.connect, self.open.as_mut()) {
            (Some(control), Some(open)) => {
                open.show_connect(control.open());
            }
            _ => {
                if let Some(pairing) = &self.deps.pairing {
                    pairing.open();
                }
            }
        }
    }

    /// Run a Connect row's action; `false` when `row` is not one.
    async fn apply_connect(&mut self, row: &str) -> bool {
        if row == connect::OPEN {
            self.open_connect();
            return true;
        }
        let Some(control) = self.deps.connect.clone() else {
            return false;
        };
        let Some(page) = self.open.as_mut().and_then(|o| o.connect.as_mut()) else {
            return false;
        };
        match row {
            connect::NAME | connect::COPY => control.copy(page).await,
            connect::NEW_CODE => control.new_code(page),
            _ => return false,
        }
        true
    }

    /// Close the panel; closing always resumes agents.
    async fn close(&mut self) {
        self.end_preview().await;
        self.deps.pause.set(false).await;
    }

    /// Forget the open panel, reverting a preview it was showing.
    async fn end_preview(&mut self) {
        if let Some(pending) = &mut self.clipboard {
            pending.cancelled = true;
        }
        if let Some(row) = self.open.take().and_then(|open| open.preview) {
            self.apply(&row, Edit::Revert).await;
        }
    }

    async fn apply(&mut self, row: &str, edit: Edit) {
        if edit == Edit::Activate && self.apply_connect(row).await {
            return;
        }
        let section_id = row.split('.').next().unwrap_or_default();
        let Some(index) = self.sections.iter().position(|s| s.id() == section_id) else {
            tracing::warn!(row, "control panel: no section owns this row");
            return;
        };
        if self.busy.contains(row) {
            if self.nav.previews.iter().any(|r| r == row) || edit == Edit::Revert {
                let queue = self.after_busy.entry(row.to_owned()).or_default();
                match (queue.back_mut(), edit) {
                    // Key repeat: one restyle for all the steps queued.
                    (Some(Edit::Preview(m)), Edit::Preview(n)) => *m += n,
                    // A revert makes previews still waiting moot.
                    (_, Edit::Revert) => {
                        while matches!(queue.back(), Some(Edit::Preview(_))) {
                            queue.pop_back();
                        }
                        queue.push_back(Edit::Revert);
                    }
                    (_, edit) => queue.push_back(edit),
                }
                return;
            }
            tracing::info!(
                row,
                "control panel: edit ignored; the last one is still running"
            );
            return;
        }
        let change = self
            .nav
            .control(row)
            .map(|control| (control.value_text(), control.edited_text(&edit)))
            .unwrap_or_default();
        tracing::debug!(row, ?edit, "control panel: applying");
        self.changes.insert(row.to_owned(), change);
        // Isolated: a section that panics fails its row, not the panel.
        let (sections, owned_row) = (Arc::clone(&self.sections), row.to_owned());
        let mut run = tokio::spawn(async move { sections[index].apply(&owned_row, edit).await });
        let joined = |joined: Result<Result<(), String>, tokio::task::JoinError>| {
            joined.unwrap_or_else(|error| {
                tracing::error!(%error, "control panel: section apply failed");
                Err("This setting failed; see the HUD log".to_owned())
            })
        };
        match tokio::time::timeout(APPLY_WAIT, &mut run).await {
            Ok(result) => self.applied(row, joined(result)),
            Err(_) => {
                self.busy.insert(row.to_owned());
                let (handle, row) = (self.handle.clone(), row.to_owned());
                tokio::spawn(async move {
                    let result = joined(run.await);
                    handle.send(PanelEvent::Applied { row, result });
                    #[cfg(test)]
                    handle.shared.updates.send_modify(|u| u.applied += 1);
                });
            }
        }
    }

    /// Log an edit's outcome (one line, with the row's value before and what
    /// the edit set) and show a failure on its row.
    fn applied(&mut self, row: &str, result: Result<(), String>) {
        let (old, new) = self.changes.remove(row).unwrap_or_default();
        if let Some(open) = self.open.as_mut() {
            open.applied(row, result.is_ok());
        }
        match result {
            Ok(()) => tracing::info!(row, old, new, "control panel: applied"),
            Err(message) => {
                tracing::warn!(row, old, new, %message, "control panel: edit failed");
                let failure = Some((row.to_owned(), message));
                match self.open.as_mut() {
                    Some(open) => open.error = failure,
                    None => self.closed_failure = failure,
                }
            }
        }
    }

    /// Let every section re-read its outside state.
    async fn refresh(&self) {
        for (index, section) in self.sections.iter().enumerate() {
            // Isolated, like `rebuild`: a failed refresh keeps the last rows.
            let sections = Arc::clone(&self.sections);
            if let Err(error) = tokio::spawn(async move { sections[index].refresh().await }).await {
                tracing::error!(section = section.id(), %error, "control panel: section refresh failed");
            }
        }
    }

    /// Rebuild the model from the sections and publish it if it changed.
    async fn rebuild(&mut self) {
        let model = match self.open.as_mut() {
            None => None,
            Some(open) => {
                let mut rows = Vec::with_capacity(self.sections.len());
                let mut summaries = Vec::new();
                for (index, section) in self.sections.iter().enumerate() {
                    // Isolated: a section that panics shows one error row
                    // and the rest of the panel (and any pause) stands.
                    let sections = Arc::clone(&self.sections);
                    let (mut section_rows, summary) = tokio::spawn(async move {
                        let section = &sections[index];
                        (section.rows().await, section.summary())
                    })
                    .await
                    .unwrap_or_else(|error| {
                        tracing::error!(section = section.id(), %error, "control panel: section rows failed");
                        let failed = Row::new(
                            format!("{}.unavailable", section.id()),
                            "This section failed to load",
                            row::Control::read_only("See the HUD log", false),
                        )
                        .caution(true);
                        (vec![failed], None)
                    });
                    summaries.extend(summary);
                    for row in section_rows
                        .iter_mut()
                        .filter(|r| self.busy.contains(&r.id) && !r.waiting)
                    {
                        row.detail = Some("Working… (Esc closes; this carries on)".to_owned());
                    }
                    rows.push(SectionRows {
                        id: section.id(),
                        title: section.title(),
                        rows: section_rows,
                    });
                }
                let ctx = ViewContext {
                    paused: self.deps.pause.is_paused(),
                    state_line: summaries.join(" · "),
                    pause_chord: self.deps.chords.get().pause.to_string(),
                    connect: open.connect.as_ref().zip(self.deps.connect.as_ref()).map(
                        |(page, control)| {
                            let remote_row = rows
                                .iter()
                                .flat_map(|s| &s.rows)
                                .any(|r| r.id == sections::NetworkSection::REMOTE);
                            control.view(page, remote_row)
                        },
                    ),
                };
                let (model, nav) = state::build(open, &rows, &ctx);
                self.nav = nav;
                Some(model)
            }
        };
        let closed = model.is_none();
        // Off the Connect card, a replacement code shows on the system card.
        if let Some(control) = &self.deps.connect
            && self.open.as_ref().is_none_or(|o| o.connect.is_none())
        {
            control.leave();
        }
        if model != self.published {
            self.published = model.clone();
        }
        self.handle.publish(
            model,
            &self.nav,
            self.open.as_ref().map(|open| open.location.clone()),
        );
        if closed {
            let notice = self.closed_notice().await;
            self.handle.publish_closed_notice(notice);
        }
    }

    /// The sections' notices joined, with the chord that reopens the panel;
    /// `None` when no section has one.
    async fn closed_notice(&self) -> Option<PanelNotice> {
        let mut parts = Vec::new();
        for index in 0..self.sections.len() {
            let sections = Arc::clone(&self.sections);
            match tokio::spawn(async move { sections[index].closed_notice().await }).await {
                Ok(Some(notice)) => parts.push(notice),
                Ok(None) => {}
                Err(error) => tracing::error!(
                    section = self.sections[index].id(),
                    %error,
                    "control panel: section notice failed"
                ),
            }
        }
        if parts.is_empty() {
            return None;
        }
        let panel_chord = crate::operator::status::hotkey(ChordRole::Panel);
        Some(PanelNotice {
            text: parts.join(" · "),
            key: reopen_hint(
                &panel_chord,
                &crate::operator::status::hotkey(ChordRole::Pause),
                &self.deps.chords.get(),
            ),
        })
    }
}

fn reopen_hint(
    panel: &crate::operator::status::HotkeyStatus,
    pause: &crate::operator::status::HotkeyStatus,
    chords: &HudChords,
) -> String {
    use crate::operator::status::HotkeyStatus::Failed;
    match (panel, pause) {
        (Failed { .. }, Failed { .. }) => "Tray → Open panel".into(),
        (Failed { .. }, _) => format!("Open panel: {}", chords.pause),
        _ => format!("Open panel: {}", chords.panel),
    }
}

#[cfg(test)]
pub(crate) mod test_progress {
    use super::ControlPanelHandle;

    #[derive(Default)]
    pub(super) struct Updates {
        pub(super) applied: u64,
        pub(super) clipboard: u64,
    }

    impl ControlPanelHandle {
        pub(crate) fn clipboard_handled(&self) -> u64 {
            self.shared.updates.borrow().clipboard
        }

        pub(crate) fn applied_sent(&self) -> u64 {
            self.shared.updates.borrow().applied
        }
    }

    pub(crate) async fn wait(panel: &ControlPanelHandle, what: &str, done: impl Fn() -> bool) {
        wait_within(panel, 3, what, done).await;
    }

    /// Subscribe before checking so simultaneous changes cannot be missed.
    /// The deadline guards hangs. Only a panel event prompts another check.
    pub(crate) async fn wait_within(
        panel: &ControlPanelHandle,
        seconds: u64,
        what: &str,
        done: impl Fn() -> bool,
    ) {
        let mut updates = panel.shared.updates.subscribe();
        tokio::time::timeout(std::time::Duration::from_secs(seconds), async {
            while !done() {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("panel never reached state {what}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::status::HotkeyStatus;

    /// The closed-panel notice names the panel chord, falls back to the pause
    /// chord when refused, and names the tray when both chords failed (CP-6).
    #[test]
    fn reopen_chord_falls_back_to_the_pause_chord() {
        let chords = HudChords::default();
        let ok = HotkeyStatus::NotApplicable;
        let failed = HotkeyStatus::Failed {
            chord: chords.panel.to_string(),
            reason: "in use".into(),
        };
        assert_eq!(reopen_hint(&failed, &failed, &chords), "Tray → Open panel");
        assert_eq!(
            reopen_hint(&failed, &ok, &chords),
            format!("Open panel: {}", chords.pause)
        );
        assert_eq!(
            reopen_hint(&ok, &ok, &chords),
            format!("Open panel: {}", chords.panel)
        );
    }
}
