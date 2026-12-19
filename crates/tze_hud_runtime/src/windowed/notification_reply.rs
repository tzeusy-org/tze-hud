//! Local editing for one focused notification. Collapsed drafts stay with
//! their exact publications and never enter the publisher's input queue.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use tze_hud_compositor::{NotificationReplyLayoutSnapshot, NotificationReplyVisualLayoutHandle};
use tze_hud_input::{
    PointerEvent, PointerEventKind, WheelStep,
    composer_draft::{ComposerDraft, ComposerInputBoxGeometry, ComposerVisualLayout, EditOutcome},
    keyboard::{RawCharacterEvent, RawKeyDownEvent},
};
use tze_hud_scene::{
    HitResult, Rect, SceneId, ZoneHitRegion, ZoneInteractionKind,
    graph::{SceneGraph, overlay::NotificationReplyView},
    types::{NOTIFICATION_REPLY_LINE_BREAKS, NOTIFICATION_REPLY_MAX_BYTES},
};
use winit::window::WindowId;

const EDGE_DRAG_SCROLL_INTERVAL: Duration = Duration::from_millis(60);

#[derive(Default)]
pub(super) struct NotificationReplyState {
    pub(super) active: Option<ZoneHitRegion>,
    keydowns: HashMap<String, u64>,
    keyboard_visit: u64,
    pub(super) ignore_character_at: Option<tze_hud_scene::MonoUs>,
    pub(super) composing: bool,
    preedit: Option<(String, Option<(usize, usize)>)>,
    pub(super) pointer_drag_anchor: Option<usize>,
    last_edge_scroll_at: Option<Instant>,
    wheel_px_accum: f32,
    blur_pending: bool,
    refresh_view: bool,
    nested_focus: bool,
    ime_anchor: Option<(WindowId, Rect)>,
    pub(super) ime_focused_window: Option<WindowId>,
    ime_preedits: HashMap<WindowId, ImePreedit>,
    #[cfg(test)]
    pub(super) test_ime_window: Option<WindowId>,
    drafts: HashMap<SceneId, ReplyDraft>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImeOwner {
    OutsideReply,
    Reply(SceneId),
    Abandoned,
}

struct ImePreedit {
    owner: ImeOwner,
    has_text: bool,
}

struct ReplyDraft {
    draft: ComposerDraft,
    hit_limit: bool,
    scroll_row: usize,
    goal_x: Option<f32>,
}

enum ReplyKey {
    Edit,
    Submit,
    Collapse,
}

impl Default for ReplyDraft {
    fn default() -> Self {
        Self {
            draft: ComposerDraft::new(NOTIFICATION_REPLY_MAX_BYTES),
            hit_limit: false,
            scroll_row: 0,
            goal_x: None,
        }
    }
}

impl NotificationReplyState {
    fn activate(&mut self, region: ZoneHitRegion) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.publication_id == region.publication_id)
            && !self.blur_pending
        {
            self.active = Some(region);
            return;
        }
        self.abandon_ime_preedit();
        self.keyboard_visit = self.keyboard_visit.wrapping_add(1);
        self.drafts.entry(region.publication_id).or_insert_with(|| {
            let cap = if matches!(region.kind, ZoneInteractionKind::DockReply { .. }) {
                tze_hud_scene::dock::INSTRUCTION_BYTES
            } else {
                NOTIFICATION_REPLY_MAX_BYTES
            };
            ReplyDraft {
                draft: ComposerDraft::new(cap),
                ..Default::default()
            }
        });
        self.active = Some(region);
        self.blur_pending = false;
        self.composing = false;
        self.preedit = None;
        self.clear_pointer_drag();
        self.wheel_px_accum = 0.0;
        self.refresh_view = true;
        self.ime_anchor = None;
    }

    pub(super) fn clear_pointer_drag(&mut self) {
        self.pointer_drag_anchor = None;
        self.last_edge_scroll_at = None;
    }

    fn deactivate(&mut self) {
        self.abandon_ime_preedit();
        self.active = None;
        self.composing = false;
        self.preedit = None;
        self.clear_pointer_drag();
        self.wheel_px_accum = 0.0;
        self.ime_anchor = None;
    }

    pub(super) fn suppress_held_key(
        &mut self,
        identity: &str,
        repeat: bool,
        can_edit_reply: bool,
    ) -> bool {
        if !repeat {
            // The original release may have occurred in a different app.
            self.release_key(identity);
            return false;
        }
        self.keydowns.get(identity).is_some_and(|visit| {
            !can_edit_reply || self.active.is_none() || *visit != self.keyboard_visit
        })
    }

    pub(super) fn release_key(&mut self, identity: &str) -> bool {
        self.keydowns.remove(identity).is_some()
    }

    fn retain_key(&mut self, raw: &RawKeyDownEvent) {
        let identity = super::keyboard::keyboard_key_identity(&raw.key_code, &raw.key);
        self.keydowns.insert(identity, self.keyboard_visit);
    }

    fn ime_owner(&self) -> ImeOwner {
        self.active
            .as_ref()
            .filter(|_| !self.blur_pending)
            .map_or(ImeOwner::OutsideReply, |region| {
                ImeOwner::Reply(region.publication_id)
            })
    }

    pub(super) fn abandon_ime_preedit(&mut self) {
        let owner = self.ime_owner();
        for preedit in self.ime_preedits.values_mut() {
            if preedit.owner == owner {
                preedit.owner = ImeOwner::Abandoned;
            }
        }
    }

    pub(super) fn abandon_window_ime_preedit(&mut self, window: WindowId) {
        if let Some(preedit) = self.ime_preedits.get_mut(&window) {
            preedit.owner = ImeOwner::Abandoned;
        }
    }

    /// An empty preedit precedes a commit. Keep its owner until that commit,
    /// disable, or the start of another composition.
    pub(super) fn update_ime_preedit(&mut self, window: WindowId, has_text: bool) -> bool {
        let owner = self.ime_owner();
        if has_text
            && self
                .ime_preedits
                .get(&window)
                .is_none_or(|preedit| !preedit.has_text)
        {
            self.ime_preedits
                .insert(window, ImePreedit { owner, has_text });
        }
        self.ime_preedits.get_mut(&window).is_none_or(|preedit| {
            preedit.has_text = has_text;
            preedit.owner == owner
        })
    }

    pub(super) fn receive_ime_commit(&mut self, window: WindowId) -> bool {
        let owner = self.ime_owner();
        self.ime_preedits
            .remove(&window)
            .is_none_or(|preedit| preedit.owner == owner)
    }

    pub(super) fn reset_window_ime_preedit(&mut self, window: WindowId) {
        self.ime_preedits.remove(&window);
    }

    #[cfg(test)]
    pub(super) fn replace_test_ime_anchor(&mut self, area: Option<Rect>) -> Option<Rect> {
        let anchor = area.map(|area| (WindowId::dummy(), area));
        std::mem::replace(&mut self.ime_anchor, anchor).map(|(_, area)| area)
    }

    fn prune(&mut self, scene: &SceneGraph) {
        self.drafts.retain(|id, _| {
            scene
                .overlay
                .dock_reply
                .as_ref()
                .is_some_and(|draft| draft.publication_id == *id)
                || scene.dock_reply_turn_live(*id)
                || !scene.overlay.notification_choices.contains_key(id)
                    && scene
                        .zone_registry
                        .active_publishes
                        .values()
                        .flatten()
                        .any(|record| record.publication_id == *id)
        });
    }

    fn snapshot(
        &self,
        handle: &NotificationReplyVisualLayoutHandle,
    ) -> Option<NotificationReplyLayoutSnapshot> {
        let pub_id = self.active.as_ref()?.publication_id;
        handle
            .lock()
            .ok()?
            .as_ref()
            .filter(|s| s.publication_id == pub_id)
            .cloned()
    }

    pub(super) fn route_pointer(
        &mut self,
        scene: &mut SceneGraph,
        layout_handle: &NotificationReplyVisualLayoutHandle,
        safe_mode: bool,
        event: &PointerEvent,
        hit: &HitResult,
        shift: bool,
    ) -> Option<(f32, f32)> {
        if event.kind == PointerEventKind::Up {
            self.clear_pointer_drag();
            return None;
        }
        let is_down = event.kind == PointerEventKind::Down && is_reply_field(hit);
        let is_drag = event.kind == PointerEventKind::Move && self.pointer_drag_anchor.is_some();
        if !is_down && !is_drag {
            return None;
        }
        if safe_mode {
            self.clear_pointer_drag();
            return None;
        }
        let snap = self.snapshot(layout_handle);
        if is_down {
            self.abandon_ime_preedit();
            self.preedit = None;
            self.composing = false;
            scene.set_notification_reply_preedit(None);
        }
        let now = event.timestamp.unwrap_or_else(Instant::now);
        let can_step = self
            .last_edge_scroll_at
            .is_none_or(|t| now.saturating_duration_since(t) >= EDGE_DRAG_SCROLL_INTERVAL);
        let drag_anchor = self.pointer_drag_anchor;
        let (target, editor) = self.editor(false)?;
        if is_down {
            editor.goal_x = None;
        }
        let Some(snap) = snap.filter(|s| s.raw_layout.text_len == editor.draft.text().len()) else {
            return is_down.then_some((event.x, event.y));
        };
        let mut scroll = current_scroll_row(scene, &snap, editor.scroll_row);
        let step = if is_drag && can_step && event.y < snap.field.y && scroll > 0 {
            -1
        } else if is_drag
            && can_step
            && event.y > snap.field.y + snap.field.height
            && scroll < max_scroll_row(&snap)
        {
            1
        } else {
            0
        };
        if step != 0 {
            scroll = (scroll as isize + step) as usize;
            scene.set_notification_reply_scroll_row(Some(scroll));
        }
        editor.scroll_row = scroll;
        let byte = floor_char_boundary(
            editor.draft.text(),
            byte_at_reply_point(&snap, scroll, event.x, event.y),
        );
        let anchor = if is_down {
            if shift {
                editor.draft.selection_anchor()
            } else {
                byte
            }
        } else {
            drag_anchor?
        };
        editor.draft.set_pointer_selection(anchor, byte);
        scene.set_notification_reply_view(Some(editor.view(target)));
        if is_down {
            self.pointer_drag_anchor = Some(anchor);
            self.last_edge_scroll_at = None;
        } else if step != 0 {
            self.last_edge_scroll_at = Some(now);
        }
        is_down.then_some((event.x, event.y))
    }

    pub(super) fn handle_wheel(
        &mut self,
        scene: &mut SceneGraph,
        layout_handle: &NotificationReplyVisualLayoutHandle,
        safe_mode: bool,
        delta_y: f32,
        step: WheelStep,
    ) {
        if safe_mode || !delta_y.is_finite() {
            return;
        }
        let Some(snap) = self.snapshot(layout_handle) else {
            return;
        };
        let max_first = max_scroll_row(&snap);
        if max_first == 0 {
            self.wheel_px_accum = 0.0;
            return;
        }
        let steps = match step {
            WheelStep::Lines => match delta_y.round() as isize {
                0 if delta_y != 0.0 => delta_y.signum() as isize,
                r => r,
            },
            WheelStep::Pages => (delta_y * snap.visible_rows.max(1) as f32).round() as isize,
            WheelStep::Pixels => {
                self.wheel_px_accum += delta_y;
                let lh = snap.line_height.max(1.0);
                let s = (self.wheel_px_accum / lh).trunc() as isize;
                self.wheel_px_accum -= s as f32 * lh;
                s
            }
        };
        let Some((_, editor)) = self.editor(false) else {
            return;
        };
        let next = (current_scroll_row(scene, &snap, editor.scroll_row) as isize + steps)
            .clamp(0, max_first as isize) as usize;
        editor.scroll_row = next;
        if (next == 0 && self.wheel_px_accum < 0.0)
            || (next == max_first && self.wheel_px_accum > 0.0)
        {
            self.wheel_px_accum = 0.0;
        }
        scene.set_notification_reply_scroll_row(Some(next));
    }

    fn editor(&mut self, suspended: bool) -> Option<(&ZoneHitRegion, &mut ReplyDraft)> {
        let region = self.active.as_ref()?;
        let editor = self.drafts.get_mut(&region.publication_id)?;
        editor.draft.set_suspended(suspended);
        Some((region, editor))
    }
}

impl super::WinitApp {
    pub(super) fn open_notification_reply(&mut self, region: ZoneHitRegion) {
        let (x, y) = (
            region.bounds.x + region.bounds.width * 0.5,
            region.bounds.y + region.bounds.height * 0.5,
        );
        if self.state.notification_reply.active.is_none() {
            self.release_composer_preedit_for_notification();
            self.state.notification_reply.nested_focus = self
                .state
                .answer_keyboard
                .focus
                .map_or_else(super::native::hud_owns_foreground, |focus| focus.nested);
        }
        self.state.notification_reply.activate(region);
        self.sync_notification_reply();
        if self.state.notification_reply.active.is_some() {
            self.focus_native_window_at(x, y);
        }
    }

    pub(super) fn blur_notification_reply(&mut self) -> bool {
        if self.state.notification_reply.active.is_some() {
            self.state.notification_reply.abandon_ime_preedit();
            self.state.notification_reply.clear_pointer_drag();
            self.state.notification_reply.blur_pending = true;
            self.state.answer_keyboard.focus = None;
            self.state.answer_keyboard.invalidate_visit();
            self.sync_notification_reply();
        }
        !self.state.notification_reply.blur_pending
    }

    pub(super) fn sync_notification_reply(&mut self) {
        use super::lifecycle::{INTERACTION_LOCK_BUDGET, spin_acquire};
        let reply = &mut self.state.notification_reply;
        if reply.active.is_none() && reply.drafts.is_empty() {
            return;
        }
        let (restore, waits, caret, rejected) = {
            let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            else {
                self.schedule_shared_scene_availability_wake();
                return;
            };
            let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET) else {
                self.schedule_shared_scene_availability_wake();
                return;
            };
            let dock = reply
                .active
                .as_ref()
                .filter(|target| matches!(target.kind, ZoneInteractionKind::DockReply { .. }));
            let dock_active = dock.is_some();
            if let Some(target) = dock
                && reply.refresh_view
                && !reply.blur_pending
            {
                scene.set_notification_reply_view(None);
                if let Some(draft) = reply.drafts.get(&target.publication_id) {
                    draft.show(target, &mut scene);
                }
            } else if !dock_active && scene.overlay.dock_reply.take().is_some() {
                scene.version += 1;
            }
            if reply.blur_pending {
                if scene.overlay.dock_reply.take().is_some() {
                    scene.version += 1;
                }
                reply.blur_pending = false;
                reply.deactivate();
                scene.set_notification_reply_view(None);
                scene.focus_notification(None);
            }
            let rejected = dock_active
                && reply.active.as_ref().is_some_and(|target| {
                    !scene.widgets_shown()
                        || scene.dock_reply_target(&target.publisher_namespace)
                            != Ok(target.publication_id)
                        || !scene.dock_roster_view().is_some_and(|roster| {
                            roster
                                .rows
                                .iter()
                                .any(|row| row.drawn && row.namespace == target.publisher_namespace)
                        })
                })
                && scene.overlay.dock_reply.take().is_some();
            if rejected {
                scene.version += 1;
            }
            reply.prune(&scene);
            let stale = reply.active.as_ref().is_some_and(|target| {
                (if dock_active {
                    &scene.overlay.dock_reply
                } else {
                    &scene.overlay.notification_reply
                })
                .as_ref()
                .is_none_or(|view| view.publication_id != target.publication_id)
            });
            if stale {
                reply.deactivate();
                self.state.answer_keyboard.focus = None;
            }
            let suspended = self
                .state
                .safe_mode_atomic
                .load(std::sync::atomic::Ordering::Acquire);
            if suspended {
                reply.abandon_ime_preedit();
                reply.composing = false;
                reply.preedit = None;
                reply.clear_pointer_drag();
                scene.set_notification_reply_preedit(None);
            }
            let refresh = std::mem::take(&mut reply.refresh_view);
            if let Some((region, editor)) = reply.editor(suspended)
                && refresh
                && !dock_active
            {
                scene.set_notification_reply_view(Some(editor.view(region)));
                scene.set_notification_reply_scroll_row(None);
                scene.set_notification_reply_preedit(reply.preedit.clone());
            } else if reply.active.is_some()
                && scene.overlay.notification_reply_preedit != reply.preedit
            {
                scene.set_notification_reply_preedit(reply.preedit.clone());
            }
            let caret = reply.active.as_ref().and_then(|target| {
                scene
                    .overlay
                    .notification_geometry
                    .iter()
                    .find(|card| card.publication_id == target.publication_id)
                    .and_then(|card| card.reply_caret)
            });
            (
                stale && !reply.nested_focus,
                scene.take_notification_wait_notifiers(),
                caret,
                rejected,
            )
        };
        if rejected {
            self.state.system_card.show_if_idle(super::toast_now(
                "Instruction not sent. Session unavailable.".into(),
            ));
        }
        for wake in waits {
            wake.notify();
        }
        if restore {
            super::native::restore_foreground();
        }
        self.sync_notification_reply_ime(caret);
    }

    fn sync_notification_reply_ime(&mut self, caret: Option<Rect>) {
        let Some(caret) = caret else {
            self.state.notification_reply.ime_anchor = None;
            return;
        };
        let secondary = self.display_window_at(caret.x, caret.y);
        let window = secondary
            .and_then(|index| self.state.secondaries.get(index))
            .map(|display| &display.window)
            .or(self.state.window.as_ref());
        let Some(window) = window else { return };
        let (x, y) = self.cursor_to_scene(secondary, (0.0, 0.0));
        let local = reply_ime_area(caret, (x, y));
        let anchor = (window.id(), local);
        if self.state.notification_reply.ime_anchor == Some(anchor) {
            return;
        }
        window.set_ime_cursor_area(
            winit::dpi::PhysicalPosition::new(local.x, local.y),
            winit::dpi::PhysicalSize::new(local.width, local.height),
        );
        self.state.notification_reply.ime_anchor = Some(anchor);
    }

    pub(super) fn reply_safe_mode(&self) -> bool {
        self.state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn active_reply_snapshot(&self) -> Option<NotificationReplyLayoutSnapshot> {
        self.state
            .notification_reply
            .snapshot(&self.state.notification_reply_visual_layout)
    }

    pub(super) fn notification_reply_text_cursor(&self, hit: &HitResult) -> bool {
        !self.reply_safe_mode()
            && (self.state.notification_reply.pointer_drag_anchor.is_some() || is_reply_field(hit))
    }

    pub(super) fn set_notification_reply_preedit(
        &mut self,
        preedit: Option<(String, Option<(usize, usize)>)>,
    ) {
        use super::lifecycle::{INTERACTION_LOCK_BUDGET, spin_acquire};
        if self.state.notification_reply.preedit == preedit {
            return;
        }
        self.state.notification_reply.preedit = preedit.clone();
        if let Some(state) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            && let Some(mut scene) = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET)
        {
            scene.set_notification_reply_preedit(preedit);
        } else {
            self.state.notification_reply.refresh_view = true;
            self.schedule_shared_scene_availability_wake();
        }
    }

    pub(super) fn route_notification_reply_key(
        &mut self,
        raw: &RawKeyDownEvent,
    ) -> Result<bool, ()> {
        use super::lifecycle::{INTERACTION_LOCK_BUDGET, spin_acquire};
        if self.state.notification_reply.blur_pending || self.state.notification_reply.composing {
            self.state.notification_reply.retain_key(raw);
            return Ok(true);
        }
        let suspended = self.reply_safe_mode();
        let snap = self.active_reply_snapshot();
        let reply = &mut self.state.notification_reply;
        let Some((target, editor)) = reply.editor(suspended) else {
            return Ok(false);
        };
        let (exit, wake, wait_wakes) = {
            let state = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET).ok_or(())?;
            let mut scene = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET).ok_or(())?;
            let mut wake = None;
            let mut exit = false;
            if !suspended {
                let dock = matches!(target.kind, ZoneInteractionKind::DockReply { .. });
                match editor.key(raw, snap.as_ref()) {
                    ReplyKey::Edit => {
                        editor.show(target, &mut scene);
                        if !dock {
                            sync_scroll_after_edit(editor, snap.as_ref(), &mut scene);
                        }
                    }
                    ReplyKey::Collapse => {
                        if dock {
                            scene.overlay.dock_reply = None;
                            scene.version += 1;
                        }
                        scene.set_notification_reply_view(None);
                        exit = true;
                    }
                    ReplyKey::Submit if dock => {
                        let id = target.publication_id;
                        wake = scene.send_dock_reply(&target.publisher_namespace, id);
                        if wake.is_some() {
                            reply.drafts.remove(&id);
                            exit = true;
                        }
                    }
                    ReplyKey::Submit => {
                        let region = scene
                            .overlay
                            .zone_hit_regions
                            .iter()
                            .find(|live| {
                                live.interaction_id == target.interaction_id
                                    && live.publication_id == target.publication_id
                                    && live.publisher_namespace == target.publisher_namespace
                            })
                            .cloned();
                        if let Some(region) = region {
                            let exit_ms = super::lifecycle::notification_exit_ms(
                                &scene,
                                &region.zone_name,
                                &self.state.global_tokens,
                            );
                            wake = scene.submit_notification_reply(
                                &region,
                                editor.text().to_owned(),
                                exit_ms,
                            );
                            if wake.is_some() {
                                reply.drafts.remove(&region.publication_id);
                                exit = true;
                            }
                        }
                    }
                }
            }
            if exit {
                scene.focus_notification(None);
            }
            (exit, wake, scene.take_notification_wait_notifiers())
        };
        reply.retain_key(raw);
        if exit {
            reply.deactivate();
            self.state.answer_keyboard.focus = None;
            self.state.answer_keyboard.invalidate_visit();
            if wake.is_some() || !reply.nested_focus {
                self.return_focus_after_key(raw);
            }
        }
        if let Some(wake) = wake {
            wake.notify();
        }
        for wake in wait_wakes {
            wake.notify();
        }
        Ok(true)
    }

    pub(super) fn route_notification_reply_text(
        &mut self,
        raw: &RawCharacterEvent,
    ) -> Result<bool, ()> {
        use super::lifecycle::{INTERACTION_LOCK_BUDGET, spin_acquire};
        if self.state.notification_reply.blur_pending || self.state.notification_reply.composing {
            return Ok(true);
        }
        if self.state.notification_reply.ignore_character_at == Some(raw.timestamp_mono_us) {
            self.state.notification_reply.ignore_character_at = None;
            return Ok(true);
        }
        let suspended = self.reply_safe_mode();
        let reply = &mut self.state.notification_reply;
        let Some((target, editor)) = reply.editor(suspended) else {
            return Ok(false);
        };
        if suspended {
            return Ok(true);
        }
        let waits = {
            let state = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET).ok_or(())?;
            let mut scene = spin_acquire(&state.scene, INTERACTION_LOCK_BUDGET).ok_or(())?;
            if matches!(target.kind, ZoneInteractionKind::DockReply { .. }) {
                let selection = editor.draft.selection();
                let kept = editor.text().len() - (selection.end - selection.start);
                if raw.character.contains(NOTIFICATION_REPLY_LINE_BREAKS)
                    || raw.character.chars().any(char::is_control)
                    || raw.character.len() > editor.draft.cap() - kept
                {
                    drop(scene);
                    drop(state);
                    self.state.system_card.show_if_idle(super::toast_now(
                        "Enter one line up to 512 UTF-8 bytes.".into(),
                    ));
                    return Ok(true);
                }
            }
            editor.insert(&raw.character);
            editor.show(target, &mut scene);
            scene.set_notification_reply_scroll_row(None);
            scene.take_notification_wait_notifiers()
        };
        for wake in waits {
            wake.notify();
        }
        Ok(true)
    }
}

fn is_reply_field(hit: &HitResult) -> bool {
    matches!(
        hit,
        HitResult::ZoneInteraction {
            kind: ZoneInteractionKind::ReplyField,
            ..
        }
    )
}

fn max_scroll_row(snap: &NotificationReplyLayoutSnapshot) -> usize {
    snap.raw_layout
        .lines
        .len()
        .max(1)
        .saturating_sub(snap.visible_rows.max(1))
}

fn current_scroll_row(
    scene: &SceneGraph,
    snap: &NotificationReplyLayoutSnapshot,
    fallback: usize,
) -> usize {
    let from_box = snap
        .raw_layout
        .input_box
        .map_or(fallback, |b| b.first_visible_row);
    scene
        .overlay
        .notification_reply_scroll_row
        .unwrap_or(from_box)
        .min(max_scroll_row(snap))
}

fn byte_at_reply_point(
    snap: &NotificationReplyLayoutSnapshot,
    row: usize,
    px: f32,
    py: f32,
) -> usize {
    let mut layout = snap.raw_layout.clone();
    layout.input_box = Some(ComposerInputBoxGeometry {
        box_top: 0.0,
        box_height: snap.field.height,
        row0_top: snap.content_inset_px - row as f32 * snap.line_height,
        line_height: snap.line_height,
        first_visible_row: row,
        visible_rows: snap.visible_rows,
    });
    layout.byte_at_point(
        px - snap.field.x - snap.content_inset_px,
        py - snap.field.y,
        snap.field.height,
    )
}

fn floor_char_boundary(text: &str, mut byte: usize) -> usize {
    byte = byte.min(text.len());
    while byte > 0 && !text.is_char_boundary(byte) {
        byte -= 1;
    }
    byte
}

fn visual_row_end_byte(text: &str, visual: &ComposerVisualLayout, row: usize) -> usize {
    if row + 1 >= visual.lines.len() {
        return text.len();
    }
    let start = floor_char_boundary(text, visual.lines[row].start_byte);
    let end = floor_char_boundary(text, visual.lines[row].end_byte);
    if end > start {
        text[..end]
            .char_indices()
            .next_back()
            .map_or(start, |(i, _)| i)
    } else {
        start
    }
}

fn sync_scroll_after_edit(
    editor: &mut ReplyDraft,
    snap: Option<&NotificationReplyLayoutSnapshot>,
    scene: &mut SceneGraph,
) {
    let Some(snap) = snap.filter(|s| s.raw_layout.text_len == editor.draft.text().len()) else {
        scene.set_notification_reply_scroll_row(None);
        return;
    };
    let visible = snap.visible_rows.max(1);
    let caret_row = snap.raw_layout.line_of(editor.draft.cursor()).unwrap_or(0);
    let mut row = current_scroll_row(scene, snap, editor.scroll_row);
    if caret_row < row {
        row = caret_row;
    } else if caret_row >= row + visible {
        row = caret_row + 1 - visible;
    }
    editor.scroll_row = row;
    scene.set_notification_reply_scroll_row(Some(row));
}

/// Translate the rendered caret from scene space to its owning window.
pub(super) fn reply_ime_area(caret: Rect, origin: (f32, f32)) -> Rect {
    Rect::new(
        caret.x - origin.0,
        caret.y - origin.1,
        caret.width,
        caret.height,
    )
}

impl ReplyDraft {
    fn show(&self, region: &ZoneHitRegion, scene: &mut SceneGraph) {
        if matches!(region.kind, ZoneInteractionKind::DockReply { .. }) {
            let view = self.view(region);
            if scene.overlay.dock_reply.as_ref() != Some(&view) {
                scene.overlay.dock_reply = Some(view);
                scene.version += 1;
            }
        } else {
            scene.set_notification_reply_view(Some(self.view(region)));
        }
    }

    fn view(&self, region: &ZoneHitRegion) -> NotificationReplyView {
        let index = match region.kind {
            ZoneInteractionKind::Action { index } => index,
            ZoneInteractionKind::DockReply { .. } => 0,
            _ => unreachable!("reply editor always has an exact action"),
        };
        NotificationReplyView {
            publication_id: region.publication_id,
            action_index: index,
            text: self.draft.text().to_owned(),
            cursor_byte: self.draft.cursor(),
            selection_anchor: self.draft.selection_anchor(),
            at_capacity: self.hit_limit || self.draft.text().len() == self.draft.cap(),
        }
    }

    fn text(&self) -> &str {
        self.draft.text()
    }

    fn insert(&mut self, text: &str) {
        self.goal_x = None;
        let edited = if text.contains(NOTIFICATION_REPLY_LINE_BREAKS) {
            let flat = text
                .replace("\r\n", " ")
                .replace(NOTIFICATION_REPLY_LINE_BREAKS, " ");
            self.draft.paste(&flat)
        } else if text.chars().take(2).count() == 1 {
            self.draft.insert(text)
        } else {
            self.draft.paste(text)
        };
        self.update_limit(edited);
    }

    fn move_to(&mut self, target: usize, extend: bool) -> EditOutcome {
        let target = floor_char_boundary(self.draft.text(), target);
        let anchor = if extend {
            self.draft.selection_anchor()
        } else {
            target
        };
        self.draft.set_pointer_selection(anchor, target)
    }

    fn move_vertical(
        &mut self,
        snap: Option<&NotificationReplyLayoutSnapshot>,
        delta_rows: isize,
        extend: bool,
    ) -> EditOutcome {
        let text = self.draft.text().to_owned();
        let Some(visual) = snap
            .map(|s| &s.raw_layout)
            .filter(|v| v.text_len == text.len() && !v.lines.is_empty())
        else {
            self.goal_x = None;
            let target = if delta_rows < 0 { 0 } else { text.len() };
            return self.move_to(target, extend);
        };
        let cur = visual.line_of(self.draft.cursor()).unwrap_or(0);
        let last = visual.lines.len().saturating_sub(1);
        let gx = *self
            .goal_x
            .get_or_insert_with(|| visual.x_at_cursor(self.draft.cursor()));
        let target = if delta_rows < 0 && cur == 0 {
            0
        } else if delta_rows > 0 && cur >= last {
            text.len()
        } else {
            let dest = (cur as isize + delta_rows).clamp(0, last as isize) as usize;
            let raw = visual.lines[dest].byte_at_x(gx);
            if dest < last {
                raw.min(visual_row_end_byte(&text, visual, dest))
            } else {
                raw
            }
        };
        self.move_to(target, extend)
    }

    fn key(
        &mut self,
        raw: &RawKeyDownEvent,
        snap: Option<&NotificationReplyLayoutSnapshot>,
    ) -> ReplyKey {
        let mods = raw.modifiers;
        let shortcut = (mods.ctrl || mods.meta) && !mods.alt;
        let plain = !mods.ctrl && !mods.meta && !mods.alt;
        let mut keep_goal_x = false;
        let page = snap.map_or(1, |s| s.visible_rows.max(1)) as isize;
        let edited = match raw.key_code.as_str() {
            "Escape" if plain && !raw.repeat => {
                if !self.draft.has_selection() {
                    return ReplyKey::Collapse;
                }
                let cursor = self.draft.cursor();
                self.draft.set_pointer_selection(cursor, cursor)
            }
            "Enter" | "NumpadEnter" if plain && !mods.shift && !raw.repeat => {
                return ReplyKey::Submit;
            }
            "KeyA" if shortcut => self.draft.select_all(),
            "Space" if plain => self.draft.insert(" "),
            "Backspace" if plain => self.draft.backspace(),
            "Delete" if plain => self.draft.delete_forward(),
            "ArrowLeft" if plain && mods.shift => self.draft.select_left(),
            "ArrowLeft" if plain => self.draft.move_left(),
            "ArrowRight" if plain && mods.shift => self.draft.select_right(),
            "ArrowRight" if plain => self.draft.move_right(),
            "ArrowUp" | "ArrowDown" | "PageUp" | "PageDown" if plain => {
                keep_goal_x = true;
                let delta = match raw.key_code.as_str() {
                    "ArrowUp" => -1,
                    "ArrowDown" => 1,
                    "PageUp" => -page,
                    _ => page,
                };
                self.move_vertical(snap, delta, mods.shift)
            }
            "Home" if shortcut => self.move_to(0, mods.shift),
            "End" if shortcut => self.move_to(self.draft.text().len(), mods.shift),
            "Home" | "End" if plain => {
                let to_end = raw.key_code == "End";
                let text = self.draft.text().to_owned();
                let target = snap
                    .map(|s| &s.raw_layout)
                    .filter(|v| v.text_len == text.len() && !v.lines.is_empty())
                    .and_then(|v| {
                        v.line_of(self.draft.cursor()).map(|r| {
                            if to_end {
                                visual_row_end_byte(&text, v, r)
                            } else {
                                v.lines[r].start_byte
                            }
                        })
                    })
                    .unwrap_or(if to_end { text.len() } else { 0 });
                self.move_to(target, mods.shift)
            }
            _ => EditOutcome::Unchanged,
        };
        if !keep_goal_x {
            self.goal_x = None;
        }
        self.update_limit(edited);
        ReplyKey::Edit
    }

    fn update_limit(&mut self, outcome: EditOutcome) {
        match outcome {
            EditOutcome::AtCapacity => self.hit_limit = true,
            EditOutcome::Mutated => self.hit_limit = false,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tze_hud_input::keyboard::KeyboardModifiers;

    fn key(code: &str, modifiers: KeyboardModifiers, repeat: bool) -> RawKeyDownEvent {
        RawKeyDownEvent {
            key_code: code.into(),
            key: code.into(),
            modifiers,
            repeat,
            timestamp_mono_us: tze_hud_scene::MonoUs(0),
        }
    }

    #[test]
    fn escape_clears_selection_then_collapses_without_changing_text() {
        let mut reply = ReplyDraft::default();
        reply.insert("use the staging DB");
        let all = key(
            "KeyA",
            KeyboardModifiers {
                ctrl: true,
                ..Default::default()
            },
            false,
        );
        assert!(matches!(reply.key(&all, None), ReplyKey::Edit));
        assert!(reply.draft.has_selection());
        let escape = key("Escape", Default::default(), false);
        assert!(matches!(reply.key(&escape, None), ReplyKey::Edit));
        assert!(!reply.draft.has_selection());
        let repeated = key("Escape", Default::default(), true);
        assert!(matches!(reply.key(&repeated, None), ReplyKey::Edit));
        assert!(matches!(reply.key(&escape, None), ReplyKey::Collapse));
        assert_eq!(reply.text(), "use the staging DB");
    }

    #[test]
    fn paste_and_committed_text_share_the_single_line_utf8_cap() {
        let mut reply = ReplyDraft::default();
        reply.insert("東京\r\nstaging");
        assert_eq!(reply.text(), "東京 staging");
        reply.insert(&"é".repeat(200));
        assert!(reply.hit_limit);
        assert!(reply.text().len() <= NOTIFICATION_REPLY_MAX_BYTES);
        assert!(reply.text().len() >= NOTIFICATION_REPLY_MAX_BYTES - 1);
        assert!(reply.text().ends_with('é'));
    }

    #[test]
    fn visual_line_navigation_goal_x_page_and_idempotent_end() {
        // REQ-card-reply-wrap-006 & REQ-card-reply-wrap-008: wrapped Up/Down with goal_x,
        // PageUp/PageDown + Shift, visual-row Home/End (idempotent on word & CJK glyph wraps),
        // Ctrl+Home/End, and Shift+Enter no-op.
        use tze_hud_input::composer_draft::ComposerVisualLine;

        let make_snap = |text: &str, rows: &[(usize, usize)]| {
            let lines = rows
                .iter()
                .map(|&(s, e)| {
                    let mut gx = Vec::new();
                    let mut x = 0.0_f32;
                    for (off, _) in text[s..e].char_indices() {
                        gx.push((s + off, x));
                        x += 10.0;
                    }
                    gx.push((e, x));
                    ComposerVisualLine {
                        start_byte: s,
                        end_byte: e,
                        glyph_x: gx,
                    }
                })
                .collect();
            NotificationReplyLayoutSnapshot {
                publication_id: SceneId::new(),
                field: Rect::new(0.0, 0.0, 120.0, 92.0),
                content_inset_px: 6.0,
                line_height: 20.0,
                visible_rows: 2,
                raw_layout: ComposerVisualLayout {
                    lines,
                    text_len: text.len(),
                    input_box: None,
                    h_scroll_px: 0.0,
                },
            }
        };

        let plain = KeyboardModifiers::default();
        let shift = KeyboardModifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl = KeyboardModifiers {
            ctrl: true,
            ..Default::default()
        };
        let mut reply = ReplyDraft::default();
        let text = "abcd efgh ijkl mnop";
        reply.insert(text);
        let snap = make_snap(text, &[(0, 5), (5, 10), (10, 15), (15, 19)]);

        // Shift+Enter is a no-op (never inserts '\n' or submits).
        assert!(matches!(
            reply.key(&key("Enter", shift, false), Some(&snap)),
            ReplyKey::Edit
        ));
        assert_eq!(reply.text(), text);

        // Start mid-row 2 (byte 12, x = 20), ArrowUp twice then ArrowDown preserves goal_x.
        reply.draft.set_pointer_selection(12, 12);
        reply.key(&key("ArrowUp", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 7);
        reply.key(&key("ArrowUp", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 2);
        reply.key(&key("ArrowUp", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 0);
        reply.key(&key("ArrowDown", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 7);

        // Shift+PageDown extends selection by visible_rows (2 -> row 3), ArrowDown on last -> len.
        reply.key(&key("PageDown", shift, false), Some(&snap));
        assert_eq!(reply.draft.selection_anchor(), 7);
        assert_eq!(reply.draft.cursor(), 17);
        reply.key(&key("ArrowDown", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), text.len());

        // Visual-row Home/End + Ctrl+Home/Ctrl+End + idempotent End on row 1 (byte 9, never jumps to row 2).
        reply.draft.set_pointer_selection(7, 7);
        reply.key(&key("Home", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 5);
        reply.key(&key("End", plain, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 9);
        reply.key(&key("End", plain, false), Some(&snap));
        assert_eq!(
            reply.draft.cursor(),
            9,
            "End is idempotent on word-wrapped row"
        );
        reply.key(&key("Home", ctrl, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), 0);
        reply.key(&key("End", ctrl, false), Some(&snap));
        assert_eq!(reply.draft.cursor(), text.len());

        // Idempotent End on unbroken CJK glyph-wrapped row (3-byte UTF-8 boundaries).
        let mut jp = ReplyDraft::default();
        let jp_text = "ああああああ";
        jp.insert(jp_text);
        let jp_snap = make_snap(jp_text, &[(0, 9), (9, 18)]);
        jp.draft.set_pointer_selection(3, 3);
        jp.key(&key("End", plain, false), Some(&jp_snap));
        assert_eq!(jp.draft.cursor(), 6);
        jp.key(&key("End", plain, false), Some(&jp_snap));
        assert_eq!(
            jp.draft.cursor(),
            6,
            "End is idempotent on CJK glyph-wrapped row"
        );

        // Stale same-byte-length multi-byte replacement never panics on mid-codepoint End/ArrowDown.
        let stale = make_snap("aaaaaaa", &[(0, 4), (4, 7)]);
        let mut utf8 = ReplyDraft::default();
        utf8.insert("ああa"); // 7 bytes, byte 4 is inside the second 3-byte char
        utf8.draft.set_pointer_selection(0, 0);
        utf8.key(&key("End", plain, false), Some(&stale));
        assert!(utf8.text().is_char_boundary(utf8.draft.cursor()));
        utf8.key(&key("ArrowDown", plain, false), Some(&stale));
        assert!(utf8.text().is_char_boundary(utf8.draft.cursor()));
    }
}
