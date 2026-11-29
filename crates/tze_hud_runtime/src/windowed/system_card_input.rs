//! Owner-local pointer input on the pairing card: Copy the code or the MCP
//! URL, or × to close pairing. Nothing reaches an agent and nothing takes
//! focus; the whole card absorbs presses so a near miss never clicks what is
//! under it. Toasts stay click-through (they publish no geometry).

use std::sync::Arc;

use tze_hud_compositor::SystemCardControl;
use winit::event::MouseButton;

use super::WinitApp;
use super::lifecycle::{begin_os_mouse_capture, end_os_mouse_capture};
use crate::shell::system_card::CardHit;

#[derive(Default)]
pub(super) struct CardInput {
    /// What × closes (`None` without an MCP listener).
    pub(super) pairing: Option<Arc<crate::pairing::Pairing>>,
    /// The left press that began on the card; its release is the card's.
    pub(super) press: Option<CardHit>,
}

impl WinitApp {
    /// The drawn pairing card under the cursor. Scene coordinates are the
    /// primary window's, where the card is drawn.
    fn system_card_hit(&self, secondary: Option<usize>) -> Option<CardHit> {
        let (x, y) = (self.state.cursor_x, self.state.cursor_y);
        secondary
            .is_none()
            .then(|| self.state.system_card.hit(x, y))
            .flatten()
    }

    /// The card captures the pointer over itself and for the rest of a press
    /// that began on it.
    pub(super) fn system_card_captures_cursor(&self) -> bool {
        self.state.system_card_input.press.is_some() || self.system_card_hit(None).is_some()
    }

    /// Over the card, whether a press would act (a control) or only be
    /// absorbed (the body). `None` off the card.
    pub(super) fn system_card_pressable_at_cursor(&self) -> Option<bool> {
        self.system_card_hit(None).map(|hit| hit.control.is_some())
    }

    /// Track hover; true when the pointer is over the card (the scene and
    /// the panel must not see the move).
    pub(super) fn system_card_pointer_moved(&mut self, secondary: Option<usize>) -> bool {
        let hit = self.system_card_hit(secondary);
        self.state
            .system_card
            .set_hovered(hit.and_then(CardHit::target));
        hit.is_some()
    }

    pub(super) fn system_card_pointer_left(&mut self) {
        self.state.system_card.set_hovered(None);
    }

    /// A mouse edge; true when the card owns it. A left release activates
    /// only the control its press began on, on the same card generation.
    pub(super) fn system_card_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        secondary: Option<usize>,
    ) -> bool {
        let hit = self.system_card_hit(secondary);
        if button != MouseButton::Left {
            return hit.is_some();
        }
        if pressed {
            let Some(hit) = hit else {
                return false;
            };
            self.state.system_card_input.press = Some(hit);
            self.state.system_card.set_pressed(hit.target());
            if let Some(window) = self.state.window.as_ref() {
                begin_os_mouse_capture(window);
            }
            return true;
        }
        let Some(press) = self.state.system_card_input.press.take() else {
            return false;
        };
        self.state.system_card.set_pressed(None);
        end_os_mouse_capture();
        if let Some((generation, control)) = press.target()
            && hit == Some(press)
        {
            self.activate_system_card_control(generation, control);
        }
        self.update_overlay_cursor_hittest();
        true
    }

    fn activate_system_card_control(&mut self, generation: u64, control: SystemCardControl) {
        let card = self.state.system_card.clone();
        if control == SystemCardControl::Close {
            if let Some(code) = card.copy_text(generation, SystemCardControl::Code)
                && let Some(pairing) = &self.state.system_card_input.pairing
            {
                pairing.close_if_current(&code);
            }
            return;
        }
        let Some(text) = card.copy_text(generation, control) else {
            return;
        };
        let succeeded = (self.state.notification_clipboard.write)(&text).is_ok();
        let what = match control {
            SystemCardControl::Code => "pairing code",
            _ => "MCP URL",
        };
        if succeeded {
            tracing::info!("{what} copied");
        } else {
            tracing::warn!("{what} copy failed");
        }
        let hold_us = u64::from(self.copy_feedback_hold_ms()) * 1_000;
        card.set_feedback((generation, control), succeeded, wall_us() + hold_us);
    }
}

fn wall_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}
