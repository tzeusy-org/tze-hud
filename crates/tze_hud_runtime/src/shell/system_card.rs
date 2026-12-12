//! Runtime system card and toast model.
//!
//! A centred card (pairing code + address) or a timed toast, shown by the
//! compositor above all content. It lives here, outside the scene graph, so
//! no agent surface (SceneSnapshot, `hud_surfaces`, zone publish results) can
//! observe it (docs/invariants.md section 3). Time is injected: every method
//! that depends on the clock takes `now_wall_us`.
//!
//! A pairing card's owner-local state (hover, press, copy feedback) and the
//! geometry the compositor drew live beside the card, keyed by the card's
//! generation, never inside it: `replace_if_current` compares whole cards, so
//! a copy must not make a late firewall warning miss its card.
//!
//! Idle cost: the handle wakes the render loop once on `set`/`clear` and on
//! each hover, press or feedback change; a card with an expiry or a feedback
//! hold reports one deadline via [`SystemCardHandle::frame_state`] and the
//! loop sleeps until then, with no per-frame redraw.

use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use serde_json::{Value, json};
use tze_hud_compositor::SystemCardControl as Control;
use tze_hud_compositor::{PanelRect, SystemCardModel};
use tze_hud_compositor::{SystemCardControlState, SystemCardGeometry, SystemCardKind};
use tze_hud_scene::render_wake::RenderWakeNotifier;

/// How long an update/event toast stays up.
pub(crate) const TOAST_TTL_US: u64 = 5_000_000;

/// A card the runtime wants on screen, with an optional wall-clock expiry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SystemCard {
    pub kind: SystemCardKind,
    pub title: String,
    /// A toast's body lines.
    pub lines: Vec<String>,
    pub host: Option<String>,
    pub expires_at_wall_us: Option<u64>,
    /// A pairing card's code, exactly as `POST /pair` accepts it.
    pub code: String,
    /// `http://<addr>/mcp`, the `/pair` reply's `mcp`; `None` while unbound.
    pub mcp_url: Option<String>,
    /// Caution text for a blocked firewall verdict.
    pub warning: Option<String>,
    /// Assigned by [`SystemCardHandle::set`]; in-place transforms keep it.
    pub generation: u64,
}

impl SystemCard {
    /// A toast that expires `TOAST_TTL_US` after `now_wall_us`.
    pub(crate) fn toast(title: impl Into<String>, now_wall_us: u64) -> Self {
        Self {
            kind: SystemCardKind::Toast,
            title: title.into(),
            expires_at_wall_us: Some(now_wall_us.saturating_add(TOAST_TTL_US)),
            ..Self::default()
        }
    }

    fn model(&self, local: &Local, hint: impl FnOnce() -> Option<String>) -> SystemCardModel {
        let mut model = SystemCardModel {
            kind: self.kind,
            title: self.title.clone(),
            lines: self.lines.clone(),
            host: self.host.clone(),
            ..SystemCardModel::default()
        };
        if self.kind == SystemCardKind::Pairing {
            let validity = format!(
                "valid for {} minutes",
                crate::pairing::CODE_TTL.as_secs() / 60
            );
            let address = self.mcp_url.as_deref().unwrap_or("this machine, port 9090");
            model.lines = [self.code.as_str(), address, &validity]
                .into_iter()
                .chain(self.warning.as_deref())
                .map(str::to_owned)
                .collect();
            model.hint = hint();
            let at =
                |slot: Option<(u64, Control)>, control| slot == Some((self.generation, control));
            model.controls = [Control::Code, Control::Mcp, Control::Close]
                .into_iter()
                .filter(|control| *control != Control::Mcp || self.mcp_url.is_some())
                .map(|control| SystemCardControlState {
                    control,
                    hovered: at(local.hovered, control),
                    pressed: at(local.pressed, control),
                    copied: local
                        .feedback
                        .filter(|f| at(Some((f.generation, f.control)), control))
                        .map(|f| f.succeeded),
                })
                .collect();
        }
        model
    }
}

/// The hint naming the pairing chord, while Windows has it registered.
fn registered_pairing_chord() -> Option<String> {
    match crate::operator::status::hotkey(tze_hud_scene::config::ChordRole::Pairing) {
        crate::operator::status::HotkeyStatus::Registered { chord } => {
            Some(format!("{chord}: Connect an agent from the keyboard"))
        }
        _ => None,
    }
}

/// What the compositor thread needs for one loop iteration.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SystemCardFrame {
    /// The card to draw now (`None` when absent or expired).
    pub model: Option<SystemCardModel>,
    /// The drawn card's generation, to tag the geometry it publishes.
    pub generation: Option<u64>,
    /// Wall-clock instant the loop must wake at: card expiry or feedback end.
    pub wake_at_wall_us: Option<u64>,
}

/// Where a press or the pointer is on the current pairing card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardHit {
    pub generation: u64,
    /// `None`: the card body, which absorbs the press.
    pub control: Option<Control>,
}

impl CardHit {
    pub(crate) fn target(self) -> Option<(u64, Control)> {
        self.control.map(|control| (self.generation, control))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CopyFeedback {
    generation: u64,
    control: Control,
    succeeded: bool,
    until_wall_us: u64,
}

/// Owner-local card state, outside the card's identity.
#[derive(Default)]
struct Local {
    generations: u64,
    hovered: Option<(u64, Control)>,
    pressed: Option<(u64, Control)>,
    feedback: Option<CopyFeedback>,
    geometry: Option<(u64, SystemCardGeometry)>,
}

/// Shared slot for the current card, stored like `ChromeState`.
#[derive(Clone)]
pub(crate) struct SystemCardHandle {
    slot: Arc<RwLock<Option<SystemCard>>>,
    local: Arc<Mutex<Local>>,
    render_wake: RenderWakeNotifier,
    /// The pairing card's chord hint, read per frame (tests replace it).
    pub(crate) chord_hint: fn() -> Option<String>,
}

impl Default for SystemCardHandle {
    fn default() -> Self {
        Self::new(RenderWakeNotifier::default())
    }
}

impl SystemCardHandle {
    pub(crate) fn new(render_wake: RenderWakeNotifier) -> Self {
        Self {
            slot: Arc::default(),
            local: Arc::default(),
            render_wake,
            chord_hint: registered_pairing_chord,
        }
    }

    fn local(&self) -> MutexGuard<'_, Local> {
        self.local.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Show `card` under a new generation (returned), replacing any current
    /// one, and wake the render loop.
    pub(crate) fn set(&self, card: SystemCard) -> u64 {
        self.install(card, true)
    }

    pub(crate) fn show_if_idle(&self, card: SystemCard) {
        self.install(card, false);
    }

    fn install(&self, mut card: SystemCard, replace: bool) -> u64 {
        card.generation = {
            let mut local = self.local();
            local.generations += 1;
            local.generations
        };
        let generation = card.generation;
        let mut slot = self.slot.write().unwrap_or_else(|e| e.into_inner());
        if !replace && slot.is_some() {
            return 0;
        }
        *slot = Some(card);
        drop(slot);
        self.render_wake.notify();
        generation
    }

    /// Transform the card only if `expected` is still the one showing
    /// (a newer code must not be overwritten by a late background result).
    pub(crate) fn replace_if_current(
        &self,
        expected: &SystemCard,
        transform: impl FnOnce(&SystemCard) -> Option<SystemCard>,
    ) -> bool {
        self.transform_current(|current| {
            if current == expected {
                transform(current)
            } else {
                None
            }
        })
    }

    /// Transform the exact current card atomically. Notify only after a changed
    /// model has been installed and the slot lock has been released.
    pub(crate) fn transform_current(
        &self,
        transform: impl FnOnce(&SystemCard) -> Option<SystemCard>,
    ) -> bool {
        let mut slot = self.slot.write().unwrap_or_else(|e| e.into_inner());
        let Some(current) = slot.as_ref() else {
            return false;
        };
        let Some(new) = transform(current).filter(|new| new != current) else {
            return false;
        };
        *slot = Some(new);
        drop(slot);
        self.render_wake.notify();
        true
    }

    /// Remove the card if it is a `kind` card, leaving other cards (an
    /// update toast) alone.
    pub(crate) fn clear_kind(&self, kind: SystemCardKind) {
        let mut slot = self.slot.write().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|c| c.kind == kind) {
            *slot = None;
            drop(slot);
            self.render_wake.notify();
        }
    }

    /// Remove the card, waking the render loop only if one was showing.
    pub(crate) fn clear(&self) {
        let had = self
            .slot
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_some();
        if had {
            self.render_wake.notify();
        }
    }

    /// Resolve the card for this loop iteration. An expired card or feedback
    /// is dropped here, so each deadline is reported until it passes, once.
    pub(crate) fn frame_state(&self, now_wall_us: u64) -> SystemCardFrame {
        let mut slot = self.slot.write().unwrap_or_else(|e| e.into_inner());
        if slot
            .as_ref()
            .and_then(|c| c.expires_at_wall_us)
            .is_some_and(|at| at <= now_wall_us)
        {
            *slot = None;
        }
        let generation = slot.as_ref().map(|c| c.generation);
        let mut local = self.local();
        local.feedback = local
            .feedback
            .filter(|f| Some(f.generation) == generation && now_wall_us < f.until_wall_us);
        let feedback_until = local.feedback.map(|f| f.until_wall_us);
        SystemCardFrame {
            model: slot.as_ref().map(|c| c.model(&local, self.chord_hint)),
            generation,
            wake_at_wall_us: slot
                .as_ref()
                .and_then(|c| c.expires_at_wall_us)
                .into_iter()
                .chain(feedback_until)
                .min(),
        }
    }

    /// Record what the compositor drew for `generation` (`None`: nothing
    /// a pointer can hit).
    pub(crate) fn set_geometry(&self, generation: u64, geometry: Option<SystemCardGeometry>) {
        self.local().geometry = geometry.map(|geometry| (generation, geometry));
    }

    /// Redraw the card (its chord hint is read per frame).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))] // global chords are Windows-only
    pub(crate) fn repaint(&self) {
        if self
            .slot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            self.render_wake.notify();
        }
    }

    /// The control rect drawn for `generation`, if any.
    pub(crate) fn control_rect(&self, generation: u64, control: Control) -> Option<PanelRect> {
        let local = self.local();
        let (_, geometry) = local.geometry.as_ref().filter(|(g, _)| *g == generation)?;
        let (_, rect) = geometry.controls.iter().find(|(c, _)| *c == control)?;
        Some(*rect)
    }

    /// A pairing card is up: raw motion must flip capture on over it.
    pub(crate) fn shows_pairing(&self) -> bool {
        let slot = self.slot.read().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .is_some_and(|c| c.kind == SystemCardKind::Pairing)
    }

    /// The drawn pairing card at surface-local `(x, y)`. Geometry drawn for
    /// another generation passes through.
    pub(crate) fn hit(&self, x: f32, y: f32) -> Option<CardHit> {
        let slot = self.slot.read().unwrap_or_else(|e| e.into_inner());
        let generation = slot.as_ref()?.generation;
        let local = self.local();
        let (drawn, geometry) = local.geometry.as_ref()?;
        let control = geometry.hit(x, y).filter(|_| *drawn == generation)?;
        Some(CardHit {
            generation,
            control,
        })
    }

    /// The text `control` copies while `generation` is still showing: the
    /// code or the MCP URL, never anything else.
    pub(crate) fn copy_text(&self, generation: u64, control: Control) -> Option<String> {
        let slot = self.slot.read().unwrap_or_else(|e| e.into_inner());
        let card = slot.as_ref().filter(|c| c.generation == generation)?;
        match control {
            Control::Code => Some(card.code.clone()),
            Control::Mcp => card.mcp_url.clone(),
            Control::Close => None,
        }
    }

    pub(crate) fn set_hovered(&self, target: Option<(u64, Control)>) {
        self.set_pointer(|local| &mut local.hovered, target);
    }

    pub(crate) fn set_pressed(&self, target: Option<(u64, Control)>) {
        self.set_pointer(|local| &mut local.pressed, target);
    }

    fn set_pointer(
        &self,
        field: fn(&mut Local) -> &mut Option<(u64, Control)>,
        target: Option<(u64, Control)>,
    ) {
        if std::mem::replace(field(&mut self.local()), target) != target {
            self.render_wake.notify();
        }
    }

    /// Show a copy's result on `control` until `until_wall_us`; a later copy
    /// restarts the hold.
    pub(crate) fn set_feedback(
        &self,
        (generation, control): (u64, Control),
        succeeded: bool,
        until_wall_us: u64,
    ) {
        self.local().feedback = Some(CopyFeedback {
            generation,
            control,
            succeeded,
            until_wall_us,
        });
        self.render_wake.notify();
    }

    /// Admin-only `/admin/status` `system_card`: kind, generation, drawn
    /// rects and feedback. Never the code, the URL or any other text.
    pub(crate) fn status_json(&self) -> Value {
        let slot = self.slot.read().unwrap_or_else(|e| e.into_inner());
        let Some(card) = slot.as_ref() else {
            return Value::Null;
        };
        let local = self.local();
        let rect = |r: &PanelRect| json!({"x": r.x, "y": r.y, "w": r.w, "h": r.h});
        let geometry = local
            .geometry
            .as_ref()
            .filter(|(g, _)| *g == card.generation);
        let controls = geometry.map(|(_, geometry)| {
            let control = |(control, at): &(Control, PanelRect)| {
                let feedback = local
                    .feedback
                    .filter(|f| (f.generation, f.control) == (card.generation, *control))
                    .map(|f| if f.succeeded { "copied" } else { "copy_failed" });
                (
                    control.id().to_owned(),
                    json!({"rect": rect(at), "feedback": feedback}),
                )
            };
            geometry
                .controls
                .iter()
                .map(control)
                .collect::<serde_json::Map<_, _>>()
        });
        json!({
            "kind": if card.kind == SystemCardKind::Pairing { "pairing" } else { "toast" },
            "generation": card.generation,
            "rect": geometry.map(|(_, geometry)| rect(&geometry.card)),
            "controls": controls,
            "hint": card.kind == SystemCardKind::Pairing && (self.chord_hint)().is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tze_hud_mcp::{CallerContext, McpConfig, McpServer};
    use tze_hud_scene::graph::SceneGraph;
    use tze_hud_scene::types::ZoneRegistry;

    const CODE: &str = "482913";
    const MCP: &str = "http://100.64.0.1:9090/mcp";

    fn pairing_card() -> SystemCard {
        SystemCard {
            kind: SystemCardKind::Pairing,
            title: "Pair an agent".into(),
            host: Some("hud-example".into()),
            code: CODE.into(),
            mcp_url: Some(MCP.into()),
            ..SystemCard::default()
        }
    }

    fn counting_handle() -> (SystemCardHandle, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        let mut handle = SystemCardHandle::new(RenderWakeNotifier::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        handle.chord_hint = || None;
        (handle, wakes)
    }

    /// The card is not scene content: neither the scene snapshot an agent
    /// receives on connect nor MCP `hud_surfaces` / zone publish results
    /// contain its text, and admin status carries no text either (PC-7).
    #[tokio::test]
    async fn system_card_absent_from_snapshot_surfaces_and_publish() {
        let (handle, _) = counting_handle();
        handle.set(pairing_card());
        assert_eq!(
            handle.frame_state(0).model.unwrap().host.as_deref(),
            Some("hud-example")
        );

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        scene.create_tab("Main", 0).unwrap();
        let snapshot_json = scene.take_snapshot(1, 1).to_json().unwrap();
        let server = McpServer::new(scene).with_config(McpConfig::with_psk("test-key"));
        let ctx = CallerContext::with_bearer("test-key");
        let call = |name: &str, args: serde_json::Value| {
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": args}})
            .to_string()
        };
        let surfaces = server
            .dispatch(&call("hud_surfaces", serde_json::json!({})), &ctx)
            .await;
        let published = server
            .dispatch(
                &call(
                    "hud_publish",
                    serde_json::json!({"s": "zone:subtitle", "text": "hi"}),
                ),
                &ctx,
            )
            .await;
        let status = handle.status_json().to_string();
        for out in [&snapshot_json, &surfaces, &published, &status] {
            for secret in [CODE, MCP, "Pair an agent", "hud-example"] {
                assert!(!out.contains(secret), "{secret} in {out}");
            }
        }
        assert!(
            surfaces.contains("zone:subtitle"),
            "server answered: {surfaces}"
        );
    }

    /// A toast schedules one deadline wake; once it fires the card is gone and
    /// no further deadline is reported. A pairing card's copy feedback folds
    /// its end into the same single deadline and dies with its generation
    /// (PC-12); clear wakes only when something was showing.
    #[test]
    fn expiries_and_feedback_share_one_deadline() {
        let (handle, wakes) = counting_handle();
        handle.clear();
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            0,
            "clearing nothing is silent"
        );
        handle.set(SystemCard::toast("Updated to dev-abc1234", 1_000));
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "set wakes the loop once");
        let expiry = 1_000 + TOAST_TTL_US;
        let shown = handle.frame_state(2_000);
        assert!(shown.model.is_some());
        assert_eq!(shown.wake_at_wall_us, Some(expiry));
        let expired = handle.frame_state(expiry);
        assert_eq!((expired.model, expired.wake_at_wall_us), (None, None));
        assert_eq!(handle.frame_state(expiry + 1).wake_at_wall_us, None);
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "expiry rides the deadline");

        handle.set(SystemCard {
            expires_at_wall_us: Some(9_000),
            ..pairing_card()
        });
        let generation = handle.frame_state(0).generation.unwrap();
        assert_eq!(handle.frame_state(0).wake_at_wall_us, Some(9_000));
        handle.set_feedback((generation, Control::Code), true, 5_000);
        let held = handle.frame_state(1_000);
        assert_eq!(held.wake_at_wall_us, Some(5_000), "the earlier deadline");
        assert_eq!(held.model.unwrap().controls[0].copied, Some(true));
        let reverted = handle.frame_state(5_000);
        assert_eq!(reverted.wake_at_wall_us, Some(9_000), "reverts once");
        assert_eq!(reverted.model.unwrap().controls[0].copied, None);
        handle.set_feedback((generation, Control::Code), false, 8_000);
        handle.set(pairing_card());
        let replaced = handle.frame_state(1_000);
        assert_eq!(
            replaced.wake_at_wall_us, None,
            "feedback died with its card"
        );
        assert!(
            replaced
                .model
                .unwrap()
                .controls
                .iter()
                .all(|c| c.copied.is_none())
        );
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            5,
            "set, set, two feedbacks, set"
        );
        handle.clear();
        assert_eq!(wakes.load(Ordering::SeqCst), 6);
        assert_eq!(handle.frame_state(0).model, None);
        handle.repaint();
        handle.set(pairing_card());
        handle.repaint();
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            8,
            "a chord hint repaint only over a card"
        );
    }

    /// The copied text comes only from the code slot and the MCP URL: digits
    /// alone, `/mcp`, never a PSK-shaped value, never for an old generation,
    /// and no MCP control while the address is the unbound fallback (PC-6/7).
    /// The hint line follows the registered chord (PC-13).
    #[test]
    fn copy_text_is_only_the_code_or_the_mcp_url() {
        let (mut handle, _) = counting_handle();
        handle.set(pairing_card());
        let generation = handle.frame_state(0).generation.unwrap();
        let copied: Vec<_> = [Control::Code, Control::Mcp, Control::Close]
            .map(|control| handle.copy_text(generation, control))
            .into();
        assert_eq!(copied, [Some(CODE.into()), Some(MCP.into()), None]);
        for text in copied.iter().flatten() {
            let hex = text.bytes().filter(u8::is_ascii_hexdigit).count();
            assert!(hex < 64 && !text.contains(' '), "{text}");
        }
        assert_eq!(handle.copy_text(generation + 1, Control::Code), None);
        let model = handle.frame_state(0).model.unwrap();
        assert_eq!(model.lines[..2], [CODE, MCP]);
        assert_eq!(model.hint, None);

        handle.chord_hint = || Some("Ctrl+Shift+F10: Connect an agent from the keyboard".into());
        handle.set(SystemCard {
            mcp_url: None,
            ..pairing_card()
        });
        let model = handle.frame_state(0).model.unwrap();
        assert_eq!(model.lines[1], "this machine, port 9090");
        let controls: Vec<_> = model.controls.iter().map(|c| c.control).collect();
        assert_eq!(controls, [Control::Code, Control::Close]);
        assert!(model.hint.unwrap().starts_with("Ctrl+Shift+F10"));
        assert_eq!(handle.copy_text(generation + 1, Control::Mcp), None);
        let toast = SystemCard::toast("Paired claude", 0);
        handle.set(toast);
        let model = handle.frame_state(0).model.unwrap();
        assert!(model.hint.is_none() && model.controls.is_empty());
    }

    /// Feedback is not part of the card's identity, so a firewall warning
    /// computed for the card shown before a copy still lands (PC-11).
    #[test]
    fn a_copy_does_not_block_a_late_firewall_warning() {
        let (handle, _) = counting_handle();
        handle.set(pairing_card());
        let mut expected = None;
        handle.transform_current(|current| {
            expected = Some(current.clone());
            None
        });
        let generation = handle.frame_state(0).generation.unwrap();
        handle.set_hovered(Some((generation, Control::Code)));
        handle.set_feedback((generation, Control::Code), true, u64::MAX);
        assert!(handle.replace_if_current(&expected.unwrap(), |current| {
            Some(SystemCard {
                warning: Some("Windows Firewall blocks remote agents".into()),
                ..current.clone()
            })
        }));
        let frame = handle.frame_state(0);
        assert_eq!(frame.generation, Some(generation), "in place");
        let model = frame.model.unwrap();
        assert_eq!(model.lines.len(), 4);
        assert_eq!(model.controls[0].copied, Some(true));
        assert!(model.controls[0].hovered);
    }
}
