//! The pairing card's Copy and × (PC-2..PC-10): owner pointer input on
//! runtime chrome, with an injected clipboard and the compositor's own hit
//! geometry. Nothing here reaches the scene or an agent.

use super::*;
use crate::pairing::PairClock;
use crate::shell::control_panel::PanelEvent;
use crate::shell::system_card::SystemCard;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use tze_hud_compositor::{SystemCardControl as Control, SystemCardGeometry};
use tze_hud_scene::config::ChordRole;
use winit::event::MouseButton;

struct Rig {
    pairing: crate::pairing::tests::Rig,
    harness: HeadlessEventLoopHarness,
    copies: std::sync::mpsc::Receiver<String>,
    fail: Arc<AtomicBool>,
}

fn rig() -> Rig {
    let pairing = crate::pairing::tests::rig();
    let mut harness = HeadlessEventLoopHarness::new();
    harness.app.state.effective_mode = crate::window::WindowMode::Overlay;
    harness.app.state.system_card = pairing.card.clone();
    harness.app.state.system_card_input.pairing = Some(Arc::clone(&pairing.pairing));
    let (tx, copies) = std::sync::mpsc::channel();
    let fail = Arc::new(AtomicBool::new(false));
    let failing = Arc::clone(&fail);
    harness.app.state.notification_clipboard.write = Arc::new(move |text| {
        tx.send(text.to_owned()).unwrap();
        match failing.load(Ordering::SeqCst) {
            true => Err("fixture clipboard busy".into()),
            false => Ok(()),
        }
    });
    pairing.pairing.open();
    Rig {
        pairing,
        harness,
        copies,
        fail,
    }
}

impl Rig {
    /// Publish what the compositor would draw for the current card.
    fn draw(&self) -> Option<SystemCardGeometry> {
        let frame = self.pairing.card.frame_state(self.pairing.clock.wall_us());
        let geometry = tze_hud_compositor::estimate_system_card_geometry(
            &HashMap::new(),
            frame.model.as_ref()?,
            1920.0,
            1080.0,
        );
        self.pairing
            .card
            .set_geometry(frame.generation?, geometry.clone());
        geometry
    }

    fn at(&self, control: Control) -> (f32, f32) {
        let geometry = self.draw().unwrap();
        let (_, r) = geometry
            .controls
            .iter()
            .find(|(c, _)| *c == control)
            .unwrap();
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    /// One left edge at `point`; true when the card owned it.
    fn edge(&mut self, point: (f32, f32), down: bool) -> bool {
        (
            self.harness.app.state.cursor_x,
            self.harness.app.state.cursor_y,
        ) = point;
        self.harness
            .app
            .system_card_button(MouseButton::Left, down, None)
    }

    fn click(&mut self, point: (f32, f32)) -> bool {
        self.edge(point, true) & self.edge(point, false)
    }

    fn feedback(&self, control: &str) -> serde_json::Value {
        let status = self.pairing.card.status_json();
        status["controls"][control]["feedback"].clone()
    }

    fn copied(&self) -> Vec<String> {
        self.copies.try_iter().collect()
    }
}

/// PC-2, PC-3, PC-4, PC-7: Copy on release writes exactly the code or the
/// MCP URL through the notification clipboard path, shows its result on
/// that control, and leaves the card, the scene and every agent alone.
#[test]
fn pairing_card_copy_writes_the_clipboard_and_shows_feedback() {
    for (control, id, expected, fails, feedback) in [
        (Control::Code, "code", "111111", false, "copied"),
        (
            Control::Mcp,
            "mcp",
            "http://127.0.0.1:9090/mcp",
            false,
            "copied",
        ),
        (Control::Code, "code", "111111", true, "copy_failed"),
    ] {
        let mut rig = rig();
        rig.fail.store(fails, Ordering::SeqCst);
        let before = rig.pairing.card.frame_state(rig.pairing.clock.wall_us());
        let version = rig.harness.scene().version;
        assert!(rig.harness.app.cursor_entry_armed(), "rule 11");
        let point = rig.at(control);
        assert!(rig.click(point));
        assert_eq!(rig.copied(), [expected]);
        assert_eq!(rig.feedback(id), feedback);
        let after = rig.pairing.card.frame_state(rig.pairing.clock.wall_us());
        assert_eq!(after.generation, before.generation, "the card stays");
        assert_eq!(after.model.unwrap().lines, before.model.unwrap().lines);
        assert_eq!(rig.harness.scene().version, version, "no scene output");
        assert!(rig.pairing.pairing.is_open());
        assert!(
            !rig.pairing
                .card
                .status_json()
                .to_string()
                .contains(expected)
        );
    }
}

/// PC-5, PC-6, PC-11: a release off the pressed control or on a new
/// generation does nothing; an in-place refresh (a late bind, or a firewall
/// warning that moves the control) keeps the press.
#[test]
fn pairing_card_release_acts_only_on_the_pressed_control_and_generation() {
    let mut rig = rig();
    let (code, mcp) = (rig.at(Control::Code), rig.at(Control::Mcp));
    assert!(rig.edge(code, true) && rig.edge(mcp, false));
    assert!(rig.copied().is_empty(), "released off the pressed control");

    assert!(rig.edge(mcp, true));
    *rig.pairing.pairing.binds(&[]).lock().unwrap() = vec!["127.0.0.2:9090".parse().unwrap()];
    rig.pairing.pairing.refresh_open_system_card();
    rig.draw();
    assert!(rig.edge(mcp, false));
    assert_eq!(rig.copied(), ["http://127.0.0.2:9090/mcp"]);

    assert!(rig.edge(code, true));
    let warned = |c: &SystemCard| {
        let warning = Some("Windows Firewall blocks remote agents. ".repeat(6));
        Some(SystemCard {
            warning,
            ..c.clone()
        })
    };
    assert!(rig.pairing.card.transform_current(warned));
    assert_ne!(rig.at(Control::Code), code, "the taller card moved Copy");
    assert!(rig.edge(code, false));
    assert_eq!(rig.copied(), ["111111"]);

    assert!(rig.edge(code, true));
    for _ in 0..crate::pairing::MAX_BAD_ATTEMPTS {
        rig.pairing
            .pairing
            .pair(br#"{"agent":"a","code":"000000"}"#);
    }
    rig.draw();
    assert!(rig.edge(code, false));
    assert!(rig.copied().is_empty(), "a replacement code is a new card");
    assert!(
        rig.pairing.pairing.is_open(),
        "and × presses never close it"
    );
}

/// PC-8, PC-9: the whole pairing card absorbs presses, over the open panel
/// too, without closing it; a toast stays click-through.
#[test]
fn pairing_card_absorbs_presses_over_the_panel_and_toasts_pass_through() {
    let mut rig = rig();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fixture =
        runtime.block_on(async { crate::windowed::panel_input::panel_task_tests::fixture() });
    let panel = fixture.panel.clone();
    rig.harness.app.state.control_panel = Some(panel.clone());
    panel.send(PanelEvent::Chord(ChordRole::Panel));
    runtime.block_on(async {
        while !panel.is_open() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    let card = rig.draw().unwrap().card;
    let body = (card.x + card.w / 2.0, card.y + card.h - 2.0);
    assert!(
        rig.click(body),
        "a body press never reaches what is under it"
    );
    assert!(rig.harness.app.system_card_captures_cursor());
    let right = |rig: &mut Rig, at: (f32, f32), down: bool| {
        (
            rig.harness.app.state.cursor_x,
            rig.harness.app.state.cursor_y,
        ) = at;
        rig.harness
            .app
            .system_card_button(MouseButton::Right, down, None)
    };
    assert!(right(&mut rig, body, true) && right(&mut rig, (0.0, 0.0), false));
    assert!(!right(&mut rig, (0.0, 0.0), true), "off the card it passes");
    let code = rig.at(Control::Code);
    let window = winit::window::WindowId::dummy();
    (
        rig.harness.app.state.cursor_x,
        rig.harness.app.state.cursor_y,
    ) = code;
    for down in [true, false] {
        rig.harness
            .app
            .handle_mouse_button(MouseButton::Left, down, window, None);
    }
    assert_eq!(rig.copied(), ["111111"]);
    assert!(
        panel.is_open(),
        "a card press is not an outside-panel press"
    );

    rig.pairing
        .card
        .set(SystemCard::toast("Updated", u64::MAX / 2));
    assert_eq!(rig.draw(), None);
    assert!(!rig.click(body) && !rig.harness.app.system_card_captures_cursor());
    assert!(!rig.click((0.0, 0.0)), "off the card nothing is absorbed");
}

/// PC-10: × closes pairing for the code it shows, in that frame.
#[test]
fn pairing_card_close_ends_pairing_for_the_shown_code() {
    let mut rig = rig();
    let close = rig.at(Control::Close);
    assert!(rig.click(close));
    assert!(rig.copied().is_empty());
    let frame = rig.pairing.card.frame_state(rig.pairing.clock.wall_us());
    assert!(frame.model.is_none() && !rig.pairing.pairing.is_open());
    assert!(!rig.harness.app.system_card_captures_cursor());
    let closed = rig
        .pairing
        .pairing
        .pair(br#"{"agent":"a","code":"111111"}"#);
    assert_eq!(closed.status, 403);
    assert!(String::from_utf8_lossy(&closed.body).contains("PAIRING_CLOSED"));
}
