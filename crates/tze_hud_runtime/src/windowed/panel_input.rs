//! The winit side of the control panel: while the panel is open
//! it owns the keyboard and the pointer over its surface. Keys, text, clicks
//! and the wheel become [`PanelEvent`]s for the panel task; nothing reaches an
//! agent. Points outside the panel pass through to the desktop. Opening takes
//! keyboard focus and closing hands it back to the window that had it.

use std::num::NonZeroU64;

use tze_hud_compositor::{DisplayRect, PanelHitTarget};
use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

use super::WinitApp;
use super::input_dispatch::{key_press_text, logical_key_to_str, physical_key_to_key_code_str};
use super::keyboard::keyboard_key_identity;
use super::native::{focus_window_for_text_input, window_is_foreground};
use crate::shell::control_panel::{ControlPanelHandle, PanelEvent, PanelKey};

/// Main-thread bookkeeping for the open panel.
#[derive(Default)]
pub(super) struct PanelInputState {
    /// The opening observed at the last focus sync, if any.
    visit: Option<NonZeroU64>,
    /// The resolved panel display window at the last sync (`Some(None)` = primary).
    window: Option<Option<usize>>,
    /// A matching release clicks only during the visit that handled the press.
    pub(super) pressed: Option<(NonZeroU64, PanelHitTarget)>,
    /// Right, middle or other buttons that went down over the panel: each
    /// one's release is the panel's too, wherever it lands.
    other_pressed: Vec<winit::event::MouseButton>,
    hovered: Option<(NonZeroU64, PanelHitTarget)>,
}

/// The panel key for a key press, if the panel handles it (typing is
/// separate: see [`key_press_text`]).
pub(super) fn panel_key(
    physical: PhysicalKey,
    logical: &Key,
    mods: ModifiersState,
) -> Option<PanelKey> {
    let (ctrl, alt, shift) = (mods.control_key(), mods.alt_key(), mods.shift_key());
    if let PhysicalKey::Code(code) = physical {
        if alt && !ctrl {
            let digit = match code {
                KeyCode::Digit1 => Some(1),
                KeyCode::Digit2 => Some(2),
                KeyCode::Digit3 => Some(3),
                KeyCode::Digit4 => Some(4),
                KeyCode::Digit5 => Some(5),
                KeyCode::Digit6 => Some(6),
                KeyCode::Digit7 => Some(7),
                KeyCode::Digit8 => Some(8),
                KeyCode::Digit9 => Some(9),
                _ => None,
            };
            if let Some(n) = digit {
                return Some(PanelKey::Section(n));
            }
            // Letters by physical position, so Alt+H is the same key on
            // every layout's QWERTY position.
            let id = physical_key_to_key_code_str(&physical);
            if let Some(letter) = id.strip_prefix("Key")
                && letter.len() == 1
            {
                return letter
                    .chars()
                    .next()
                    .map(|c| PanelKey::Alt(c.to_ascii_lowercase()));
            }
        }
        if ctrl && !alt {
            match code {
                KeyCode::KeyA => return Some(PanelKey::SelectAll),
                KeyCode::KeyC => return Some(PanelKey::Copy),
                KeyCode::KeyF => return Some(PanelKey::Find),
                KeyCode::KeyX => return Some(PanelKey::Cut),
                KeyCode::KeyV => return Some(PanelKey::Paste),
                KeyCode::Minus | KeyCode::NumpadSubtract => return Some(PanelKey::ZoomOut),
                KeyCode::Equal | KeyCode::NumpadAdd => return Some(PanelKey::ZoomIn),
                _ => {}
            }
        }
    }
    let Key::Named(named) = logical else {
        return None;
    };
    Some(match named {
        NamedKey::ArrowUp => PanelKey::Up,
        NamedKey::ArrowDown => PanelKey::Down,
        NamedKey::ArrowLeft if shift => PanelKey::SelectLeft,
        NamedKey::ArrowRight if shift => PanelKey::SelectRight,
        NamedKey::ArrowLeft => PanelKey::Left,
        NamedKey::ArrowRight => PanelKey::Right,
        NamedKey::Tab if shift => PanelKey::BackTab,
        NamedKey::Tab => PanelKey::Tab,
        NamedKey::Enter => PanelKey::Enter,
        NamedKey::Space if !ctrl && !alt => PanelKey::Space,
        NamedKey::Escape => PanelKey::Escape,
        NamedKey::Backspace => PanelKey::Backspace,
        NamedKey::Delete => PanelKey::Delete,
        NamedKey::Home if shift => PanelKey::SelectHome,
        NamedKey::End if shift => PanelKey::SelectEnd,
        NamedKey::Home => PanelKey::Home,
        NamedKey::End => PanelKey::End,
        NamedKey::PageUp => PanelKey::PageUp,
        NamedKey::PageDown => PanelKey::PageDown,
        _ => return None,
    })
}

impl WinitApp {
    /// Take the opening and its resolved window together. A missing overlay
    /// falls back to the primary, like other local chrome.
    pub(super) fn panel_target(&self) -> Option<(NonZeroU64, Option<usize>, Option<DisplayRect>)> {
        let panel = self
            .state
            .control_panel
            .as_ref()
            .filter(|panel| panel.is_open())?;
        let (visit, location) = panel.opening()?;
        let (window, display) = self.panel_display_target(location.display.as_deref());
        Some((visit, window, display))
    }

    fn panel_display_target(&self, name: Option<&str>) -> (Option<usize>, Option<DisplayRect>) {
        let layout = self
            .state
            .placement_layout
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(name) = name
            && let Some((index, display)) = layout
                .displays()
                .iter()
                .filter(|display| !display.primary)
                .enumerate()
                .find(|(_, display)| display.name == name)
        {
            return (Some(index), Some(display.clone()));
        }
        (
            None,
            layout
                .displays()
                .iter()
                .find(|display| display.primary)
                .cloned(),
        )
    }

    pub(super) fn panel_display_name(&self) -> Option<String> {
        self.panel_target()?.2.map(|display| display.name)
    }

    fn panel_visit_on_window(&self, secondary: Option<usize>) -> Option<NonZeroU64> {
        let (visit, window, _) = self.panel_target()?;
        (window == secondary).then_some(visit)
    }

    fn send_panel_event(&self, visit: NonZeroU64, event: PanelEvent) {
        if let Some(panel) = &self.state.control_panel {
            panel.send_for_visit(visit, event);
        }
    }

    /// Route a key event to the open panel. Returns true when the panel owns
    /// it (the caller must not dispatch it anywhere else).
    pub(super) fn panel_key_event(&mut self, secondary: Option<usize>, event: &KeyEvent) -> bool {
        self.route_panel_key_input(
            secondary,
            event.physical_key,
            &event.logical_key,
            event.text.as_deref(),
            event.state == ElementState::Pressed,
            event.repeat,
        )
    }

    /// A test-generated press has no native repeat.
    #[cfg(any(test, feature = "test-harness"))]
    pub(super) fn panel_key_input(
        &mut self,
        secondary: Option<usize>,
        physical: PhysicalKey,
        logical: &Key,
        text: Option<&str>,
        pressed: bool,
    ) -> bool {
        self.route_panel_key_input(secondary, physical, logical, text, pressed, false)
    }

    fn route_panel_key_input(
        &mut self,
        secondary: Option<usize>,
        physical: PhysicalKey,
        logical: &Key,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
    ) -> bool {
        if self.state.answer_keyboard.focus.is_some()
            || self.state.answer_keyboard.return_key.is_some()
        {
            return false;
        }
        let Some(visit) = self.panel_visit_on_window(secondary) else {
            return false;
        };
        let identity = keyboard_key_identity(
            &physical_key_to_key_code_str(&physical),
            &logical_key_to_str(logical),
        );
        if !pressed {
            self.state.notification_keydowns.remove(&identity);
            self.state.notification_reply.release_key(&identity);
            self.state
                .consumed_shell_shortcut_keydowns
                .remove(&identity);
            return true;
        }
        if self
            .state
            .notification_reply
            .suppress_held_key(&identity, repeat, false)
        {
            return true;
        }
        // Its release must not reach an agent if the panel closes first.
        self.state.consumed_shell_shortcut_keydowns.insert(identity);
        let mods = self.state.modifiers;
        if let Some(key) = panel_key(physical, logical, mods) {
            self.send_panel_event(visit, PanelEvent::Key(key));
        } else if let Some(text) = key_press_text(logical, text, mods) {
            self.send_panel_event(visit, PanelEvent::Text(text));
        }
        true
    }

    /// IME-composed text goes to the panel's search while it is open.
    pub(super) fn panel_text(&self, secondary: Option<usize>, text: &str) -> bool {
        if self.state.answer_keyboard.focus.is_some()
            || self.state.answer_keyboard.return_key.is_some()
        {
            return false;
        }
        let Some(visit) = self.panel_visit_on_window(secondary) else {
            return false;
        };
        self.send_panel_event(visit, PanelEvent::Text(text.to_owned()));
        true
    }

    fn panel_hit(&self, secondary: Option<usize>) -> Option<PanelHitTarget> {
        self.panel_hit_for_visit(secondary)
            .map(|(_, target)| target)
    }

    fn panel_hit_for_visit(
        &self,
        secondary: Option<usize>,
    ) -> Option<(NonZeroU64, PanelHitTarget)> {
        let (visit, window, display) = self.panel_target()?;
        if window != secondary {
            return None;
        }
        self.panel_hit_on_display(visit, display)
            .map(|hit| (visit, hit))
    }

    fn panel_hit_on_display(
        &self,
        visit: NonZeroU64,
        display: Option<DisplayRect>,
    ) -> Option<PanelHitTarget> {
        let (x, y) = display.map_or((0.0, 0.0), |display| (display.rect.x, display.rect.y));
        self.state.control_panel.as_ref()?.hit_for_visit(
            visit,
            self.state.cursor_x - x,
            self.state.cursor_y - y,
        )
    }

    /// Pointer moved to the current cursor position. Returns true when it is
    /// over the panel (the scene must not see it).
    pub(super) fn panel_pointer_moved(&mut self, secondary: Option<usize>) -> bool {
        let Some((visit, window, display)) = self.panel_target() else {
            self.state.panel_input.hovered = None;
            return false;
        };
        let hit = if window == secondary {
            self.panel_hit_on_display(visit, display)
        } else {
            None
        };
        // Hover tracks rows, tiles and chips; the bare panel is no target.
        let hover = hit.clone().filter(|t| *t != PanelHitTarget::Panel);
        let previous = self
            .state
            .panel_input
            .hovered
            .as_ref()
            .filter(|(seen, _)| *seen == visit);
        if hover.as_ref() != previous.map(|(_, target)| target) {
            self.state.panel_input.hovered = hover.clone().map(|target| (visit, target));
            self.send_panel_event(visit, PanelEvent::Hover(hover));
        }
        hit.is_some()
    }

    /// Left button edge. Returns true when the panel owns it.
    pub(super) fn panel_left_button(&mut self, pressed: bool, secondary: Option<usize>) -> bool {
        let hit = self.panel_hit_for_visit(secondary);
        if pressed {
            self.state.panel_input.pressed = hit;
            let Some((visit, target)) = self.state.panel_input.pressed.as_ref() else {
                return false;
            };
            // Ordinary panel buttons retain the external app's focus. A text
            // field/search click can retry focus refused on panel opening.
            if let Some(window) = self.panel_window(secondary)
                && !window_is_foreground(window)
                && self
                    .state
                    .control_panel
                    .as_ref()
                    .is_some_and(|panel| panel.accepts_text(*visit, target))
            {
                focus_window_for_text_input(window);
            }
            return true;
        }
        // The panel owns the release of its press even if that visit ended.
        let Some((visit, target)) = self.state.panel_input.pressed.take() else {
            return false;
        };
        if let Some((hit_visit, hit_target)) = hit
            && hit_visit == visit
            && hit_target == target
        {
            self.send_panel_event(visit, PanelEvent::Click(target));
        }
        true
    }

    /// A right, middle or other button over the panel does nothing, and the
    /// scene must not see it either (no context menu for a widget under the
    /// panel), including the release of a press that began over it. Returns
    /// true when the panel owns the edge.
    pub(super) fn panel_other_button(
        &mut self,
        button: winit::event::MouseButton,
        pressed: bool,
        secondary: Option<usize>,
    ) -> bool {
        let over = self.panel_hit(secondary).is_some();
        let held = &mut self.state.panel_input.other_pressed;
        let was_held = held.contains(&button);
        held.retain(|b| *b != button);
        if pressed {
            if over {
                held.push(button);
            }
            return over;
        }
        was_held || over
    }

    /// Wheel over the panel scrolls it. Returns true when the panel owns it.
    pub(super) fn panel_wheel(&mut self, dy: f32, secondary: Option<usize>) -> bool {
        let Some((visit, _)) = self.panel_hit_for_visit(secondary) else {
            return false;
        };
        self.send_panel_event(visit, PanelEvent::Scroll(dy));
        true
    }

    /// The panel window gained or lost keyboard focus.
    pub(super) fn panel_window_focus(&self, secondary: Option<usize>, focused: bool) {
        if let Some(visit) = self.panel_visit_on_window(secondary) {
            self.send_panel_event(visit, PanelEvent::WindowFocus(focused));
        }
    }

    /// The panel target under the cursor, if any.
    fn panel_hit_at_cursor(&self) -> Option<(NonZeroU64, PanelHitTarget)> {
        // Both winit and raw click-through motion use scene coordinates.
        let (visit, _, display) = self.panel_target()?;
        self.panel_hit_on_display(visit, display)
            .map(|hit| (visit, hit))
    }

    fn panel_window(&self, secondary: Option<usize>) -> Option<&winit::window::Window> {
        match secondary {
            Some(index) => self
                .state
                .secondaries
                .get(index)
                .map(|display| display.window.as_ref()),
            None => self.state.window.as_deref(),
        }
    }

    /// True while the open panel should capture the pointer at the cursor.
    pub(super) fn panel_captures_cursor(&self) -> bool {
        self.panel_hit_at_cursor().is_some()
    }

    /// Over the open panel, whether a press would act: chips, tiles, steppers,
    /// Reset and rows do; search, text fields and bare panel do not. `None`
    /// off the panel.
    pub(super) fn panel_pressable_at_cursor(&self) -> Option<bool> {
        let (visit, hit) = self.panel_hit_at_cursor()?;
        let panel = self.state.control_panel.as_ref()?;
        Some(
            !matches!(hit, PanelHitTarget::Search | PanelHitTarget::Panel)
                && !panel.accepts_text(visit, &hit),
        )
    }

    fn focus_panel_on_window(&mut self, secondary: Option<usize>) -> bool {
        self.select_text_input_window(secondary);
        self.panel_window(secondary).is_none_or(|window| {
            focus_window_for_text_input(window);
            window_is_foreground(window)
        })
    }

    /// Synchronize the latest opening even if a close and reopen landed in
    /// the same winit turn. An unchanged visit costs one atomic load.
    pub(super) fn sync_panel_focus(&mut self) {
        let panel = self.state.control_panel.as_ref();
        let observed = self.state.panel_input.visit;
        let latest = panel.and_then(ControlPanelHandle::open_visit);
        if latest == observed {
            if let Some(visit) = latest {
                let target_window = self.panel_target().map(|(_, secondary, _)| secondary);
                if target_window != self.state.panel_input.window {
                    self.state.panel_input.window = target_window;
                    self.state.panel_input.pressed = None;
                    self.state.panel_input.hovered = None;
                    if let Some(secondary) = target_window {
                        let focused = self.focus_panel_on_window(secondary);
                        self.send_panel_event(visit, PanelEvent::WindowFocus(focused));
                    }
                    self.push_focus_ring_owner();
                    self.update_overlay_cursor_hittest();
                }
            }
            return;
        }
        let opening = latest.and_then(|_| panel.and_then(ControlPanelHandle::opening));
        let visit = opening.as_ref().map(|(visit, _)| *visit);
        if visit == observed {
            return;
        }
        self.state.panel_input.visit = visit;
        if let Some((visit, location)) = opening {
            self.blur_notification_reply();
            self.state.answer_keyboard.focus = None;
            self.state.input_processor.chrome_feedback_cancel_pending = true;
            let secondary = self.panel_display_target(location.display.as_deref()).0;
            self.state.panel_input.window = Some(secondary);
            // A coalesced reopen keeps the outer origin if HUD already has
            // focus. If an external app is in front now, the focus take
            // records it. Tray visits carry the origin from click time.
            let tray_origin = location
                .tray
                .map(|tray| super::native::tray_focus_return(tray.origin));
            let focused = self.focus_panel_on_window(secondary);
            if let Some(origin) = tray_origin {
                super::native::redirect_focus_return(origin);
            }
            if !focused {
                tracing::warn!(
                    "control panel: Windows refused keyboard focus; click the panel to type"
                );
            }
            self.send_panel_event(visit, PanelEvent::WindowFocus(focused));
        } else {
            self.state.panel_input.window = None;
            if self.state.answer_keyboard.focus.is_none()
                && self.state.answer_keyboard.return_key.is_none()
            {
                super::native::restore_foreground();
            }
        }
        self.update_overlay_cursor_hittest();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, logical: Key, mods: ModifiersState) -> Option<PanelKey> {
        panel_key(PhysicalKey::Code(code), &logical, mods)
    }

    /// Navigation keys, Alt+digit/letter accelerators and Ctrl+−/= map to
    /// panel keys; plain letters are typing, not keys.
    #[test]
    fn keys_map_to_panel_keys() {
        let none = ModifiersState::empty();
        let named = |n| Key::Named(n);
        assert_eq!(
            key(KeyCode::ArrowDown, named(NamedKey::ArrowDown), none),
            Some(PanelKey::Down)
        );
        assert_eq!(
            key(KeyCode::Tab, named(NamedKey::Tab), ModifiersState::SHIFT),
            Some(PanelKey::BackTab)
        );
        assert_eq!(
            key(KeyCode::Escape, named(NamedKey::Escape), none),
            Some(PanelKey::Escape)
        );
        assert_eq!(
            key(
                KeyCode::Digit3,
                Key::Character("3".into()),
                ModifiersState::ALT
            ),
            Some(PanelKey::Section(3))
        );
        assert_eq!(
            key(
                KeyCode::KeyH,
                Key::Character("h".into()),
                ModifiersState::ALT
            ),
            Some(PanelKey::Alt('h'))
        );
        assert_eq!(
            key(
                KeyCode::Equal,
                Key::Character("=".into()),
                ModifiersState::CONTROL
            ),
            Some(PanelKey::ZoomIn)
        );
        assert_eq!(
            key(
                KeyCode::Minus,
                Key::Character("-".into()),
                ModifiersState::CONTROL
            ),
            Some(PanelKey::ZoomOut)
        );
        assert_eq!(
            key(
                KeyCode::KeyF,
                Key::Character("f".into()),
                ModifiersState::CONTROL
            ),
            Some(PanelKey::Find)
        );
        assert_eq!(key(KeyCode::KeyH, Key::Character("h".into()), none), None);
        assert_eq!(
            key(
                KeyCode::Space,
                named(NamedKey::Space),
                ModifiersState::CONTROL
            ),
            None
        );
    }
}

#[cfg(test)]
pub(super) mod panel_task_tests {
    use crate::shell::control_panel::{
        ControlPanelDeps, ControlPanelHandle, PanelEvent, PanelKey, PauseControl, default_sections,
        spawn_control_panel,
    };
    use crate::windowed::WindowedRuntimeState;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tze_hud_compositor::{ControlPanelModel, PanelHitTarget};
    use tze_hud_compositor::{PanelBody, PanelFocus, PanelPart, PanelTone};
    use tze_hud_scene::config::{ChordRole, HudChords};
    use tze_hud_scene::render_wake::RenderWakeNotifier;
    use tze_hud_scene::types::LeaseState;

    #[derive(Default)]
    struct TestClipboard {
        text: Option<String>,
        writes: Vec<String>,
        reads: usize,
        read_gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
        fail: bool,
    }

    pub(in crate::windowed) struct Fixture {
        state: WindowedRuntimeState,
        pub(in crate::windowed) panel: ControlPanelHandle,
        wakes: Arc<AtomicUsize>,
        main_work: RenderWakeNotifier,
        main_work_calls: Arc<AtomicUsize>,
        clipboard: Arc<Mutex<TestClipboard>>,
    }

    pub(in crate::windowed) fn fixture() -> Fixture {
        fixture_with(default_sections)
    }

    fn fixture_with(
        sections: impl FnOnce(&ControlPanelDeps) -> Vec<Box<dyn crate::shell::control_panel::Section>>,
    ) -> Fixture {
        fixture_with_clock(sections, Arc::new(tze_hud_scene::SystemClock::new()))
    }

    fn fixture_with_clock(
        sections: impl FnOnce(&ControlPanelDeps) -> Vec<Box<dyn crate::shell::control_panel::Section>>,
        clock: Arc<dyn tze_hud_scene::Clock>,
    ) -> Fixture {
        fixture_with_display_probe(
            sections,
            clock,
            Arc::new(crate::question_placement::Win32Probe),
        )
    }

    fn fixture_with_display_probe(
        sections: impl FnOnce(&ControlPanelDeps) -> Vec<Box<dyn crate::shell::control_panel::Section>>,
        clock: Arc<dyn tze_hud_scene::Clock>,
        display_probe: Arc<dyn crate::question_placement::DisplayProbe>,
    ) -> Fixture {
        let state = WindowedRuntimeState::new_headless_with_clock(clock);
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        let render_wake = RenderWakeNotifier::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        });
        let main_work_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&main_work_calls);
        let real_main_work = state.wake.main_work_notifier();
        let main_work = RenderWakeNotifier::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            real_main_work.notify();
        });
        let clipboard = Arc::new(Mutex::new(TestClipboard::default()));
        let deps = ControlPanelDeps {
            display_probe,
            display_layout: Arc::clone(&state.placement_layout),
            clipboard: crate::clipboard::Clipboard {
                read: {
                    let clipboard = Arc::clone(&clipboard);
                    Arc::new(move || {
                        let (gate, result) = {
                            let mut clipboard = clipboard.lock().unwrap();
                            clipboard.reads += 1;
                            (
                                clipboard.read_gate.clone(),
                                if clipboard.fail {
                                    Err("Clipboard is busy".to_owned())
                                } else {
                                    Ok(clipboard.text.clone())
                                },
                            )
                        };
                        if let Some(gate) = gate {
                            let (released, changed) = &*gate;
                            let released = released.lock().unwrap();
                            let (_released, timeout) = changed
                                .wait_timeout_while(released, Duration::from_secs(5), |released| {
                                    !*released
                                })
                                .unwrap();
                            if timeout.timed_out() {
                                return Err("Test clipboard gate timed out".into());
                            }
                        }
                        result
                    })
                },
                write: {
                    let clipboard = Arc::clone(&clipboard);
                    Arc::new(move |text| {
                        let mut clipboard = clipboard.lock().unwrap();
                        if clipboard.fail {
                            return Err("Clipboard is busy".to_owned());
                        }
                        clipboard.text = Some(text.to_owned());
                        clipboard.writes.push(text.to_owned());
                        Ok(())
                    })
                },
            },
            scene: Arc::clone(&state.shared_state.try_lock().expect("fresh state").scene),
            pause: PauseControl::new(
                Arc::clone(&state.shared_state),
                Arc::clone(&state.chrome_state),
                Arc::clone(&state.safe_mode_atomic),
                render_wake.clone(),
                Some(state.portal_projection_driver.portal_handle()),
                main_work.clone(),
            ),
            chords: crate::shell::control_panel::chords::ChordControl::fixed(HudChords::default()),
            pairing: None,
            agents: None,
            connect: None,
            runtime: None,
            appearance: None,
            render_wake,
            main_wake: Default::default(),
        };
        let sections = sections(&deps);
        let panel = spawn_control_panel(
            &tokio::runtime::Handle::current(),
            deps,
            sections,
            state.shutdown.clone(),
        );
        Fixture {
            state,
            panel,
            wakes,
            main_work,
            main_work_calls,
            clipboard,
        }
    }

    impl Fixture {
        fn paused(&self) -> bool {
            self.state.safe_mode_atomic.load(Ordering::Acquire)
        }

        /// Send `event` and wait until the task has handled it (a Refresh
        /// round trip republishes nothing when the model is unchanged, so
        /// poll the observable state instead).
        async fn send_and_wait(&self, event: PanelEvent, done: impl Fn(&Self) -> bool) {
            assert!(self.panel.send(event));
            for _ in 0..200 {
                if done(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("panel never reached the expected state");
        }

        fn model(&self) -> Option<ControlPanelModel> {
            self.panel.current_model()
        }
    }

    /// The pause chord pauses agents (suspending leases) and opens the panel;
    /// pressing it again resumes and closes. Drives the production task
    /// against the headless runtime's real scene and safe-mode flag.
    #[tokio::test(flavor = "multi_thread")]
    async fn portal_liveness_paused_during_safe_mode() {
        use tze_hud_portal::hub::{PortalHub, PortalKey, PortalLimits, Publish};
        use tze_hud_scene::{Clock, TestClock};

        // Wall time can rewind independently; monotonic observations never do.
        #[derive(Debug)]
        struct DivergentClock {
            wall: TestClock,
            mono: std::sync::atomic::AtomicU64,
        }
        impl Clock for DivergentClock {
            fn now_us(&self) -> u64 {
                self.wall.now_us()
            }
            fn monotonic_us(&self) -> u64 {
                self.mono.fetch_add(1, Ordering::Relaxed)
            }
        }
        let clock = Arc::new(DivergentClock {
            wall: TestClock::new(1_000),
            mono: std::sync::atomic::AtomicU64::new(9_000_000_000_000),
        });
        assert!(clock.monotonic_us() > clock.now_us());
        let mut f = fixture_with_clock(default_sections, clock.clone());
        let lease_id = f
            .state
            .shared_state
            .lock()
            .await
            .scene
            .lock()
            .await
            .grant_lease("agent", 60_000);
        let lease_state = || async {
            let st = f.state.shared_state.lock().await;
            let scene = st.scene.lock().await;
            scene.leases[&lease_id].state
        };

        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| {
            f.paused() && f.panel.is_open()
        })
        .await;
        assert_eq!(lease_state().await, LeaseState::Suspended);
        assert!(f.state.chrome_state.read().unwrap().safe_mode_active);
        let model = f.model().expect("panel open");
        assert_eq!(model.tiles[1].id, "agents.pause");
        assert_eq!(
            model.tiles[1].emphasis,
            PanelTone::Caution,
            "paused tile is caution"
        );
        assert_eq!(model.hint_end, "Esc close and resume");

        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| {
            !f.paused() && !f.panel.is_open()
        })
        .await;
        assert_eq!(lease_state().await, LeaseState::Active);
        assert!(f.model().is_none());

        let portals = f.state.portal_projection_driver.portal_handle();
        let scene_handle = Arc::clone(&f.state.shared_state.lock().await.scene);
        assert!(Arc::ptr_eq(
            &portals.clock,
            &scene_handle.lock().await.clock()
        ));
        *portals.hub.lock().unwrap() = PortalHub::new(PortalLimits {
            input_ttl_us: 80_000_000,
            ..Default::default()
        });
        let mcp = tze_hud_mcp::McpServer::with_shared_scene(Arc::clone(&scene_handle))
            .with_config(tze_hud_mcp::McpConfig::with_psk("panel-test"))
            .with_portals(portals.clone())
            .with_safe_mode(Arc::clone(&f.state.safe_mode_atomic));
        async fn call(
            mcp: &tze_hud_mcp::McpServer,
            name: &str,
            arguments: serde_json::Value,
        ) -> serde_json::Value {
            let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}).to_string();
            serde_json::from_str(
                &mcp.dispatch(&body, &mcp.caller_context(Some("panel-test".into())))
                    .await,
            )
            .unwrap()
        }
        assert_eq!(
            call(
                &mcp,
                "hud_publish",
                serde_json::json!({"surface":"portal:mcp", "content":"before"})
            )
            .await["result"]["isError"],
            serde_json::Value::Null
        );
        // Separate agent identities let one genuine poll refresh exactly one row.
        let key = |id: &str| PortalKey::new(id, id);
        let publish = |id: &str| {
            portals
                .hub
                .lock()
                .unwrap()
                .publish_with_hold(
                    &key(id),
                    Publish {
                        text: Some(id.into()),
                        ..Default::default()
                    },
                    None,
                    clock.now_us(),
                )
                .unwrap()
        };
        for id in [
            "idle",
            "finite",
            "indefinite",
            "polled",
            "cancelled",
            "orphan",
            "recovered",
            "replace",
            "dismiss",
            "input",
            "max",
        ] {
            publish(id);
        }
        {
            let mut hub = portals.hub.lock().unwrap();
            hub.hold(&key("finite"), 50_000, clock.now_us()).unwrap();
            hub.hold(&key("indefinite"), 0, clock.now_us()).unwrap();
            hub.hold(&key("max"), 0, clock.now_us()).unwrap();
            hub.submit_reply(&key("input"), "expires while paused".into(), clock.now_us())
                .unwrap();
        }
        let (tiles, leases, tab) = {
            let mut scene = scene_handle.lock().await;
            let tab = scene.create_tab("Portals", 1).unwrap();
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            let tiles: std::collections::BTreeMap<_, _> = scene
                .tiles
                .values()
                .filter_map(|tile| {
                    let identity = &scene
                        .overlay
                        .portal_surfaces
                        .get(&tile.id)?
                        .identity
                        .session_id;
                    Some((identity.rsplit('/').next()?.to_owned(), tile.id))
                })
                .collect();
            let leases: std::collections::BTreeMap<_, _> = tiles
                .iter()
                .map(|(id, tile)| (id.clone(), scene.tiles[tile].lease_id))
                .collect();
            (tiles, leases, tab)
        };
        clock.wall.advance(10_000);
        // Accepted but unpainted before pause; the driver must not grant around it.
        publish("unrendered");
        for id in ["orphan", "recovered"] {
            portals
                .hub
                .lock()
                .unwrap()
                .degrade(&key(id), clock.now_us());
            scene_handle
                .lock()
                .await
                .disconnect_lease(&leases[id], clock.now_millis())
                .unwrap();
        }
        let input_expiry = portals
            .hub
            .lock()
            .unwrap()
            .get(&key("input"))
            .unwrap()
            .inputs[0]
            .expires_us;
        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| f.paused())
            .await;
        let pause = PauseControl::new(
            Arc::clone(&f.state.shared_state),
            Arc::clone(&f.state.chrome_state),
            Arc::clone(&f.state.safe_mode_atomic),
            Default::default(),
            Some(portals.clone()),
            f.main_work.clone(),
        );
        pause.set(true).await;
        let refused = call(
            &mcp,
            "hud_publish",
            serde_json::json!({"surface":"portal:mcp", "content":"rejected"}),
        )
        .await;
        assert_eq!(refused["result"]["isError"], true);
        assert!(refused.to_string().contains("SAFE_MODE_ACTIVE"));
        clock.wall.advance(20_000);
        {
            let mut hub = portals.hub.lock().unwrap();
            hub.poll_input("polled", &[], Some(0), clock.now_us());
            hub.poll_input("recovered", &[], Some(0), clock.now_us());
            let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let request = hub
                .begin_input_poll("cancelled", 5_000_000, clock.now_us(), Arc::clone(&active))
                .unwrap()
                .unwrap();
            active.store(false, Ordering::Release);
            hub.end_input_poll("cancelled", request);
            hub.clear(&key("replace")).unwrap();
        }
        {
            let mut scene = scene_handle.lock().await;
            f.state
                .portal_projection_driver
                .viewer_dismiss_tile(&mut scene, tiles["dismiss"]);
        }
        clock.wall.advance(80_000);
        let resume_wall = clock.now_us();
        {
            let mut scene = scene_handle.lock().await;
            scene.expire_leases();
            let version = scene.version;
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            assert_eq!(scene.leases[&leases["idle"]].state, LeaseState::Suspended);
            assert!(!scene.tiles.contains_key(&tiles["orphan"]));
            assert!(
                !scene.tiles.contains_key(&tiles["recovered"]),
                "poll recovery cannot extend pre-existing scene grace"
            );
            assert!(!scene.tiles.contains_key(&tiles["replace"]));
            assert!(!scene.tiles.contains_key(&tiles["dismiss"]));
            assert_eq!(scene.tiles.len(), tiles.len() - 4);
            // A second idle paused drain neither consumes readiness nor mutates pixels.
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            assert!(scene.version >= version);
            let settled_version = scene.version;
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            assert_eq!(scene.version, settled_version);
            let hub = portals.hub.lock().unwrap();
            assert!(hub.get(&key("unrendered")).unwrap().dirty);
            assert!(hub.get(&key("input")).unwrap().inputs.is_empty());
            assert_eq!(hub.get(&key("idle")).unwrap().transcript[0].text, "idle");
            assert!(
                !scene
                    .overlay
                    .portal_surfaces
                    .values()
                    .any(|surface| surface.identity.session_id.ends_with("/unrendered"))
            );
            drop(hub);
            let deadline = f
                .state
                .portal_projection_driver
                .next_wake_deadline(&scene)
                .unwrap();
            assert!(
                deadline.wall_us > resume_wall,
                "blocked render/cue debt cannot spin on a past deadline"
            );
        }
        let readiness = f.main_work_calls.load(Ordering::SeqCst);
        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| {
            !f.paused() && !f.panel.is_open()
        })
        .await;
        assert_eq!(f.main_work_calls.load(Ordering::SeqCst), readiness + 1);
        let readiness = f.main_work_calls.load(Ordering::SeqCst);
        pause.set(false).await;
        assert_eq!(
            f.main_work_calls.load(Ordering::SeqCst),
            readiness,
            "idempotent exit adds no readiness"
        );
        assert!(
            !publish("replace").reattached,
            "explicit clear starts a fresh attach"
        );
        assert!(
            publish("dismiss").reattached,
            "runtime dismiss retains a tombstone"
        );
        {
            let mut scene = scene_handle.lock().await;
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            assert_eq!(scene.tiles[&tiles["idle"]].lease_id, leases["idle"]);
            assert_eq!(scene.leases[&leases["idle"]].state, LeaseState::Active);
            assert_eq!(
                portals
                    .hub
                    .lock()
                    .unwrap()
                    .get(&key("unrendered"))
                    .unwrap()
                    .unread,
                0
            );
        }
        {
            let mut hub = portals.hub.lock().unwrap();
            assert!(hub.sweep(resume_wall + 19_999_999).is_empty());
            hub.sweep(resume_wall + 20_000_000);
            for id in ["idle", "cancelled"] {
                assert!(hub.get(&key(id)).unwrap().degraded_since_us.is_some());
            }
            assert!(hub.get(&key("polled")).unwrap().degraded_since_us.is_none());
            hub.sweep(resume_wall + 30_000_000);
            assert!(
                hub.get(&key("polled")).unwrap().degraded_since_us.is_some(),
                "a genuine paused poll gets 30 s, without credit for the remaining pause"
            );
            assert!(hub.get(&key("finite")).unwrap().degraded_since_us.is_none());
            hub.sweep(resume_wall + 40_000_000);
            assert!(hub.get(&key("finite")).unwrap().degraded_since_us.is_some());
            assert!(
                hub.get(&key("indefinite"))
                    .unwrap()
                    .degraded_since_us
                    .is_none()
            );
            assert_eq!(input_expiry, 81_000_000, "input TTL was never shifted");
        }
        // Maximum suspension still reaps a healthy scene surface and tombstones
        // its hub attachment. Resume must not grant it a replacement lease.
        pause.set(true).await;
        clock
            .wall
            .advance(tze_hud_scene::SceneGraph::DEFAULT_MAX_SUSPENSION_MS + 1);
        {
            let mut scene = scene_handle.lock().await;
            scene.expire_leases();
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            assert!(portals.hub.lock().unwrap().get(&key("max")).is_none());
        }
        pause.set(false).await;
        {
            let mut scene = scene_handle.lock().await;
            f.state.portal_projection_driver.drain(
                &mut scene,
                &mut f.state.input_processor,
                Some(tab),
            );
            assert!(!scene.tiles.contains_key(&tiles["max"]));
        }
        // Rewind wall time independently of monotonically increasing readings;
        // saturating deadlines near u64::MAX must never wrap into the past.
        for (start, paused_at, resumed_at) in [
            (100_000_000, 110_000_000, 50_000_000),
            (
                u64::MAX - 40_000_000,
                u64::MAX - 30_000_000,
                u64::MAX - 10_000_000,
            ),
        ] {
            clock.wall.set_us(start);
            *portals.hub.lock().unwrap() = PortalHub::new(PortalLimits::default());
            *scene_handle.lock().await =
                tze_hud_scene::SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
            publish("remaining");
            clock.wall.set_us(paused_at);
            pause.set(true).await;
            pause.set(true).await;
            clock.wall.set_us(resumed_at);
            pause.set(false).await;
            pause.set(false).await;
            let deadline = resumed_at.saturating_add(20_000_000);
            let mut hub = portals.hub.lock().unwrap();
            hub.take_due(resumed_at);
            assert_eq!(hub.next_deadline().unwrap().at_us, deadline);
            assert!(hub.sweep(deadline - 1).is_empty());
            hub.sweep(deadline);
            assert!(
                hub.get(&key("remaining"))
                    .unwrap()
                    .degraded_since_us
                    .is_some()
            );
        }
        // Poison refuses agent work but never vetoes local pause/resume.
        let hub = Arc::clone(&portals.hub);
        let _ = std::thread::spawn(move || {
            let _guard = hub.lock().unwrap();
            panic!("poison fixture");
        })
        .join();
        pause.set(true).await;
        assert!(f.paused());
        assert_eq!(
            f.state
                .portal_projection_driver
                .next_wake_deadline(&*scene_handle.lock().await),
            None
        );
        pause.set(false).await;
        assert!(!f.paused());
    }

    /// The panel chord opens without pausing; the pause tile pauses in place;
    /// Esc closes and resumes.
    #[tokio::test(flavor = "multi_thread")]
    async fn panel_chord_opens_running_and_escape_closes_and_resumes() {
        let f = fixture();
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        assert!(!f.paused());

        // The pause flag can change before the panel publishes the click's focus.
        let tile = PanelHitTarget::Tile(1, PanelPart::Body);
        f.send_and_wait(PanelEvent::Click(tile), |f| {
            f.paused() && f.model().is_some_and(|m| m.focus == PanelFocus::Tile(1))
        })
        .await;
        assert!(f.panel.is_open(), "pausing from the panel keeps it open");

        // The pause chord on a panel opened by the panel chord only toggles.
        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| !f.paused())
            .await;
        assert!(f.panel.is_open());
        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| f.paused())
            .await;

        f.send_and_wait(PanelEvent::Key(PanelKey::Escape), |f| !f.panel.is_open())
            .await;
        assert!(!f.paused(), "closing always resumes");

        use crate::shell::control_panel::TrayCommand;
        let tray = |command| PanelEvent::Tray(command, Default::default());
        f.send_and_wait(tray(TrayCommand::OpenPanel), |f| f.panel.is_open())
            .await;
        f.send_and_wait(tray(TrayCommand::TogglePanel), |f| !f.panel.is_open())
            .await;
        // Tray Pause works from a closed panel. Resume also closes a panel
        // regardless of which entry point originally opened it.
        f.send_and_wait(tray(TrayCommand::Pause), |f| {
            f.paused() && f.panel.is_open()
        })
        .await;
        f.send_and_wait(tray(TrayCommand::Resume), |f| {
            !f.paused() && !f.panel.is_open()
        })
        .await;
        let shutdown = f.state.shutdown.clone();
        f.panel.set_quit(Arc::new(move || {
            shutdown.trigger(crate::threads::ShutdownReason::Clean)
        }));
        f.send_and_wait(tray(TrayCommand::Quit), |f| f.state.shutdown.is_triggered())
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn panel_owns_its_opening_monitor_until_close() {
        use crate::question_placement::{DisplayProbe, Foreground, NotificationState};
        use crate::shell::control_panel::{TrayCommand, TrayFocusOrigin, TrayVisit};
        use crate::windowed::WinitApp;
        use tze_hud_compositor::{DisplayLayout, DisplayRect, estimate_control_panel_geometry};
        use tze_hud_scene::Rect;
        use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

        #[derive(Debug)]
        struct Probe(Mutex<&'static str>, AtomicUsize);
        impl DisplayProbe for Probe {
            fn foreground(&self) -> Option<Foreground> {
                self.1.fetch_add(1, Ordering::Relaxed);
                Some(Foreground {
                    display: self.0.lock().unwrap().to_string(),
                    window: 1,
                })
            }
            fn pointer_display(&self) -> Option<String> {
                None
            }
            fn notification_state(&self) -> Option<NotificationState> {
                None
            }
            fn fills_monitor(&self, _: &Foreground) -> bool {
                false
            }
        }

        let probe = Arc::new(Probe(Mutex::new(r"\\.\DISPLAY3"), AtomicUsize::new(0)));
        let f = fixture_with_display_probe(
            default_sections,
            Arc::new(tze_hud_scene::SystemClock::new()),
            probe.clone(),
        );
        let primary = Rect::new(0.0, 0.0, 1280.0, 720.0);
        let secondary = Rect::new(-880.0, 108.0, 880.0, 500.0);
        *f.state.placement_layout.lock().unwrap() = DisplayLayout::new(
            vec![
                DisplayRect {
                    name: "DISPLAY1".into(),
                    rect: primary,
                    primary: true,
                },
                DisplayRect {
                    name: "DISPLAY3".into(),
                    rect: secondary,
                    primary: false,
                },
            ],
            &Default::default(),
        );
        let panel = f.panel;
        let mut app = WinitApp { state: f.state };
        app.state.control_panel = Some(panel.clone());

        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("panel opens on DISPLAY3", || panel.is_open()).await;
        app.sync_panel_focus();
        app.push_focus_ring_owner();
        assert_eq!(app.state.keyboard_window, Some(0));
        assert!(app.panel_visit_on_window(Some(0)).is_some());
        assert!(app.panel_visit_on_window(None).is_none());
        assert!(!app.panel_text(None, "wrong display"));
        assert_eq!(
            app.state
                .surface_ui
                .lock()
                .unwrap()
                .panel_display
                .as_deref(),
            Some("DISPLAY3")
        );

        let geometry = estimate_control_panel_geometry(
            &Default::default(),
            &panel.current_model().unwrap(),
            secondary.width,
            secondary.height,
        );
        assert!(geometry.max_scroll > 0.0);
        let search = geometry
            .hits
            .iter()
            .find(|hit| hit.target == PanelHitTarget::Search)
            .unwrap()
            .rect;
        panel.set_geometry(panel.open_visit().unwrap(), 1, || geometry);
        app.state.cursor_x = secondary.x + search.x + search.w * 0.5;
        app.state.cursor_y = secondary.y + search.y + search.h * 0.5;
        assert_eq!(app.panel_hit(Some(0)), Some(PanelHitTarget::Search));
        assert!(app.panel_captures_cursor());
        assert!(!app.panel_wheel(120.0, None));
        assert!(app.panel_wheel(120.0, Some(0)));
        wait("secondary wheel scrolls", || {
            panel.current_model().unwrap().scroll_px > 0.0
        })
        .await;
        assert!(app.panel_left_button(true, Some(0)));
        assert!(app.panel_left_button(false, Some(0)));

        *probe.0.lock().unwrap() = "DISPLAY1";
        app.handle_window_focus_with_foreground(Some(0), false, false);
        wait("secondary lost focus", || {
            panel.current_model().unwrap().notice.is_some()
        })
        .await;
        assert_eq!(app.panel_display_name().as_deref(), Some("DISPLAY3"));
        assert_eq!(probe.1.load(Ordering::Relaxed), 1);
        assert!(app.panel_key_input(
            Some(0),
            PhysicalKey::Code(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
        ));
        wait("panel closed", || !panel.is_open()).await;
        // The task can publish the next opening before winit observes close.
        app.push_focus_ring_owner();
        assert_eq!(app.state.surface_ui.lock().unwrap().panel_display, None);

        for role in [ChordRole::Pause, ChordRole::Pairing, ChordRole::Panel] {
            panel.send(PanelEvent::Chord(role));
            wait("reopen re-samples foreground", || panel.is_open()).await;
            app.sync_panel_focus();
            assert_eq!(app.panel_display_name().as_deref(), Some("DISPLAY1"));
            assert_eq!(app.state.keyboard_window, None);
            panel.send(PanelEvent::Key(PanelKey::Escape));
            wait("chord-opened panel closed", || !panel.is_open()).await;
            app.sync_panel_focus();
        }

        *probe.0.lock().unwrap() = "DISPLAY3";
        let visit = TrayVisit {
            display: Some("DISPLAY1".into()),
            origin: TrayFocusOrigin::Replace(Some(11)),
        };
        for command in [
            TrayCommand::TogglePanel,
            TrayCommand::OpenPanel,
            TrayCommand::Pause,
        ] {
            panel.send(PanelEvent::Tray(command, visit.clone()));
            wait("tray opens on its click monitor", || panel.is_open()).await;
            app.sync_panel_focus();
            assert_eq!(app.panel_display_name().as_deref(), Some("DISPLAY1"));
            assert_eq!(panel.opening().unwrap().1.tray, Some(visit.clone()));
            panel.send(PanelEvent::Key(PanelKey::Escape));
            wait("tray-opened panel closed", || !panel.is_open()).await;
            app.sync_panel_focus();
        }
        assert_eq!(
            probe.1.load(Ordering::Relaxed),
            4,
            "tray never reads foreground"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn coalesced_panel_reopen_restores_identical_hit_geometry() {
        use crate::windowed::WinitApp;
        use tze_hud_compositor::PanelPart;

        let f = fixture();
        let panel = f.panel;
        let mut app = WinitApp { state: f.state };
        app.state.control_panel = Some(panel.clone());
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("panel opens", || panel.is_open()).await;
        app.sync_panel_focus();

        let mut seen = 0;
        let first = panel.model_if_changed(&mut seen).unwrap().unwrap();
        let geometry = tze_hud_compositor::estimate_control_panel_geometry(
            &Default::default(),
            &first.model,
            1280.0,
            720.0,
        );
        let tile = first
            .model
            .tiles
            .iter()
            .position(|tile| tile.id == "visibility.hide_all")
            .unwrap();
        let target = PanelHitTarget::Tile(tile, PanelPart::Body);
        let rect = geometry
            .hits
            .iter()
            .find(|hit| hit.target == target)
            .unwrap()
            .rect;
        let point = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
        (app.state.cursor_x, app.state.cursor_y) = point;
        panel.set_geometry(first.visit, 1, || geometry.clone());
        assert_eq!(panel.hit(point.0, point.1), Some(target.clone()));
        assert!(app.panel_left_button(true, None));

        panel.send(PanelEvent::Key(PanelKey::Escape));
        wait("panel closes", || !panel.is_open()).await;
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("panel reopens", || panel.is_open()).await;
        let second = panel.model_if_changed(&mut seen).unwrap().unwrap();
        assert_ne!(first.visit, second.visit);
        assert_eq!(first.model, second.model);
        assert_eq!(first.display, second.display);

        panel.set_geometry(first.visit, 2, || panic!("stale geometry rebuilt"));
        assert_eq!(panel.hit(point.0, point.1), None);
        panel.set_geometry(second.visit, 1, || geometry);
        assert_eq!(panel.hit(point.0, point.1), Some(target.clone()));

        assert!(
            app.panel_left_button(false, None),
            "old press owns its release"
        );
        app.sync_panel_focus();
        assert_eq!(app.state.panel_input.visit, Some(second.visit));
        panel.send_for_visit(first.visit, PanelEvent::Click(target));
        panel.send_for_visit(second.visit, PanelEvent::Text("current visit".into()));
        wait("current visit handles input", || {
            panel.current_model().unwrap().query == "current visit"
        })
        .await;
        let scene = Arc::clone(&app.state.shared_state.lock().await.scene);
        assert_eq!(scene.lock().await.owner_hidden(), Default::default());

        // Ordinary model publication does not start a new visit.
        assert_eq!(
            panel.model_if_changed(&mut seen).unwrap().unwrap().visit,
            second.visit
        );
    }

    #[tokio::test]
    async fn panel_input_queued_for_an_old_opening_is_dropped() {
        use crate::windowed::WinitApp;
        use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

        let f = fixture();
        let panel = f.panel;
        let mut app = WinitApp { state: f.state };
        app.state.control_panel = Some(panel.clone());
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("panel opens", || panel.is_open()).await;
        let visit = panel.open_visit().unwrap();
        let geometry = tze_hud_compositor::estimate_control_panel_geometry(
            &Default::default(),
            &panel.current_model().unwrap(),
            800.0,
            480.0,
        );
        let search = geometry
            .hits
            .iter()
            .find(|hit| hit.target == PanelHitTarget::Search)
            .unwrap()
            .rect;
        panel.set_geometry(visit, 1, || geometry);
        (app.state.cursor_x, app.state.cursor_y) = (search.x + 1.0, search.y + 1.0);
        let scene = Arc::clone(&app.state.shared_state.lock().await.scene);

        // This current-thread runtime leaves the task's queue untouched until
        // we yield. The window still routes the input against the old visit.
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        assert!(app.panel_key_input(
            None,
            PhysicalKey::Code(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
        ));
        assert!(app.panel_text(None, "stale IME"));
        assert!(app.panel_key_input(
            None,
            PhysicalKey::Code(KeyCode::KeyX),
            &Key::Character("x".into()),
            Some("x"),
            true,
        ));
        assert!(app.panel_pointer_moved(None));
        assert!(app.panel_wheel(120.0, None));
        app.handle_window_focus_with_foreground(None, false, false);
        assert_eq!(panel.open_visit(), Some(visit));

        // The global hide chord changes the scene only after the task has
        // drained the preceding events, even if a stale Escape closed it.
        panel.send(PanelEvent::Chord(ChordRole::Hide));
        wait("the task drains the queued input", || {
            scene
                .try_lock()
                .is_ok_and(|scene| scene.owner_hidden().portals)
        })
        .await;
        let model = panel
            .current_model()
            .expect("the old Escape must leave the new panel open");
        assert_ne!(panel.open_visit(), Some(visit));
        assert_eq!(model.query, "");
        assert_eq!(model.scroll_px, 0.0);
        assert_eq!(model.hover, None);
        assert_eq!(model.notice, None);

        assert!(app.panel_text(None, "current visit"));
        wait("current input reaches the reopened panel", || {
            panel
                .current_model()
                .is_some_and(|model| model.query == "current visit")
        })
        .await;
    }

    /// Visibility (CP-6): Alt+H hides everything, a class row shows one class
    /// again, and closing leaves a notice naming what is hidden and the chord
    /// that reopens the panel; Hide all off shows everything and clears it.
    /// The scene's leases stay untouched throughout.
    #[tokio::test(flavor = "multi_thread")]
    async fn hide_all_class_rows_and_the_closed_notice() {
        use tze_hud_scene::graph::SurfaceClasses;

        let f = fixture();
        let scene = Arc::clone(&f.state.shared_state.lock().await.scene);
        let lease_id = scene.lock().await.grant_lease("agent", 60_000);
        let hidden = || scene.try_lock().map(|s| s.owner_hidden()).ok();
        use crate::shell::control_panel::TrayCommand;
        // Native Hide/Show remains usable when the panel is closed and keeps
        // the very same lease/publication state as the Alt+H path below.
        f.send_and_wait(
            PanelEvent::Tray(TrayCommand::HideAll, Default::default()),
            |_| hidden() == Some(SurfaceClasses::ALL),
        )
        .await;
        f.send_and_wait(
            PanelEvent::Tray(TrayCommand::ShowAll, Default::default()),
            |_| hidden() == Some(SurfaceClasses::NONE),
        )
        .await;
        assert!(!f.panel.is_open());
        let row = |id: &str| {
            let Some(PanelBody::Sections(cards)) = f.model().map(|m| m.body) else {
                return None;
            };
            cards.into_iter().flat_map(|c| c.items).find(|i| i.id == id)
        };

        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        let model = f.model().unwrap();
        assert_eq!(model.tiles[0].id, "visibility.hide_all");
        assert_eq!(model.tiles[0].shortcut.as_deref(), Some("Alt+H"));

        let wakes = f.wakes.load(Ordering::SeqCst);
        f.send_and_wait(PanelEvent::Key(PanelKey::Alt('h')), |_| {
            hidden() == Some(SurfaceClasses::ALL)
        })
        .await;
        assert!(f.wakes.load(Ordering::SeqCst) > wakes, "hiding repaints");
        f.send_and_wait(PanelEvent::Hover(None), |f| {
            f.model()
                .is_some_and(|m| m.tiles[0].emphasis == PanelTone::Caution)
        })
        .await;
        assert!(
            row("visibility.portals").is_some_and(|r| r.emphasis == PanelTone::Caution
                && r.control == tze_hud_compositor::PanelControl::Toggle(false))
        );

        // Show portals again from its row: every other class stays hidden.
        f.send_and_wait(
            PanelEvent::Click(PanelHitTarget::Row(
                "visibility.portals".into(),
                PanelPart::Body,
            )),
            |_| hidden().is_some_and(|h| !h.portals && h.zones),
        )
        .await;

        assert!(
            f.panel.current_closed_notice().is_none(),
            "no notice while open"
        );
        f.send_and_wait(PanelEvent::Key(PanelKey::Escape), |f| !f.panel.is_open())
            .await;
        f.send_and_wait(PanelEvent::Hover(None), |f| {
            f.panel.current_closed_notice().is_some()
        })
        .await;
        assert_eq!(
            f.panel.current_closed_notice(),
            Some(tze_hud_compositor::PanelNotice {
                text: "Zones and widgets hidden".into(),
                key: "Open panel: Ctrl+Shift+F11".into(),
            })
        );

        // Hide all off (it is not all hidden, so the toggle first hides all).
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        f.send_and_wait(PanelEvent::Key(PanelKey::Alt('h')), |_| {
            hidden() == Some(SurfaceClasses::ALL)
        })
        .await;
        f.send_and_wait(PanelEvent::Key(PanelKey::Alt('h')), |_| {
            hidden() == Some(SurfaceClasses::NONE)
        })
        .await;
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| {
            !f.panel.is_open() && f.panel.current_closed_notice().is_none()
        })
        .await;
        // Hide all, then show every surviving class individually. The internal
        // tile bit remains set, but no visible class is suppressed.
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        f.send_and_wait(PanelEvent::Key(PanelKey::Alt('h')), |_| {
            hidden() == Some(SurfaceClasses::ALL)
        })
        .await;
        f.send_and_wait(PanelEvent::Hover(None), |_| {
            row("visibility.hide_all")
                .is_some_and(|r| r.control == tze_hud_compositor::PanelControl::Toggle(true))
        })
        .await;
        for id in [
            "visibility.portals",
            "visibility.zones",
            "visibility.widgets",
        ] {
            f.send_and_wait(
                PanelEvent::Click(PanelHitTarget::Row(id.into(), PanelPart::Body)),
                |_| {
                    row(id).is_some_and(|r| {
                        r.control == tze_hud_compositor::PanelControl::Toggle(true)
                    })
                },
            )
            .await;
        }
        assert_eq!(
            hidden(),
            Some(SurfaceClasses {
                tiles: true,
                ..SurfaceClasses::NONE
            })
        );
        f.send_and_wait(PanelEvent::Hover(None), |_| {
            row("visibility.hide_all").is_some_and(|r| {
                r.emphasis != PanelTone::Caution
                    && !r.reset
                    && r.detail.as_deref() == Some("Hides every agent surface; agents keep running")
            })
        })
        .await;
        let hide_all = row("visibility.hide_all").expect("published visibility row");
        assert_eq!(
            hide_all.control,
            tze_hud_compositor::PanelControl::Toggle(false)
        );
        assert_ne!(hide_all.emphasis, PanelTone::Caution);
        assert!(!hide_all.reset);
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| !f.panel.is_open())
            .await;
        assert!(f.panel.current_closed_notice().is_none());
        // reset_shows_what_is_hidden also awaits Section::closed_notice directly
        // under this same mask, proving None after computation completes.
        assert_eq!(
            hidden(),
            Some(SurfaceClasses {
                tiles: true,
                ..SurfaceClasses::NONE
            })
        );
        assert_eq!(
            scene.lock().await.leases[&lease_id].state,
            LeaseState::Active,
            "hiding never touches leases"
        );
    }

    /// The hide chord (R5.1) makes exactly the Hide all tile's edit from any
    /// app: with the panel closed it hides everything and the pill shows,
    /// or shows everything and the pill goes; a partial hide becomes
    /// everything; with the panel open the tile flips and the panel stays.
    /// It never opens, closes or pauses anything, and leases stay untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn hide_chord_toggles_hide_all_like_the_tile() {
        use tze_hud_scene::graph::SurfaceClasses;

        let f = fixture();
        let scene = Arc::clone(&f.state.shared_state.lock().await.scene);
        let lease_id = scene.lock().await.grant_lease("agent", 60_000);
        let hidden = || scene.try_lock().map(|s| s.owner_hidden()).ok();
        let pill = |f: &Fixture| f.panel.current_closed_notice().map(|n| n.text);

        // S1: nothing hidden, panel closed: everything hidden, the pill shows.
        f.send_and_wait(PanelEvent::Chord(ChordRole::Hide), |f| {
            hidden() == Some(SurfaceClasses::ALL) && pill(f).is_some()
        })
        .await;
        assert_eq!(pill(&f).as_deref(), Some("Everything hidden"));
        assert!(!f.panel.is_open() && !f.paused(), "nothing opens or pauses");

        // S2: everything hidden: everything shows and the pill goes.
        f.send_and_wait(PanelEvent::Chord(ChordRole::Hide), |f| {
            hidden() == Some(SurfaceClasses::NONE) && pill(f).is_none()
        })
        .await;
        assert!(!f.panel.is_open() && !f.paused());

        // S3: only widgets hidden (the Show widgets row's state): everything.
        scene.lock().await.set_owner_hidden(SurfaceClasses {
            widgets: true,
            ..SurfaceClasses::NONE
        });
        f.send_and_wait(PanelEvent::Chord(ChordRole::Hide), |_| {
            hidden() == Some(SurfaceClasses::ALL)
        })
        .await;
        f.send_and_wait(PanelEvent::Chord(ChordRole::Hide), |_| {
            hidden() == Some(SurfaceClasses::NONE)
        })
        .await;

        // S4: panel open: the chord flips the tile and the panel stays open.
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        let tile = |f: &Fixture| f.model().map(|m| m.tiles[0].clone());
        assert_eq!(
            tile(&f).map(|t| (t.id, t.control)),
            Some((
                "visibility.hide_all".to_owned(),
                tze_hud_compositor::PanelControl::Toggle(false)
            ))
        );
        for on in [true, false] {
            f.send_and_wait(PanelEvent::Chord(ChordRole::Hide), |f| {
                tile(f).is_some_and(|t| t.control == tze_hud_compositor::PanelControl::Toggle(on))
            })
            .await;
            assert!(f.panel.is_open(), "the panel stays open");
            assert_eq!(
                hidden(),
                Some(if on {
                    SurfaceClasses::ALL
                } else {
                    SurfaceClasses::NONE
                })
            );
        }
        assert!(!f.paused());
        assert_eq!(
            scene.lock().await.leases[&lease_id].state,
            LeaseState::Active,
            "hiding never touches leases"
        );
    }

    /// Typing searches; input after close is ignored; input that changes
    /// nothing republishes nothing (no wake, so no frame).
    #[tokio::test(flavor = "multi_thread")]
    async fn search_idle_cost_and_stale_input() {
        let f = fixture();
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        f.send_and_wait(PanelEvent::Text("chord".into()), |f| {
            matches!(f.model().map(|m| m.body), Some(PanelBody::Results { .. }))
        })
        .await;
        let Some(PanelBody::Results { items, .. }) = f.model().map(|m| m.body) else {
            unreachable!()
        };
        let ids: Vec<_> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "input.pause_chord",
                "input.panel_chord",
                "input.answer_chord",
                "input.hide_chord"
            ],
            "pairing is off in this fixture, so its chord is not listed"
        );

        // Events are handled in order, so once the sentinel's change shows,
        // the five no-op hovers before it have been handled too.
        let wakes = f.wakes.load(Ordering::SeqCst);
        for _ in 0..5 {
            assert!(f.panel.send(PanelEvent::Hover(None)));
        }
        f.send_and_wait(PanelEvent::Text("s".into()), |f| {
            f.model().is_some_and(|m| m.query == "chords")
        })
        .await;
        assert_eq!(
            f.wakes.load(Ordering::SeqCst),
            wakes + 1,
            "only the sentinel changed the model, so only it woke the compositor"
        );

        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| !f.panel.is_open())
            .await;
        assert!(f.panel.send(PanelEvent::Key(PanelKey::Down)));
        assert!(f.panel.send(PanelEvent::Text("x".into())));
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        let model = f.model().unwrap();
        assert_eq!(model.query, "", "text sent while closed was dropped");
        assert_eq!(
            model.focus,
            PanelFocus::Search,
            "keys sent while closed were dropped"
        );
    }

    /// When Windows refuses the panel keyboard focus the header says so, and
    /// the chords still close it and resume (CP-1).
    #[tokio::test(flavor = "multi_thread")]
    async fn refused_focus_shows_a_notice_and_chords_still_work() {
        let f = fixture();
        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| {
            f.panel.is_open() && f.paused()
        })
        .await;
        assert_eq!(f.model().unwrap().notice, None);
        f.send_and_wait(PanelEvent::WindowFocus(false), |f| {
            f.model().is_some_and(|m| m.notice.is_some())
        })
        .await;
        assert_eq!(
            f.model().unwrap().notice.as_deref(),
            Some("Click the panel to type · chords still work")
        );
        f.send_and_wait(PanelEvent::WindowFocus(true), |f| {
            f.model().is_some_and(|m| m.notice.is_none())
        })
        .await;
        f.send_and_wait(PanelEvent::WindowFocus(false), |f| {
            f.model().is_some_and(|m| m.notice.is_some())
        })
        .await;
        f.send_and_wait(PanelEvent::Chord(ChordRole::Pause), |f| {
            !f.panel.is_open() && !f.paused()
        })
        .await;
    }

    /// An open, idle panel re-reads its sections once a second but wakes the
    /// compositor only when something changed: several refresh ticks with
    /// nothing new draw nothing (CP-11). This fixture has the always-present
    /// sections only (no agents, runtime or appearance services), so it
    /// proves the refresh loop and the publish dedupe, not that every
    /// section's rows are stable between ticks.
    #[tokio::test(start_paused = true)]
    async fn an_idle_open_panel_does_not_wake_on_refresh_ticks() {
        let f = fixture();
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        // Let the first ticks and the opening rebuild settle.
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        let wakes = f.wakes.load(Ordering::SeqCst);
        // Paused time: this sleep runs five refresh intervals.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            f.wakes.load(Ordering::SeqCst),
            wakes,
            "refresh ticks with nothing new wake nothing"
        );
        // The panel is still live: a real change still wakes it.
        f.send_and_wait(PanelEvent::Text("p".into()), |f| {
            f.model().is_some_and(|m| m.query == "p")
        })
        .await;
        assert!(f.wakes.load(Ordering::SeqCst) > wakes);
    }

    /// A theme preview slower than the panel waits (a heavy restyle): the
    /// steps, Enter and Esc sent while it runs queue and apply in order,
    /// never dropped as a second edit of a busy row.
    #[tokio::test(flavor = "multi_thread")]
    async fn edits_behind_a_slow_preview_apply_in_order() {
        use crate::shell::control_panel::row::{BoxFuture, Control, Edit, Row, Section};
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct SlowTheme(Arc<Mutex<Vec<Edit>>>);
        impl Section for SlowTheme {
            fn id(&self) -> &'static str {
                "look"
            }
            fn title(&self) -> &'static str {
                "Look"
            }
            fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
                Box::pin(async {
                    vec![
                        Row::new(
                            "look.theme",
                            "Theme",
                            Control::Choice {
                                options: vec!["a".into(), "b".into()],
                                selected: 0,
                            },
                        )
                        .previews(),
                    ]
                })
            }
            fn apply<'a>(&'a self, _: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async move {
                    if matches!(edit, Edit::Preview(_)) {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                    self.0.lock().unwrap().push(edit);
                    Ok(())
                })
            }
        }
        let theme = SlowTheme::default();
        let edits = Arc::clone(&theme.0);
        let f = fixture_with(move |_| vec![Box::new(theme)]);
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        f.send_and_wait(PanelEvent::Key(PanelKey::Down), |f| {
            f.model()
                .is_some_and(|m| m.focus == PanelFocus::Row("look.theme".into()))
        })
        .await;
        let settled = |n: usize| {
            let edits = Arc::clone(&edits);
            async move {
                for _ in 0..300 {
                    if edits.lock().unwrap().len() >= n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        assert!(f.panel.send(PanelEvent::Key(PanelKey::Right)));
        // Esc while the preview still runs.
        assert!(f.panel.send(PanelEvent::Key(PanelKey::Escape)));
        settled(2).await;
        assert_eq!(*edits.lock().unwrap(), [Edit::Preview(1), Edit::Revert]);
        assert!(f.panel.is_open(), "the Esc reverted; it did not close");

        // Three steps and Enter while the first still runs: the waiting
        // steps merge into one restyle (key repeat), then Enter keeps what
        // the section shows, in order.
        edits.lock().unwrap().clear();
        for key in [
            PanelKey::Right,
            PanelKey::Right,
            PanelKey::Right,
            PanelKey::Enter,
        ] {
            assert!(f.panel.send(PanelEvent::Key(key)));
        }
        settled(3).await;
        assert_eq!(
            *edits.lock().unwrap(),
            [Edit::Preview(1), Edit::Preview(2), Edit::Keep]
        );

        // Steps then Esc while busy: the waiting steps are dropped.
        edits.lock().unwrap().clear();
        for key in [PanelKey::Right, PanelKey::Right, PanelKey::Escape] {
            assert!(f.panel.send(PanelEvent::Key(key)));
        }
        settled(2).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(*edits.lock().unwrap(), [Edit::Preview(1), Edit::Revert]);
    }

    /// Every panel action logs one line with the row's old and new value,
    /// whichever section owns it (G6).
    #[tokio::test]
    async fn each_action_logs_its_old_and_new_value() {
        #[derive(Clone, Default)]
        struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        // Two live dispatches force per-thread filtering. Otherwise a sibling
        // test without a subscriber can reach the callsite first and cache Interest::never.
        let _inert_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        // Current-thread runtime: the panel task logs on this thread.
        let _guard = tracing::subscriber::set_default(subscriber);

        let f = fixture();
        f.send_and_wait(PanelEvent::Chord(ChordRole::Panel), |f| f.panel.is_open())
            .await;
        let scene = Arc::clone(&f.state.shared_state.lock().await.scene);
        let hidden = || scene.try_lock().map(|s| s.owner_hidden()).ok();
        f.send_and_wait(
            PanelEvent::Click(PanelHitTarget::Row(
                "visibility.portals".into(),
                PanelPart::Body,
            )),
            // The log line follows the change: wait for both.
            |_| {
                hidden().is_some_and(|h| h.portals)
                    && String::from_utf8_lossy(&sink.0.lock().unwrap())
                        .contains("control panel: applied")
            },
        )
        .await;
        let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = log
            .lines()
            .filter(|l| l.contains("control panel: applied"))
            .collect();
        assert_eq!(lines.len(), 1, "{log}");
        let line = lines[0];
        assert!(line.contains(r#"row="visibility.portals""#), "{line}");
        assert!(line.contains(r#"old="on""#), "{line}");
        assert!(line.contains(r#"new="off""#), "{line}");
    }

    /// The winit-side routing: while the panel is open it owns every key
    /// (typed text searches, Esc closes) and the pointer inside it; a click
    /// is press and release on the same target; outside the panel the
    /// pointer passes through. After close nothing is captured.
    #[tokio::test(flavor = "multi_thread")]
    async fn winit_routing_keys_and_pointer_reach_the_open_panel_only() {
        use crate::shell::control_panel::Section;
        use crate::shell::control_panel::row::{BoxFuture, Control, Edit, Row};
        use crate::windowed::WinitApp;
        use tze_hud_compositor::PanelPart;
        use winit::event::MouseButton::{Middle, Right};
        use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey, SmolStr};

        struct TextRows(Arc<AtomicUsize>, Arc<Mutex<Vec<Edit>>>);
        impl Section for TextRows {
            fn id(&self) -> &'static str {
                "text"
            }
            fn title(&self) -> &'static str {
                "Text"
            }
            fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
                Box::pin(async {
                    vec![
                        Row::new(
                            "text.field",
                            "Field",
                            Control::Field {
                                text: "value".into(),
                                confirm: None,
                            },
                        ),
                        Row::new(
                            "text.disclosure",
                            "Disclosure",
                            Control::Disclosure {
                                open: false,
                                text: "value".into(),
                            },
                        ),
                    ]
                })
            }
            fn apply<'a>(&'a self, _: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                self.1.lock().unwrap().push(edit);
                Box::pin(async { Ok(()) })
            }
        }
        let text_edits = Arc::new(AtomicUsize::new(0));
        let text_values = Arc::new(Mutex::new(Vec::new()));
        let f = fixture_with(|deps| {
            let mut sections = default_sections(deps);
            sections.push(Box::new(TextRows(
                Arc::clone(&text_edits),
                Arc::clone(&text_values),
            )));
            sections
        });
        let panel = f.panel.clone();
        let mut state = f.state;
        state.control_panel = Some(panel.clone());
        let mut app = WinitApp { state };
        let letter = |c: &str| {
            (
                PhysicalKey::Code(KeyCode::KeyC),
                Key::Character(SmolStr::new(c)),
            )
        };
        let (code, logical) = letter("c");
        assert!(
            !app.panel_key_input(None, code, &logical, None, true),
            "closed panel takes no keys"
        );

        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("1", || panel.is_open()).await;
        let visit = panel.open_visit().unwrap();
        assert!(panel.accepts_text(visit, &PanelHitTarget::Search));
        assert!(panel.accepts_text(
            visit,
            &PanelHitTarget::Row("text.field".into(), PanelPart::Body)
        ));
        assert!(!panel.accepts_text(
            visit,
            &PanelHitTarget::Row("text.field".into(), PanelPart::Reset)
        ));
        assert!(!panel.accepts_text(
            visit,
            &PanelHitTarget::Row("text.disclosure".into(), PanelPart::Body)
        ));
        assert!(!panel.accepts_text(visit, &PanelHitTarget::Panel));

        let clipboard = Arc::clone(&f.clipboard);

        // Winit sends ordinary Space as a named key, while letters are text.
        // Rebuild after each letter so the first word really auto-focuses a row.
        {
            let mut query = String::new();
            for character in "disclosure".chars() {
                let (code, logical) = letter(&character.to_string());
                assert!(app.panel_key_input(None, code, &logical, None, true));
                assert!(app.panel_key_input(None, code, &logical, None, false));
                query.push(character);
                wait("query word", || {
                    panel.current_model().is_some_and(|m| m.query == query)
                })
                .await;
            }
            let space = (
                PhysicalKey::Code(KeyCode::Space),
                Key::Named(NamedKey::Space),
            );
            assert!(app.panel_key_input(None, space.0, &space.1, Some(" "), true));
            assert!(app.panel_key_input(None, space.0, &space.1, None, false));
            let (code, logical) = letter("text");
            assert!(app.panel_key_input(None, code, &logical, None, true));
            assert!(app.panel_key_input(None, code, &logical, None, false));
            wait("second query word", || {
                panel
                    .current_model()
                    .is_some_and(|m| m.query.ends_with("text"))
            })
            .await;
            let model = panel.current_model().unwrap();
            assert_eq!(model.query, "disclosure text");
            assert_eq!(
                model.focus,
                tze_hud_compositor::PanelFocus::Row("text.disclosure".into())
            );
            assert_eq!(text_edits.load(Ordering::SeqCst), 0);

            // Explicit keyboard selection gives Space its row action again.
            for named in [NamedKey::ArrowUp, NamedKey::ArrowDown, NamedKey::Space] {
                let logical = Key::Named(named);
                let physical =
                    PhysicalKey::Unidentified(winit::keyboard::NativeKeyCode::Unidentified);
                assert!(app.panel_key_input(None, physical, &logical, None, true));
                assert!(app.panel_key_input(None, physical, &logical, None, false));
            }
            wait("explicit disclosure action", || {
                text_edits.load(Ordering::SeqCst) == 1
            })
            .await;
            panel.send(PanelEvent::Key(PanelKey::Escape));
            wait("search cleared", || {
                panel.current_model().is_some_and(|m| m.query.is_empty())
            })
            .await;
        }

        // A typed key searches; its release is swallowed too.
        assert!(app.panel_key_input(None, code, &logical, None, true));
        assert!(app.panel_key_input(None, code, &logical, None, false));
        wait("2", || {
            panel.current_model().is_some_and(|m| m.query == "c")
        })
        .await;

        // Windows VK_PACKET text (touch keyboard, SendInput Unicode) has no
        // layout key; it types into the search from the event text.
        let packet = (
            PhysicalKey::Unidentified(winit::keyboard::NativeKeyCode::Unidentified),
            Key::Unidentified(winit::keyboard::NativeKey::Windows(0xE7)),
        );
        assert!(app.panel_key_input(None, packet.0, &packet.1, Some("é"), true));
        assert!(app.panel_key_input(None, packet.0, &packet.1, Some("é"), false));
        wait("2b", || {
            panel.current_model().is_some_and(|m| m.query == "cé")
        })
        .await;
        let backspace = (
            PhysicalKey::Code(KeyCode::Backspace),
            Key::Named(NamedKey::Backspace),
        );
        assert!(app.panel_key_input(None, backspace.0, &backspace.1, None, true));
        assert!(app.panel_key_input(None, backspace.0, &backspace.1, None, false));
        wait("2c", || {
            panel.current_model().is_some_and(|m| m.query == "c")
        })
        .await;

        // Pointer: lay the model out the way the compositor would.
        let model = panel.current_model().unwrap();
        let geometry = tze_hud_compositor::estimate_control_panel_geometry(
            &Default::default(),
            &model,
            1920.0,
            1080.0,
        );
        panel.set_geometry(panel.open_visit().unwrap(), 1, || geometry.clone());
        let tile = geometry
            .hits
            .iter()
            .find(|h| h.target == PanelHitTarget::Tile(1, PanelPart::Body))
            .expect("pause tile")
            .rect;
        // R3.1 S1-S2: a press on a tile acts, so it shows the hand; the
        // search field takes text instead and keeps the arrow.
        let search = geometry
            .hits
            .iter()
            .find(|h| h.target == PanelHitTarget::Search)
            .expect("search field")
            .rect;
        (app.state.cursor_x, app.state.cursor_y) = (search.x + 4.0, search.y + search.h / 2.0);
        assert_eq!(app.panel_pressable_at_cursor(), Some(false));
        app.update_portal_cursor_icon();
        assert_eq!(
            app.state.cursor_tracker.current(),
            tze_hud_input::PortalCursor::Default
        );
        (app.state.cursor_x, app.state.cursor_y) = (tile.x + tile.w / 2.0, tile.y + tile.h / 2.0);
        assert_eq!(app.panel_pressable_at_cursor(), Some(true));
        app.update_portal_cursor_icon();
        assert_eq!(
            app.state.cursor_tracker.current(),
            tze_hud_input::PortalCursor::Pointer
        );
        assert!(app.panel_captures_cursor());
        assert!(
            app.panel_other_button(Right, true, None),
            "a right click over the panel never reaches the scene"
        );
        assert!(
            app.panel_other_button(Right, false, Some(0)),
            "nor does its release"
        );
        assert!(
            !app.panel_other_button(Right, true, Some(0)),
            "another display's pointer is the scene's"
        );
        app.panel_other_button(Right, false, Some(0));
        // Each button keeps its own press: a middle press over the panel
        // owns its release even after a right press elsewhere ended.
        assert!(app.panel_other_button(Middle, true, None));
        assert!(!app.panel_other_button(Right, true, Some(0)));
        assert!(!app.panel_other_button(Right, false, Some(0)));
        assert!(
            app.panel_other_button(Middle, false, Some(0)),
            "the middle release stays the panel's"
        );
        assert!(app.panel_left_button(true, None));
        assert!(app.panel_left_button(false, None));
        wait("3", || app.state.safe_mode_atomic.load(Ordering::Acquire)).await;

        // A release whose press went to the scene stays with the scene.
        assert!(!app.panel_left_button(false, None));

        // In click-through overlay mode raw mouse motion must keep waking the
        // loop while the panel is open, even with nothing interactive in the
        // scene, and entering the panel must count as a capture change.
        app.state.effective_mode = crate::windowed::WindowMode::Overlay;
        app.state.overlay_capturing = false;
        assert!(
            app.cursor_entry_armed(),
            "open panel arms cursor-entry wakes"
        );
        assert!(
            app.cursor_entry_signature().capture,
            "cursor over the panel captures"
        );

        // Outside the panel the pointer passes through to the desktop.
        (app.state.cursor_x, app.state.cursor_y) = (1.0, 1.0);
        assert!(!app.panel_captures_cursor());
        assert!(!app.cursor_entry_signature().capture);
        assert!(!app.panel_left_button(true, None));
        assert!(!app.panel_other_button(Right, true, None));
        assert!(!app.panel_other_button(Right, false, None));

        let esc = (
            PhysicalKey::Code(KeyCode::Escape),
            Key::Named(NamedKey::Escape),
        );
        // Esc with a query clears it; a second Esc closes and resumes.
        assert!(app.panel_key_input(None, esc.0, &esc.1, None, true));
        wait("4", || {
            panel.current_model().is_some_and(|m| m.query.is_empty())
        })
        .await;
        assert!(app.panel_key_input(None, esc.0, &esc.1, None, true));
        wait("5", || !panel.is_open()).await;
        assert!(
            !app.state.safe_mode_atomic.load(Ordering::Acquire),
            "closing resumes"
        );
        assert!(
            !app.panel_key_input(None, esc.0, &esc.1, None, false),
            "closed: release flows on"
        );
        assert!(!app.panel_captures_cursor());
        assert!(
            !app.cursor_entry_armed(),
            "closed panel, empty scene: no raw-motion wakes"
        );

        // Editing is local: the real key route changes the published field,
        // while clipboard operations and selection never apply its setting.
        let applied_before = text_edits.load(Ordering::SeqCst);
        text_values.lock().unwrap().clear();
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("editor open", || panel.is_open()).await;
        panel.send(PanelEvent::Click(PanelHitTarget::Row(
            "text.field".into(),
            PanelPart::Body,
        )));
        let field_value = || {
            let model = panel.current_model()?;
            let items = match model.body {
                PanelBody::Sections(sections) => {
                    sections.into_iter().flat_map(|s| s.items).collect()
                }
                PanelBody::Results { items, .. } => items,
                _ => Vec::new(),
            };
            items.into_iter().find_map(|item| match item.control {
                tze_hud_compositor::PanelControl::Field { text, caret }
                    if item.id == "text.field" =>
                {
                    Some((text, caret))
                }
                _ => None,
            })
        };
        wait("field selected", || {
            field_value().is_some_and(|(_, c)| c.is_some_and(|c| c.cursor == 5 && c.anchor == 0))
        })
        .await;
        let key = |app: &mut WinitApp, physical, logical, mods| {
            app.state.modifiers = mods;
            assert!(app.panel_key_input(None, PhysicalKey::Code(physical), &logical, None, true));
            assert!(app.panel_key_input(None, PhysicalKey::Code(physical), &logical, None, false));
            app.state.modifiers = ModifiersState::empty();
        };
        key(
            &mut app,
            KeyCode::KeyA,
            Key::Character("a".into()),
            ModifiersState::CONTROL,
        );
        key(
            &mut app,
            KeyCode::KeyC,
            Key::Character("c".into()),
            ModifiersState::CONTROL,
        );
        wait("copy selected value", || {
            clipboard
                .lock()
                .unwrap()
                .writes
                .last()
                .is_some_and(|s| s == "value")
        })
        .await;
        key(
            &mut app,
            KeyCode::ArrowRight,
            Key::Named(NamedKey::ArrowRight),
            ModifiersState::empty(),
        );
        key(
            &mut app,
            KeyCode::ArrowLeft,
            Key::Named(NamedKey::ArrowLeft),
            ModifiersState::SHIFT,
        );
        key(
            &mut app,
            KeyCode::KeyX,
            Key::Character("X".into()),
            ModifiersState::empty(),
        );
        wait("replace shift selection", || {
            field_value().is_some_and(|(text, _)| text == "valuX")
        })
        .await;
        key(
            &mut app,
            KeyCode::KeyA,
            Key::Character("a".into()),
            ModifiersState::CONTROL,
        );
        key(
            &mut app,
            KeyCode::KeyX,
            Key::Character("x".into()),
            ModifiersState::CONTROL,
        );
        wait("cut selected value", || {
            field_value().is_some_and(|(text, _)| text.is_empty())
        })
        .await;
        assert_eq!(
            clipboard.lock().unwrap().writes.last().map(String::as_str),
            Some("valuX")
        );
        clipboard.lock().unwrap().text = Some("a👩‍💻e\u{301}z\r\nnext\tline".into());
        key(
            &mut app,
            KeyCode::KeyV,
            Key::Character("v".into()),
            ModifiersState::CONTROL,
        );
        let pasted = "a👩‍💻e\u{301}z next line";
        wait("paste into field", || {
            field_value().is_some_and(|(text, _)| text == pasted)
        })
        .await;
        key(
            &mut app,
            KeyCode::KeyA,
            Key::Character("a".into()),
            ModifiersState::CONTROL,
        );
        let writes = clipboard.lock().unwrap().writes.len();
        clipboard.lock().unwrap().fail = true;
        key(
            &mut app,
            KeyCode::KeyX,
            Key::Character("x".into()),
            ModifiersState::CONTROL,
        );
        wait("failed clipboard feedback", || panel.current_model().is_some_and(|m| {
            matches!(m.body, PanelBody::Sections(ref sections) if sections.iter().flat_map(|s| &s.items).any(|i| i.id == "text.field" && i.detail_tone == PanelTone::Danger))
        })).await;
        assert_eq!(
            field_value().unwrap().0,
            pasted,
            "a failed cut loses no text"
        );
        assert_eq!(clipboard.lock().unwrap().writes.len(), writes);
        clipboard.lock().unwrap().fail = false;
        key(
            &mut app,
            KeyCode::ArrowRight,
            Key::Named(NamedKey::ArrowRight),
            ModifiersState::empty(),
        );
        key(
            &mut app,
            KeyCode::Home,
            Key::Named(NamedKey::Home),
            ModifiersState::SHIFT,
        );
        key(
            &mut app,
            KeyCode::KeyD,
            Key::Character("done".into()),
            ModifiersState::empty(),
        );
        wait("replace home selection", || {
            field_value().is_some_and(|(text, _)| text == "done")
        })
        .await;
        assert_eq!(text_edits.load(Ordering::SeqCst), applied_before);
        key(
            &mut app,
            KeyCode::Enter,
            Key::Named(NamedKey::Enter),
            ModifiersState::empty(),
        );
        wait("explicit field save", || {
            text_edits.load(Ordering::SeqCst) == applied_before + 1
        })
        .await;
        assert_eq!(
            *text_values.lock().unwrap(),
            vec![Edit::Text("done".into())]
        );

        // A slow clipboard call cannot hold input or Esc. Closing and
        // reopening the same field must not accept its old delayed result.
        panel.send(PanelEvent::Click(PanelHitTarget::Row(
            "text.field".into(),
            PanelPart::Body,
        )));
        key(
            &mut app,
            KeyCode::KeyA,
            Key::Character("a".into()),
            ModifiersState::CONTROL,
        );
        wait("field reselected", || {
            field_value().is_some_and(|(_, c)| c.is_some_and(|c| c.cursor != c.anchor))
        })
        .await;
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let reads = clipboard.lock().unwrap().reads;
        let sent = panel.clipboard_sent();
        {
            let mut io = clipboard.lock().unwrap();
            io.read_gate = Some(Arc::clone(&gate));
            io.text = Some("stale clipboard".into());
        }
        key(
            &mut app,
            KeyCode::KeyV,
            Key::Character("v".into()),
            ModifiersState::CONTROL,
        );
        wait("clipboard provider waiting", || {
            clipboard.lock().unwrap().reads == reads + 1
        })
        .await;
        key(
            &mut app,
            KeyCode::KeyX,
            Key::Character("local".into()),
            ModifiersState::empty(),
        );
        wait("typing while clipboard waits", || {
            field_value().is_some_and(|(text, _)| text == "local")
        })
        .await;
        let ctrl = |app: &mut WinitApp, code, ch: &str| {
            key(
                app,
                code,
                Key::Character(ch.into()),
                ModifiersState::CONTROL,
            );
        };
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("close with clipboard waiting", || !panel.is_open()).await;
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("reopen before clipboard result", || panel.is_open()).await;
        panel.send(PanelEvent::Click(PanelHitTarget::Row(
            "text.field".into(),
            PanelPart::Body,
        )));
        ctrl(&mut app, KeyCode::KeyA, "a");
        wait("reopened field selected", || {
            field_value().is_some_and(|(_, c)| c.is_some_and(|c| c.cursor != c.anchor))
        })
        .await;
        ctrl(&mut app, KeyCode::KeyV, "v");
        panel.send(PanelEvent::WindowFocus(false));
        wait("duplicate drained while provider waits", || {
            panel.current_model().is_some_and(|m| m.notice.is_some())
        })
        .await;
        assert_eq!(clipboard.lock().unwrap().reads, reads + 1);
        {
            let (released, changed) = &*gate;
            *released.lock().unwrap() = true;
            changed.notify_one();
            clipboard.lock().unwrap().read_gate = None;
        }
        wait("old clipboard completion queued", || {
            panel.clipboard_sent() == sent + 1
        })
        .await;
        panel.send(PanelEvent::WindowFocus(true));
        wait("old completion drained", || {
            panel.current_model().is_some_and(|m| m.notice.is_none())
        })
        .await;
        assert!(
            field_value().unwrap().0 == "value"
                && text_edits.load(Ordering::SeqCst) == applied_before + 1
        );

        clipboard.lock().unwrap().text = Some(" ".into());
        panel.send(PanelEvent::Click(PanelHitTarget::Search));
        key(
            &mut app,
            KeyCode::KeyF,
            Key::Character("field".into()),
            ModifiersState::empty(),
        );
        wait("search again", || {
            panel.current_model().is_some_and(|m| m.query == "field")
        })
        .await;
        assert_eq!(
            panel.current_model().unwrap().focus,
            PanelFocus::Row("text.field".into())
        );
        let reads = clipboard.lock().unwrap().reads;
        ctrl(&mut app, KeyCode::KeyV, "v");
        wait("pasted into the search", || {
            panel.current_model().is_some_and(|m| m.query == "field ")
        })
        .await;
        assert!(
            clipboard.lock().unwrap().reads == reads + 1
                && panel.current_model().unwrap().focus == PanelFocus::Row("text.field".into())
                && field_value() == Some(("value".into(), None))
                && text_edits.load(Ordering::SeqCst) == applied_before + 1
        );
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("editor closed", || !panel.is_open()).await;
    }

    /// An edit that waits on something slow (an administrator prompt, a
    /// download) must not hold the human override: the row shows it is
    /// working, a second press does not start another, Esc still closes and
    /// resumes agents, and the outcome shows when the panel is reopened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_edit_runs_beside_the_panel_and_esc_still_resumes() {
        use crate::shell::control_panel::Section;
        use crate::shell::control_panel::row::{BoxFuture, Control, Edit, Row};

        struct Slow {
            started: Arc<AtomicUsize>,
            release: Arc<tokio::sync::Notify>,
        }
        impl Section for Slow {
            fn id(&self) -> &'static str {
                "slow"
            }
            fn title(&self) -> &'static str {
                "Slow"
            }
            fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
                Box::pin(async {
                    vec![
                        Row::new("slow.go", "Go", Control::Action { confirm: None }).detail("Idle"),
                        Row::new("slow.wait", "Wait", Control::Action { confirm: None })
                            .detail("Waiting for administrator approval…")
                            .waiting(true),
                    ]
                })
            }
            fn apply<'a>(&'a self, row: &'a str, _: Edit) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async move {
                    if row == "slow.go" {
                        self.started.fetch_add(1, Ordering::SeqCst);
                    }
                    self.release.notified().await;
                    if row == "slow.wait" {
                        Ok(())
                    } else {
                        Err("The prompt was declined".to_owned())
                    }
                })
            }
        }

        let state = WindowedRuntimeState::new_headless();
        let deps = ControlPanelDeps {
            display_probe: Arc::new(crate::question_placement::Win32Probe),
            display_layout: Arc::clone(&state.placement_layout),
            clipboard: Default::default(),
            scene: Arc::clone(&state.shared_state.lock().await.scene),
            pause: PauseControl::new(
                Arc::clone(&state.shared_state),
                Arc::clone(&state.chrome_state),
                Arc::clone(&state.safe_mode_atomic),
                RenderWakeNotifier::default(),
                Some(state.portal_projection_driver.portal_handle()),
                state.wake.main_work_notifier(),
            ),
            chords: crate::shell::control_panel::chords::ChordControl::fixed(HudChords::default()),
            pairing: None,
            agents: None,
            connect: None,
            runtime: None,
            appearance: None,
            render_wake: RenderWakeNotifier::default(),
            main_wake: RenderWakeNotifier::default(),
        };
        let (started, release) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(tokio::sync::Notify::new()),
        );
        let mut sections = default_sections(&deps);
        sections.push(Box::new(Slow {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));
        let panel = spawn_control_panel(
            &tokio::runtime::Handle::current(),
            deps,
            sections,
            state.shutdown.clone(),
        );
        let paused = || state.safe_mode_atomic.load(Ordering::Acquire);
        let detail_of = |id: &str| {
            let Some(PanelBody::Sections(cards)) = panel.current_model().map(|m| m.body) else {
                return None;
            };
            cards
                .iter()
                .flat_map(|c| &c.items)
                .find(|i| i.id == id)
                .and_then(|i| i.detail.clone())
        };
        let detail = || detail_of("slow.go");
        let go = PanelHitTarget::Row("slow.go".into(), PanelPart::Body);

        panel.send(PanelEvent::Chord(ChordRole::Pause));
        wait("paused and open", || paused() && panel.is_open()).await;
        panel.send(PanelEvent::Click(PanelHitTarget::Row(
            "slow.wait".into(),
            PanelPart::Body,
        )));
        panel.send(PanelEvent::Click(go.clone()));
        wait("working", || {
            detail().is_some_and(|d| d.starts_with("Working"))
        })
        .await;
        assert_eq!(
            detail_of("slow.wait").as_deref(),
            Some("Waiting for administrator approval…")
        );
        panel.send(PanelEvent::Click(go));
        panel.send(PanelEvent::Key(PanelKey::Escape));
        wait("closed and resumed while the edit runs", || {
            !panel.is_open() && !paused()
        })
        .await;
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "a busy row starts nothing new"
        );

        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("reopened, still working", || {
            detail().is_some_and(|d| d.starts_with("Working"))
        })
        .await;
        release.notify_waiters();
        wait("the outcome shows", || {
            detail().as_deref() == Some("The prompt was declined")
        })
        .await;
        wait("wait row finished", || panel.applied_sent() == 2).await;

        // A failure while the panel is closed shows when it reopens.
        panel.send(PanelEvent::Click(PanelHitTarget::Row(
            "slow.go".into(),
            PanelPart::Body,
        )));
        wait("working again", || {
            detail().is_some_and(|d| d.starts_with("Working"))
        })
        .await;
        panel.send(PanelEvent::Key(PanelKey::Escape));
        wait("closed", || !panel.is_open()).await;
        release.notify_one();
        // Events are handled in order: once the outcome is queued, the
        // reopen chord lands after it, on a closed panel.
        wait("the outcome is queued", || panel.applied_sent() == 3).await;
        panel.send(PanelEvent::Chord(ChordRole::Panel));
        wait("the closed-time failure shows", || {
            detail().as_deref() == Some("The prompt was declined")
        })
        .await;
        panel.send(PanelEvent::Key(PanelKey::Escape));
        wait("closed", || !panel.is_open()).await;
    }

    async fn wait(what: &str, done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("panel never reached state {what}");
    }

    /// A section that panics must not take the human override with it: a
    /// panicking `rows` shows one error row and a panicking `apply` fails its
    /// row, while the panel stays usable and the pause holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicking_section_fails_alone_and_the_pause_holds() {
        use crate::shell::control_panel::Section;
        use crate::shell::control_panel::row::{BoxFuture, Control, Edit, Row};

        struct Broken {
            rows_panic: bool,
        }
        impl Section for Broken {
            fn id(&self) -> &'static str {
                if self.rows_panic { "norows" } else { "noapply" }
            }
            fn title(&self) -> &'static str {
                "Broken"
            }
            fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
                Box::pin(async move {
                    assert!(!self.rows_panic, "section bug in rows");
                    vec![Row::new("noapply.boom", "Boom", Control::Toggle(false))]
                })
            }
            fn apply<'a>(&'a self, _: &'a str, _: Edit) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async { panic!("section bug in apply") })
            }
        }

        let state = WindowedRuntimeState::new_headless();
        let deps = ControlPanelDeps {
            display_probe: Arc::new(crate::question_placement::Win32Probe),
            display_layout: Arc::clone(&state.placement_layout),
            clipboard: Default::default(),
            scene: Arc::clone(&state.shared_state.lock().await.scene),
            pause: PauseControl::new(
                Arc::clone(&state.shared_state),
                Arc::clone(&state.chrome_state),
                Arc::clone(&state.safe_mode_atomic),
                RenderWakeNotifier::default(),
                Some(state.portal_projection_driver.portal_handle()),
                state.wake.main_work_notifier(),
            ),
            chords: crate::shell::control_panel::chords::ChordControl::fixed(HudChords::default()),
            pairing: None,
            agents: None,
            connect: None,
            runtime: None,
            appearance: None,
            render_wake: RenderWakeNotifier::default(),
            main_wake: RenderWakeNotifier::default(),
        };
        let mut sections = default_sections(&deps);
        sections.push(Box::new(Broken { rows_panic: true }));
        sections.push(Box::new(Broken { rows_panic: false }));
        let panel = spawn_control_panel(
            &tokio::runtime::Handle::current(),
            deps,
            sections,
            state.shutdown.clone(),
        );
        let paused = || state.safe_mode_atomic.load(Ordering::Acquire);
        let detail = |id: &str| {
            let Some(PanelBody::Sections(cards)) = panel.current_model().map(|m| m.body) else {
                return None;
            };
            cards
                .iter()
                .flat_map(|c| &c.items)
                .find(|i| i.id == id)
                .map(|i| (i.label.clone(), i.detail.clone()))
        };

        panel.send(PanelEvent::Chord(ChordRole::Pause));
        wait("paused and open", || paused() && panel.is_open()).await;
        assert_eq!(
            detail("norows.unavailable")
                .map(|(label, _)| label)
                .as_deref(),
            Some("This section failed to load")
        );

        let boom = PanelHitTarget::Row("noapply.boom".into(), PanelPart::Body);
        panel.send(PanelEvent::Click(boom));
        wait("apply failure shown", || {
            detail("noapply.boom").and_then(|(_, d)| d).as_deref()
                == Some("This setting failed; see the HUD log")
        })
        .await;
        assert!(panel.is_open() && paused(), "the panel and the pause stand");

        panel.send(PanelEvent::Key(PanelKey::Escape));
        wait("closed and resumed", || !panel.is_open() && !paused()).await;
    }

    /// REQ-safe-mode-single-004, 005, 006: multi-display paused panel captures
    /// only its own rect on DISPLAY3, leaves DISPLAY1/DISPLAY2 passthrough
    /// during live token preview, and relocates to primary on DISPLAY3 disconnect.
    #[tokio::test(flavor = "multi_thread")]
    async fn paused_secondary_panel_capture_preview_and_disconnect_fallback() {
        use crate::question_placement::{DisplayProbe, Foreground, NotificationState};
        use crate::window::{HitRegion, WindowMode};
        use crate::windowed::WinitApp;
        use tze_hud_compositor::{DisplayLayout, DisplayRect, estimate_control_panel_geometry};
        use tze_hud_scene::types::Rect;

        #[derive(Debug)]
        struct Probe(&'static str);
        impl DisplayProbe for Probe {
            fn foreground(&self) -> Option<Foreground> {
                Some(Foreground {
                    display: self.0.into(),
                    window: 1,
                })
            }
            fn pointer_display(&self) -> Option<String> {
                None
            }
            fn notification_state(&self) -> Option<NotificationState> {
                None
            }
            fn fills_monitor(&self, _: &Foreground) -> bool {
                false
            }
        }
        let disp = |n: &str, rect, primary| DisplayRect {
            name: n.into(),
            rect,
            primary,
        };
        let (d1, d2, d3) = (
            Rect::new(0.0, 0.0, 1280.0, 720.0),
            Rect::new(1280.0, 0.0, 1280.0, 720.0),
            Rect::new(-880.0, 108.0, 880.0, 500.0),
        );
        let f = fixture_with_display_probe(
            default_sections,
            Arc::new(tze_hud_scene::SystemClock::new()),
            Arc::new(Probe("DISPLAY3")),
        );
        let mk_layout = |ds: Vec<DisplayRect>| DisplayLayout::new(ds, &Default::default());
        *f.state.placement_layout.lock().unwrap() = mk_layout(vec![
            disp("DISPLAY1", d1, true),
            disp("DISPLAY2", d2, false),
            disp("DISPLAY3", d3, false),
        ]);
        let panel = f.panel;
        let mut app = WinitApp { state: f.state };
        app.state.effective_mode = WindowMode::Overlay;
        app.state.control_panel = Some(panel.clone());
        app.state.hit_regions = vec![
            HitRegion::new(100.0, 100.0, 200.0, 200.0),
            HitRegion::new(1380.0, 100.0, 200.0, 200.0),
        ];

        panel.send(PanelEvent::Chord(ChordRole::Pause));
        wait("paused on DISPLAY3", || {
            panel.is_open() && app.state.safe_mode_atomic.load(Ordering::Acquire)
        })
        .await;
        app.sync_panel_focus();
        app.sync_safe_mode_interaction();
        assert_eq!(app.panel_display_name().as_deref(), Some("DISPLAY3"));

        let model = panel.current_model().unwrap();
        let geom =
            estimate_control_panel_geometry(&Default::default(), &model, d3.width, d3.height);
        let search = geom
            .hits
            .iter()
            .find(|h| h.target == PanelHitTarget::Search)
            .unwrap()
            .rect;
        panel.set_geometry(panel.open_visit().unwrap(), 1, || geom);

        let cap = |a: &mut WinitApp, x, y| {
            (a.state.cursor_x, a.state.cursor_y) = (x, y);
            a.update_overlay_cursor_hittest();
            a.state.overlay_capturing
        };
        assert!(cap(
            &mut app,
            d3.x + search.x + search.w * 0.5,
            d3.y + search.y + search.h * 0.5
        ));
        assert!(!cap(&mut app, 150.0, 150.0) && !cap(&mut app, 1450.0, 150.0));

        // Live preview token update while paused keeps DISPLAY2 passthrough and unfocused.
        app.state
            .global_tokens
            .insert("color.primary".into(), "#123456".into());
        assert!(!cap(&mut app, 1450.0, 150.0));
        assert_eq!(app.state.keyboard_window, Some(1));

        // Disconnecting DISPLAY3 relocates panel_display to DISPLAY1; DISPLAY2 stays passthrough.
        *app.state.placement_layout.lock().unwrap() = mk_layout(vec![
            disp("DISPLAY1", d1, true),
            disp("DISPLAY2", d2, false),
        ]);
        app.sync_panel_focus();
        assert_eq!(app.panel_display_name().as_deref(), Some("DISPLAY1"));
        assert_eq!(
            app.state
                .surface_ui
                .lock()
                .unwrap()
                .panel_display
                .as_deref(),
            Some("DISPLAY1")
        );
        assert_eq!(app.state.keyboard_window, None);
        assert!(!cap(&mut app, 1450.0, 150.0));

        panel.send(PanelEvent::Key(PanelKey::Escape));
        wait("resumed", || {
            !panel.is_open() && !app.state.safe_mode_atomic.load(Ordering::Acquire)
        })
        .await;
    }
}
