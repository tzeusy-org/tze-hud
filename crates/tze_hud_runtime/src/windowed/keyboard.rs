use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::time::Instant;

use tze_hud_input::{
    CommandAction, CommandProcessor, CommandSource, HotkeyResizeAxis, HotkeyResizeDir,
    KeyboardModifiers, PortalFocusTarget, RawCharacterEvent, RawCommandEvent, RawKeyDownEvent,
    RawKeyUpEvent, ShellReservedShortcut,
};

use super::WinitApp;
use super::lifecycle::{INTERACTION_LOCK_BUDGET, input_event_time, spin_acquire};
use crate::shell::{ChromeShortcut, ChromeTab, handle_shortcut};

pub(super) enum ComposerTargetLookup {
    Ready(tze_hud_scene::SceneId),
    Busy,
    Unavailable,
}

// ── Debug-log preview helpers ─────────────────────────────────────────────────

/// Return a 64-byte-bounded preview of `s` for use in `tracing` fields.
///
/// Mirrors the inline `char_log_preview` block introduced in PR #768
/// for `raw.character`. Reused here to bound all unbounded string fields in
/// debug-level tracing callsites (key names, namespaces, character payloads).
///
/// Returns a borrowed `&str` for strings that already fit (zero allocation),
/// and an owned `String` with an appended `…` ellipsis for longer inputs.
fn str_preview(s: &str) -> std::borrow::Cow<'_, str> {
    const MAX: usize = 64;
    if s.len() <= MAX {
        std::borrow::Cow::Borrowed(s)
    } else {
        let mut end = MAX;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        std::borrow::Cow::Owned(format!("{}…", &s[..end]))
    }
}

/// Stable identity for a keyboard chord, used to pair a consumed `KeyDown`
/// with its later `KeyUp`.
///
/// Prefer the physical `key_code` (layout- and modifier-independent: `Equal`,
/// `Minus`, `NumpadAdd`, …); fall back to the logical `key` only when the OS
/// did not supply a code.
pub(super) fn keyboard_key_identity(raw_key_code: &str, raw_key: &str) -> String {
    if raw_key_code.is_empty() {
        raw_key.to_string()
    } else {
        raw_key_code.to_string()
    }
}

#[derive(Default)]
pub(super) struct DrawerActionOutcome {
    pub(super) take_text_focus: bool,
    pub(super) composer_changed: bool,
    pub(super) composer_focus_lost: bool,
}

/// Resolve a directional whole-portal resize chord (Ctrl+Shift+Arrow).
///
/// Returns the `(direction, axis)` pair for the arrow chords, or `None` for any
/// other key or modifier combination:
///
/// | Chord | Result |
/// |-------|--------|
/// | Ctrl+Shift+ArrowRight | grow width |
/// | Ctrl+Shift+ArrowLeft | shrink width |
/// | Ctrl+Shift+ArrowDown | grow height |
/// | Ctrl+Shift+ArrowUp | shrink height |
///
/// Both Ctrl and Shift are required; Alt / Meta must NOT be held (an OS window-
/// management chord, never a portal resize). The physical `key_code` is used so
/// the chord is layout-independent. Growing width toward the right / height
/// toward the bottom matches the top-left anchoring of the pointer and
/// Ctrl+`+`/`-` resize paths.
fn directional_portal_resize(
    key_code: &str,
    modifiers: &KeyboardModifiers,
) -> Option<(HotkeyResizeDir, HotkeyResizeAxis)> {
    if !modifiers.ctrl || !modifiers.shift || modifiers.alt || modifiers.meta {
        return None;
    }
    match key_code {
        "ArrowRight" => Some((HotkeyResizeDir::Grow, HotkeyResizeAxis::Width)),
        "ArrowLeft" => Some((HotkeyResizeDir::Shrink, HotkeyResizeAxis::Width)),
        "ArrowDown" => Some((HotkeyResizeDir::Grow, HotkeyResizeAxis::Height)),
        "ArrowUp" => Some((HotkeyResizeDir::Shrink, HotkeyResizeAxis::Height)),
        _ => None,
    }
}

/// Whether a key event is the bare Tab / Shift+Tab focus-traversal chord.
///
/// `true` only for `Tab` with no Ctrl / Alt / Meta held — the exact chord that
/// drives keyboard focus traversal.  Shift is allowed (Shift+Tab = reverse
/// traversal).  Ctrl+Tab / Ctrl+Shift+Tab are shell-reserved (tab switching);
/// Alt+Tab and Win/Cmd+Tab are OS window switchers — all excluded.
///
/// Used to keep the key-down intercept (`dispatch_key_down_event_inner`) and the
/// key-up swallow (`dispatch_key_up_event_inner`) in lockstep: a bare Tab
/// key-down is consumed for traversal, so its matching key-up must be swallowed
/// too, never reaching the composer or agent as a raw release.
fn is_bare_tab_chord(key: &str, modifiers: &KeyboardModifiers) -> bool {
    key == "Tab" && !modifiers.ctrl && !modifiers.alt && !modifiers.meta
}

/// Decode the tab actions implemented by [`crate::shell::handle_shortcut`].
/// Pairing is handled at the earlier winit OS-event stage. Other reserved
/// chords, including the Ctrl+Shift+M no-op, return `None` and are consumed by
/// [`ShellReservedShortcut`] routing without an action or agent delivery.
fn chrome_shortcut(raw: &RawKeyDownEvent) -> Option<ChromeShortcut> {
    if !raw.modifiers.ctrl || raw.modifiers.alt {
        return None;
    }
    match (raw.key.as_str(), raw.modifiers.shift) {
        ("Tab", false) => Some(ChromeShortcut::Next),
        ("Tab", true) => Some(ChromeShortcut::Prev),
        ("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8", false) => {
            raw.key.parse::<usize>().ok().map(ChromeShortcut::Goto)
        }
        ("9", false) => Some(ChromeShortcut::Last),
        _ => None,
    }
}

/// Translate an default keyboard binding into the platform-neutral
/// command vocabulary. Composer editing and shell-reserved shortcuts are
/// intercepted before this helper is called.
fn keyboard_command(
    raw: &RawKeyDownEvent,
    focus: &tze_hud_input::FocusOwner,
) -> Option<RawCommandEvent> {
    if raw.modifiers.ctrl || raw.modifiers.alt || raw.modifiers.meta {
        return None;
    }

    let node_focused = matches!(focus, tze_hud_input::FocusOwner::Node { .. });
    let tile_focused = matches!(focus, tze_hud_input::FocusOwner::Tile(_));
    let action = match (raw.key_code.as_str(), raw.key.as_str()) {
        ("Tab", _) | (_, "Tab") => {
            if raw.modifiers.shift {
                CommandAction::NavigatePrev
            } else {
                CommandAction::NavigateNext
            }
        }
        ("Enter" | "NumpadEnter", _) | (_, "Enter") => CommandAction::Activate,
        ("Space", _) | (_, " ") | (_, "Space") if node_focused => CommandAction::Activate,
        ("Escape", _) | (_, "Escape") => CommandAction::Cancel,
        ("ContextMenu", _) | (_, "ContextMenu") => CommandAction::Context,
        ("F10", _) | (_, "F10") if raw.modifiers.shift => CommandAction::Context,
        ("PageUp", _) | (_, "PageUp") if tile_focused => CommandAction::ScrollUp,
        ("PageDown", _) | (_, "PageDown") if tile_focused => CommandAction::ScrollDown,
        ("ArrowUp", _) | (_, "ArrowUp") if node_focused => CommandAction::NavigatePrev,
        ("ArrowDown", _) | (_, "ArrowDown") if node_focused => CommandAction::NavigateNext,
        ("ArrowUp", _) | (_, "ArrowUp") if tile_focused => CommandAction::ScrollUp,
        ("ArrowDown", _) | (_, "ArrowDown") if tile_focused => CommandAction::ScrollDown,
        _ => return None,
    };

    Some(RawCommandEvent {
        action,
        source: CommandSource::Keyboard,
        device_id: "keyboard".to_string(),
        timestamp_mono_us: raw.timestamp_mono_us,
    })
}

/// Return the local page-scroll step for the two page-key bindings only.
/// ArrowUp/ArrowDown share the abstract scroll command at tile focus, but they
/// are not page keys and must not inherit this page-sized local side effect.
fn keyboard_page_scroll_delta(raw: &RawKeyDownEvent) -> Option<f32> {
    match (raw.key_code.as_str(), raw.key.as_str()) {
        ("PageUp", _) | (_, "PageUp") => Some(-tze_hud_input::KEYBOARD_PAGE_SCROLL_PX),
        ("PageDown", _) | (_, "PageDown") => Some(tze_hud_input::KEYBOARD_PAGE_SCROLL_PX),
        _ => None,
    }
}

/// Home, End, Space/Shift+Space and PageDown/PageUp while OUTPUT holds reading focus.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ReadingScroll {
    Top,
    Tail,
    Page(f32),
}

fn reading_scroll_key(raw: &RawKeyDownEvent) -> Option<ReadingScroll> {
    let m = &raw.modifiers;
    if m.ctrl || m.alt || m.meta {
        return None;
    }
    let page = tze_hud_input::KEYBOARD_PAGE_SCROLL_PX;
    match (raw.key_code.as_str(), raw.key.as_str()) {
        ("Home", _) | (_, "Home") => Some(ReadingScroll::Top),
        ("End", _) | (_, "End") => Some(ReadingScroll::Tail),
        ("Space", _) | (_, " " | "Space") => {
            Some(ReadingScroll::Page(if m.shift { -page } else { page }))
        }
        _ => keyboard_page_scroll_delta(raw).map(ReadingScroll::Page),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandDispatchOutcome {
    Done,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivationReleaseOutcome {
    NotTracked,
    Released,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellShortcutOutcome {
    Consumed,
    Busy,
}

/// Keyboard work deferred from the winit event-loop thread because a required
/// lock was busy. Post-edit history resets retain only the reset intent, since
/// replaying their already accepted raw key would duplicate the draft or send.
///
/// Stored in `WindowedRuntimeState::pending_keyboard_events` and retried once
/// per `about_to_wait` iteration via `drain_pending_keyboard_events`, matching
/// the `drain_portal_projection` sibling pattern.
#[derive(Debug)]
pub(super) enum PendingKeyboardEvent {
    KeyDown(RawKeyDownEvent),
    KeyUp(RawKeyUpEvent),
    Character(RawCharacterEvent),
    ResetInputHistory(tze_hud_scene::SceneId),
}

/// Outcome of a Tab / Shift+Tab keyboard focus-traversal attempt.
///
/// `Done` — the traversal ran (the FocusManager cycle advanced, or was empty)
/// and the Tab event was consumed.
/// `Busy` — a required lock (shared-state / scene) stayed contended past the
/// bounded `INTERACTION_LOCK_BUDGET` spin; the caller defers the Tab event to
/// the next `about_to_wait` drain (the overrun fallback).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TabFocusOutcome {
    Done,
    Busy,
}

/// Outcome of an Escape-clear attempt on a composer-less focus stop.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum EscapeClearOutcome {
    /// Focus was released (a node/tile owner was cleared).
    Cleared,
    /// No owner to clear — the caller proceeds with normal Escape handling.
    NoOwner,
    /// A required lock stayed contended — the caller defers the event.
    Busy,
}

/// Runtime-local portal focus classification, including lock-busy recovery.
enum PortalKeyFocus {
    /// A required lock stayed contended — defer the event and retry.
    Busy,
    /// Focus is on the composer — normal editing, no recovery.
    Composer,
    /// Focus is anywhere recovery does not apply.
    Other,
    /// Focus is on a non-composer portal control sharing a tile with a composer.
    Control(PortalControlSnapshot),
}

/// Owned snapshot of a focused portal control (hud-2v8br), captured under the
/// scene lock so the runtime can recover composer focus after releasing it.
struct PortalControlSnapshot {
    tile_id: tze_hud_scene::SceneId,
    /// The sibling composer node to redirect typing / Escape into.
    composer_node: tze_hud_scene::SceneId,
}

/// Returns `true` for the Escape key (recovery-to-composer trigger, hud-2v8br).
pub(super) fn is_escape_key(key: &str, key_code: &str) -> bool {
    key_code == "Escape" || key == "Escape"
}

/// Returns `true` for Enter / Space — the activation keys for a Tab-focused
/// portal control (hud-2v8br), mirroring a pointer click.
pub(super) fn is_activation_key(key: &str, key_code: &str) -> bool {
    matches!(key_code, "Enter" | "NumpadEnter" | "Space")
        || matches!(key, "Enter" | "\r" | "\n" | " ")
}

fn restore_front_requeued_event(
    pending_keyboard_events: &mut VecDeque<PendingKeyboardEvent>,
    len_after_pop: usize,
) -> bool {
    if pending_keyboard_events.len() <= len_after_pop {
        return false;
    }

    if let Some(requeued_event) = pending_keyboard_events.pop_back() {
        pending_keyboard_events.push_front(requeued_event);
    }
    true
}

/// Bounded FIFO keyboard drain helper: runs `dispatch` at most `limit` times,
/// stopping on `ControlFlow::Break(())` so newly deferred events wait for next tick.
fn drain_keyboard_queue_bounded<F>(limit: usize, mut dispatch: F)
where
    F: FnMut() -> ControlFlow<()>,
{
    for _ in 0..limit {
        if dispatch().is_break() {
            break;
        }
    }
}

impl WinitApp {
    /// Snap the input-pane history's scroll offset back to the tail.
    ///
    /// Called on every accepted composer keystroke: unlike ordinary content
    /// growth (which deliberately leaves a `ScrolledBack` viewport alone), a
    /// viewer actively typing into their own composer should not be stranded
    /// away from their live draft. Busy locks retain the reset in the keyboard
    /// FIFO without replaying the accepted edit. No-op (and no scene write)
    /// once the tile is already at the tail.
    pub(super) fn reset_input_history_scroll_to_tail(&mut self, tile_id: tze_hud_scene::SceneId) {
        if let Ok(state) = self.state.shared_state.try_lock()
            && let Ok(mut scene) = state.scene.try_lock()
        {
            self.state
                .input_processor
                .reset_portal_input_scroll_to_tail(tile_id, &mut scene);
        } else {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::ResetInputHistory(tile_id));
        }
    }

    // ── Keyboard drain helpers ────────────────────────────────────────────

    /// Execute a shell-reserved shortcut locally before any portal/composer or
    /// focused-agent route. Tab shortcuts update the authoritative scene and its
    /// lock-free event-loop mirror. Other reserved chords (for example
    /// Ctrl+Shift+M) are consumed without any action.
    ///
    /// The bounded lock/defer behavior matches other deliberate keyboard
    /// actions in this module. On contention the caller requeues the original
    /// event at FIFO front rather than leaking it through the agent path.
    fn handle_shell_reserved_shortcut(&mut self, raw: &RawKeyDownEvent) -> ShellShortcutOutcome {
        let Some(shortcut) = chrome_shortcut(raw) else {
            // A reserved chord with no chrome action (Ctrl+Shift+M,
            // Ctrl+Shift+Escape) is consumed without one.
            return ShellShortcutOutcome::Consumed;
        };

        let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET) else {
            return ShellShortcutOutcome::Busy;
        };
        let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
            return ShellShortcutOutcome::Busy;
        };

        // SceneGraph is authoritative for actual content visibility. Chrome's
        // internal tab slots are reconciled to the same runtime-owned order so
        // the existing shell state machine chooses the target index, while
        // deliberately avoiding agent-supplied scene tab names in chrome.
        let mut ordered_tabs: Vec<(tze_hud_scene::SceneId, u32, u64)> = scene
            .tabs
            .values()
            .map(|tab| (tab.id, tab.display_order, tab.created_at_ms))
            .collect();
        ordered_tabs.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.as_uuid().as_bytes().cmp(b.0.as_uuid().as_bytes()))
        });
        let active_index = scene
            .active_tab
            .and_then(|active| ordered_tabs.iter().position(|(id, ..)| *id == active))
            .unwrap_or(0);

        let mut chrome = match self.state.chrome_state.try_write() {
            Ok(chrome) => chrome,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return ShellShortcutOutcome::Busy;
            }
        };
        chrome.tabs = (0..ordered_tabs.len())
            .map(|index| ChromeTab {
                active: index == active_index,
            })
            .collect();
        chrome.active_tab_index = active_index;
        let result = handle_shortcut(&mut chrome, shortcut);
        debug_assert!(result.consumed);
        let target_tab = result
            .new_tab_index
            .and_then(|index| ordered_tabs.get(index))
            .map(|(id, ..)| *id);
        drop(chrome);

        if let Some(target_tab) = target_tab
            && scene.switch_active_tab(target_tab).is_ok()
        {
            state.refresh_active_tab_mirror(&scene);
        }
        ShellShortcutOutcome::Consumed
    }

    /// Route OS key-down input through native shell, portal, composer and
    /// focused-command handling. Safe mode captures input before local routing.
    pub(super) fn dispatch_key_down_event(&mut self, raw: &RawKeyDownEvent) {
        // ── Priority 1: Safe-mode capture ─────────────────────────────────
        // (See the inner fn / historical comments for the full precedence
        // rationale.)  Lock-free AtomicBool mirror read; never fails under
        // contention.  Safe mode owns ALL input — drop before anything else.
        if self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
        {
            tracing::debug!(
                key = %str_preview(&raw.key),
                "safe-mode capture: key dropped (safe mode active — chrome layer owns input)"
            );
            return;
        }

        // FIFO guard: if earlier events are still pending, queue this one
        // immediately so it cannot bypass them even when the lock is free.
        if !self.state.pending_keyboard_events.is_empty()
            || !self.state.pending_pointer_buttons.is_empty()
        {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
            return;
        }
        // Resolve the active tab via the lock-free mirror.
        // None = mirror momentarily busy → defer to the next about_to_wait.
        let Some(active_tab) = self.active_tab_for_keyboard_dispatch() else {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
            return;
        };
        self.dispatch_key_down_event_inner(raw, active_tab);
    }

    pub(super) fn focused_drawer_iid(
        &self,
        scene: &tze_hud_scene::SceneGraph,
        tab: tze_hud_scene::SceneId,
    ) -> Option<String> {
        let node_id = self.state.focus_manager.current_owner(tab).node_id()?;
        match &scene.nodes.get(&node_id)?.data {
            tze_hud_scene::NodeData::HitRegion(hr) if hr.interaction_id.starts_with("drawer:") => {
                Some(hr.interaction_id.clone())
            }
            _ => None,
        }
    }

    pub(super) fn restore_drawer_focus(
        fm: &mut tze_hud_input::FocusManager,
        driver: &crate::portal::PortalDriver,
        scene: &tze_hud_scene::SceneGraph,
        tab: tze_hud_scene::SceneId,
        iid: &str,
    ) {
        if let Some(active) = driver.active_conversation()
            && let Some(nid) = Self::find_drawer_hit_node(scene, active, iid)
                .or_else(|| Self::find_drawer_hit_node(scene, active, "drawer:settings"))
        {
            fm.focus_node_via_command(tab, active, nid, scene);
        }
    }

    pub(super) fn find_drawer_hit_node(
        scene: &tze_hud_scene::SceneGraph,
        tile_id: tze_hud_scene::SceneId,
        iid: &str,
    ) -> Option<tze_hud_scene::SceneId> {
        let root = scene.tiles.get(&tile_id)?.root_node?;
        scene
            .nodes
            .get(&root)?
            .children
            .iter()
            .copied()
            .find(|cid| {
                matches!(
                    scene.nodes.get(cid).map(|n| &n.data),
                    Some(tze_hud_scene::NodeData::HitRegion(hr))
                        if hr.accepts_focus && hr.interaction_id == iid
                )
            })
    }

    pub(super) fn apply_drawer_action_in_scene(
        driver: &mut crate::portal::PortalDriver,
        input_processor: &mut tze_hud_input::InputProcessor,
        focus_manager: &mut tze_hud_input::FocusManager,
        scene: &mut tze_hud_scene::SceneGraph,
        tab_id: tze_hud_scene::SceneId,
        action: crate::portal::DrawerAction,
        focus_origin: (bool, Option<&str>),
    ) -> DrawerActionOutcome {
        let (tab_nav, focused_drawer_iid) = focus_origin;
        use crate::portal::DrawerAction;
        let mut out = DrawerActionOutcome::default();
        match action {
            DrawerAction::OpenPreview(speaker) => {
                let was_composer = input_processor.is_composer_active();
                if let Some(active_id) = driver.active_conversation()
                    && driver.open_drawer_preview(scene, speaker, was_composer)
                {
                    input_processor.restore_tile_scroll_state(
                        active_id,
                        (0.0, 0.0),
                        Some(false),
                        scene,
                    );
                    if was_composer {
                        input_processor.clear_keyboard_focus(focus_manager, scene, tab_id);
                        out.composer_focus_lost = true;
                    }
                    if let Some(nid) =
                        Self::find_drawer_hit_node(scene, active_id, "drawer:preview_close")
                    {
                        focus_manager.focus_node_via_command(tab_id, active_id, nid, scene);
                    }
                    out.take_text_focus = true;
                }
                return out;
            }
            DrawerAction::ClosePreview => {
                if let Some(restore) = driver.close_drawer_preview(scene) {
                    input_processor.restore_tile_scroll_state(
                        restore.tile_id,
                        restore.scroll,
                        restore.follow_tail,
                        scene,
                    );
                    if restore.was_composer_focused
                        && scene.tile_id_shown(restore.tile_id)
                        && let Some(&node) = scene.overlay.tile_composer_nodes.get(&restore.tile_id)
                    {
                        input_processor.recover_composer_focus(
                            focus_manager,
                            scene,
                            tab_id,
                            restore.tile_id,
                            node,
                        );
                        out.take_text_focus = true;
                        out.composer_changed = true;
                    } else {
                        let tag = match restore.speaker {
                            tze_hud_portal::hub::OutputKind::Viewer => "viewer",
                            tze_hud_portal::hub::OutputKind::Assistant => "assistant",
                        };
                        if let Some(nid) = Self::find_drawer_hit_node(
                            scene,
                            restore.tile_id,
                            &format!("drawer:preview:{tag}"),
                        ) {
                            focus_manager.focus_node_via_command(
                                tab_id,
                                restore.tile_id,
                                nid,
                                scene,
                            );
                        } else {
                            input_processor.clear_keyboard_focus(focus_manager, scene, tab_id);
                        }
                    }
                }
                return out;
            }
            DrawerAction::Quote(speaker) => {
                let Some(active_id) = driver.active_conversation() else {
                    return out;
                };
                if !scene.overlay.tile_composer_nodes.contains_key(&active_id) {
                    return out;
                }
                let selected_quote = if speaker.is_none()
                    && input_processor
                        .output_reading
                        .selection
                        .is_some_and(|s| s.tile == active_id)
                    && let Some(tze_hud_input::portal_reading::ReadingEffect::Copy(text)) =
                        input_processor.output_copy()
                {
                    let formatted = tze_hud_portal::render::format_quoted_markdown(&text);
                    (!formatted.is_empty()).then_some(formatted)
                } else {
                    None
                };
                let effective_speaker = speaker.or_else(|| driver.drawer_preview_speaker());
                let Some(quoted) = selected_quote
                    .as_ref()
                    .cloned()
                    .or_else(|| driver.quote_markdown(active_id, effective_speaker))
                else {
                    return out;
                };
                if selected_quote.is_some() {
                    let _ = input_processor.output_escape(scene);
                }
                if let Some(restore) = driver.close_drawer_preview(scene) {
                    input_processor.restore_tile_scroll_state(
                        restore.tile_id,
                        restore.scroll,
                        restore.follow_tail,
                        scene,
                    );
                }
                driver.ensure_drawer_expanded(scene);
                if !scene.tile_id_shown(active_id) {
                    return out;
                }
                let Some(&composer_node) = scene.overlay.tile_composer_nodes.get(&active_id) else {
                    return out;
                };
                input_processor.recover_composer_focus(
                    focus_manager,
                    scene,
                    tab_id,
                    active_id,
                    composer_node,
                );
                let needs_leading_nl = input_processor.composer_draft_snapshot().is_some_and(
                    |(text, cursor, selection_anchor, ..)| {
                        let insert_pos = cursor.min(selection_anchor).min(text.len());
                        insert_pos > 0 && !text[..insert_pos].ends_with('\n')
                    },
                );
                let payload = if needs_leading_nl {
                    format!("\n{quoted}")
                } else {
                    quoted
                };
                let _ = input_processor.insert_multiline_into_composer(&payload);
                driver.clear_input_feedback_for_tile(active_id, scene);
                out.take_text_focus = true;
                out.composer_changed = true;
                return out;
            }
            _ => {}
        }
        let next = driver.drawer_action(scene, action);
        if matches!(action, DrawerAction::TogglePicker) && driver.drawer_picker_open() {
            out.take_text_focus = true;
        }
        if let Some(restore) = driver.take_pending_preview_restore() {
            input_processor.restore_tile_scroll_state(
                restore.tile_id,
                restore.scroll,
                restore.follow_tail,
                scene,
            );
        }
        if matches!(action, DrawerAction::Close | DrawerAction::Minimize) {
            input_processor.clear_keyboard_focus(focus_manager, scene, tab_id);
            out.composer_focus_lost = true;
        } else if tab_nav
            && let Some(next_id) = next
            && let Some(nid) =
                Self::find_drawer_hit_node(scene, next_id, &format!("drawer:tab:{next_id}"))
        {
            focus_manager.focus_node_via_command(tab_id, next_id, nid, scene);
        } else if let Some(next_id) = next
            && scene.tile_id_shown(next_id)
            && let Some(&node) = scene.overlay.tile_composer_nodes.get(&next_id)
        {
            input_processor.recover_composer_focus(focus_manager, scene, tab_id, next_id, node);
            out.take_text_focus = true;
            out.composer_changed = true;
        } else if let Some(iid) = focused_drawer_iid {
            Self::restore_drawer_focus(focus_manager, driver, scene, tab_id, iid);
        }
        out
    }

    /// FIFO-ordered inner routing for a key-down event.
    ///
    /// Called by [`Self::dispatch_key_down_event`] (Stage-1) with the active tab
    /// already resolved, and by `drain_pending_keyboard_events` for queued
    /// events.  This MUST NOT re-apply the FIFO guard (`pending_keyboard_events`
    /// non-empty), since the drain processes the queue in order and a guard here
    /// would rotate the front event to the back forever (livelock).
    ///
    /// `active_tab` is the value already read from the mirror: `Some(tab)` to
    /// route, `None` to drop (no active tab → no composer / agent target).
    pub(super) fn dispatch_key_down_event_inner(
        &mut self,
        raw: &RawKeyDownEvent,
        active_tab: Option<tze_hud_scene::SceneId>,
    ) {
        // ── Priority 2: Shell/chrome-reserved shortcuts ───────────────────
        //
        // Shell-reserved shortcuts (Ctrl+Tab, Ctrl+1..9, Ctrl+Shift+M, etc.)
        // MUST win over portal resize hotkeys and MUST never reach agents.
        //
        // The HUD's global chords (pause, panel, pairing) are OS hotkeys and
        // never reach the window; while the control panel is open it takes
        // every key before this router.
        if ShellReservedShortcut::is_reserved(
            &raw.key,
            raw.modifiers.ctrl,
            raw.modifiers.shift,
            raw.modifiers.alt,
        ) {
            match self.handle_shell_reserved_shortcut(raw) {
                ShellShortcutOutcome::Consumed => {
                    self.state
                        .consumed_shell_shortcut_keydowns
                        .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                    tracing::debug!(
                        key = %str_preview(&raw.key),
                        ctrl = raw.modifiers.ctrl,
                        shift = raw.modifiers.shift,
                        "shell-reserved shortcut handled locally and consumed"
                    );
                }
                ShellShortcutOutcome::Busy => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                }
            }
            return;
        }

        // Held local keys never turn into agent input after focus or publication
        // changes. Shell/panel routing still has first refusal.
        let key_identity = keyboard_key_identity(&raw.key_code, &raw.key);
        let reply = &mut self.state.notification_reply;
        let held_reply_key = reply.suppress_held_key(&key_identity, raw.repeat, true);
        if held_reply_key || self.state.notification_keydowns.contains(&key_identity) {
            if held_reply_key || reply.active.is_some() {
                reply.ignore_character_at = Some(raw.timestamp_mono_us);
            }
            return;
        }

        // Finish the physical exit sequence before letting any later key reach
        // the saved editor. Its character event is consumed by the same debt.
        if self.state.answer_keyboard.return_key.is_some() {
            self.state.notification_keydowns.insert(key_identity);
            return;
        }

        match self.route_notification_reply_key(raw) {
            Ok(true) => return,
            Err(()) => {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                return;
            }
            Ok(false) => {}
        }

        // Esc dismisses an open drag-handle context menu before tab/notification routing.
        if is_escape_key(&raw.key, &raw.key_code)
            && !(raw.modifiers.ctrl || raw.modifiers.alt || raw.modifiers.meta)
            && (self.state.context_menu_open
                || self
                    .state
                    .pipeline
                    .hit_test_snapshot
                    .load()
                    .context_menu
                    .is_some())
        {
            self.state.context_menu_open = true;
            self.cancel_context_menu();
            self.tick_context_menu_auto_dismiss();
            self.state
                .consumed_command_keydowns
                .insert(keyboard_key_identity(&raw.key_code, &raw.key));
            return;
        }

        // No active tab → nothing else to route to. Drop after global shell
        // handling, which must not depend on a focused content tab.
        let Some(tab_id) = active_tab else {
            match self.route_notification_key(raw, None) {
                Err(()) => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                }
                Ok(false)
                    if is_escape_key(&raw.key, &raw.key_code)
                        && !raw.modifiers.ctrl
                        && !raw.modifiers.alt
                        && !raw.modifiers.meta =>
                {
                    self.return_focus_after_key(raw);
                }
                _ => {}
            }
            return;
        };

        let owner = self.state.focus_manager.current_owner(tab_id);
        if self.state.composer_preedit.is_none()
            && self.state.answer_keyboard.focus.is_none()
            && !raw.modifiers.meta
            && let Some(id) = self.state.portal_projection_driver.active_conversation()
            && owner.tile_id().is_none_or(|focused| focused == id)
        {
            use crate::portal::DrawerAction;
            let bare_esc = is_escape_key(&raw.key, &raw.key_code)
                && !raw.modifiers.ctrl
                && !raw.modifiers.alt
                && !raw.modifiers.shift;
            let picker_open = self.state.portal_projection_driver.drawer_picker_open();
            let preview_open = self.state.portal_projection_driver.drawer_preview_open();
            let mut picker_swallow_char_keydown = false;
            let action = if picker_open {
                match (
                    raw.modifiers.alt,
                    raw.modifiers.ctrl,
                    raw.modifiers.shift,
                    raw.key_code.as_str(),
                ) {
                    (false, false, false, _) if bare_esc => Some(DrawerAction::ClosePicker),
                    (false, true, false, "KeyK") => Some(DrawerAction::ClosePicker),
                    (true, false, false, "KeyI") => Some(DrawerAction::Select(id)),
                    (false, false, false, "ArrowDown")
                    | (false, true, false, "KeyN")
                    | (false, false, false, "Tab") => Some(DrawerAction::PickerMove(1)),
                    (false, false, false, "ArrowUp")
                    | (false, true, false, "KeyP")
                    | (false, false, true, "Tab") => Some(DrawerAction::PickerMove(-1)),
                    (false, false, false, "Home") => Some(DrawerAction::PickerJump(false)),
                    (false, false, false, "End") => Some(DrawerAction::PickerJump(true)),
                    (false, false, false, "Enter" | "NumpadEnter") => {
                        Some(DrawerAction::PickerAccept)
                    }
                    (false, false, false, "Backspace") => Some(DrawerAction::PickerBackspace),
                    (false, false, false | true, "Space") => Some(DrawerAction::PickerSpace),
                    _ => {
                        // Consume printable keydowns while picker is open without
                        // populating `notification_keydowns`, so the matching
                        // Character/IME event still feeds `drawer_picker_input`.
                        picker_swallow_char_keydown = true;
                        None
                    }
                }
            } else if bare_esc && preview_open {
                Some(DrawerAction::ClosePreview)
            } else if bare_esc && self.state.portal_projection_driver.drawer_settings_open() {
                Some(DrawerAction::Settings)
            } else {
                match (
                    raw.modifiers.alt,
                    raw.modifiers.ctrl,
                    raw.modifiers.shift,
                    raw.key_code.as_str(),
                ) {
                    (true, false, false, "KeyI") => Some(DrawerAction::Select(id)),
                    (false, true, false, "KeyK") => Some(DrawerAction::TogglePicker),
                    (false, true, false, "PageDown") => Some(DrawerAction::Next),
                    (false, true, true, "KeyK") | (false, true, false, "PageUp") => {
                        Some(DrawerAction::Previous)
                    }
                    (false, true, true, "KeyQ") => Some(DrawerAction::Quote(None)),
                    _ => None,
                }
            };
            if picker_swallow_char_keydown {
                let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
                else {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                    return;
                };
                let Some(scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                    return;
                };
                if scene.tile_id_shown(id)
                    && scene.tiles.get(&id).is_some_and(|t| t.tab_id == tab_id)
                {
                    self.state.consumed_command_keydowns.insert(key_identity);
                    return;
                }
            }
            let key_for_focused_drawer = action.is_none()
                && !self.state.input_processor.is_composer_active()
                && owner.node_id().is_some()
                && !raw.modifiers.alt
                && !raw.modifiers.ctrl
                && matches!(
                    raw.key_code.as_str(),
                    "Enter" | "Space" | "ArrowLeft" | "ArrowRight" | "Home" | "End"
                );
            if action.is_some() || key_for_focused_drawer {
                let mut handled_drawer = false;
                'drawer: {
                    let Some(state) =
                        spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
                    else {
                        self.state
                            .pending_keyboard_events
                            .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                        return;
                    };
                    let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET)
                    else {
                        self.state
                            .pending_keyboard_events
                            .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                        return;
                    };
                    if !scene.tile_id_shown(id) || scene.tiles[&id].tab_id != tab_id {
                        break 'drawer;
                    }
                    // Tab onto a card keeps the drawer stop underneath it.
                    // Only Esc closing an open drawer dialog precedes that card.
                    if scene.overlay.notification_focus.is_some() && !bare_esc && !picker_open {
                        break 'drawer;
                    }
                    let mut moved_focus = false;
                    let focused_drawer_iid = self.focused_drawer_iid(&scene, tab_id);
                    let tab_nav = focused_drawer_iid
                        .as_deref()
                        .is_some_and(|s| s.starts_with("drawer:tab:"))
                        && matches!(
                            raw.key_code.as_str(),
                            "ArrowLeft" | "ArrowRight" | "Home" | "End"
                        );
                    let resolved = action.or_else(|| {
                        let iid = focused_drawer_iid.as_deref()?;
                        let mapped = self
                            .state
                            .portal_projection_driver
                            .drawer_action_for_interaction_id(iid)?;
                        match raw.key_code.as_str() {
                            "Enter" | "Space" => Some(mapped),
                            "ArrowLeft" if tab_nav => Some(DrawerAction::Previous),
                            "ArrowRight" if tab_nav => Some(DrawerAction::Next),
                            "Home" if tab_nav => Some(DrawerAction::First),
                            "End" if tab_nav => Some(DrawerAction::Last),
                            "ArrowLeft" | "ArrowRight" => {
                                let rev = raw.key_code == "ArrowLeft";
                                self.state.input_processor.navigate_focus(
                                    &mut self.state.focus_manager,
                                    &mut scene,
                                    tab_id,
                                    rev,
                                );
                                moved_focus = true;
                                None
                            }
                            _ => None,
                        }
                    });
                    if moved_focus {
                        self.state.notification_keydowns.insert(key_identity);
                        handled_drawer = true;
                    } else if let Some(action) = resolved {
                        let allow_repeat = matches!(
                            action,
                            DrawerAction::PickerMove(_)
                                | DrawerAction::PickerBackspace
                                | DrawerAction::PickerSpace
                        );
                        if allow_repeat {
                            self.state.consumed_command_keydowns.insert(key_identity);
                        } else {
                            self.state.notification_keydowns.insert(key_identity);
                        }
                        handled_drawer = true;
                        if !raw.repeat || allow_repeat {
                            let _ = Self::apply_drawer_action_in_scene(
                                &mut self.state.portal_projection_driver,
                                &mut self.state.input_processor,
                                &mut self.state.focus_manager,
                                &mut scene,
                                tab_id,
                                action,
                                (tab_nav, focused_drawer_iid.as_deref()),
                            );
                        }
                    }
                }
                if handled_drawer {
                    if self.state.input_processor.is_composer_active() {
                        self.push_local_composer_echo(Instant::now());
                    } else {
                        self.clear_local_composer_echo();
                    }
                    return;
                }
            }
        }

        {
            // Priority 4: Portal resize hotkeys (Ctrl+`+`/`-` and Ctrl+Shift+Arrow).
            if let Some(dir) = HotkeyResizeDir::from_key(&raw.key, raw.modifiers.ctrl)
                .or_else(|| HotkeyResizeDir::from_key_code(&raw.key_code, raw.modifiers.ctrl))
            {
                if self.apply_portal_resize_hotkey(tab_id, dir, HotkeyResizeAxis::Both) {
                    self.state
                        .consumed_portal_resize_keydowns
                        .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                    tracing::debug!(
                        key = %str_preview(&raw.key),
                        key_code = %str_preview(&raw.key_code),
                        "portal resize: Ctrl hotkey consumed"
                    );
                    return;
                }
            } else if !self.state.input_processor.is_composer_active()
                && let Some((dir, axis)) = directional_portal_resize(&raw.key_code, &raw.modifiers)
                && self.apply_portal_resize_hotkey(tab_id, dir, axis)
            {
                self.state
                    .consumed_portal_resize_keydowns
                    .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                tracing::debug!(
                    key_code = %str_preview(&raw.key_code),
                    ?axis,
                    "portal resize: Ctrl+Shift+Arrow consumed"
                );
                return;
            }
        }

        match self.route_notification_key(raw, active_tab) {
            Ok(true) => return,
            Err(()) => {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                return;
            }
            Ok(false) => {}
        }

        // Portal OUTPUT reading keys (hud-ljhku.2).
        match self.route_output_reading_key(raw, tab_id) {
            Ok(true) => {
                self.state
                    .notification_keydowns
                    .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                return;
            }
            Err(()) => {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                return;
            }
            Ok(false) => {}
        }

        // Bare Tab / Shift+Tab focus traversal (after shell/resize, before composer).
        if is_bare_tab_chord(&raw.key, &raw.modifiers) {
            let command = keyboard_command(raw, self.state.focus_manager.current_owner(tab_id))
                .expect("bare Tab is always a command binding");
            if self.navigate_portal_focus(tab_id, raw.modifiers.shift, &command)
                == TabFocusOutcome::Busy
            {
                // A required lock was busy — defer and retry on the next drain,
                // mirroring the composer/namespace busy-defer paths below.
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
            }
            return;
        }

        // ── Portal control keyboard recovery (hud-2v8br) ────────────────────
        //
        // When Tab has parked focus on a non-composer portal control (minimize /
        // restore / submit), a keyboard-only viewer must never be stranded:
        //   - Escape recovers focus to the composer (explicit recovery),
        //   - other keys are consumed; printable text recovers via the
        //     following Character event (dispatch_character_event_inner).
        // Gated on `!is_composer_active()` so normal composer editing (where the
        // composer is the focus sink) is untouched — Enter submits, Space types,
        // Escape leaves (keeping the draft), all handled by the intercept below.
        if !self.state.input_processor.is_composer_active() {
            match self.portal_key_focus(tab_id) {
                PortalKeyFocus::Busy => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                    return;
                }
                PortalKeyFocus::Control(control) => {
                    if is_escape_key(&raw.key, &raw.key_code) {
                        if self.refocus_composer_from_control(
                            tab_id,
                            control.tile_id,
                            control.composer_node,
                        ) == TabFocusOutcome::Busy
                        {
                            self.state
                                .pending_keyboard_events
                                .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                        } else {
                            self.state
                                .notification_keydowns
                                .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                        }
                        return;
                    }
                    // Consume: printable text recovers via the Character event.
                    return;
                }
                PortalKeyFocus::Other => {
                    // Escape on a composer-less focus stop (a focusable node with
                    // no composer sibling, or a tile-level stop) clears focus so
                    // the keyboard user is never stranded on a control they cannot
                    // type into — a later Tab re-enters the cycle.
                    if is_escape_key(&raw.key, &raw.key_code) {
                        let command =
                            keyboard_command(raw, self.state.focus_manager.current_owner(tab_id))
                                .expect("unmodified Escape is always a CANCEL command binding");
                        match self.try_escape_clear_focus(tab_id, &command) {
                            EscapeClearOutcome::Cleared => {
                                self.state
                                    .consumed_command_keydowns
                                    .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                                self.return_focus_after_key(raw);
                                return;
                            }
                            EscapeClearOutcome::Busy => {
                                self.state
                                    .pending_keyboard_events
                                    .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                                return;
                            }
                            EscapeClearOutcome::NoOwner => {
                                self.return_focus_after_key(raw);
                                return;
                            }
                        }
                    }
                }
                PortalKeyFocus::Composer => {}
            }
        }

        // ── Composer draft intercept ──────────────────────────────
        if self.state.input_processor.is_composer_active() {
            // Every Escape stops here and never changes draft text: a bare one
            // collapses a selection, else leaves, keeping the draft for refocus.
            if is_escape_key(&raw.key, &raw.key_code) {
                let modified = raw.modifiers.ctrl || raw.modifiers.alt || raw.modifiers.meta;
                let selection_caret = self
                    .state
                    .input_processor
                    .composer_draft_snapshot()
                    .and_then(|(_, cursor, anchor, ..)| (cursor != anchor).then_some(cursor));
                if modified || selection_caret.is_some() {
                    if let Some(cursor) = selection_caret.filter(|_| !modified) {
                        self.state
                            .input_processor
                            .route_pointer_selection_to_composer(cursor, cursor);
                        self.push_local_composer_echo(Instant::now());
                    }
                    self.state
                        .notification_keydowns
                        .insert(keyboard_key_identity(&raw.key_code, &raw.key));
                    return;
                }
                let command = keyboard_command(raw, self.state.focus_manager.current_owner(tab_id))
                    .expect("bare Escape is a cancel binding");
                match self.try_escape_clear_focus(tab_id, &command) {
                    EscapeClearOutcome::Busy => self
                        .state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone())),
                    _ => {
                        self.clear_local_composer_echo();
                        self.return_focus_after_key(raw);
                    }
                }
                return;
            }
            let history_tile_id = match self.composer_target_for_tab(tab_id) {
                ComposerTargetLookup::Ready(tile_id) => Some(tile_id),
                ComposerTargetLookup::Busy => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                    return;
                }
                ComposerTargetLookup::Unavailable => None,
            };
            // Soft-wrap vertical caret movement: for ArrowUp/ArrowDown,
            // hand the input layer the compositor's latest wrapped-line layout so
            // the caret can step between visual rows. Read the reverse channel only
            // for the vertical keys (avoids cloning the layout on every keystroke);
            // `None`/stale simply falls back to hard-newline movement.
            if matches!(raw.key_code.as_str(), "ArrowUp" | "ArrowDown") {
                let layout = self
                    .state
                    .composer_visual_layout
                    .lock()
                    .ok()
                    .and_then(|g| g.clone());
                self.state
                    .input_processor
                    .set_composer_visual_layout(layout);
            }
            // Ctrl+C / Ctrl+X (copy / cut): snapshot the current selection to the
            // OS clipboard BEFORE routing the keystroke — a cut mutates the draft
            // in `route_key_down_to_composer` below, so the copy must be read
            // first. The input layer then consumes the keystroke (and, for cut,
            // deletes the selection), so it never leaks to the agent. Clipboard
            // write is a no-op off Windows; an empty selection writes nothing
            //. Ctrl+Alt is excluded so it cannot shadow AltGr.
            if raw.modifiers.ctrl
                && !raw.modifiers.alt
                && matches!(raw.key_code.as_str(), "KeyC" | "KeyX")
            {
                if let Some(selected) = self.state.input_processor.composer_selected_text() {
                    let _ = crate::clipboard::write_text(&selected);
                }
            }
            let composer_input_started = Instant::now();
            let prev_caret = self
                .state
                .input_processor
                .composer_draft_snapshot()
                .map(|(_, cursor, anchor, ..)| (cursor, anchor));
            let (consumed, outcome) = self.state.input_processor.route_key_down_to_composer(
                &raw.key_code,
                &raw.key,
                raw.modifiers.shift,
                raw.modifiers.ctrl,
                raw.modifiers.alt,
            );
            let key_down_is_terminal =
                matches!(outcome, tze_hud_input::ComposerOutcome::Submitted(_));
            let edited = matches!(outcome, tze_hud_input::ComposerOutcome::Edited);
            if let tze_hud_input::ComposerOutcome::Submitted(text) = outcome {
                let accepted = history_tile_id
                    .is_some_and(|tid| self.submit_composer_reply(tid, text.clone()));
                if !accepted && let Some((cursor, anchor)) = prev_caret {
                    self.state
                        .input_processor
                        .restore_composer_draft(text, cursor, anchor);
                }
            }
            if edited
                && let Some(tile_id) = history_tile_id
                && let Ok(state) = self.state.shared_state.try_lock()
                && let Ok(mut scene) = state.scene.try_lock()
            {
                self.state
                    .portal_projection_driver
                    .clear_input_feedback_for_tile(tile_id, &mut scene);
            }
            if key_down_is_terminal {
                if self.state.input_processor.is_composer_active() {
                    self.push_local_composer_echo(composer_input_started);
                } else {
                    self.clear_local_composer_echo();
                }
            }
            if consumed {
                tracing::debug!(
                    key_code = %str_preview(&raw.key_code),
                    "composer: KeyDown consumed by draft manager"
                );
                if !key_down_is_terminal {
                    self.push_local_composer_echo(composer_input_started);
                    if let Some(tile_id) = history_tile_id {
                        self.reset_input_history_scroll_to_tail(tile_id);
                    }
                }
                return;
            }
        }

        let focus_owner = self.state.focus_manager.current_owner(tab_id).clone();

        // ── Platform-neutral command dispatch ─────────────
        // Composer editing and portal-control compatibility have already had
        // first refusal above. Ordinary focused elements receive the abstract
        // command rather than a device-specific raw key.
        if let Some(command) = keyboard_command(raw, &focus_owner) {
            let key_identity = keyboard_key_identity(&raw.key_code, &raw.key);
            if matches!(
                command.action,
                CommandAction::NavigateNext | CommandAction::NavigatePrev
            ) {
                let reverse = command.action == CommandAction::NavigatePrev;
                if self.navigate_portal_focus(tab_id, reverse, &command) == TabFocusOutcome::Busy {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
                } else {
                    self.state.consumed_command_keydowns.insert(key_identity);
                }
                return;
            }
            if self.dispatch_focused_command(
                tab_id,
                &command,
                keyboard_page_scroll_delta(raw),
                &key_identity,
            ) == CommandDispatchOutcome::Busy
            {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::KeyDown(raw.clone()));
            } else {
                self.state.consumed_command_keydowns.insert(key_identity);
            }
        }
    }

    /// Advance keyboard focus by one step for a Tab / Shift+Tab key-down
    /// and apply the resulting local focus transition.
    ///
    /// Drives [`tze_hud_input::InputProcessor::navigate_focus`] — the no-pointer
    /// analogue of the pointer click-to-focus path — so the composer (and any
    /// focusable region) is reachable without a pointer.  The composer
    /// activation / hit-region-focus bookkeeping is handled inside
    /// `navigate_focus`; this method mirrors the pointer path's transition
    /// handling in `lifecycle.rs`, including composer blur delivery-context
    /// capture and local-echo clear.
    ///
    /// Returns [`TabFocusOutcome::Busy`] when the shared-state or scene lock
    /// stays contended past [`INTERACTION_LOCK_BUDGET`], so the caller can defer
    /// the Tab event to the next drain (the overrun fallback).
    fn navigate_portal_focus(
        &mut self,
        tab_id: tze_hud_scene::SceneId,
        reverse: bool,
        command: &RawCommandEvent,
    ) -> TabFocusOutcome {
        // A Tab / Shift+Tab focus traversal is a discrete, deliberate user action
        // that must produce visible feedback this frame, so acquire with a bounded
        // spin (INTERACTION_LOCK_BUDGET) rather than a single try_lock — the same
        // strategy `apply_portal_resize_hotkey` uses for the resize hotkey, also a
        // discrete keyboard action.  A single contended try_lock (compositor /
        // streaming publish holding the scene) would otherwise force a full
        // about_to_wait round-trip before the focus moves.  navigate_focus needs
        // &mut scene to update hit_region_states focus flags; on a true overrun we
        // fall back to deferring the event via TabFocusOutcome::Busy.
        let transition = {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                tracing::trace!("tab focus traversal deferred: shared_state lock budget elapsed");
                return TabFocusOutcome::Busy;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                tracing::trace!("tab focus traversal deferred: scene lock budget elapsed");
                return TabFocusOutcome::Busy;
            };
            let transition = self.state.input_processor.navigate_focus(
                &mut self.state.focus_manager,
                &mut scene,
                tab_id,
                reverse,
            );
            let owner = self.state.focus_manager.current_owner(tab_id).clone();
            let namespace = owner
                .tile_id()
                .and_then(|tile_id| scene.tiles.get(&tile_id))
                .map(|tile| tile.namespace.clone());
            let _ = namespace.and_then(|namespace| {
                CommandProcessor::new().process(command, &owner, &mut scene, move |_| {
                    Some(namespace.clone())
                })
            });
            transition
        };

        // Mirror the pointer path's local transition handling after unlocking.
        let mut composer_focus_lost = false;
        if let Some((ev, ns)) = &transition.gained {
            tracing::debug!(
                namespace = %str_preview(ns),
                tile_id = ?ev.tile_id,
                node_id = ?ev.node_id,
                source = ?ev.source,
                reverse,
                "tab focus traversal: focus gained"
            );
        }
        if let Some((ev, ns)) = &transition.lost {
            tracing::debug!(
                namespace = %str_preview(ns),
                tile_id = ?ev.tile_id,
                node_id = ?ev.node_id,
                reason = ?ev.reason,
                "tab focus traversal: focus lost"
            );
            composer_focus_lost = true;
        }

        // Clear the local composer echo overlay if focus left a composer region.
        if composer_focus_lost {
            self.clear_local_composer_echo();
        }

        TabFocusOutcome::Done
    }

    /// Process a non-navigation command against the current focus owner and
    /// live scene. Lock contention defers the originating keyboard event through
    /// the established FIFO queue; missing focus is a completed no-op.
    fn dispatch_focused_command(
        &mut self,
        tab_id: tze_hud_scene::SceneId,
        command: &RawCommandEvent,
        page_scroll_delta_y: Option<f32>,
        key_identity: &str,
    ) -> CommandDispatchOutcome {
        let dispatch = {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                return CommandDispatchOutcome::Busy;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                return CommandDispatchOutcome::Busy;
            };
            let owner = self.state.focus_manager.current_owner(tab_id).clone();
            let namespace = owner
                .tile_id()
                .and_then(|tile_id| scene.tiles.get(&tile_id))
                .map(|tile| tile.namespace.clone());
            let dispatch = namespace.and_then(|namespace| {
                CommandProcessor::new().process(command, &owner, &mut scene, move |_| {
                    Some(namespace.clone())
                })
            });
            let _ = dispatch.as_ref().and_then(|dispatch| {
                page_scroll_delta_y.and_then(|delta_y| {
                    let scrolled = self.state.input_processor.process_keyboard_scroll(
                        dispatch.event.tile_id,
                        delta_y,
                        &mut scene,
                    );
                    if scrolled.is_some() {
                        self.state
                            .portal_projection_driver
                            .sync_scroll_context(&mut scene);
                    }
                    scrolled
                })
            });
            dispatch
        };

        if let Some(dispatch) = dispatch {
            if dispatch.event.action == CommandAction::Activate
                && let Some(node_id) = dispatch.event.node_id
            {
                self.state
                    .keyboard_activation_nodes
                    .insert(key_identity.to_string(), node_id);
            }
            tracing::debug!(
                namespace = %str_preview(&dispatch.namespace),
                tile_id = ?dispatch.event.tile_id,
                node_id = ?dispatch.event.node_id,
                action = ?dispatch.event.action,
                source = ?dispatch.event.source,
                local_ack_us = dispatch.local_ack_us,
                "command input applied to local focus"
            );
        }
        CommandDispatchOutcome::Done
    }

    /// Clear keyboard ACTIVATE feedback on the same node that received the
    /// matching key-down, even if focus moved before the key was released.
    fn release_keyboard_activation(&mut self, raw: &RawKeyUpEvent) -> ActivationReleaseOutcome {
        let key_identity = keyboard_key_identity(&raw.key_code, &raw.key);
        let Some(node_id) = self
            .state
            .keyboard_activation_nodes
            .get(&key_identity)
            .copied()
        else {
            return ActivationReleaseOutcome::NotTracked;
        };

        {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                return ActivationReleaseOutcome::Busy;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                return ActivationReleaseOutcome::Busy;
            };
            if let Some(hit_region_state) = scene.hit_region_states.get_mut(&node_id) {
                hit_region_state.pressed = false;
            }
        }
        self.state.keyboard_activation_nodes.remove(&key_identity);
        ActivationReleaseOutcome::Released
    }

    /// Classify the active tab's keyboard focus for portal typing-recovery
    /// (hud-2v8br) under a bounded scene lock.
    ///
    /// Returns [`PortalKeyFocus::Busy`] when the shared-state / scene lock stays
    /// contended past [`INTERACTION_LOCK_BUDGET`] (caller defers the event);
    /// otherwise the classification, with a [`PortalControlSnapshot`] (namespace
    /// + activation coordinates resolved from the scene) for the `Control` case.
    fn portal_key_focus(&self, tab_id: tze_hud_scene::SceneId) -> PortalKeyFocus {
        let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET) else {
            return PortalKeyFocus::Busy;
        };
        let Some(scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
            return PortalKeyFocus::Busy;
        };
        let owner = self.state.focus_manager.current_owner(tab_id).clone();
        match self
            .state
            .input_processor
            .classify_portal_focus(&owner, &scene)
        {
            PortalFocusTarget::Composer => PortalKeyFocus::Composer,
            PortalFocusTarget::Other => PortalKeyFocus::Other,
            PortalFocusTarget::Control {
                tile_id,
                composer_node,
                ..
            } => PortalKeyFocus::Control(PortalControlSnapshot {
                tile_id,
                composer_node,
            }),
        }
    }

    /// Redirect keyboard focus from a portal control to its sibling composer
    /// (typing / Escape recovery, hud-2v8br).
    ///
    /// Mirrors [`Self::navigate_portal_focus`]'s local transition handling.
    /// Returns [`TabFocusOutcome::Busy`] on lock contention so the caller defers.
    fn refocus_composer_from_control(
        &mut self,
        tab_id: tze_hud_scene::SceneId,
        tile_id: tze_hud_scene::SceneId,
        composer_node: tze_hud_scene::SceneId,
    ) -> TabFocusOutcome {
        let transition = {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                return TabFocusOutcome::Busy;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                return TabFocusOutcome::Busy;
            };
            self.state.input_processor.recover_composer_focus(
                &mut self.state.focus_manager,
                &mut scene,
                tab_id,
                tile_id,
                composer_node,
            )
        };

        // Mirror pointer / Tab composer cleanup after unlocking.
        let composer_focus_lost = transition.lost.is_some();
        tracing::debug!("portal recovery: focus redirected to composer");

        if composer_focus_lost {
            self.clear_local_composer_echo();
        }
        TabFocusOutcome::Done
    }

    /// Escape recovery for a composer-less focus stop: a focusable
    /// node whose tile has no composer, or a tile-level stop. It delivers the
    /// CANCEL command to the current owner before clearing focus to
    /// `None`, so a keyboard user is never stranded on a control they cannot
    /// type into; a subsequent Tab re-enters the cycle at the first stop.
    ///
    /// Returns [`EscapeClearOutcome::Cleared`] when it released a real owner,
    /// [`EscapeClearOutcome::NoOwner`] when there was nothing to clear (caller
    /// proceeds normally), or [`EscapeClearOutcome::Busy`] on lock contention
    /// (caller defers the event).
    fn try_escape_clear_focus(
        &mut self,
        tab_id: tze_hud_scene::SceneId,
        command: &RawCommandEvent,
    ) -> EscapeClearOutcome {
        {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                return EscapeClearOutcome::Busy;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                return EscapeClearOutcome::Busy;
            };
            // Nothing to clear when focus is already absent / on chrome.
            if matches!(
                self.state.focus_manager.current_owner(tab_id),
                tze_hud_input::FocusOwner::None | tze_hud_input::FocusOwner::ChromeElement(_)
            ) {
                return EscapeClearOutcome::NoOwner;
            }
            let owner = self.state.focus_manager.current_owner(tab_id).clone();
            let namespace = owner
                .tile_id()
                .and_then(|tile_id| scene.tiles.get(&tile_id))
                .map(|tile| tile.namespace.clone());
            let _ = namespace
                .filter(|_| !self.state.input_processor.is_composer_active())
                .and_then(|namespace| {
                    CommandProcessor::new().process(command, &owner, &mut scene, move |_| {
                        Some(namespace.clone())
                    })
                });
            self.state.input_processor.clear_keyboard_focus(
                &mut self.state.focus_manager,
                &mut scene,
                tab_id,
            );
        };
        tracing::debug!("portal recovery: Escape cleared the outer focus stop");

        EscapeClearOutcome::Cleared
    }

    /// OUTPUT reading keys; `Ok(true)` consumed, `Err` when the scene is busy.
    fn route_output_reading_key(
        &mut self,
        raw: &RawKeyDownEvent,
        tab_id: tze_hud_scene::SceneId,
    ) -> Result<bool, ()> {
        let m = &raw.modifiers;
        let copy = m.ctrl && !m.alt && !m.meta && raw.key_code == "KeyC";
        let select_all = m.ctrl && !m.alt && !m.meta && !m.shift && raw.key_code == "KeyA";
        let escape = is_escape_key(&raw.key, &raw.key_code) && !m.ctrl && !m.alt && !m.meta;
        let tab = is_bare_tab_chord(&raw.key, m);
        let activate = !m.ctrl && !m.alt && !m.meta && is_activation_key(&raw.key, &raw.key_code);
        let reader = &self.state.input_processor.output_reading;
        let focused = reader.focus.map(|f| f.0);
        let entry = match self.state.focus_manager.current_owner(tab_id) {
            tze_hud_input::FocusOwner::Node { tile_id, node_id }
                if self.state.input_processor.composer_focused_node() == Some(*node_id)
                    && self
                        .state
                        .input_processor
                        .portal_output_layout(*tile_id)
                        .is_some() =>
            {
                Some(*tile_id)
            }
            _ => None,
        };
        // OUTPUT reading focus: a selection (it takes it from the caret), a
        // focused link or Copy stop, or the focused portal tile.
        let held = reader.selection.map(|s| s.tile).or(focused);
        let reading_tile = held.or(match self.state.focus_manager.current_owner(tab_id) {
            tze_hud_input::FocusOwner::Tile(tile)
                if self
                    .state
                    .input_processor
                    .portal_output_layout(*tile)
                    .is_some() =>
            {
                Some(*tile)
            }
            _ => None,
        });
        // At tile focus PageUp/PageDown keep their command path, same step.
        let scroll = reading_scroll_key(raw)
            .zip(reading_tile)
            .filter(|_| held.is_some() || keyboard_page_scroll_delta(raw).is_none());
        let relevant = (copy && reader.selection.is_some())
            || (select_all && reading_tile.is_some())
            || (escape && (reader.selection.is_some() || focused.is_some()))
            || (tab && (focused.is_some() || (entry.is_some() && !m.shift)))
            || focused.is_some()
            || scroll.is_some();
        if !relevant {
            return Ok(false);
        }
        let mut effect = None;
        let consumed = {
            let state = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET).ok_or(())?;
            let mut scene = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET).ok_or(())?;
            let ip = &mut self.state.input_processor;
            if copy && ip.output_reading.selection.is_some() {
                effect = ip.output_copy();
                true
            } else if let (true, Some(tile)) = (select_all, reading_tile) {
                ip.output_select_all(tile, &mut scene);
                true
            } else if escape {
                ip.output_escape(&mut scene)
            } else if tab {
                match focused.or(entry) {
                    // Shift+Tab off the first stop returns to the composer.
                    Some(tile) => {
                        ip.output_tab(tile, &mut scene, m.shift, focused.is_none())
                            || (m.shift && focused.is_some())
                    }
                    None => false,
                }
            } else if let (true, Some(tile)) = (activate, focused) {
                effect = ip.output_activate(tile, &mut scene, input_event_time());
                true
            } else if let Some((scroll, tile)) = scroll {
                // Unmoved OUTPUT changes nothing, so no frame is drawn.
                let moved = match scroll {
                    ReadingScroll::Top => ip.scroll_tile_to_top(tile, &mut scene),
                    ReadingScroll::Tail => ip.reset_tile_scroll_to_tail(tile, &mut scene),
                    ReadingScroll::Page(dy) => {
                        ip.process_keyboard_scroll(tile, dy, &mut scene).is_some()
                    }
                };
                if moved {
                    self.state
                        .portal_projection_driver
                        .sync_scroll_context(&mut scene);
                }
                true
            } else {
                // Any other key leaves the reading stop; typing reaches the composer.
                ip.output_reading.focus = None;
                ip.sync_output_reading(&mut scene);
                false
            }
        };
        if let Some(effect) = effect {
            self.perform_reading_effect(effect);
        }
        Ok(consumed)
    }

    /// Explicit Tab joins notification controls at the existing content cycle's
    /// wrap boundary. Preserve that content owner while local card focus is
    /// active, so Escape/activation/removal restores editing without a steal.
    fn route_notification_key(
        &mut self,
        raw: &RawKeyDownEvent,
        tab: Option<tze_hud_scene::SceneId>,
    ) -> Result<bool, ()> {
        let modified = raw.modifiers.ctrl || raw.modifiers.alt || raw.modifiers.meta;
        let traversal = is_bare_tab_chord(&raw.key, &raw.modifiers);
        let activation = !modified && is_activation_key(&raw.key, &raw.key_code);
        let mut go_to_origin = super::window_go_to::GoToOrigin::Keyboard(None);
        let window_go_to = &self.state.window_go_to;
        let mut authorize_go_to = || {
            let foreground = window_go_to.foreground();
            if !window_go_to.keyboard_owns_foreground(foreground) {
                return false;
            }
            go_to_origin = super::window_go_to::GoToOrigin::Keyboard(foreground);
            true
        };
        let mut wake = None;
        let mut answer_exit = false;
        let mut return_focus = false;
        // Tab onto a control: its bounds, to move keys to its display's window.
        let mut tabbed_to = None;
        let consumed = {
            let state = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET).ok_or(())?;
            let mut scene = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET).ok_or(())?;
            // A focus-loss event may precede this key before the settle
            // retry. Apply the retained chrome cleanup before routing new input.
            if self.state.input_processor.chrome_feedback_cancel_pending {
                self.state.input_processor.clear_chrome_feedback(&mut scene);
            }
            scene.prune_notification_feedback();
            // Another key (Esc included) ends a key hold; a repeat does not.
            if !raw.repeat && self.state.answer_keyboard.hold_key.take().is_some() {
                super::notification_hold::cancel_hold(&mut scene, &self.state.global_tokens);
            }
            let reveal_key_handled = !modified
                && ((is_escape_key(&raw.key, &raw.key_code)
                    && self.state.notification_reveal.dismiss(&mut scene))
                    || (scene.overlay.notification_focus.is_some()
                        && matches!(raw.key_code.as_str(), "PageUp" | "PageDown")
                        && scene
                            .overlay
                            .notification_reveal_panel
                            .is_some_and(|panel| {
                                let dy = if raw.key_code == "PageUp" {
                                    -panel.bounds.height
                                } else {
                                    panel.bounds.height
                                };
                                super::notification_reveal::scroll_panel(&mut scene, dy)
                            })));
            if reveal_key_handled {
                true
            } else if let Some(focus) = self.state.answer_keyboard.focus {
                if !self
                    .state
                    .safe_mode_atomic
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    let outcome = super::answer_focus::route_answer_key(
                        &mut scene,
                        focus,
                        raw,
                        &self.state.global_tokens,
                        authorize_go_to,
                    );
                    wake = outcome.activation;
                    answer_exit = outcome.exit;
                    return_focus = outcome.return_focus;
                    self.state.answer_keyboard.hold_key = outcome.hold_key;
                }
                true
            } else {
                let controls = super::notification_reveal::keyboard_stops(&scene);
                if controls.is_empty() || (modified && scene.overlay.notification_focus.is_none()) {
                    false
                } else if traversal {
                    let current = controls
                        .iter()
                        .position(|r| Some(&r.id) == scene.overlay.notification_focus.as_ref());
                    if let Some(index) = current {
                        if (raw.modifiers.shift && index == 0)
                            || (!raw.modifiers.shift && index + 1 == controls.len())
                        {
                            let entered_reverse = scene.overlay.notification_focus_entered_reverse;
                            scene.focus_notification(None);
                            // Reversing at the entry edge returns to the saved stop;
                            // continuing across the far edge advances the content cycle.
                            raw.modifiers.shift != entered_reverse
                        } else {
                            if !raw.repeat {
                                let next = if raw.modifiers.shift {
                                    index - 1
                                } else {
                                    index + 1
                                };
                                scene.focus_notification(Some(controls[next].id.clone()));
                                tabbed_to = Some(controls[next].bounds);
                            }
                            true
                        }
                    } else if tab.is_none_or(|tab| {
                        self.state.focus_manager.traversal_would_wrap(
                            tab,
                            &scene,
                            raw.modifiers.shift,
                        )
                    }) {
                        if !raw.repeat {
                            let next = if raw.modifiers.shift {
                                controls.len() - 1
                            } else {
                                0
                            };
                            scene.overlay.notification_focus_entered_reverse = raw.modifiers.shift;
                            scene.focus_notification(Some(controls[next].id.clone()));
                            tabbed_to = Some(controls[next].bounds);
                        }
                        true
                    } else {
                        false
                    }
                } else if let Some(control) = controls
                    .iter()
                    .find(|r| Some(&r.id) == scene.overlay.notification_focus.as_ref())
                {
                    if is_escape_key(&raw.key, &raw.key_code) {
                        scene.focus_notification(None);
                    } else if activation
                        && !raw.repeat
                        && !self
                            .state
                            .safe_mode_atomic
                            .load(std::sync::atomic::Ordering::Acquire)
                        && let Some(control) = &control.region
                        && (control.kind != tze_hud_scene::ZoneInteractionKind::GoTo
                            || authorize_go_to())
                    {
                        // The pending-keyboard drain bypasses the outer FIFO guard;
                        // a key queued before pause must not activate a card afterward.
                        let tokens = &self.state.global_tokens;
                        if super::notification_hold::needs_hold(&scene, control, tokens) {
                            let key = keyboard_key_identity(&raw.key_code, &raw.key);
                            scene.begin_notification_hold(control.clone(), Some(key.clone()));
                            self.state.answer_keyboard.hold_key = Some(key);
                        } else {
                            let duration = super::lifecycle::notification_exit_ms(
                                &scene,
                                &control.zone_name,
                                tokens,
                            );
                            wake = scene.activate_notification(control, duration);
                        }
                        return_focus = matches!(
                            wake,
                            Some(tze_hud_scene::graph::NotificationActivation::Callback(_))
                        );
                    }
                    true
                } else {
                    false
                }
            }
        };
        if answer_exit {
            self.state.answer_keyboard.focus = None;
            self.state.answer_keyboard.invalidate_visit();
        }
        if return_focus {
            self.return_focus_after_key(raw);
        }
        if let Some(bounds) = tabbed_to {
            let (x, y) = (
                bounds.x + bounds.width * 0.5,
                bounds.y + bounds.height * 0.5,
            );
            if self.display_window_at(x, y) != self.state.keyboard_window {
                self.focus_native_window_at(x, y);
            }
        }
        if consumed {
            self.state
                .notification_keydowns
                .insert(keyboard_key_identity(&raw.key_code, &raw.key));
        }
        if let Some(wake) = wake {
            if matches!(wake, tze_hud_scene::graph::NotificationActivation::Reply(_)) {
                self.state.notification_reply.ignore_character_at = Some(raw.timestamp_mono_us);
            }
            self.deliver_notification_activation(wake, go_to_origin);
        }
        Ok(consumed)
    }

    /// Route key releases through native shell, notification and command state.
    /// Safe mode captures releases before local routing.
    pub(super) fn dispatch_key_up_event(&mut self, raw: &RawKeyUpEvent) {
        // ── Safe-mode capture ──────────────────────────────────────────────
        // Mirror the key-down safe-mode guard: if safe mode is active, chrome
        // owns ALL input including key-release events.
        // Lock-free read via the AtomicBool mirror — see `dispatch_key_down_event`
        // Priority 1 comment for the memory-ordering rationale.
        if self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.state
                .consumed_shell_shortcut_keydowns
                .remove(&keyboard_key_identity(&raw.key_code, &raw.key));
            self.state
                .notification_keydowns
                .remove(&keyboard_key_identity(&raw.key_code, &raw.key));
            self.state
                .notification_reply
                .release_key(&keyboard_key_identity(&raw.key_code, &raw.key));
            self.state.answer_keyboard.hold_key = None;
            tracing::debug!(
                key = %str_preview(&raw.key),
                "safe-mode capture: KeyUp dropped (safe mode active — chrome layer owns input)"
            );
            return;
        }

        // FIFO guard: if earlier events are still pending, queue this one
        // immediately so it cannot bypass them even when the lock is free.
        if !self.state.pending_keyboard_events.is_empty()
            || !self.state.pending_pointer_buttons.is_empty()
        {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::KeyUp(raw.clone()));
            return;
        }
        // Resolve the active tab via the lock-free mirror.
        let Some(active_tab) = self.active_tab_for_keyboard_dispatch() else {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::KeyUp(raw.clone()));
            return;
        };
        self.dispatch_key_up_event_inner(raw, active_tab);
    }

    /// FIFO-ordered inner routing for a key-up event.  See
    /// [`Self::dispatch_key_down_event_inner`] for why this MUST NOT re-apply
    /// the FIFO guard (livelock).
    pub(super) fn dispatch_key_up_event_inner(
        &mut self,
        raw: &RawKeyUpEvent,
        active_tab: Option<tze_hud_scene::SceneId>,
    ) {
        let key_identity = keyboard_key_identity(&raw.key_code, &raw.key);
        let reply_key = self.state.notification_reply.release_key(&key_identity);
        // Releasing a held key ends its hold this turn (settle cancels it).
        if self.state.answer_keyboard.hold_key.as_ref() == Some(&key_identity) {
            self.state.answer_keyboard.hold_key = None;
        }
        if self.state.answer_keyboard.return_key.as_ref() == Some(&key_identity) {
            self.state.answer_keyboard.return_key = None;
            self.state.notification_keydowns.remove(&key_identity);
            self.state.consumed_command_keydowns.remove(&key_identity);
            super::native::restore_foreground();
            return;
        }
        if self.state.notification_keydowns.remove(&key_identity)
            || reply_key
            || self.state.notification_reply.active.is_some()
            || self.state.answer_keyboard.focus.is_some()
            || self.state.answer_keyboard.return_key.is_some()
        {
            return;
        }
        if self
            .state
            .consumed_shell_shortcut_keydowns
            .remove(&key_identity)
        {
            tracing::debug!(
                key_code = %str_preview(&raw.key_code),
                "shell-reserved shortcut: matching KeyUp consumed"
            );
            return;
        }
        if ShellReservedShortcut::is_reserved(
            &raw.key,
            raw.modifiers.ctrl,
            raw.modifiers.shift,
            raw.modifiers.alt,
        ) {
            // Pairing and safe-mode presses are consumed at the earlier
            // winit OS-event stage, so Stage 2 may see a release without having
            // observed the press. Classifying the release closes that route;
            // identity tracking above also covers modifier-release reordering.
            tracing::debug!(
                key_code = %str_preview(&raw.key_code),
                "shell-reserved shortcut: release-only KeyUp consumed"
            );
            return;
        }

        // No active tab → nothing else to route to. Drop after clearing any
        // global shell-owned key sequence above.
        let Some(tab_id) = active_tab else { return };

        // ── Keyboard focus traversal: swallow the matching Tab KeyUp ──
        //
        // A bare Tab / Shift+Tab KeyDown is unconditionally consumed by focus
        // traversal in `dispatch_key_down_event_inner` (never forwarded as raw
        // input).  Its matching KeyUp must therefore also be swallowed: otherwise
        // the agent that just gained focus would receive a raw Tab release with no
        // preceding KeyDown — an impossible key sequence that contradicts the
        // "Tab is never forwarded as raw input" contract.  The modifier guard
        // matches the KeyDown intercept exactly (Ctrl / Alt / Meta excluded), so a
        // shell-reserved Ctrl+Tab or OS Alt/Meta+Tab release still routes normally.
        if is_bare_tab_chord(&raw.key, &raw.modifiers) {
            tracing::debug!("tab focus traversal: matching KeyUp swallowed (KeyDown consumed)");
            return;
        }

        match self.release_keyboard_activation(raw) {
            ActivationReleaseOutcome::Released => {
                self.state.consumed_command_keydowns.remove(&key_identity);
                tracing::debug!(
                    key_code = %str_preview(&raw.key_code),
                    "command input: matching ACTIVATE KeyUp cleared local feedback"
                );
                return;
            }
            ActivationReleaseOutcome::Busy => {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::KeyUp(raw.clone()));
                return;
            }
            ActivationReleaseOutcome::NotTracked => {}
        }

        if self.state.consumed_command_keydowns.remove(&key_identity) {
            tracing::debug!(
                key_code = %str_preview(&raw.key_code),
                "command input: matching KeyUp swallowed after command KeyDown"
            );
            return;
        }

        // ── Portal resize hotkey: KeyUp fallback ──────────────
        //
        // On live Windows, SendInput-driven Ctrl chords can deliver ONLY the
        // `KeyUp` for `=`/`-`/`+` (the `KeyDown` never arrives while Ctrl is
        // held), so a key-down-only resize intercept silently does nothing.
        // We therefore also resize on key-up.
        //
        // Two cases, in order:
        //   1. The matching `KeyDown` already resized → swallow this `KeyUp`
        //      (dedup) so a normal physical down/up pair resizes exactly once.
        //   2. No `KeyDown` was consumed → treat this `KeyUp` as the resize
        //      trigger (the release-only live stream).
        //
        // Direction resolution mirrors the key-down path: logical key first,
        // then the physical `KeyCode` fallback (PR #937) so the chord is
        // deterministic regardless of layout or held modifiers.
        let resize_key_code = key_identity;
        if self
            .state
            .consumed_portal_resize_keydowns
            .remove(&resize_key_code)
        {
            tracing::debug!(
                key = %str_preview(&raw.key),
                key_code = %str_preview(&raw.key_code),
                "portal resize: matching KeyUp consumed after KeyDown resize"
            );
            return;
        }
        if let Some(dir) = HotkeyResizeDir::from_key(&raw.key, raw.modifiers.ctrl)
            .or_else(|| HotkeyResizeDir::from_key_code(&raw.key_code, raw.modifiers.ctrl))
            && self.apply_portal_resize_hotkey(tab_id, dir, HotkeyResizeAxis::Both)
        {
            tracing::debug!(
                key = %str_preview(&raw.key),
                key_code = %str_preview(&raw.key_code),
                "portal resize: Ctrl KeyUp fallback consumed (resize applied)"
            );
            return;
        }
        // Directional Ctrl+Shift+Arrow whole-portal resize: same KeyUp fallback as
        // the Ctrl+`+`/`-` chord, so a SendInput-driven release-only
        // stream still resizes. Gated on `!is_composer_active()` to mirror the
        // key-down intercept (never steal composer word/line-select).
        if !self.state.input_processor.is_composer_active()
            && let Some((dir, axis)) = directional_portal_resize(&raw.key_code, &raw.modifiers)
            && self.apply_portal_resize_hotkey(tab_id, dir, axis)
        {
            tracing::debug!(
                key_code = %str_preview(&raw.key_code),
                ?axis,
                "portal resize: Ctrl+Shift+Arrow directional KeyUp fallback consumed (resize applied)"
            );
        }
    }

    /// Route post-IME text, direct character input and clipboard paste into the
    /// native composer. Safe mode captures text before local routing.
    pub(super) fn dispatch_character_event(&mut self, raw: &RawCharacterEvent) {
        // ── Safe-mode capture ──────────────────────────────────────────────
        // All character input (Key::Character, paste shortcut, IME commits) is
        // captured by the chrome layer when safe mode is active.
        // Lock-free read via the AtomicBool mirror — see `dispatch_key_down_event`
        // Priority 1 comment for the memory-ordering rationale.
        if self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
        {
            tracing::debug!(
                "safe-mode capture: CharacterEvent dropped (safe mode active — chrome layer owns input)"
            );
            return;
        }

        // FIFO guard: if earlier events are still pending, queue this one
        // immediately so it cannot bypass them even when the lock is free.
        if !self.state.pending_keyboard_events.is_empty()
            || !self.state.pending_pointer_buttons.is_empty()
        {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::Character(raw.clone()));
            return;
        }
        // Resolve the active tab via the lock-free mirror.
        let Some(active_tab) = self.active_tab_for_keyboard_dispatch() else {
            self.state
                .pending_keyboard_events
                .push_back(PendingKeyboardEvent::Character(raw.clone()));
            return;
        };
        self.dispatch_character_event_inner(raw, active_tab);
    }

    /// FIFO-ordered inner routing for a character event.  See
    /// [`Self::dispatch_key_down_event_inner`] for why this MUST NOT re-apply
    /// the FIFO guard (livelock).
    pub(super) fn dispatch_character_event_inner(
        &mut self,
        raw: &RawCharacterEvent,
        active_tab: Option<tze_hud_scene::SceneId>,
    ) {
        if self.state.answer_keyboard.return_key.is_none() {
            match self.route_notification_reply_text(raw) {
                Ok(true) => return,
                Err(()) => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::Character(raw.clone()));
                    return;
                }
                Ok(false) => {}
            }
        }
        if self.state.notification_keydowns.is_empty()
            && self.state.answer_keyboard.focus.is_none()
            && self.state.answer_keyboard.return_key.is_none()
            && self.state.portal_projection_driver.drawer_picker_open()
            && let Some(tab_id) = active_tab
            && let Some(id) = self.state.portal_projection_driver.active_conversation()
        {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::Character(raw.clone()));
                return;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::Character(raw.clone()));
                return;
            };
            if scene.tile_id_shown(id) && scene.tiles.get(&id).is_some_and(|t| t.tab_id == tab_id) {
                self.state
                    .portal_projection_driver
                    .drawer_picker_input(&mut scene, &raw.character);
                return;
            }
        }
        if !self.state.notification_keydowns.is_empty()
            || self.state.answer_keyboard.focus.is_some()
            || self.state.answer_keyboard.return_key.is_some()
        {
            return;
        }
        {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::Character(raw.clone()));
                return;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                self.state
                    .pending_keyboard_events
                    .push_back(PendingKeyboardEvent::Character(raw.clone()));
                return;
            };
            if self.state.input_processor.chrome_feedback_cancel_pending {
                self.state.input_processor.clear_chrome_feedback(&mut scene);
            }
            scene.prune_notification_feedback();
            if scene.overlay.notification_focus.is_some() {
                return;
            }
        }
        let Some(tab_id) = active_tab else { return };

        // ── Portal control typing recovery (hud-2v8br) ──────────────────────
        //
        // A printable character typed while a non-composer portal control holds
        // focus recovers to the composer so the keystroke lands in the input box
        // instead of being dispatched to the agent as a raw CharacterEvent. After
        // the redirect the composer is active, so the intercept below inserts the
        // character. Whitespace-only characters (e.g. the Space that just
        // activated a control) are consumed without typing, matching the
        // Enter/Space activation semantics in dispatch_key_down_event_inner.
        if !self.state.input_processor.is_composer_active() {
            match self.portal_key_focus(tab_id) {
                PortalKeyFocus::Busy => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::Character(raw.clone()));
                    return;
                }
                PortalKeyFocus::Control(control) => {
                    if raw.character.trim().is_empty() {
                        // Space/whitespace on a control is an activation key, not
                        // text — consume it so it neither types nor leaks.
                        return;
                    }
                    if self.refocus_composer_from_control(
                        tab_id,
                        control.tile_id,
                        control.composer_node,
                    ) == TabFocusOutcome::Busy
                    {
                        self.state
                            .pending_keyboard_events
                            .push_back(PendingKeyboardEvent::Character(raw.clone()));
                        return;
                    }
                    // Composer now active — fall through to the intercept below,
                    // which inserts raw.character into the draft.
                }
                PortalKeyFocus::Composer | PortalKeyFocus::Other => {}
            }
        }

        // ── Composer draft intercept ──────────────────────────────
        //
        // Native composer editing sanitises incoming text. An all-control paste
        // can produce EditOutcome::Unchanged and needs no echo/history update.
        if self.state.input_processor.is_composer_active() {
            let history_tile_id = match self.composer_target_for_tab(tab_id) {
                ComposerTargetLookup::Ready(tile_id) => Some(tile_id),
                ComposerTargetLookup::Busy => {
                    self.state
                        .pending_keyboard_events
                        .push_back(PendingKeyboardEvent::Character(raw.clone()));
                    return;
                }
                ComposerTargetLookup::Unavailable => None,
            };
            // Capture the input-started-at instant for local-ack latency
            // measurement.
            let composer_input_started = Instant::now();
            let outcome = self
                .state
                .input_processor
                .route_character_to_composer(&raw.character);
            // Truncate for debug logs: raw.character carries clipboard text and
            // can be arbitrarily large.  Formatting is lazy (tracing skips it
            // below info in production), but defensive truncation avoids
            // surprises in debug builds with large paste payloads.
            let char_log_preview = str_preview(&raw.character);
            if outcome != tze_hud_input::EditOutcome::Unchanged {
                tracing::debug!(
                    character = %char_log_preview,
                    outcome = ?outcome,
                    "composer: Character consumed by draft manager"
                );
                if let Some(tile_id) = history_tile_id
                    && let Ok(state) = self.state.shared_state.try_lock()
                    && let Ok(mut scene) = state.scene.try_lock()
                {
                    self.state
                        .portal_projection_driver
                        .clear_input_feedback_for_tile(tile_id, &mut scene);
                }
                self.push_local_composer_echo(composer_input_started);
                if let Some(tile_id) = history_tile_id {
                    self.reset_input_history_scroll_to_tail(tile_id);
                }
            } else {
                // EditOutcome::Unchanged: the draft was not mutated (e.g. the
                // clipboard contained only control characters that sanitised to
                // empty, or the paste arrived while the composer was at
                // capacity and already at its limit).  No echo push needed.
                tracing::debug!(
                    character = %char_log_preview,
                    "composer: Character absorbed (Unchanged — all-control or no-op paste)"
                );
            }
        }
    }

    /// Retry deferred keyboard events in strict FIFO order via inner dispatch fns.
    pub(super) fn drain_pending_keyboard_events(&mut self) {
        let queued = self.state.pending_keyboard_events.len();
        let limit = self
            .state
            .pending_pointer_buttons
            .front()
            .map_or(queued, |front| front.keys_ahead.min(queued));
        drain_keyboard_queue_bounded(limit, || {
            let Some(active_tab) = self.active_tab_for_keyboard_dispatch() else {
                return ControlFlow::Break(());
            };
            let Some(event) = self.state.pending_keyboard_events.pop_front() else {
                return ControlFlow::Break(());
            };
            let len_after_pop = self.state.pending_keyboard_events.len();
            match event {
                PendingKeyboardEvent::KeyDown(raw) => {
                    self.dispatch_key_down_event_inner(&raw, active_tab)
                }
                PendingKeyboardEvent::KeyUp(raw) => {
                    self.dispatch_key_up_event_inner(&raw, active_tab)
                }
                PendingKeyboardEvent::Character(raw) => {
                    self.dispatch_character_event_inner(&raw, active_tab)
                }
                PendingKeyboardEvent::ResetInputHistory(tile_id) => {
                    self.reset_input_history_scroll_to_tail(tile_id)
                }
            }
            if restore_front_requeued_event(&mut self.state.pending_keyboard_events, len_after_pop)
            {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        let drained = queued.saturating_sub(self.state.pending_keyboard_events.len());
        self.note_keys_drained(drained);
    }

    /// Read `active_tab_mirror` without locking the scene (`None` if mirror busy).
    pub(super) fn active_tab_for_keyboard_dispatch(
        &self,
    ) -> Option<Option<tze_hud_scene::SceneId>> {
        match self.state.active_tab_mirror.try_lock() {
            Ok(guard) => Some(*guard),
            Err(std::sync::TryLockError::WouldBlock) => {
                tracing::trace!("keyboard dispatch deferred: active_tab mirror busy");
                None
            }
            // A poisoned mirror still yields a valid Copy value — recover it.
            Err(std::sync::TryLockError::Poisoned(p)) => Some(*p.into_inner()),
        }
    }

    /// Try to read the agent namespace for a keyboard tile without blocking the
    /// event-loop thread.
    ///
    /// Returns:
    /// - `None` — shared-state or scene lock is busy; caller must defer to the
    ///   next iteration.
    /// - `Some(None)` — lock acquired; tile not found in scene.
    /// - `Some(Some(ns))` — lock acquired; namespace resolved.
    ///
    /// See `active_tab_for_keyboard_dispatch` for the rationale.
    pub(super) fn namespace_for_keyboard_tile(
        &self,
        tile_id: tze_hud_scene::SceneId,
    ) -> Option<Option<String>> {
        let Ok(state) = self.state.shared_state.try_lock() else {
            tracing::trace!("keyboard dispatch deferred: shared_state lock busy");
            return None;
        };
        let Ok(scene) = state.scene.try_lock() else {
            tracing::trace!("keyboard dispatch deferred: scene lock busy");
            return None;
        };
        Some(scene.tiles.get(&tile_id).map(|tile| tile.namespace.clone()))
    }

    /// Resolve the focused composer's tile without taking scene locks.
    pub(super) fn composer_focused_tile_id(&self) -> Option<tze_hud_scene::SceneId> {
        self.state.input_processor.composer_focused_node()?;
        let tab_id = self.active_tab_for_keyboard_dispatch().flatten()?;
        self.state.focus_manager.current_owner(tab_id).tile_id()
    }

    pub(super) fn composer_target_for_tab(
        &self,
        tab_id: tze_hud_scene::SceneId,
    ) -> ComposerTargetLookup {
        let Some(_) = self.state.input_processor.composer_focused_node() else {
            return ComposerTargetLookup::Unavailable;
        };

        // The focus manager's active tab holds the authoritative FocusOwner.
        // For a composer region the owner is FocusOwner::Node { tile_id,.. };
        // from the tile_id we can look up the agent namespace.
        let Some(tile_id) = self.state.focus_manager.current_owner(tab_id).tile_id() else {
            return ComposerTargetLookup::Unavailable;
        };
        match self.namespace_for_keyboard_tile(tile_id) {
            Some(Some(_)) => ComposerTargetLookup::Ready(tile_id),
            Some(None) => ComposerTargetLookup::Unavailable,
            None => ComposerTargetLookup::Busy,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::ops::ControlFlow;

    use tze_hud_input::{
        CommandAction, CommandSource, FocusOwner, KeyboardModifiers, RawKeyDownEvent,
    };
    use tze_hud_scene::{MonoUs, SceneId};

    use super::{
        PendingKeyboardEvent, ReadingScroll, drain_keyboard_queue_bounded, is_bare_tab_chord,
        keyboard_command, reading_scroll_key, restore_front_requeued_event,
    };

    /// R4.2: the OUTPUT reading keys and their page step; any
    /// Ctrl/Alt/Meta chord, and every other key, stays out of the map.
    #[test]
    fn reading_scroll_keys_map_home_end_and_page_keys() {
        let page = tze_hud_input::KEYBOARD_PAGE_SCROLL_PX;
        let none = KeyboardModifiers::NONE;
        let shift = KeyboardModifiers {
            shift: true,
            ..none
        };
        let ctrl = KeyboardModifiers { ctrl: true, ..none };
        let alt = KeyboardModifiers { alt: true, ..none };
        let meta = KeyboardModifiers { meta: true, ..none };
        for (key_code, key, modifiers, expected) in [
            ("Home", "Home", none, Some(ReadingScroll::Top)),
            ("End", "End", none, Some(ReadingScroll::Tail)),
            ("Space", " ", none, Some(ReadingScroll::Page(page))),
            ("Space", " ", shift, Some(ReadingScroll::Page(-page))),
            (
                "Unidentified",
                "Space",
                none,
                Some(ReadingScroll::Page(page)),
            ),
            ("Home", "Home", ctrl, None),
            ("End", "End", alt, None),
            ("Space", " ", meta, None),
            (
                "PageDown",
                "PageDown",
                none,
                Some(ReadingScroll::Page(page)),
            ),
            ("PageUp", "PageUp", shift, Some(ReadingScroll::Page(-page))),
            ("PageDown", "PageDown", ctrl, None),
            ("KeyA", "a", none, None),
        ] {
            let raw = RawKeyDownEvent {
                key_code: key_code.to_string(),
                key: key.to_string(),
                modifiers,
                repeat: false,
                timestamp_mono_us: MonoUs(1),
            };
            assert_eq!(
                reading_scroll_key(&raw),
                expected,
                "{key_code} {modifiers:?}"
            );
        }
    }

    fn command_binding(
        key_code: &str,
        key: &str,
        modifiers: KeyboardModifiers,
        focus: &FocusOwner,
    ) -> Option<CommandAction> {
        keyboard_command(
            &RawKeyDownEvent {
                key_code: key_code.to_string(),
                key: key.to_string(),
                modifiers,
                repeat: false,
                timestamp_mono_us: MonoUs(42),
            },
            focus,
        )
        .map(|command| {
            assert_eq!(command.source, CommandSource::Keyboard);
            assert_eq!(command.device_id, "keyboard");
            assert_eq!(command.timestamp_mono_us, MonoUs(42));
            command.action
        })
    }

    #[test]
    fn default_keyboard_bindings_cover_the_command_vocabulary() {
        let tile_id = SceneId::new();
        let node_focus = FocusOwner::Node {
            tile_id,
            node_id: SceneId::new(),
        };
        let tile_focus = FocusOwner::Tile(tile_id);
        let shift = KeyboardModifiers {
            shift: true,
            ..KeyboardModifiers::NONE
        };

        let cases = [
            (
                "Tab",
                "Tab",
                KeyboardModifiers::NONE,
                CommandAction::NavigateNext,
            ),
            ("Tab", "Tab", shift, CommandAction::NavigatePrev),
            (
                "Enter",
                "Enter",
                KeyboardModifiers::NONE,
                CommandAction::Activate,
            ),
            (
                "Escape",
                "Escape",
                KeyboardModifiers::NONE,
                CommandAction::Cancel,
            ),
            (
                "ContextMenu",
                "ContextMenu",
                KeyboardModifiers::NONE,
                CommandAction::Context,
            ),
            ("F10", "F10", shift, CommandAction::Context),
            (
                "ArrowUp",
                "ArrowUp",
                KeyboardModifiers::NONE,
                CommandAction::NavigatePrev,
            ),
            (
                "ArrowDown",
                "ArrowDown",
                KeyboardModifiers::NONE,
                CommandAction::NavigateNext,
            ),
        ];
        for (key_code, key, modifiers, expected) in cases {
            assert_eq!(
                command_binding(key_code, key, modifiers, &node_focus),
                Some(expected),
                "unexpected node-focused binding for {key_code}"
            );
        }

        assert_eq!(
            command_binding("Space", " ", KeyboardModifiers::NONE, &node_focus),
            Some(CommandAction::Activate),
            "Space activates only a focused node"
        );
        assert_eq!(
            command_binding("Space", " ", KeyboardModifiers::NONE, &tile_focus),
            None,
            "Space must not activate tile-level focus"
        );
        for (key, action) in [
            ("PageUp", CommandAction::ScrollUp),
            ("PageDown", CommandAction::ScrollDown),
        ] {
            assert_eq!(
                command_binding(key, key, KeyboardModifiers::NONE, &tile_focus),
                Some(action),
                "{key} scrolls tile-level focus"
            );
            assert_eq!(
                command_binding(key, key, KeyboardModifiers::NONE, &node_focus),
                None,
                "{key} must not scroll while a node owns focus"
            );
        }

        assert_eq!(
            command_binding("ArrowUp", "ArrowUp", KeyboardModifiers::NONE, &tile_focus,),
            Some(CommandAction::ScrollUp)
        );
        assert_eq!(
            command_binding(
                "ArrowDown",
                "ArrowDown",
                KeyboardModifiers::NONE,
                &tile_focus,
            ),
            Some(CommandAction::ScrollDown)
        );
        assert_eq!(
            command_binding(
                "Enter",
                "Enter",
                KeyboardModifiers {
                    ctrl: true,
                    ..KeyboardModifiers::NONE
                },
                &node_focus,
            ),
            None,
            "modifier shortcuts must remain outside the command adapter"
        );
    }

    /// the bare Tab / Shift+Tab focus-traversal chord is recognised,
    /// and the modifier-laden Tab variants (shell-reserved Ctrl+Tab, OS Alt/Meta
    /// window switchers) are NOT — for BOTH the key-down intercept and the key-up
    /// swallow, which share this predicate.
    ///
    /// This guards the key-up contract: because a bare Tab key-down is always
    /// consumed for traversal (never forwarded), `dispatch_key_up_event_inner`
    /// must early-return on the same predicate so the matching bare Tab key-UP is
    /// never delivered to the composer or agent as a raw release.  A regression
    /// that narrowed/loosened either guard would diverge them and surface here.
    #[test]
    fn bare_tab_chord_predicate_matches_keydown_and_keyup_intercepts() {
        let bare = KeyboardModifiers::NONE;
        let shift = KeyboardModifiers {
            shift: true,
            ..KeyboardModifiers::NONE
        };
        let ctrl = KeyboardModifiers {
            ctrl: true,
            ..KeyboardModifiers::NONE
        };
        let ctrl_shift = KeyboardModifiers {
            ctrl: true,
            shift: true,
            ..KeyboardModifiers::NONE
        };
        let alt = KeyboardModifiers {
            alt: true,
            ..KeyboardModifiers::NONE
        };
        let meta = KeyboardModifiers {
            meta: true,
            ..KeyboardModifiers::NONE
        };

        // Bare Tab and Shift+Tab ARE focus traversal → consumed on key-down and
        // swallowed on key-up (never delivered to composer/agent).
        assert!(is_bare_tab_chord("Tab", &bare), "Tab → traversal");
        assert!(
            is_bare_tab_chord("Tab", &shift),
            "Shift+Tab → reverse traversal"
        );

        // Modifier-laden Tab variants are NOT traversal → routed normally
        // (Ctrl+Tab/Ctrl+Shift+Tab shell-reserved; Alt/Meta+Tab OS switchers).
        assert!(
            !is_bare_tab_chord("Tab", &ctrl),
            "Ctrl+Tab is shell-reserved"
        );
        assert!(
            !is_bare_tab_chord("Tab", &ctrl_shift),
            "Ctrl+Shift+Tab is shell-reserved"
        );
        assert!(
            !is_bare_tab_chord("Tab", &alt),
            "Alt+Tab is the OS switcher"
        );
        assert!(
            !is_bare_tab_chord("Tab", &meta),
            "Win/Cmd+Tab is the OS switcher"
        );

        // Non-Tab keys are never affected by the traversal guards.
        assert!(!is_bare_tab_chord("a", &bare), "plain character is not Tab");
        assert!(!is_bare_tab_chord("Enter", &bare), "Enter is not Tab");
    }

    fn key_down(key: &str, timestamp_mono_us: u64) -> PendingKeyboardEvent {
        PendingKeyboardEvent::KeyDown(RawKeyDownEvent {
            key_code: format!("Key{}", key.to_ascii_uppercase()),
            key: key.to_string(),
            modifiers: KeyboardModifiers::NONE,
            repeat: false,
            timestamp_mono_us: MonoUs(timestamp_mono_us),
        })
    }

    fn assert_key_down(event: &PendingKeyboardEvent, expected: &str) {
        match event {
            PendingKeyboardEvent::KeyDown(raw) => assert_eq!(
                raw.key, expected,
                "pending keyboard event order must preserve FIFO"
            ),
            other => panic!("expected KeyDown({expected:?}), got {other:?}"),
        }
    }

    #[test]
    fn restore_front_requeued_event_keeps_blocked_event_ahead_of_later_events() {
        let mut queue: VecDeque<PendingKeyboardEvent> =
            [key_down("b", 2_000), key_down("c", 3_000)]
                .into_iter()
                .collect();
        let len_after_pop = queue.len();

        // Simulate the real drain path after "a" was popped from the front and
        // the inner dispatch had to retry because a required delivery-context or
        // namespace lookup was busy. The inner dispatch appends the same event to
        // the tail; the drain must restore it to the front before returning.
        queue.push_back(key_down("a", 1_000));

        assert!(
            restore_front_requeued_event(&mut queue, len_after_pop),
            "helper must detect that the popped event was requeued"
        );
        assert_eq!(queue.len(), 3, "restoration must not drop any event");
        assert_key_down(&queue[0], "a");
        assert_key_down(&queue[1], "b");
        assert_key_down(&queue[2], "c");
    }

    /// The drain must stop after the queue length it started with, even when new
    /// events arrive mid-drain; those wait for the next wake. Without the bound a
    /// steady producer turns one tick into an endless dispatch storm (the
    /// composer-echo livelock) and honour Break. The real-path drain tests never enqueue
    /// mid-drain, so this is the only guard on the bound.
    #[test]
    fn keyboard_drain_stops_at_initial_queue_length_when_events_arrive_mid_drain() {
        let initial_events: usize = 4;
        let mut queue: VecDeque<PendingKeyboardEvent> = (0..initial_events)
            .map(|i| key_down(["a", "b", "c", "d"][i], (i as u64 + 1) * 1_000))
            .collect();
        let mut iters = 0usize;
        let mut arrivals = 0usize;

        drain_keyboard_queue_bounded(queue.len(), || {
            iters += 1;
            if queue.pop_front().is_none() {
                return ControlFlow::Break(());
            }
            // A concurrent arrival while the drain runs.
            if arrivals < initial_events {
                queue.push_back(key_down("x", arrivals as u64 * 9_000));
                arrivals += 1;
            }
            ControlFlow::Continue(())
        });

        assert_eq!(iters, initial_events, "drain ran past its initial bound");
        assert_eq!(queue.len(), initial_events, "arrivals must stay queued");

        // A Break (inner dispatch re-queued the front event) must stop the drain
        // at once, leaving the rest queued in FIFO order.
        let mut queue: VecDeque<PendingKeyboardEvent> = [
            key_down("a", 1_000),
            key_down("b", 2_000),
            key_down("c", 3_000),
        ]
        .into_iter()
        .collect();
        let mut iters = 0usize;
        drain_keyboard_queue_bounded(queue.len(), || {
            iters += 1;
            let event = queue.pop_front().expect("within limit");
            queue.push_back(event);
            let len_after_pop = queue.len() - 1;
            restore_front_requeued_event(&mut queue, len_after_pop);
            ControlFlow::Break(())
        });
        assert_eq!(iters, 1, "drain must honour ControlFlow::Break");
        assert_key_down(&queue[0], "a");
        assert_key_down(&queue[1], "b");
        assert_key_down(&queue[2], "c");
    }

    use super::super::WinitApp;
    use super::super::portal::PortalProjectionDrain;
    use super::super::test_support::{
        make_windowed_keyboard_test_app, portal_scene_with_control, portal_scene_with_focus,
    };
    use std::sync::Arc;
    use tze_hud_input::{FocusManager, InputProcessor, RawKeyUpEvent};

    #[test]
    fn ctrl_resize_hotkey_resizes_focused_portal_while_composer_active() {
        use tze_hud_input::{FocusManager, InputProcessor, KeyboardModifiers};
        use tze_hud_scene::types::{HitRegionNode, TileScrollConfig};
        use tze_hud_scene::{Node, NodeData, Rect, SceneGraph, SceneId};

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("portal-agent", 60_000);
        let tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(100.0, 100.0, 400.0, 300.0),
                1,
            )
            .unwrap();
        scene
            .register_tile_scroll_config(tile_id, TileScrollConfig::vertical())
            .unwrap();

        let composer_id = SceneId::new();
        scene
            .set_tile_root(
                tile_id,
                Node {
                    layout: Default::default(),
                    id: composer_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0.0, 0.0, 400.0, 60.0),
                        interaction_id: "portal-composer".to_string(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        accepts_composer_input: true,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();

        let mut processor = InputProcessor::new();
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        let (_input_result, transition) = processor.process_with_focus(
            &tze_hud_input::PointerEvent {
                x: 110.0,
                y: 110.0,
                kind: tze_hud_input::PointerEventKind::Down,
                device_id: 1,
                timestamp: None,
            },
            &mut scene,
            &mut focus_manager,
            tab_id,
        );
        assert!(
            transition.and_then(|t| t.gained).is_some(),
            "pointer down must focus the composer node"
        );
        assert!(
            processor.is_composer_active(),
            "composer must be active after focusing the portal composer"
        );

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);

        let bounds = |app: &WinitApp| {
            let shared = app
                .state
                .shared_state
                .try_lock()
                .expect("shared state must be available during key dispatch test");
            let scene = shared
                .scene
                .try_lock()
                .expect("scene must be available during key dispatch test");
            scene.tiles.get(&tile_id).unwrap().bounds
        };

        let dispatch_ctrl_key =
            |app: &mut WinitApp, key_code: &str, key: &str, shift: bool, timestamp: u64| {
                app.dispatch_key_down_event_inner(
                    &RawKeyDownEvent {
                        key_code: key_code.to_string(),
                        key: key.to_string(),
                        modifiers: KeyboardModifiers {
                            ctrl: true,
                            shift,
                            ..KeyboardModifiers::NONE
                        },
                        repeat: false,
                        timestamp_mono_us: tze_hud_scene::MonoUs(timestamp),
                    },
                    Some(tab_id),
                );
            };
        let dispatch_ctrl_key_up =
            |app: &mut WinitApp, key_code: &str, key: &str, shift: bool, timestamp: u64| {
                app.dispatch_key_up_event_inner(
                    &RawKeyUpEvent {
                        key_code: key_code.to_string(),
                        key: key.to_string(),
                        modifiers: KeyboardModifiers {
                            ctrl: true,
                            shift,
                            ..KeyboardModifiers::NONE
                        },
                        timestamp_mono_us: tze_hud_scene::MonoUs(timestamp),
                    },
                    Some(tab_id),
                );
            };

        let before_equal = bounds(&app);
        dispatch_ctrl_key(&mut app, "Equal", "=", false, 1);
        let after_equal = bounds(&app);

        assert!(
            after_equal.width > before_equal.width,
            "Ctrl+= must grow the focused portal even when the composer is active"
        );
        assert!(
            after_equal.height > before_equal.height,
            "Ctrl+= must grow the focused portal vertically as well"
        );

        // The matching KeyUp for a KeyDown that already resized must be swallowed
        // by the dedup set, NOT applied as a second resize.
        dispatch_ctrl_key_up(&mut app, "Equal", "=", false, 2);
        let after_equal_release = bounds(&app);
        assert_eq!(
            after_equal_release.width, after_equal.width,
            "matching Ctrl+= KeyUp must not apply a second horizontal resize after KeyDown already resized"
        );
        assert_eq!(
            after_equal_release.height, after_equal.height,
            "matching Ctrl+= KeyUp must not apply a second vertical resize after KeyDown already resized"
        );

        dispatch_ctrl_key(&mut app, "Equal", "+", true, 3);
        let after_plus = bounds(&app);
        assert!(
            after_plus.width > after_equal_release.width,
            "Ctrl++ must grow the focused portal even when the composer is active"
        );
        assert!(
            after_plus.height > after_equal_release.height,
            "Ctrl++ must grow the focused portal vertically as well"
        );

        dispatch_ctrl_key(&mut app, "Minus", "-", false, 4);
        let after_minus = bounds(&app);
        assert!(
            after_minus.width < after_plus.width,
            "Ctrl+- must shrink the focused portal even when the composer is active"
        );
        assert!(
            after_minus.height < after_plus.height,
            "Ctrl+- must shrink the focused portal vertically as well"
        );
    }

    /// focus acquired via keyboard Tab traversal (no pointer) must
    /// enable the same keyboard operations as click-to-focus. A keyboard-only
    /// viewer (Mobile Presence Node / glasses) Tabs onto the portal composer and
    /// then the Ctrl+= resize chord must resolve and resize the focused portal —
    /// exactly as it does when focus was acquired by a click.
    #[test]
    fn ctrl_resize_hotkey_resizes_portal_focused_via_tab_without_pointer() {
        use tze_hud_input::{FocusManager, InputProcessor, KeyboardModifiers};
        use tze_hud_scene::types::{HitRegionNode, TileScrollConfig};
        use tze_hud_scene::{Node, NodeData, Rect, SceneGraph, SceneId};

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("portal-agent", 60_000);
        let tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(100.0, 100.0, 400.0, 300.0),
                1,
            )
            .unwrap();
        scene
            .register_tile_scroll_config(tile_id, TileScrollConfig::vertical())
            .unwrap();

        // Focusable composer affordance — the only Tab stop in this portal.
        let composer_id = SceneId::new();
        scene
            .set_tile_root(
                tile_id,
                Node {
                    layout: Default::default(),
                    id: composer_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0.0, 0.0, 400.0, 60.0),
                        interaction_id: "portal-composer".to_string(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        accepts_composer_input: true,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();

        // NB: no pointer event is ever synthesized. Focus is acquired purely
        // through the windowed Tab key path.
        let processor = InputProcessor::new();
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);

        let bounds = |app: &WinitApp| {
            let shared = app
                .state
                .shared_state
                .try_lock()
                .expect("shared state must be available during key dispatch test");
            let scene = shared
                .scene
                .try_lock()
                .expect("scene must be available during key dispatch test");
            scene.tiles.get(&tile_id).unwrap().bounds
        };

        // Bare Tab (no modifiers) advances focus onto the composer — the
        // no-pointer analogue of a click. This is the wiring proven by
        // (PR #980); here we assert it unlocks the resize chord.
        app.dispatch_key_down_event_inner(
            &RawKeyDownEvent {
                key_code: "Tab".to_string(),
                key: "Tab".to_string(),
                modifiers: KeyboardModifiers::NONE,
                repeat: false,
                timestamp_mono_us: tze_hud_scene::MonoUs(1),
            },
            Some(tab_id),
        );
        assert!(
            app.state.input_processor.is_composer_active(),
            "bare Tab must focus the portal composer without any pointer event"
        );

        let dispatch_ctrl_key =
            |app: &mut WinitApp, key_code: &str, key: &str, shift: bool, timestamp: u64| {
                app.dispatch_key_down_event_inner(
                    &RawKeyDownEvent {
                        key_code: key_code.to_string(),
                        key: key.to_string(),
                        modifiers: KeyboardModifiers {
                            ctrl: true,
                            shift,
                            ..KeyboardModifiers::NONE
                        },
                        repeat: false,
                        timestamp_mono_us: tze_hud_scene::MonoUs(timestamp),
                    },
                    Some(tab_id),
                );
            };

        let before = bounds(&app);
        dispatch_ctrl_key(&mut app, "Equal", "=", false, 2);
        let after = bounds(&app);
        assert!(
            after.width > before.width && after.height > before.height,
            "Ctrl+= must grow the portal whose composer was focused via Tab \
             (Tab-acquired focus must enable the same keyboard ops as a click)"
        );
    }

    /// On live Windows the OS (SendInput) can deliver
    /// ONLY the `KeyUp` for the Equal/Minus chord — the `KeyDown` never arrives
    /// while Ctrl is held. A key-down-only resize intercept therefore silently
    /// does nothing. The key-up fallback in `dispatch_key_up_event_inner` must
    /// resize on the release in that case.
    #[test]
    fn ctrl_resize_keyup_fallback_resizes_when_live_windows_omits_keydown() {
        use tze_hud_input::{FocusManager, InputProcessor, KeyboardModifiers};
        use tze_hud_scene::types::{HitRegionNode, TileScrollConfig};
        use tze_hud_scene::{Node, NodeData, Rect, SceneGraph, SceneId};

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("portal-agent", 60_000);
        let tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(100.0, 100.0, 400.0, 300.0),
                1,
            )
            .unwrap();
        scene
            .register_tile_scroll_config(tile_id, TileScrollConfig::vertical())
            .unwrap();

        let composer_id = SceneId::new();
        scene
            .set_tile_root(
                tile_id,
                Node {
                    layout: Default::default(),
                    id: composer_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0.0, 0.0, 400.0, 60.0),
                        interaction_id: "portal-composer".to_string(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        accepts_composer_input: true,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();

        let mut processor = InputProcessor::new();
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        let (_input_result, transition) = processor.process_with_focus(
            &tze_hud_input::PointerEvent {
                x: 110.0,
                y: 110.0,
                kind: tze_hud_input::PointerEventKind::Down,
                device_id: 1,
                timestamp: None,
            },
            &mut scene,
            &mut focus_manager,
            tab_id,
        );
        assert!(
            transition.and_then(|t| t.gained).is_some(),
            "pointer down must focus the composer node"
        );

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);

        let bounds = |app: &WinitApp| {
            let shared = app
                .state
                .shared_state
                .try_lock()
                .expect("shared state must be available during key dispatch test");
            let scene = shared
                .scene
                .try_lock()
                .expect("scene must be available during key dispatch test");
            scene.tiles.get(&tile_id).unwrap().bounds
        };

        let dispatch_ctrl_key_up =
            |app: &mut WinitApp, key_code: &str, key: &str, shift: bool, timestamp: u64| {
                app.dispatch_key_up_event_inner(
                    &RawKeyUpEvent {
                        key_code: key_code.to_string(),
                        key: key.to_string(),
                        modifiers: KeyboardModifiers {
                            ctrl: true,
                            shift,
                            ..KeyboardModifiers::NONE
                        },
                        timestamp_mono_us: tze_hud_scene::MonoUs(timestamp),
                    },
                    Some(tab_id),
                );
            };

        // No KeyDown was ever consumed, so each KeyUp must drive the resize.
        let before_equal = bounds(&app);
        dispatch_ctrl_key_up(&mut app, "Equal", "=", false, 1);
        let after_equal = bounds(&app);
        assert!(
            after_equal.width > before_equal.width,
            "Ctrl+= release fallback must grow the focused portal when the live OS stream omitted Equal KeyDown"
        );
        assert!(
            after_equal.height > before_equal.height,
            "Ctrl+= release fallback must grow the focused portal vertically as well"
        );

        dispatch_ctrl_key_up(&mut app, "Minus", "-", false, 2);
        let after_minus = bounds(&app);
        assert!(
            after_minus.width < after_equal.width,
            "Ctrl+- release fallback must shrink the focused portal when the live OS stream omitted Minus KeyDown"
        );
        assert!(
            after_minus.height < after_equal.height,
            "Ctrl+- release fallback must shrink the focused portal vertically as well"
        );
    }

    #[test]
    fn ctrl_resize_hotkey_ignores_unfocused_portal_on_windowed_dispatch_path() {
        use tze_hud_input::{FocusManager, FocusRequest, InputProcessor, KeyboardModifiers};

        use tze_hud_scene::types::TileScrollConfig;
        use tze_hud_scene::{Rect, SceneGraph};

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("portal-agent", 60_000);
        let portal_tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(100.0, 100.0, 400.0, 300.0),
                1,
            )
            .unwrap();
        scene
            .register_tile_scroll_config(portal_tile_id, TileScrollConfig::vertical())
            .unwrap();

        let plain_tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(700.0, 100.0, 240.0, 160.0),
                2,
            )
            .unwrap();

        let mut focus_manager = FocusManager::new();
        let (focus_result, _transition) = focus_manager.request_focus(
            FocusRequest {
                tile_id: plain_tile_id,
                node_id: None,
                steal: true,
                requesting_namespace: "portal-agent".to_string(),
            },
            tab_id,
            &scene,
        );
        assert_eq!(
            focus_result,
            tze_hud_input::FocusResult::Granted,
            "test setup must focus the non-portal tile"
        );

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, InputProcessor::new());

        let portal_bounds = |app: &WinitApp| {
            let shared = app
                .state
                .shared_state
                .try_lock()
                .expect("shared state must be available during key dispatch test");
            let scene = shared
                .scene
                .try_lock()
                .expect("scene must be available during key dispatch test");
            scene.tiles.get(&portal_tile_id).unwrap().bounds
        };

        let before = portal_bounds(&app);
        app.dispatch_key_down_event_inner(
            &RawKeyDownEvent {
                key_code: "Equal".to_string(),
                key: "=".to_string(),
                modifiers: KeyboardModifiers {
                    ctrl: true,
                    ..KeyboardModifiers::NONE
                },
                repeat: false,
                timestamp_mono_us: tze_hud_scene::MonoUs(1),
            },
            Some(tab_id),
        );
        let after = portal_bounds(&app);

        assert_eq!(
            after, before,
            "Ctrl+= must not resize a portal that does not hold focus"
        );
        assert!(
            app.state.portal_resize_states.is_empty(),
            "unfocused portal hotkey must not create resize state"
        );
    }

    fn portal_with_focused_control() -> (WinitApp, SceneId, SceneId) {
        let (mut scene, tab_id, _tile_id, composer_id, control_id) = portal_scene_with_control();
        let mut processor = InputProcessor::new();
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        processor.navigate_focus(&mut focus_manager, &mut scene, tab_id, false);
        processor.navigate_focus(&mut focus_manager, &mut scene, tab_id, false);
        assert_eq!(
            focus_manager.current_owner(tab_id).node_id(),
            Some(control_id),
            "test setup: focus must rest on the control"
        );

        let app = make_windowed_keyboard_test_app(scene, focus_manager, processor);
        (app, tab_id, composer_id)
    }

    /// Typing a printable character while a portal control holds focus recovers
    /// to the composer and inserts the character — a keyboard user is never
    /// stranded with dead typing.
    #[test]
    fn typing_on_focused_portal_control_recovers_to_composer() {
        use tze_hud_input::RawCharacterEvent;

        let (mut app, tab_id, composer_id) = portal_with_focused_control();
        app.dispatch_character_event_inner(
            &RawCharacterEvent {
                character: "h".to_string(),
                timestamp_mono_us: tze_hud_scene::MonoUs(1),
            },
            Some(tab_id),
        );

        assert!(
            app.state.input_processor.is_composer_active(),
            "typing on a control must recover focus to the composer (draft active)"
        );
        assert_eq!(
            app.state.focus_manager.current_owner(tab_id).node_id(),
            Some(composer_id),
            "recovery must move focus onto the composer node"
        );
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .map(|s| s.0),
            Some("h".to_string()),
            "the typed character must land in the composer draft after recovery"
        );
    }

    /// Escape on a Tab-focused portal control recovers focus to the composer.
    #[test]
    fn escape_on_focused_portal_control_recovers_to_composer() {
        let (mut app, tab_id, composer_id) = portal_with_focused_control();
        app.dispatch_key_down_event_inner(
            &test_key_down("Escape", "Escape", KeyboardModifiers::NONE),
            Some(tab_id),
        );

        assert_eq!(
            app.state.focus_manager.current_owner(tab_id).node_id(),
            Some(composer_id),
            "Escape on a control must recover focus to the composer"
        );
        assert!(
            app.state.input_processor.is_composer_active(),
            "composer draft must be active after Escape recovery"
        );
    }

    /// Escape on a composer-less focus stop (a focusable node whose
    /// tile has no composer) clears focus to None — the keyboard user is never
    /// stranded after the focused node is released.
    #[test]
    fn escape_on_composerless_stop_clears_focus_to_none() {
        use tze_hud_input::{FocusManager, InputProcessor, KeyboardModifiers};

        use tze_hud_scene::types::HitRegionNode;
        use tze_hud_scene::{Node, NodeData, Rect, SceneGraph, SceneId};

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("agent", 60_000);
        let tile_id = scene
            .create_tile(
                tab_id,
                "agent",
                lease_id,
                Rect::new(100.0, 100.0, 300.0, 200.0),
                1,
            )
            .unwrap();
        // A plain focusable control — NO composer in the tile.
        let node_id = SceneId::new();
        scene
            .set_tile_root(
                tile_id,
                Node {
                    layout: Default::default(),
                    id: node_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0.0, 0.0, 120.0, 40.0),
                        interaction_id: "plain".to_string(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        accepts_composer_input: false,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();

        let mut processor = InputProcessor::new();
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        processor.navigate_focus(&mut focus_manager, &mut scene, tab_id, false);
        assert_eq!(focus_manager.current_owner(tab_id).node_id(), Some(node_id));

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);

        app.dispatch_key_down_event_inner(
            &test_key_down("Escape", "Escape", KeyboardModifiers::NONE),
            Some(tab_id),
        );

        assert_eq!(
            *app.state.focus_manager.current_owner(tab_id),
            tze_hud_input::FocusOwner::None,
            "Escape on a composer-less stop must clear focus to None"
        );
    }

    /// Typing into the composer while the input-pane history is scrolled back
    /// must snap the history's scroll offset back to the tail (:
    /// "don't strand the viewer scrolled-up" while they're actively drafting).
    #[test]
    fn typing_while_scrolled_back_resets_history_scroll_to_tail() {
        use tze_hud_input::RawCharacterEvent;

        let (mut scene, tab_id, tile_id, composer_id, _control_id) = portal_scene_with_control();
        let mut processor = InputProcessor::new();
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        processor.navigate_focus(&mut focus_manager, &mut scene, tab_id, false);
        assert_eq!(
            focus_manager.current_owner(tab_id).node_id(),
            Some(composer_id),
            "test setup: focus must rest on the composer"
        );
        assert!(
            processor.is_composer_active(),
            "test setup: landing focus on the composer must activate the draft"
        );

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);

        // Native history reports its content growth through the input processor.
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            scene
                .register_tile_scroll_config(tile_id, tze_hud_scene::TileScrollConfig::vertical())
                .unwrap();
            app.state
                .input_processor
                .notify_tile_content_appended(tile_id, 630.0, 200.0, 21.0, &mut scene);
        }
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            let _ = app.state.input_processor.process_scroll_event(
                &tze_hud_input::ScrollEvent {
                    x: 300.0,
                    y: 250.0,
                    delta_x: 0.0,
                    delta_y: -50.0,
                },
                &mut scene,
            );
            assert!(
                !scene.tile_follow_tail_at_tail(tile_id),
                "test setup: scrolling up must leave the tile ScrolledBack"
            );
        }

        // Type a character while the history is scrolled back.
        app.dispatch_character_event_inner(
            &RawCharacterEvent {
                character: "h".to_string(),
                timestamp_mono_us: tze_hud_scene::MonoUs(1),
            },
            Some(tab_id),
        );

        let shared = app.state.shared_state.try_lock().unwrap();
        let scene = shared.scene.try_lock().unwrap();
        assert!(
            scene.tile_follow_tail_at_tail(tile_id),
            "typing into the focused composer must snap the input-pane history \
             back to the tail"
        );
    }

    /// Streamed agent output re-renders the portal while the viewer drafts.
    /// The composer keeps focus and the unsent draft across that re-render, and
    /// typing continues into the same draft.
    #[test]
    fn streamed_output_keeps_the_focused_draft() {
        use tze_hud_input::{FocusManager, InputProcessor, RawCharacterEvent};
        use tze_hud_scene::SceneGraph;

        let clock = tze_hud_scene::TestClock::from_us(200);
        let mut driver = crate::portal::PortalDriver::new(tze_hud_mcp::PortalHandle::new(
            tze_hud_portal::hub::PortalHub::default(),
            Arc::new(clock.clone()),
        ));
        let handle = driver.portal_handle();
        let key = tze_hud_portal::hub::PortalKey::new("test-agent", "proj-stream");
        let publish = |driver: &mut crate::portal::PortalDriver, text: &str, at: u64| {
            driver
                .hub_mut()
                .publish(
                    &key,
                    tze_hud_portal::hub::Publish {
                        text: Some(text.to_string()),
                        ..Default::default()
                    },
                    at,
                )
                .expect("publish accepted");
        };
        publish(&mut driver, "assistant ready", 100);

        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let mut processor = InputProcessor::new();
        driver.drain(&mut scene, &mut processor, Some(tab_id));
        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        processor.navigate_focus(&mut focus_manager, &mut scene, tab_id, false);
        assert!(
            processor.is_composer_active(),
            "test setup: composer focused"
        );

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);
        app.state.portal_projection_driver = driver;
        let type_text = |app: &mut WinitApp, text: &str, at: u64| {
            app.dispatch_character_event_inner(
                &RawCharacterEvent {
                    character: text.to_string(),
                    timestamp_mono_us: tze_hud_scene::MonoUs(at),
                },
                Some(tab_id),
            );
        };
        type_text(&mut app, "abc", 1);
        let composer_before = app.state.input_processor.composer_focused_node();
        let root_before = {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            scene.tiles.values().next().unwrap().root_node
        };

        // The agent streams more output; settling re-renders the portal tile.
        clock.advance_us(200_000);
        publish(
            &mut app.state.portal_projection_driver,
            "assistant ready\nmore output",
            200_200,
        );
        assert!(matches!(
            app.settle_scene_work(),
            PortalProjectionDrain::Completed {
                scene_changed: true
            }
        ));
        // The next frame's settle prunes focus and drafts on removed nodes.
        let _ = app.settle_scene_work();
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            assert_ne!(
                scene.tiles.values().next().unwrap().root_node,
                root_before,
                "test setup: the streamed update replaces the tile root"
            );
        }
        assert_eq!(
            app.state.input_processor.composer_focused_node(),
            composer_before,
            "the composer keeps its node across the re-render"
        );
        assert!(
            app.state.input_processor.is_composer_active(),
            "streamed output must not blur the composer"
        );
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "abc",
            "streamed output must not drop the unsent draft"
        );

        type_text(&mut app, "d", 2);
        app.dispatch_key_down_event_inner(
            &RawKeyDownEvent {
                key_code: "Enter".into(),
                key: "Enter".into(),
                modifiers: tze_hud_input::KeyboardModifiers::NONE,
                repeat: false,
                timestamp_mono_us: tze_hud_scene::MonoUs(3),
            },
            Some(tab_id),
        );
        let hub = handle.hub.lock().unwrap();
        let portal = hub.get(&key).unwrap();
        assert_eq!(
            portal
                .replies
                .iter()
                .map(|r| r.text.as_str())
                .collect::<Vec<_>>(),
            ["abcd"]
        );
    }

    /// A hub-backed portal's submission routes to the portal hub, so the
    /// thread keeps its reading position as the hub echo paints during settle.
    #[test]
    fn authority_attached_submit_preserves_scrolled_back_thread() {
        use tze_hud_input::{FocusManager, InputProcessor, RawCharacterEvent};
        use tze_hud_scene::{NodeData, SceneGraph, SceneId};

        // Publish and drain to MATERIALISE a hub-backed portal tile (binding
        // it in the driver). A submission on this tile is routed to the hub,
        // and the driver reports it handled. Only the common submission reset
        // pins the tail; the raw-tile echo helper never runs.
        let clock = tze_hud_scene::TestClock::from_us(200);
        let mut driver = crate::portal::PortalDriver::new(tze_hud_mcp::PortalHandle::new(
            tze_hud_portal::hub::PortalHub::default(),
            Arc::new(clock.clone()),
        ));
        let handle = driver.portal_handle();
        let history = format!("assistant ready\n{}", "prior output\n".repeat(80));
        driver
            .hub_mut()
            .publish(
                &tze_hud_portal::hub::PortalKey::new("test-agent", "proj-npcdf"),
                tze_hud_portal::hub::Publish {
                    text: Some(history.clone()),
                    ..Default::default()
                },
                100,
            )
            .expect("publish accepted");

        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let mut processor = InputProcessor::new();

        driver.drain(&mut scene, &mut processor, Some(tab_id));
        assert_eq!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf"
                ))
                .unwrap()
                .last_render_us,
            Some(200)
        );

        let tile_id = *scene
            .tiles
            .keys()
            .next()
            .expect("drain must materialise a portal tile");
        let tile_bounds = scene.tiles.get(&tile_id).unwrap().bounds;

        crate::portal::tests::measured_panes(&mut scene, tile_id, 900.0, 900.0);
        processor.reconcile_portal_document_layouts(&mut scene);

        let mut focus_manager = FocusManager::new();
        focus_manager.add_tab(tab_id);
        processor.navigate_focus(&mut focus_manager, &mut scene, tab_id, false);
        assert!(
            processor.is_composer_active(),
            "test setup: focusing the composer must activate the draft"
        );

        let mut app = make_windowed_keyboard_test_app(scene, focus_manager, processor);
        app.state.portal_projection_driver = driver;

        // Type a character (non-empty draft required for a real submission). This
        // resets to the tail, matching a viewer actively drafting.
        app.dispatch_character_event_inner(
            &RawCharacterEvent {
                character: "viewer-reply-same-frame".to_string(),
                timestamp_mono_us: tze_hud_scene::MonoUs(1),
            },
            Some(tab_id),
        );

        // Scroll the viewer back up, away from the tail (a point in the tile body,
        // below the composer's 60px-tall hit region).
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            app.state.input_processor.process_scroll_event(
                &tze_hud_input::ScrollEvent {
                    x: tile_bounds.x + tile_bounds.width * 0.75,
                    y: tile_bounds.y + 200.0,
                    delta_x: 0.0,
                    delta_y: -50.0,
                },
                &mut scene,
            );
            let _ = app.state.input_processor.process_scroll_event(
                &tze_hud_input::ScrollEvent {
                    x: tile_bounds.x + tile_bounds.width * 0.25,
                    y: tile_bounds.y + 200.0,
                    delta_x: 0.0,
                    delta_y: -50.0,
                },
                &mut scene,
            );
            assert!(
                !scene.tile_follow_tail_at_tail(tile_id),
                "test setup: scrolling up must leave the tile ScrolledBack"
            );
        }

        // Submit with Enter. The submission routes to the authority (echo path
        // skipped), so the direct submission reset must pin the tail.
        clock.advance_us(1);
        let none = tze_hud_input::KeyboardModifiers::NONE;
        app.dispatch_key_down_event_inner(&test_key_down("Enter", "Enter", none), Some(tab_id));

        let ready = handle.input_notify("test-agent").unwrap();
        let mut notified = std::pin::pin!(ready.notified());
        assert!(!notified.as_mut().enable());
        for key in ["Enter", "Space", "Enter", "Backspace"] {
            app.dispatch_key_down_event_inner(&test_key_down(key, key, none), Some(tab_id));
            app.dispatch_key_up_event_inner(
                &RawKeyUpEvent {
                    key_code: key.into(),
                    key: key.into(),
                    modifiers: none,
                    timestamp_mono_us: tze_hud_scene::MonoUs(3),
                },
                Some(tab_id),
            );
        }
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            ""
        );
        app.submit_composer_reply(SceneId::new(), "not a portal".into());
        assert!(
            !notified.as_mut().enable(),
            "repeat/whitespace/nonportal signal no accepted input"
        );
        let shared = app.state.shared_state.try_lock().unwrap();
        let scene = shared.scene.try_lock().unwrap();
        assert!(
            !scene.tile_follow_tail_at_tail(tile_id),
            "submission must preserve OUTPUT reading position"
        );
        assert_eq!(scene.portal_input_scroll_offset(tile_id).1, 800.0);
        assert_eq!(scene.tile_scroll_offset_local(tile_id).1, 700.0);
        drop(scene);
        drop(shared);
        // Execute the actual production settle order: deferred
        // keyboard work, then portal drain in this same Winit maintenance turn.
        assert!(matches!(
            app.settle_scene_work(),
            PortalProjectionDrain::Completed {
                scene_changed: true
            }
        ));
        {
            let hub = handle.hub.lock().unwrap();
            let portal = hub
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf",
                ))
                .unwrap();
            assert_eq!(
                portal.last_render_us,
                Some(201),
                "reply paints strictly inside the 100 ms pacing slot"
            );
            assert_eq!(portal.replies.len(), 1);
            assert_eq!(portal.inputs.len(), 1);
            assert_eq!(portal.replies[0].text, "viewer-reply-same-frame");
        }
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            let transcript_painted = scene
                .nodes
                .values()
                .filter_map(|node| match &node.data {
                    NodeData::TextMarkdown(text)
                        if !text.content.starts_with("You · ")
                            && !text.content.starts_with("Assistant · ") =>
                    {
                        Some(text.content.as_str())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                transcript_painted
                    .matches("viewer-reply-same-frame")
                    .count(),
                1,
                "one hub echo in the transcript, no raw duplicate: {transcript_painted}"
            );
            assert!(
                scene.nodes.values().any(|node| matches!(
                    &node.data,
                    NodeData::TextMarkdown(text)
                        if text.content == "You · viewer-reply-same-frame"
                )),
                "scrolled-back thread surfaces compact latest viewer context strip"
            );
            assert!(!scene.tile_follow_tail_at_tail(tile_id));
        }
        app.settle_scene_work();
        assert_eq!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf"
                ))
                .unwrap()
                .last_render_us,
            Some(201),
            "no perpetual local dirty frame"
        );

        // The first reply is now native scene history. The composer keeps focus
        // across that re-render, so the viewer types the next
        // reply without clicking again, then submits it after scrolling back.
        let tail_after_first = {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            scene.tile_scroll_offset_local(tile_id).1
        };
        assert!(
            tail_after_first > 0.0,
            "native history must overflow: content={} viewport={} tail={tail_after_first}",
            app.state
                .input_processor
                .tile_total_content_height_px(tile_id),
            tile_bounds.height
        );
        assert!(
            app.state.input_processor.is_composer_active(),
            "a send must not blur the composer"
        );
        app.dispatch_character_event_inner(
            &RawCharacterEvent {
                character: "viewer-reply-after-scroll-back".into(),
                timestamp_mono_us: tze_hud_scene::MonoUs(5),
            },
            Some(tab_id),
        );
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            app.state.input_processor.process_scroll_event(
                &tze_hud_input::ScrollEvent {
                    x: tile_bounds.x + tile_bounds.width * 0.25,
                    y: tile_bounds.y + 200.0,
                    delta_x: 0.0,
                    delta_y: -50.0,
                },
                &mut scene,
            );
            assert!(!scene.tile_follow_tail_at_tail(tile_id));
            assert!(scene.tile_scroll_offset_local(tile_id).1 < tail_after_first);
        }
        clock.advance_us(1);
        app.dispatch_key_down_event_inner(&test_key_down("Enter", "Enter", none), Some(tab_id));
        assert!(notified.as_mut().enable());
        let mut notified = std::pin::pin!(ready.notified());
        assert!(!notified.as_mut().enable());
        for key in ["Enter", "Space", "Enter", "Backspace"] {
            app.dispatch_key_down_event_inner(&test_key_down(key, key, none), Some(tab_id));
            app.dispatch_key_up_event_inner(
                &RawKeyUpEvent {
                    key_code: key.into(),
                    key: key.into(),
                    modifiers: none,
                    timestamp_mono_us: tze_hud_scene::MonoUs(7),
                },
                Some(tab_id),
            );
        }
        assert!(!notified.as_mut().enable());
        assert!(matches!(
            app.settle_scene_work(),
            PortalProjectionDrain::Completed {
                scene_changed: true
            }
        ));
        {
            let hub = handle.hub.lock().unwrap();
            let portal = hub
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf",
                ))
                .unwrap();
            assert_eq!(portal.last_render_us, Some(202));
            assert_eq!(portal.inputs.len(), 2);
            assert_eq!(portal.replies.len(), 2);
            let expected = ["viewer-reply-same-frame", "viewer-reply-after-scroll-back"];
            assert_eq!(
                portal
                    .inputs
                    .iter()
                    .map(|input| input.text.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                portal
                    .replies
                    .iter()
                    .map(|reply| reply.text.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_ne!(portal.inputs[0].id, portal.inputs[1].id);
            assert!(portal.replies[0].seq < portal.replies[1].seq);
            assert_eq!(portal.inputs[0].at_us, 201);
            assert_eq!(portal.inputs[1].at_us, 202);
        }
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            assert!(!scene.tile_follow_tail_at_tail(tile_id));
            assert!(
                scene.tile_scroll_offset_local(tile_id).1 < tail_after_first,
                "sending keeps the current reading position"
            );
            let painted = scene
                .nodes
                .values()
                .filter_map(|node| match &node.data {
                    NodeData::TextMarkdown(text)
                        if !text.content.starts_with("You · ")
                            && !text.content.starts_with("Assistant · ") =>
                    {
                        Some(text.content.as_str())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(painted.matches("viewer-reply-same-frame").count(), 1);
            assert_eq!(painted.matches("viewer-reply-after-scroll-back").count(), 1);
            assert!(
                painted.find("viewer-reply-same-frame").unwrap()
                    < painted.find("viewer-reply-after-scroll-back").unwrap()
            );
            assert!(scene.nodes.values().any(|node| matches!(
                &node.data,
                NodeData::TextMarkdown(text)
                    if text.content == "You · viewer-reply-after-scroll-back"
            )));
        }
        app.settle_scene_work();
        assert_eq!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf"
                ))
                .unwrap()
                .last_render_us,
            Some(202),
            "the second reply also leaves no perpetual local dirty frame"
        );

        // Model either lock becoming busy after the composer target lookup,
        // at the post-edit reset boundary. Accepted text is already local;
        // retrying the raw character would duplicate it or submit it twice.
        let shared_handle = Arc::clone(&app.state.shared_state);
        let scene_handle = {
            let shared = shared_handle.try_lock().unwrap();
            Arc::clone(&shared.scene)
        };
        let mut recovered_input_offsets = Vec::new();
        for busy_scene in [false, true] {
            let output_offset = {
                let mut scene = scene_handle.try_lock().unwrap();
                crate::portal::tests::measured_panes(&mut scene, tile_id, 900.0, 900.0);
                app.state
                    .input_processor
                    .reconcile_portal_document_layouts(&mut scene);
                app.state
                    .input_processor
                    .reset_portal_input_scroll_to_tail(tile_id, &mut scene);
                assert_eq!(scene.portal_input_scroll_offset(tile_id).1, 800.0);
                app.state.input_processor.process_scroll_event(
                    &tze_hud_input::ScrollEvent {
                        x: tile_bounds.x + tile_bounds.width * 0.25,
                        y: tile_bounds.y + 200.0,
                        delta_x: 0.0,
                        delta_y: -50.0,
                    },
                    &mut scene,
                );
                assert_eq!(scene.portal_input_scroll_offset(tile_id).1, 800.0);
                assert!(!scene.tile_follow_tail_at_tail(tile_id));
                scene.tile_scroll_offset_local(tile_id)
            };
            app.state.input_processor.route_character_to_composer("z");
            app.push_local_composer_echo(std::time::Instant::now());
            let accepted_draft = app
                .state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0;
            let shared_guard = (!busy_scene).then(|| shared_handle.try_lock().unwrap());
            let scene_guard = busy_scene.then(|| scene_handle.try_lock().unwrap());
            app.reset_input_history_scroll_to_tail(tile_id);
            // A maintenance turn while still busy must retain the reset intent.
            app.drain_pending_keyboard_events();
            drop(scene_guard);
            drop(shared_guard);
            app.settle_scene_work();
            let scene = scene_handle.try_lock().unwrap();
            recovered_input_offsets.push(scene.portal_input_scroll_offset(tile_id).1);
            assert_eq!(scene.tile_scroll_offset_local(tile_id), output_offset);
            assert!(!scene.tile_follow_tail_at_tail(tile_id));
            assert_eq!(
                app.state
                    .input_processor
                    .composer_draft_snapshot()
                    .unwrap()
                    .0,
                accepted_draft
            );
            drop(scene);
            let hub = handle.hub.lock().unwrap();
            let portal = hub
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf",
                ))
                .unwrap();
            assert_eq!(portal.inputs.len(), 2, "tail recovery sends no reply");
            assert_eq!(portal.replies.len(), 2, "tail recovery authors no echo");
            assert!(!notified.as_mut().enable());
        }

        assert_eq!(
            recovered_input_offsets,
            [800.0, 800.0],
            "accepted draft reset must survive both shared-state and scene contention"
        );

        // Later raw text waits behind the retained reset and is accepted once,
        // after the busy turn. The drain must stop rather than spin on the reset.
        let draft_before_retry = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .unwrap()
            .0;
        let scene_guard = scene_handle.try_lock().unwrap();
        app.reset_input_history_scroll_to_tail(tile_id);
        app.dispatch_character_event(&RawCharacterEvent {
            character: "!".into(),
            timestamp_mono_us: tze_hud_scene::MonoUs(8),
        });
        app.drain_pending_keyboard_events();
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            draft_before_retry
        );
        drop(scene_guard);
        app.settle_scene_work();
        assert!(app.state.pending_keyboard_events.is_empty());
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            format!("{draft_before_retry}!")
        );

        // A wheel in either half scrolls the thread. A concurrent edit never resets it.
        app.state.cursor_x = tile_bounds.x + tile_bounds.width * 0.25;
        app.state.cursor_y = tile_bounds.y + 200.0;
        let mut ordered_offsets = Vec::new();
        let mut observed_tail = Vec::new();
        for wheel_after_edit in [true, false] {
            app.reset_input_history_scroll_to_tail(tile_id);
            let output_before = scene_handle
                .try_lock()
                .unwrap()
                .tile_scroll_offset_local(tile_id);
            let scene_guard = scene_handle.try_lock().unwrap();
            let replay = app.state.wake.observe_main_replay();
            let held = if wheel_after_edit {
                app.reset_input_history_scroll_to_tail(tile_id);
                drop(scene_guard);
                app.enqueue_scroll_event(0.0, -50.0, tze_hud_input::WheelStep::Pixels);
                None
            } else {
                app.enqueue_scroll_event(0.0, -50.0, tze_hud_input::WheelStep::Pixels);
                app.dispatch_character_event(&RawCharacterEvent {
                    character: "?".into(),
                    timestamp_mono_us: tze_hud_scene::MonoUs(9),
                });
                Some(scene_guard)
            };
            // Retaining the wheel schedules a single wake. Its turn drains
            // earlier keys before the wheel and later keys immediately after.
            assert_eq!(app.state.pending_pointer_buttons.len(), 1);
            replay(held);
            app.settle_scene_work();
            assert!(app.state.pending_keyboard_events.is_empty());
            assert!(app.state.pending_pointer_buttons.is_empty());
            assert!(app.state.pending_scroll.is_empty());
            app.push_focus_ring_owner();
            let scene = scene_handle.try_lock().unwrap();
            ordered_offsets.push(scene.portal_input_scroll_offset(tile_id).1);
            let status = crate::operator::surface_status::portals_json(
                &scene,
                &app.state.surface_ui.lock().unwrap(),
                &[],
            );
            assert_eq!(status.as_array().unwrap().len(), 1);
            observed_tail.push(
                status[0]["input"]["at_tail"]
                    .as_bool()
                    .expect("current shaped INPUT"),
            );
            assert_eq!(
                status[0]["input"]["draft_chars"],
                app.state
                    .input_processor
                    .composer_draft_snapshot()
                    .unwrap()
                    .0
                    .chars()
                    .count()
            );
            assert_eq!(status[0]["output"]["at_tail"], false);
            assert_eq!(
                scene.tile_scroll_offset_local(tile_id).1,
                output_before.1 - 50.0
            );
            assert!(!scene.tile_follow_tail_at_tail(tile_id));
        }
        assert_eq!(
            (ordered_offsets, observed_tail),
            (vec![800.0, 800.0], vec![true, true]),
            "wheel and accepted edits must retain their arrival order and actual observer tail"
        );
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            format!("{draft_before_retry}!?")
        );

        // A stale target has no editor or scene work to recover. It must leave
        // no perpetually deferred reset and must not retarget the live portal.
        let stale_tile = SceneId::new();
        let pane_offsets = {
            let scene = scene_handle.try_lock().unwrap();
            (
                scene.portal_input_scroll_offset(tile_id),
                scene.tile_scroll_offset_local(tile_id),
            )
        };
        let scene_guard = scene_handle.try_lock().unwrap();
        app.reset_input_history_scroll_to_tail(stale_tile);
        app.drain_pending_keyboard_events();
        drop(scene_guard);
        app.settle_scene_work();
        assert!(app.state.pending_keyboard_events.is_empty());
        let scene = scene_handle.try_lock().unwrap();
        assert_eq!(
            (
                scene.portal_input_scroll_offset(tile_id),
                scene.tile_scroll_offset_local(tile_id)
            ),
            pane_offsets
        );
        drop(scene);

        // A known portal whose hub is unavailable must not fall back to a raw
        // success echo. Register readiness before the refusal, as a real poll does.
        let limit = handle.hub.lock().unwrap().limits().input_item_bytes;
        app.submit_composer_reply(tile_id, "x".repeat(limit + 1));
        {
            let hub = handle.hub.lock().unwrap();
            let portal = hub
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf",
                ))
                .unwrap();
            assert_eq!(portal.inputs.len(), 2, "cap refusal admits no input");
            assert_eq!(portal.replies.len(), 2, "cap refusal authors no echo");
        }
        assert!(
            !notified.as_mut().enable(),
            "cap refusal never signals accepted input"
        );
        let hub = Arc::clone(&handle.hub);
        let _ = std::thread::spawn(move || {
            let _guard = hub.lock().unwrap();
            panic!("poison hub fixture");
        })
        .join();
        app.submit_composer_reply(tile_id, "refused-known-portal".into());
        {
            let hub = handle.hub.lock().err().unwrap().into_inner();
            let portal = hub
                .get(&tze_hud_portal::hub::PortalKey::new(
                    "test-agent",
                    "proj-npcdf",
                ))
                .unwrap();
            assert_eq!(portal.inputs.len(), 2, "refusal admits no new input");
            assert_eq!(portal.replies.len(), 2, "refusal authors no hub echo");
        }
        assert!(
            !notified.as_mut().enable(),
            "refusal does not notify accepted input"
        );

        // A tile may disappear before its retained reset reaches the scene.
        // Recovery must finish without recreating the target or sending input.
        let mut scene = scene_handle.try_lock().unwrap();
        app.reset_input_history_scroll_to_tail(tile_id);
        let namespace = scene.tiles[&tile_id].namespace.clone();
        scene.delete_tile(tile_id, &namespace).unwrap();
        drop(scene);
        app.settle_scene_work();
        assert!(app.state.pending_keyboard_events.is_empty());
        assert!(
            !scene_handle
                .try_lock()
                .unwrap()
                .tiles
                .contains_key(&tile_id)
        );
        assert!(!notified.as_mut().enable());
    }

    fn test_key_down(code: &str, key: &str, modifiers: KeyboardModifiers) -> RawKeyDownEvent {
        RawKeyDownEvent {
            key_code: code.into(),
            key: key.into(),
            modifiers,
            repeat: false,
            timestamp_mono_us: MonoUs(1),
        }
    }

    fn single_portal_keyboard_app(accepts_composer_input: bool) -> (SceneId, SceneId, WinitApp) {
        use tze_hud_input::{FocusManager, InputProcessor};
        use tze_hud_scene::types::{HitRegionNode, TileScrollConfig};
        use tze_hud_scene::{Node, NodeData, Rect, SceneGraph};
        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("portal-agent", 60_000);
        let tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(100., 100., 400., 300.),
                1,
            )
            .unwrap();
        scene
            .register_tile_scroll_config(tile_id, TileScrollConfig::vertical())
            .unwrap();
        let node_id = SceneId::new();
        scene
            .set_tile_root(
                tile_id,
                Node {
                    layout: Default::default(),
                    id: node_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0., 0., 400., 60.),
                        interaction_id: "portal-surface".into(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        accepts_composer_input,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();
        let (mut processor, mut fm) = (InputProcessor::new(), FocusManager::new());
        fm.add_tab(tab_id);
        let (_, tr) = processor.process_with_focus(
            &tze_hud_input::PointerEvent {
                x: 110.,
                y: 110.,
                kind: tze_hud_input::PointerEventKind::Down,
                device_id: 1,
                timestamp: None,
            },
            &mut scene,
            &mut fm,
            tab_id,
        );
        assert!(tr.and_then(|t| t.gained).is_some());
        (
            tab_id,
            tile_id,
            make_windowed_keyboard_test_app(scene, fm, processor),
        )
    }

    fn tile_bounds(app: &WinitApp, tile_id: SceneId) -> tze_hud_scene::Rect {
        let shared = app.state.shared_state.try_lock().unwrap();
        let scene = shared.scene.try_lock().unwrap();
        scene.tiles.get(&tile_id).unwrap().bounds
    }

    #[test]
    fn shell_reserved_ctrl_tab_does_not_resize_focused_portal() {
        let (scene, tab_id, tile_id, fm) = portal_scene_with_focus();
        let mut app =
            make_windowed_keyboard_test_app(scene, fm, tze_hud_input::InputProcessor::new());
        let before = tile_bounds(&app, tile_id);
        let ctrl = KeyboardModifiers {
            ctrl: true,
            ..KeyboardModifiers::NONE
        };
        app.dispatch_key_down_event_inner(&test_key_down("Tab", "Tab", ctrl), Some(tab_id));
        assert_eq!(tile_bounds(&app, tile_id), before);
        assert!(app.state.portal_resize_states.is_empty());
    }

    #[test]
    fn ctrl_resize_hotkey_is_captured_by_safe_mode_before_resizing() {
        let (_tab_id, tile_id, mut app) = single_portal_keyboard_app(true);
        app.state
            .safe_mode_atomic
            .store(true, std::sync::atomic::Ordering::Release);
        let before = tile_bounds(&app, tile_id);
        let ctrl = KeyboardModifiers {
            ctrl: true,
            ..KeyboardModifiers::NONE
        };
        app.dispatch_key_down_event(&test_key_down("Equal", "=", ctrl));
        assert_eq!(tile_bounds(&app, tile_id), before);
        assert!(app.state.portal_resize_states.is_empty());
    }

    #[test]
    fn ctrl_shift_arrow_dispatch_respects_composer_focus() {
        let cs = KeyboardModifiers {
            ctrl: true,
            shift: true,
            ..KeyboardModifiers::NONE
        };
        let (tab1, tile1, mut app1) = single_portal_keyboard_app(false);
        assert!(!app1.state.input_processor.is_composer_active());
        let w1 = tile_bounds(&app1, tile1).width;
        app1.dispatch_key_down_event_inner(
            &test_key_down("ArrowRight", "ArrowRight", cs),
            Some(tab1),
        );
        assert!(tile_bounds(&app1, tile1).width > w1);

        let (tab2, tile2, mut app2) = single_portal_keyboard_app(true);
        assert!(app2.state.input_processor.is_composer_active());
        let w2 = tile_bounds(&app2, tile2).width;
        app2.dispatch_key_down_event_inner(
            &test_key_down("ArrowRight", "ArrowRight", cs),
            Some(tab2),
        );
        assert_eq!(tile_bounds(&app2, tile2).width, w2);
    }

    #[test]
    fn drawer_keyboard_esc_arrows_aa_focus_and_rejected_reply_restore() {
        use tze_hud_portal::hub::{PortalKey, Publish};
        let mut scene = tze_hud_scene::SceneGraph::new(1440., 900.);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let mut fm = tze_hud_input::FocusManager::new();
        fm.add_tab(tab_id);
        let mut app =
            make_windowed_keyboard_test_app(scene, fm, tze_hud_input::InputProcessor::new());
        let handle = app.state.portal_projection_driver.portal_handle();
        let (k1, k2) = (PortalKey::new("a1", "p1"), PortalKey::new("a2", "p2"));
        let now = app.state.portal_projection_driver.now_wall_us();
        for (k, msg, dt) in [(&k1, "one", 0), (&k2, "two", 100)] {
            let p = Publish {
                text: Some(msg.into()),
                ..Default::default()
            };
            handle.hub.lock().unwrap().publish(k, p, now + dt).unwrap();
        }
        app.drain_portal_projection();
        app.sync_portal_tile_owners();
        let active = |a: &WinitApp| a.state.portal_projection_driver.active_conversation();
        let t1 = active(&app).unwrap();
        let focus_drawer = |app: &mut WinitApp, tile_id: SceneId, iid: &str| {
            let shared = app.state.shared_state.clone();
            let guard = shared.try_lock().unwrap();
            let scene = guard.scene.try_lock().unwrap();
            let nid = WinitApp::find_drawer_hit_node(&scene, tile_id, iid).unwrap();
            app.state
                .focus_manager
                .focus_node_via_command(tab_id, tile_id, nid, &scene);
        };
        let press = |a: &mut WinitApp, k: &str| {
            a.dispatch_key_down_event_inner(
                &test_key_down(k, k, KeyboardModifiers::NONE),
                Some(tab_id),
            );
        };
        focus_drawer(&mut app, t1, "drawer:settings");
        press(&mut app, "Enter");
        assert!(app.state.portal_projection_driver.drawer_settings_open());
        assert!(
            app.state
                .focus_manager
                .current_owner(tab_id)
                .node_id()
                .is_some()
        );
        // Esc with active notification answer visit must NOT close the drawer Aa bar.
        app.state.answer_keyboard.focus = Some(crate::windowed::answer_focus::AnswerFocus {
            publication_id: SceneId::new(),
            nested: false,
        });
        press(&mut app, "Escape");
        assert!(app.state.portal_projection_driver.drawer_settings_open());
        app.state.answer_keyboard.focus = None;
        app.state.answer_keyboard.return_key = None;
        app.state.notification_keydowns.clear();
        focus_drawer(&mut app, t1, "drawer:settings");
        press(&mut app, "Escape");
        assert!(!app.state.portal_projection_driver.drawer_settings_open());
        // ArrowRight on focused tab switches tab and keeps focus on the new active tab.
        focus_drawer(&mut app, t1, &format!("drawer:tab:{t1}"));
        press(&mut app, "ArrowRight");
        let t2 = active(&app).unwrap();
        assert_ne!(t2, t1);
        assert_eq!(
            app.state.focus_manager.current_owner(tab_id).tile_id(),
            Some(t2)
        );
        // Focused composer ArrowLeft moves caret without drawer hijack; rejected submit restores draft+caret.
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            let cnode = scene.overlay.tile_composer_nodes[&t2];
            app.state.input_processor.recover_composer_focus(
                &mut app.state.focus_manager,
                &mut scene,
                tab_id,
                t2,
                cnode,
            );
        }
        app.state
            .input_processor
            .route_character_to_composer("keep me");
        press(&mut app, "ArrowLeft");
        assert_eq!(active(&app), Some(t2));
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .1,
            6
        );
        handle.hub.lock().unwrap().clear(&k2).unwrap();
        press(&mut app, "Enter");
        let (text, cursor, ..) = app.state.input_processor.composer_draft_snapshot().unwrap();
        assert_eq!((text.as_str(), cursor), ("keep me", 6));
    }

    #[test]
    fn drawer_ctrl_k_picker_quote_expanded_preview_and_ime_end_to_end() {
        let mut scene = tze_hud_scene::SceneGraph::new(1440., 900.);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let mut fm = tze_hud_input::FocusManager::new();
        fm.add_tab(tab_id);
        let mut app =
            make_windowed_keyboard_test_app(scene, fm, tze_hud_input::InputProcessor::new());
        let handle = app.state.portal_projection_driver.portal_handle();
        let ctrl = KeyboardModifiers {
            ctrl: true,
            ..KeyboardModifiers::NONE
        };
        let ctrl_shift = KeyboardModifiers {
            ctrl: true,
            shift: true,
            ..KeyboardModifiers::NONE
        };
        let alt = KeyboardModifiers {
            alt: true,
            ..KeyboardModifiers::NONE
        };
        let attach_pub =
            |agent: &str, id: &str, project: &str, topic: &str, text: &str, now: u64| {
                let k = tze_hud_portal::hub::PortalKey::new(agent, id);
                handle
                    .hub
                    .lock()
                    .unwrap()
                    .publish_in_project(
                        &k,
                        project,
                        tze_hud_portal::hub::Publish {
                            display_name: Some(topic.into()),
                            text: Some(text.into()),
                            ..Default::default()
                        },
                        None,
                        now,
                    )
                    .unwrap();
                k
            };
        let py_example = format!(
            "Mixed 中文 & Python:\n```python\ndef process(items):\n    for x in items:\n        emit(x)\n{}\n```",
            (0..40)
                .map(|i| format!("    step_{i}()"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let now = app.state.portal_projection_driver.now_wall_us();
        let k1 = attach_pub(
            "agent-alpha",
            "p1",
            "SameProject",
            "Build pipeline",
            &py_example,
            now,
        );
        let k2 = attach_pub(
            "agent-beta",
            "p2",
            "SameProject",
            "Release 日本語",
            "Second session",
            now + 100,
        );
        app.drain_portal_projection();
        app.sync_portal_tile_owners();
        let t1 = app
            .state
            .portal_projection_driver
            .active_conversation()
            .unwrap();
        let focus_composer = |a: &mut WinitApp, tile_id: SceneId| {
            let shared = a.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            let cnode = scene.overlay.tile_composer_nodes[&tile_id];
            a.state.input_processor.recover_composer_focus(
                &mut a.state.focus_manager,
                &mut scene,
                tab_id,
                tile_id,
                cnode,
            );
        };
        let key_tap = |a: &mut WinitApp, key_code: &str, key: &str, mods: KeyboardModifiers| {
            a.dispatch_key_down_event_inner(&test_key_down(key_code, key, mods), Some(tab_id));
            a.dispatch_key_up_event_inner(
                &tze_hud_input::keyboard::RawKeyUpEvent {
                    key_code: key_code.into(),
                    key: key.into(),
                    modifiers: mods,
                    timestamp_mono_us: tze_hud_scene::MonoUs(10),
                },
                Some(tab_id),
            );
        };
        let type_char = |a: &mut WinitApp, ch: &str| {
            a.dispatch_character_event_inner(
                &tze_hud_input::keyboard::RawCharacterEvent {
                    character: ch.into(),
                    timestamp_mono_us: tze_hud_scene::MonoUs(11),
                },
                Some(tab_id),
            );
        };

        // Focus Tab 1 composer and start a draft.
        focus_composer(&mut app, t1);
        app.state
            .input_processor
            .route_character_to_composer("draft-one");

        // IME composition active: Ctrl+K, Ctrl+Shift+Q, and Alt+I must do nothing.
        app.state.composer_preedit = Some(tze_hud_compositor::ComposerPreedit {
            text: "にほん".into(),
            cursor: Some((3, 3)),
        });
        key_tap(&mut app, "KeyK", "k", ctrl);
        assert!(!app.state.portal_projection_driver.drawer_picker_open());
        key_tap(&mut app, "KeyQ", "Q", ctrl_shift);
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "draft-one"
        );
        app.state.composer_preedit = None;

        // Ctrl+K opens searchable picker; stray 'k' while KeyK is held is ignored;
        // IME commit / typed query filters without touching Tab 1's draft.
        app.dispatch_key_down_event_inner(&test_key_down("KeyK", "k", ctrl), Some(tab_id));
        assert!(app.state.portal_projection_driver.drawer_picker_open());
        type_char(&mut app, "k");
        app.dispatch_key_up_event_inner(
            &tze_hud_input::keyboard::RawKeyUpEvent {
                key_code: "KeyK".into(),
                key: "k".into(),
                modifiers: ctrl,
                timestamp_mono_us: tze_hud_scene::MonoUs(12),
            },
            Some(tab_id),
        );
        // Typing CJK filter selects Tab 2 ("Release 日本語"), Escape closes picker keeping Tab 1 + draft + no OS focus return.
        type_char(&mut app, "日本語");
        key_tap(&mut app, "Escape", "Escape", KeyboardModifiers::NONE);
        assert!(!app.state.portal_projection_driver.drawer_picker_open());
        assert!(app.state.answer_keyboard.return_key.is_none());
        assert_eq!(
            app.state.portal_projection_driver.active_conversation(),
            Some(t1)
        );
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "draft-one"
        );

        // Open picker again, type multi-word query using Space KeyDown (no synthetic
        // Character event for Space, matching winit 0.30), and Enter switches to Tab 2.
        key_tap(&mut app, "KeyK", "k", ctrl);
        type_char(&mut app, "Release");
        key_tap(&mut app, "Space", " ", KeyboardModifiers::NONE);
        type_char(&mut app, "日本語");
        key_tap(&mut app, "Enter", "Enter", KeyboardModifiers::NONE);
        let t2 = app
            .state
            .portal_projection_driver
            .active_conversation()
            .unwrap();
        assert_ne!(t2, t1);
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            ""
        );

        // IME preedit persists when picker opens without an active composer (e.g. clicking chevron).
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            app.state.input_processor.clear_keyboard_focus(
                &mut app.state.focus_manager,
                &mut scene,
                tab_id,
            );
            let outcome = WinitApp::apply_drawer_action_in_scene(
                &mut app.state.portal_projection_driver,
                &mut app.state.input_processor,
                &mut app.state.focus_manager,
                &mut scene,
                tab_id,
                crate::portal::DrawerAction::TogglePicker,
                (false, None),
            );
            assert!(outcome.take_text_focus);
        }
        assert!(app.state.portal_projection_driver.drawer_picker_open());
        assert!(!app.state.input_processor.is_composer_active());
        app.set_composer_preedit("けんさく".into(), Some((4, 4)));
        assert!(app.state.composer_preedit.is_some());
        // Escape during active IME composition must not dismiss the picker.
        key_tap(&mut app, "Escape", "Escape", KeyboardModifiers::NONE);
        assert!(app.state.portal_projection_driver.drawer_picker_open());
        app.set_composer_preedit(String::new(), None);
        // Wheel over open picker must not scroll the hidden transcript underneath.
        let before_t2_follow = {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            let b = scene.tiles[&t2].bounds;
            app.state.cursor_x = b.x + b.width * 0.5;
            app.state.cursor_y = b.y + b.height * 0.5;
            scene.overlay.tile_follow_tail_at_tail.get(&t2).copied()
        };
        app.enqueue_scroll_event(0.0, -3.0, tze_hud_input::WheelStep::Lines);
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            assert_eq!(scene.tile_scroll_offset_local(t2), (0.0, 0.0));
            assert_eq!(
                scene.overlay.tile_follow_tail_at_tail.get(&t2).copied(),
                before_t2_follow
            );
        }
        // Switch back to Tab 1 via Home + Enter -> original draft intact!
        key_tap(&mut app, "Home", "Home", KeyboardModifiers::NONE);
        key_tap(&mut app, "Enter", "Enter", KeyboardModifiers::NONE);
        assert_eq!(
            app.state.portal_projection_driver.active_conversation(),
            Some(t1)
        );
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "draft-one"
        );

        // Ctrl+Shift+Q quotes original Python + CJK Markdown into Tab 1 draft locally,
        // preserving 4/8 spaces, keeping Tab 2 untouched, and sending zero MCP inputs.
        key_tap(&mut app, "KeyQ", "Q", ctrl_shift);
        let draft_after_quote = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .unwrap()
            .0;
        assert!(draft_after_quote.starts_with("draft-one\n> Mixed 中文 & Python:\n"));
        assert!(draft_after_quote.contains(">     for x in items:\n>         emit(x)\n"));
        assert!(draft_after_quote.contains(">     step_39()"));
        assert!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&k1)
                .unwrap()
                .inputs
                .is_empty()
        );
        assert!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&k2)
                .unwrap()
                .inputs
                .is_empty()
        );

        // Stress case: submit a long viewer turn, start a second draft, backscroll,
        // open expanded preview for both speakers, Escape restores exact scroll + follow_tail + composer focus + draft.
        let _ = app.state.portal_projection_driver.submit_reply_for_tile(
            t1,
            "Owner 40-line follow-up\nline2".into(),
            now + 400,
        );
        app.drain_portal_projection();
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            app.state.input_processor.restore_tile_scroll_state(
                t1,
                (0.0, 420.0),
                Some(false),
                &mut scene,
            );
            app.state
                .portal_projection_driver
                .sync_scroll_context(&mut scene);
        }
        let publish_transcript_layout = |a: &mut WinitApp, tile_id: SceneId, height: f32| {
            let shared = a.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            crate::portal::tests::measured_panes(&mut scene, tile_id, height, 100.0);
            a.state
                .input_processor
                .reconcile_portal_document_layouts(&mut scene);
        };
        for speaker in [
            tze_hud_portal::hub::OutputKind::Viewer,
            tze_hud_portal::hub::OutputKind::Assistant,
        ] {
            {
                let shared = app.state.shared_state.try_lock().unwrap();
                let mut scene = shared.scene.try_lock().unwrap();
                let outcome = WinitApp::apply_drawer_action_in_scene(
                    &mut app.state.portal_projection_driver,
                    &mut app.state.input_processor,
                    &mut app.state.focus_manager,
                    &mut scene,
                    tab_id,
                    crate::portal::DrawerAction::OpenPreview(speaker),
                    (false, None),
                );
                assert!(outcome.take_text_focus);
            }
            assert!(app.state.portal_projection_driver.drawer_preview_open());
            assert!(!app.state.input_processor.is_composer_active());
            // Simulate compositor publishing the preview layout before Escape.
            publish_transcript_layout(&mut app, t1, 120.0);
            key_tap(&mut app, "Escape", "Escape", KeyboardModifiers::NONE);
            assert!(!app.state.portal_projection_driver.drawer_preview_open());
            assert!(app.state.answer_keyboard.return_key.is_none());
            assert!(app.state.input_processor.is_composer_active());
            // Next frame publishes the restored full transcript layout: reconcile MUST keep 420.0.
            publish_transcript_layout(&mut app, t1, 2400.0);
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            assert_eq!(scene.tile_scroll_offset_local(t1), (0.0, 420.0));
            assert_eq!(
                scene.overlay.tile_follow_tail_at_tail.get(&t1),
                Some(&false)
            );
            assert_eq!(
                app.state
                    .input_processor
                    .composer_draft_snapshot()
                    .unwrap()
                    .0,
                draft_after_quote
            );
        }

        // Ctrl+Shift+Q while viewing an expanded You preview quotes You (not Assistant).
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            let _ = WinitApp::apply_drawer_action_in_scene(
                &mut app.state.portal_projection_driver,
                &mut app.state.input_processor,
                &mut app.state.focus_manager,
                &mut scene,
                tab_id,
                crate::portal::DrawerAction::OpenPreview(tze_hud_portal::hub::OutputKind::Viewer),
                (false, None),
            );
        }
        key_tap(&mut app, "KeyQ", "Q", ctrl_shift);
        assert!(!app.state.portal_projection_driver.drawer_preview_open());
        let after_viewer_quote = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .unwrap()
            .0;
        assert!(after_viewer_quote.contains("> Owner 40-line follow-up\n> line2"));

        // Ctrl+Shift+Q with an active OUTPUT selection quotes the selection, clears it,
        // and lets immediate Space typing go to the composer rather than scrolling OUTPUT.
        publish_transcript_layout(&mut app, t1, 2400.0);
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            assert!(app.state.input_processor.output_select_all(t1, &mut scene));
            assert!(app.state.input_processor.output_reading.selection.is_some());
        }
        key_tap(&mut app, "KeyQ", "Q", ctrl_shift);
        assert!(app.state.input_processor.output_reading.selection.is_none());
        let before_space = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .unwrap()
            .0;
        key_tap(&mut app, "Space", " ", KeyboardModifiers::NONE);
        let after_space = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .unwrap()
            .0;
        assert_eq!(after_space, format!("{before_space} "));

        // Alt+I closes an open expanded preview and restores scroll + focuses composer.
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let mut scene = shared.scene.try_lock().unwrap();
            let _ = WinitApp::apply_drawer_action_in_scene(
                &mut app.state.portal_projection_driver,
                &mut app.state.input_processor,
                &mut app.state.focus_manager,
                &mut scene,
                tab_id,
                crate::portal::DrawerAction::OpenPreview(
                    tze_hud_portal::hub::OutputKind::Assistant,
                ),
                (false, None),
            );
        }
        assert!(app.state.portal_projection_driver.drawer_preview_open());
        key_tap(&mut app, "KeyI", "i", alt);
        assert!(!app.state.portal_projection_driver.drawer_preview_open());
        assert!(app.state.input_processor.is_composer_active());
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            assert_eq!(scene.tile_scroll_offset_local(t1), (0.0, 420.0));
        }
        assert!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&k2)
                .unwrap()
                .inputs
                .is_empty()
        );
    }
}
