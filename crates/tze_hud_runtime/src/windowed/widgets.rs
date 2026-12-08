use std::time::Instant;

use tze_hud_compositor::LocalComposerState;
use tze_hud_scene::types::{DragHandleContextMenuState, WidgetParameterValue};
use winit::{event::Ime, window::WindowId};

use super::hittest::{combined_overlay_hit_regions, pressable_control_regions};
use super::input_dispatch::nanoseconds_since_start;
use super::lifecycle::record_pending_input_latency;
use super::{HitRegion, WinitApp};
use crate::widget_hover::{
    WidgetHoverTracker, build_hover_trackers, hidden_mutations_for_removed, tick_hover_trackers,
};

/// Default empty-draft placeholder hint used when a composer's owning
/// `HitRegionNode` has no `composer_placeholder` override configured.
///
/// The portal composer is a chat-message composer (`portal-bottom-chat-composer`),
/// so this matches the existing UX. Rendered — dimmed, from
/// `portal.composer.placeholder_color` — only while the draft is empty; it is
/// never part of the draft buffer and is never submitted.
///
/// Per-composer override: a
/// `HitRegionNode`'s `composer_placeholder` config is threaded through
/// `composer_draft_snapshot` and resolved below — `None` inherits this
/// default, `Some("")` opts the composer out of any placeholder, and
/// `Some(text)` supplies non-chat composers with their own hint copy.
const COMPOSER_DEFAULT_PLACEHOLDER: &str = "Type a message…";

/// Window-space anchor rect for the OS IME candidate window, in physical pixels.
/// `x`/`y` is the caret's top-left; `height` is the caret
/// line height. Width is a fixed 1px (the caret is a thin vertical bar).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ImeCaretAnchor {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) height: f32,
}

/// Compute the IME candidate-window anchor for a composer caret (
/// finding 3), given the node's window-space region and the compositor-published
/// shaped layout. Pure geometry so it is unit-testable without a live window.
///
/// - `region_{x,y,w,h}` — the composer node's window-space bounds (tile origin +
///   tile-local HitRegion bounds).
/// - `content_inset` — the composer's interior text inset (`portal.spacing.content_inset_px`).
/// - `layout` — the FRESH published `ComposerVisualLayout` (caller filters on
///   `text_len`); `None` when none is available yet.
/// - `cursor_byte` — the caret's raw-draft byte offset.
///
/// With a fresh layout the caret x is the shaped `x_at_cursor` (offset by the
/// inset), corrected by `l.h_scroll_px` for the single-line profile's
/// caret-follow horizontal scroll — `x_at_cursor` is measured in unscrolled
/// draft space, so this recovers the SAME rendered screen x the chrome-layer
/// caret quad draws at (`layout.caret_x - layout.h_scroll_px`,
/// `append_composer_caret_vertices`); `h_scroll_px` is `0.0` for the
/// multi-line profile (wraps instead of scrolling), so this is a no-op there.
/// When the layout carries input-box geometry (multi-line profile), the
/// vertical position is the caret's visual row within that box. Without a
/// layout (first post-focus frame, or a single-line profile before its layout is
/// published) the anchor falls back to the node interior — still near the caret,
/// never the window origin. The x is clamped into the node interior so a long
/// draft cannot push the anchor outside the composer region.
pub(super) fn composer_ime_caret_anchor(
    region_x: f32,
    region_y: f32,
    region_w: f32,
    region_h: f32,
    content_inset: f32,
    layout: Option<&tze_hud_input::ComposerVisualLayout>,
    cursor_byte: usize,
) -> ImeCaretAnchor {
    let (caret_x, caret_top, caret_h) = match layout {
        Some(l) => {
            let x = content_inset + l.x_at_cursor(cursor_byte) - l.h_scroll_px;
            let (top, h) = match l.input_box {
                Some(bx) => {
                    let row = l.line_of(cursor_byte).unwrap_or(0);
                    (bx.row0_top + row as f32 * bx.line_height, bx.line_height)
                }
                // Single-line / no box geometry: caret spans the interior.
                None => (content_inset, (region_h - content_inset * 2.0).max(1.0)),
            };
            (x, top, h)
        }
        None => (
            content_inset,
            (region_h - content_inset).max(0.0),
            content_inset.max(1.0),
        ),
    };

    let caret_x = caret_x.clamp(content_inset, (region_w - content_inset).max(content_inset));
    ImeCaretAnchor {
        x: region_x + caret_x,
        y: region_y + caret_top,
        height: caret_h.max(1.0),
    }
}

/// Resolve a composer's placeholder hint from its `HitRegionNode` override
/// (as reported by `composer_draft_snapshot`), falling back to
/// [`COMPOSER_DEFAULT_PLACEHOLDER`] when unset.
///
/// Mirrors `HitRegionNode::composer_placeholder`'s three-state convention:
/// `None` (unset) → the global default; `Some("")` (explicit opt-out) →
/// `None` (no placeholder rendered); `Some(text)` (custom) → `Some(text)`.
fn resolve_composer_placeholder(override_config: Option<String>) -> Option<String> {
    match override_config {
        None => Some(COMPOSER_DEFAULT_PLACEHOLDER.to_string()),
        Some(text) if text.is_empty() => None,
        Some(text) => Some(text),
    }
}

/// Runtime-only press identity. It survives menu dismissal until the matching
/// release so cancelled/stale edges can never reach agent content underneath.
#[derive(Clone, Copy)]
pub(super) struct ContextMenuPress {
    menu: Option<(tze_hud_scene::SceneId, u64)>,
    window: winit::window::WindowId,
    pub(super) armed: bool,
}

#[cfg(test)]
impl ContextMenuPress {
    /// A press on no menu target, for input-retention tests.
    pub(super) fn unarmed(window: winit::window::WindowId) -> Self {
        Self {
            menu: None,
            window,
            armed: false,
        }
    }
}

fn menu_target_live(scene: &tze_hud_scene::SceneGraph, id: tze_hud_scene::SceneId) -> bool {
    scene.tile_id_shown(id)
        || (scene.zones_shown()
            && scene.zone_by_id(id).is_some_and(|zone| {
                scene
                    .zone_registry
                    .active_publishes
                    .get(&zone.name)
                    .is_some_and(|p| !p.is_empty())
            }))
}

impl WinitApp {
    /// Push the current composer draft snapshot to the compositor thread for
    /// local echo rendering.
    ///
    /// Called immediately after every keystroke that mutates the draft buffer.
    /// The snapshot is written to the shared `local_composer_state` slot;
    /// the compositor thread drains it once per frame (no round-trip).
    ///
    /// Also records an input-to-local-ack latency sample for the composer path's
    /// p99 measurement.
    ///
    /// No-ops if the draft manager reports no active draft (safety guard).
    pub(super) fn push_local_composer_echo(&mut self, input_started_at: std::time::Instant) {
        if let Some((text, cursor_byte, selection_anchor, at_capacity, node_id, placeholder_cfg)) =
            self.state.input_processor.composer_draft_snapshot()
        {
            let state = LocalComposerState {
                text,
                cursor_byte,
                selection_anchor,
                at_capacity,
                node_id,
                placeholder: resolve_composer_placeholder(placeholder_cfg),
                preedit: self.state.composer_preedit.clone(),
                preedit_range: None,
            };
            if let Ok(mut guard) = self.state.local_composer_state.lock() {
                *guard = Some(Some(state));
            }
            // Measure input-to-local-ack: the "local ack" for a composer
            // keystroke is the moment the snapshot is handed to the compositor.
            // This is the equivalent of `result.local_ack_us` for pointer events.
            let local_ack_us = input_started_at.elapsed().as_micros() as u64;
            record_pending_input_latency(
                &self.state.pending_input_latency,
                input_started_at,
                local_ack_us,
            );
            // Request a redraw so the compositor picks up the new state promptly.
            if let Some(window) = &self.state.window {
                window.request_redraw();
            }
            // The caret may have moved; re-anchor the OS IME candidate window to
            // it so CJK/other input methods track the caret.
            self.update_composer_ime_cursor_area();
        }
    }

    /// Anchor the OS IME candidate window to the shaped composer caret position.
    ///
    /// `set_ime_allowed(true)` is set at composer focus (see
    /// [`super::lifecycle::focus_window_for_text_input`]) but `set_ime_cursor_area`
    /// was never called, so CJK/accented candidate windows floated at the window
    /// origin instead of following the caret. This re-anchors the IME area on
    /// every composer caret move. Position-only: `Ime::Preedit` composition stays
    /// separate from this position update, which only tells the OS *where* to
    /// place the candidate window, not how to render preedit.
    ///
    /// Geometry is single-authority: the caret x, visual row, and input-box come
    /// from the compositor-published `composer_visual_layout` (the same slot the
    /// pointer hit-test and vertical caret movement read), never re-derived here.
    /// When no fresh layout is published yet (e.g. the first frame after focus, or
    /// a single-line profile before its layout is published) the area is anchored
    /// to the composer node's interior as a safe fallback — still near the caret,
    /// never the window origin. Best-effort: a momentarily-contended scene lock
    /// skips this update and the next caret move refreshes it.
    /// Resolve the next OS IME cursor anchor if one should be pushed to `window_id`.
    ///
    /// Returns `None` without mutating the cached anchor while an IME preedit
    /// composition is active (`hud-ljhku.13`: the OS candidate popup keeps the
    /// anchor it had when composition began), or when the resolved anchor is
    /// unchanged for `(window_id, node_id)` (avoiding redundant OS IME calls on
    /// caret-blink and streaming frames). Clears the cached anchor when no
    /// composer is focused so the next focus re-anchors unconditionally.
    pub(super) fn next_composer_ime_anchor(
        &mut self,
        window_id: WindowId,
    ) -> Option<ImeCaretAnchor> {
        if self.state.composer_preedit.is_some() {
            return None;
        }
        let Some((text, cursor_byte, _, _, node_id, _)) =
            self.state.input_processor.composer_draft_snapshot()
        else {
            self.state.composer_ime_anchor = None;
            return None;
        };
        let Some(tile_id) = self.composer_focused_tile_id() else {
            self.state.composer_ime_anchor = None;
            return None;
        };

        // Resolve the composer node's window-space region: tile origin + the
        // node's tile-local HitRegion bounds (the inverse of the pointer path's
        // `tile_local_pointer_xy`). Scene lock is best-effort — skip on contention.
        let Ok(state) = self.state.shared_state.try_lock() else {
            return None;
        };
        let Ok(scene) = state.scene.try_lock() else {
            return None;
        };
        let tile = scene.tiles.get(&tile_id)?;
        let node = scene.nodes.get(&node_id)?;
        let tze_hud_scene::NodeData::HitRegion(hr) = &node.data else {
            return None;
        };
        let region_x = tile.bounds.x + hr.bounds.x;
        let region_y = tile.bounds.y + hr.bounds.y;
        let region_w = hr.bounds.width.max(1.0);
        let region_h = hr.bounds.height.max(1.0);
        drop(scene);
        drop(state);

        let content_inset =
            tze_hud_config::resolve_portal_tokens(&self.state.global_tokens).content_inset_px;

        // Prefer the shaped caret geometry from the published layout; fall back to
        // the node interior when no fresh layout exists.
        let layout = self
            .state
            .composer_visual_layout
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .filter(|l| l.text_len == text.len() && !l.lines.is_empty());

        let anchor = composer_ime_caret_anchor(
            region_x,
            region_y,
            region_w,
            region_h,
            content_inset,
            layout.as_ref(),
            cursor_byte,
        );
        let key = (window_id, node_id, anchor);
        if self.state.composer_ime_anchor == Some(key) {
            return None;
        }
        self.state.composer_ime_anchor = Some(key);
        Some(anchor)
    }

    pub(super) fn update_composer_ime_cursor_area(&mut self) {
        let Some(window_id) = self.state.window.as_ref().map(|w| w.id()) else {
            return;
        };
        let Some(anchor) = self.next_composer_ime_anchor(window_id) else {
            return;
        };
        if let Some(window) = self.state.window.as_ref() {
            window.set_ime_cursor_area(
                winit::dpi::PhysicalPosition::new(anchor.x, anchor.y),
                winit::dpi::PhysicalSize::new(1.0_f32, anchor.height),
            );
        }
    }

    /// Forward an IME composition (winit `Ime::Preedit`) to the focused
    /// composer's echo (hud-ljhku.13). The compositor draws it underlined at
    /// the caret; it never enters the draft (only `Ime::Commit` text does).
    /// Empty text clears it (composition committed or cancelled). The OS
    /// candidate window keeps the anchor it had when composition began
    /// (`update_composer_ime_cursor_area` is not re-run here).
    /// Route an OS key press unless an IME composition owns it
    /// (hud-ljhku.13 R13.2). winit 0.30 on Windows still reports keys the
    /// IME handles as `KeyboardInput` with logical key `Process` (the
    /// physical key is the real one); while a composition is drawn in the
    /// composer, Backspace, Enter and arrows edit the composition, not the
    /// draft. Returns whether the key was routed; when not, the caller
    /// skips the paste and character paths for it too.
    pub(super) fn dispatch_os_key_down(
        &mut self,
        raw: &tze_hud_input::keyboard::RawKeyDownEvent,
    ) -> bool {
        if raw.key == "Process" || self.state.composer_preedit.is_some() {
            return false;
        }
        self.dispatch_key_down_event(raw);
        true
    }

    pub(super) fn text_input_window_id(&self) -> Option<WindowId> {
        #[cfg(test)]
        if self.state.window.is_none() {
            return Some(
                self.state
                    .notification_reply
                    .test_ime_window
                    .unwrap_or_else(WindowId::dummy),
            );
        }
        match self.state.keyboard_window {
            Some(index) => self.state.secondaries.get(index).map(|d| d.window.id()),
            None => self.state.window.as_ref().map(|window| window.id()),
        }
    }

    fn blur_text_input_ime(&mut self, window: WindowId) {
        self.state
            .notification_reply
            .abandon_window_ime_preedit(window);
        if self.text_input_window_id() == Some(window) {
            self.state.notification_reply.composing = false;
            self.set_notification_reply_preedit(None);
            self.set_composer_preedit(String::new(), None);
        }
    }

    pub(super) fn update_text_input_ime_focus(&mut self, window: WindowId, focused: bool) {
        self.state.composer_ime_anchor = None;
        let ime_focus = &mut self.state.notification_reply.ime_focused_window;
        if focused {
            if let Some(previous) = ime_focus.replace(window)
                && previous != window
            {
                self.blur_text_input_ime(previous);
            }
        } else {
            if *ime_focus == Some(window) {
                *ime_focus = None;
            }
            self.blur_text_input_ime(window);
        }
    }

    pub(super) fn accepts_text_input_ime(&self, window: WindowId) -> bool {
        self.state.notification_reply.ime_focused_window == Some(window)
            && self.text_input_window_id() == Some(window)
    }

    pub(super) fn select_text_input_window(&mut self, secondary: Option<usize>) {
        if self.state.keyboard_window != secondary {
            if let Some(previous) = self.text_input_window_id() {
                self.blur_text_input_ime(previous);
            }
            self.state.keyboard_window = secondary;
        }
    }

    fn set_text_input_preedit(
        &mut self,
        window: WindowId,
        text: String,
        cursor: Option<(usize, usize)>,
    ) {
        let safe_mode = self.reply_safe_mode();
        let reply = &mut self.state.notification_reply;
        if !reply.update_ime_preedit(window, !text.is_empty()) {
            return;
        }
        if reply.active.is_some() {
            if safe_mode {
                reply.abandon_window_ime_preedit(window);
                reply.composing = false;
                self.set_notification_reply_preedit(None);
                return;
            }
            reply.composing = !text.is_empty();
            let preedit = (!text.is_empty()).then_some((text, cursor));
            self.set_notification_reply_preedit(preedit);
        } else if self.state.answer_keyboard.focus.is_none() {
            self.set_composer_preedit(text, cursor);
        }
    }

    pub(super) fn release_composer_preedit_for_notification(&mut self) {
        self.state.notification_reply.abandon_ime_preedit();
        self.set_composer_preedit(String::new(), None);
    }

    pub(super) fn dispatch_text_input_ime(
        &mut self,
        window: WindowId,
        secondary: Option<usize>,
        event: Ime,
        timestamp_mono_us: tze_hud_scene::MonoUs,
    ) {
        if !self.accepts_text_input_ime(window) {
            if matches!(event, Ime::Commit(_) | Ime::Disabled) {
                self.state
                    .notification_reply
                    .reset_window_ime_preedit(window);
            }
            return;
        }
        match event {
            Ime::Preedit(text, cursor) => {
                self.set_text_input_preedit(window, text, cursor);
            }
            Ime::Disabled => {
                self.state
                    .notification_reply
                    .reset_window_ime_preedit(window);
                self.set_text_input_preedit(window, String::new(), None);
            }
            Ime::Commit(text) => {
                self.dispatch_text_input_commit(window, secondary, text, timestamp_mono_us);
            }
            Ime::Enabled => {}
        }
    }

    fn dispatch_text_input_commit(
        &mut self,
        window: WindowId,
        secondary: Option<usize>,
        text: String,
        timestamp_mono_us: tze_hud_scene::MonoUs,
    ) {
        if !self.state.notification_reply.receive_ime_commit(window) {
            return;
        }
        self.state.composer_preedit = None;
        self.state.notification_reply.composing = false;
        self.set_notification_reply_preedit(None);
        if self.panel_text(secondary, &text) {
            return;
        }
        self.state
            .wake
            .mark_main_work_pending(crate::idle_efficiency::RuntimeWakeupSource::SceneChange);
        self.dispatch_character_event(&tze_hud_input::keyboard::RawCharacterEvent {
            character: text,
            timestamp_mono_us,
        });
    }

    pub(super) fn set_composer_preedit(&mut self, text: String, cursor: Option<(usize, usize)>) {
        let preedit =
            (!text.is_empty()).then_some(tze_hud_compositor::ComposerPreedit { text, cursor });
        if preedit == self.state.composer_preedit {
            return;
        }
        self.state.composer_preedit = preedit;
        let Some((text, cursor_byte, selection_anchor, at_capacity, node_id, placeholder_cfg)) =
            self.state.input_processor.composer_draft_snapshot()
        else {
            // No composer: nothing draws it.
            self.state.composer_preedit = None;
            return;
        };
        let state = LocalComposerState {
            text,
            cursor_byte,
            selection_anchor,
            at_capacity,
            node_id,
            placeholder: resolve_composer_placeholder(placeholder_cfg),
            preedit: self.state.composer_preedit.clone(),
            preedit_range: None,
        };
        if let Ok(mut guard) = self.state.local_composer_state.lock() {
            *guard = Some(Some(state));
        }
        if let Some(window) = &self.state.window {
            window.request_redraw();
        }
    }

    /// Clear the local composer echo (called on blur, submit, cancel).
    ///
    /// Stores `Some(None)` (explicit deactivation) in the shared slot so the
    /// compositor clears the overlay on the next frame.
    pub(super) fn clear_local_composer_echo(&mut self) {
        self.state.composer_preedit = None;
        self.state.composer_ime_anchor = None;
        if let Ok(mut guard) = self.state.local_composer_state.lock() {
            *guard = Some(None);
        }
        if let Some(window) = &self.state.window {
            window.request_redraw();
        }
    }

    /// Rebuild runtime-managed widget hover trackers and refresh overlay hit-regions.
    pub(super) fn refresh_widget_hover_tracking(&mut self) {
        let (surf_w, surf_h) = if let Some(window) = &self.state.window {
            let size = window.inner_size();
            (size.width as f32, size.height as f32)
        } else {
            (
                self.state.config.window.width as f32,
                self.state.config.window.height as f32,
            )
        };

        let mut next_trackers: Option<std::collections::HashMap<String, WidgetHoverTracker>> = None;
        let mut dynamic_hit_regions: Option<Vec<HitRegion>> = None;
        let mut removed_mutations = Vec::new();
        if let Ok(state) = self.state.shared_state.try_lock() {
            if let Ok(scene) = state.scene.try_lock() {
                let next =
                    build_hover_trackers(&scene, surf_w, surf_h, &self.state.widget_hover_trackers);
                removed_mutations =
                    hidden_mutations_for_removed(&self.state.widget_hover_trackers, &next);
                dynamic_hit_regions = Some(combined_overlay_hit_regions(
                    &self.state.static_hit_regions,
                    &scene,
                ));
                self.state.pressable_regions = pressable_control_regions(
                    &scene,
                    self.state
                        .safe_mode_atomic
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                next_trackers = Some(next);
            }
        }
        if let Some(next) = next_trackers {
            self.state.widget_hover_trackers = next;
        }
        self.apply_widget_hover_mutations(removed_mutations);

        // Pointer capture includes explicit static regions plus compositor-managed
        // zone interaction regions (notification dismiss/action affordances).
        //
        // If the scene lock is briefly unavailable, keep the last known dynamic
        // regions. Dropping to the usually-empty static set makes overlay
        // hit-testing flicker to passthrough during mutation bursts.
        if let Some(dynamic_hit_regions) = dynamic_hit_regions {
            self.state.hit_regions = dynamic_hit_regions;
        } else if self.state.hit_regions.is_empty() {
            self.state.hit_regions = self.state.static_hit_regions.clone();
        }
    }

    /// Tick widget hover trackers and apply local parameter mutations.
    pub(super) fn tick_widget_hover_tracking(&mut self) {
        if self.state.widget_hover_trackers.is_empty() {
            return;
        }
        if self.is_safe_mode_active() {
            self.state
                .widget_hover_trackers
                .values_mut()
                .for_each(|t| t.hover_started_at = None);
            return;
        }
        let suppress = self
            .state
            .input_processor
            .drag_states
            .values()
            .any(|d| d.element_kind == tze_hud_scene::DragHandleElementKind::Widget)
            || self
                .state
                .pipeline
                .hit_test_snapshot
                .load()
                .active_drag_handles(
                    self.state.cursor_x,
                    self.state.cursor_y,
                    self.active_drag_hover(),
                )
                .any(|h| h.is_widget);
        let (cx, cy) = if suppress {
            (f32::NAN, f32::NAN)
        } else {
            (self.state.cursor_x, self.state.cursor_y)
        };
        let mutations = tick_hover_trackers(
            &mut self.state.widget_hover_trackers,
            cx,
            cy,
            Instant::now(),
        );
        self.apply_widget_hover_mutations(mutations);
    }

    /// Apply runtime-local hover mutations to widget instance params.
    fn apply_widget_hover_mutations(
        &mut self,
        mutations: Vec<crate::widget_hover::WidgetHoverMutation>,
    ) {
        if mutations.is_empty() {
            return;
        }

        if let Ok(state) = self.state.shared_state.try_lock() {
            if let Ok(mut scene) = state.scene.try_lock() {
                for mutation in mutations {
                    if let Err(e) = scene.set_widget_param_local(
                        &mutation.instance_name,
                        &mutation.param_name,
                        WidgetParameterValue::F32(mutation.value),
                    ) {
                        tracing::debug!(
                            error = %e,
                            widget = %mutation.instance_name,
                            param = %mutation.param_name,
                            "widget hover: failed to apply local hover mutation"
                        );
                    }
                }
            }
        }
    }

    // ── Chrome context menu (drag handle reset gesture) ────────────────────

    /// Show the chrome context menu anchored at the cursor position if the
    /// cursor is currently over a drag handle.
    ///
    /// Called on right-click (desktop).  No-op if the cursor is not on a
    /// drag handle.
    pub(super) fn handle_right_click_on_drag_handle(&mut self, secondary: Option<usize>) {
        let (cx, cy) = (self.state.cursor_x, self.state.cursor_y);
        let opened = {
            let Ok(state) = self.state.shared_state.try_lock() else {
                return;
            };
            let Ok(mut scene) = state.scene.try_lock() else {
                return;
            };
            let Some(element_id) = scene
                .overlay
                .drag_handle_hit_regions
                .iter()
                .find(|r| r.bounds.contains_point(cx, cy) && menu_target_live(&scene, r.element_id))
                .map(|r| r.element_id)
            else {
                return;
            };
            let monitor = secondary
                .and_then(|i| self.state.secondaries.get(i).map(|s| &s.spec))
                .or(self.state.primary_monitor.as_ref());
            let viewport = monitor
                .zip(self.state.primary_monitor.as_ref())
                .map(|(monitor, primary)| monitor.scene_rect(primary));
            let px_scale = monitor.map(|m| {
                m.scale as f32 * tze_hud_config::tokens::effective_scale(&self.state.global_tokens)
            });
            scene.overlay.drag_handle_context_menu = Some(DragHandleContextMenuState {
                element_id,
                anchor_x: cx,
                anchor_y: cy,
                shown_at_ns: nanoseconds_since_start(),
                reset_button_rect: None,
                viewport,
                px_scale,
            });
            scene.bump_geometry_epoch();
            true
        };
        if opened {
            self.state.context_menu_open = true;
            self.state.context_menu_dismiss_pending = false;
            if let Some(press) = self.state.context_menu_press.as_mut() {
                press.armed = false;
            }
        }
    }

    /// Own both delivered edges before generic pointer dispatch. Reset requires
    /// the same painted menu, item and window on Down and Up. Busy/stale input
    /// is consumed and dismissed, never replayed against a newer menu or agent.
    pub(super) fn handle_context_menu_edge(
        &mut self,
        pressed: bool,
        window: winit::window::WindowId,
    ) -> bool {
        let native_allowed = self.notification_pointer_permitted();
        let menu = {
            self.state.shared_state.try_lock().ok().and_then(|shared| {
                shared
                    .scene
                    .try_lock()
                    .ok()
                    .map(|scene| scene.overlay.drag_handle_context_menu.clone())
            })
        };
        let (x, y) = (self.state.cursor_x, self.state.cursor_y);
        if pressed {
            let snapshot_has_menu = self
                .state
                .pipeline
                .hit_test_snapshot
                .load()
                .context_menu
                .is_some();
            if !self.state.context_menu_open
                && !snapshot_has_menu
                && menu.as_ref().is_none_or(|m| m.is_none())
            {
                return false;
            }
            if !native_allowed {
                self.cancel_context_menu();
            }
            // Cancellation is authoritative immediately, even before its
            // deferred scene teardown can acquire the lock.
            let current = menu
                .as_ref()
                .and_then(|m| m.as_ref())
                .filter(|_| !self.state.context_menu_dismiss_pending);
            self.state.context_menu_press = Some(ContextMenuPress {
                menu: current.map(|m| (m.element_id, m.shown_at_ns)),
                window,
                armed: current
                    .is_some_and(|m| m.reset_button_rect.is_some_and(|r| r.contains_point(x, y))),
            });
            if menu.is_none() {
                self.cancel_context_menu();
            }
            return true;
        }
        let Some(press) = self.state.context_menu_press.take() else {
            return false;
        };
        let reset = {
            let mut reset = None;
            if let Ok(shared) = self.state.shared_state.try_lock()
                && let Ok(mut scene) = shared.scene.try_lock()
            {
                if let Some(menu) = scene.overlay.drag_handle_context_menu.as_ref()
                    && press.armed
                    && native_allowed
                    && press.window == window
                    && press.menu == Some((menu.element_id, menu.shown_at_ns))
                    && nanoseconds_since_start().saturating_sub(menu.shown_at_ns) < 3_000_000_000
                    && menu
                        .reset_button_rect
                        .is_some_and(|r| r.contains_point(x, y))
                    && menu_target_live(&scene, menu.element_id)
                {
                    reset = Some(menu.element_id);
                }
                if scene.overlay.drag_handle_context_menu.take().is_some() {
                    scene.bump_geometry_epoch();
                }
                self.state.context_menu_dismiss_pending = false;
            } else {
                self.state.context_menu_dismiss_pending = true;
            }
            reset
        };
        self.state.context_menu_open = false;
        if self.state.context_menu_dismiss_pending {
            self.schedule_shared_scene_availability_wake();
        }
        if let Some(id) = reset {
            self.perform_reset_element_geometry(id);
        }
        true
    }

    pub(super) fn cancel_context_menu(&mut self) {
        if let Some(press) = self.state.context_menu_press.as_mut() {
            press.armed = false;
        }
        if self.state.context_menu_open {
            self.state.context_menu_dismiss_pending = true;
            self.state.context_menu_open = false;
        }
    }

    /// Auto-dismiss the context menu after 3 seconds.
    ///
    /// Called each frame from `RedrawRequested`.  No-op when no menu is showing.
    pub(super) fn tick_context_menu_auto_dismiss(&mut self) {
        let settled = {
            if let Ok(shared) = self.state.shared_state.try_lock()
                && let Ok(mut scene) = shared.scene.try_lock()
            {
                let expired = scene
                    .overlay
                    .drag_handle_context_menu
                    .as_ref()
                    .is_some_and(|m| {
                        nanoseconds_since_start().saturating_sub(m.shown_at_ns) >= 3_000_000_000
                            || !menu_target_live(&scene, m.element_id)
                    });
                if (expired || self.state.context_menu_dismiss_pending)
                    && scene.overlay.drag_handle_context_menu.take().is_some()
                {
                    scene.bump_geometry_epoch();
                }
                self.state.context_menu_open = scene.overlay.drag_handle_context_menu.is_some();
                self.state.context_menu_dismiss_pending = false;
                true
            } else {
                false
            }
        };
        if !settled && self.state.context_menu_dismiss_pending {
            self.schedule_shared_scene_availability_wake();
        }
    }

    /// Reset the saved geometry override and release local viewer geometry locks.
    ///
    /// The "Reset to default" context-menu action runs on the main thread and
    /// persists the updated element store in the background.
    ///
    /// No-op if the element has no user override.
    fn perform_reset_element_geometry(&mut self, element_id: tze_hud_scene::SceneId) {
        // Clear the override and collect the updated store and optional persist path.
        let (store_snapshot, persist_file) = {
            let Ok(mut state) = self.state.shared_state.try_lock() else {
                tracing::warn!("perform_reset_element_geometry: could not acquire shared state");
                return;
            };
            // Hand geometry authority back to the adapter FIRST,
            // before the override no-op short-circuit below: a whole-portal
            // move/resize takes the viewer lock but does not always write an
            // element-store override, so the lock must be released here even when
            // there is no override to clear. A portal member's reset releases the
            // WHOLE portal group so every constituent surface becomes
            // adapter-controlled again — not just the one the reset menu was
            // opened on.
            {
                // Classify under the scene lock before touching saved overrides.
                // A busy or removed Zone menu must never fall into Tile persistence.
                let Ok(mut scene) = state.scene.try_lock() else {
                    return;
                };
                let stored_zone = state
                    .element_store
                    .entries
                    .get(&element_id)
                    .is_some_and(|entry| entry.element_type == tze_hud_scene::ElementType::Zone);
                if scene.zone_by_id(element_id).is_some() || stored_zone {
                    scene.reset_zone_placement(element_id);
                    return;
                }
                match super::portal::resolve_portal_group(&scene, element_id) {
                    Some(group) => {
                        for member_id in group.member_ids {
                            scene.unlock_viewer_geometry(member_id);
                        }
                    }
                    None => scene.unlock_viewer_geometry(element_id),
                }
            }

            // Clear the override.
            let previous = state.element_store.reset_geometry_override(element_id);
            let Some(_) = previous else {
                tracing::debug!(
                    element_id = %element_id,
                    "perform_reset_element_geometry: no override — geometry lock released, no override to clear"
                );
                return;
            };
            let store_snapshot = state.element_store.clone();
            let persist_file = state.element_store_file.clone();
            (store_snapshot, persist_file)
        };

        // Persist the updated store on a background thread to avoid blocking the
        // Winit event loop with sync disk I/O (atomic write + fsync).
        if let Some(file) = persist_file {
            std::thread::spawn(move || {
                if let Err(e) = file.save(&store_snapshot) {
                    tracing::warn!(error = %e, "perform_reset_element_geometry: persist failed");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tze_hud_scene::graph::SceneGraph;

    // ─── resolve_composer_placeholder ─────────────────────────

    /// Unset override (`None`, i.e. no `composer_placeholder` configured on
    /// the owning `HitRegionNode`) falls back to the global default —
    /// backward-compatible with every existing chat-composer caller.
    #[test]
    fn resolve_composer_placeholder_falls_back_to_default_when_unset() {
        assert_eq!(
            resolve_composer_placeholder(None),
            Some(COMPOSER_DEFAULT_PLACEHOLDER.to_string())
        );
    }

    /// A custom per-composer hint overrides the global default verbatim.
    #[test]
    fn resolve_composer_placeholder_uses_custom_override() {
        assert_eq!(
            resolve_composer_placeholder(Some("Search…".to_string())),
            Some("Search…".to_string())
        );
    }

    /// An explicit opt-out (`Some("")`) suppresses the placeholder entirely —
    /// distinct from the unset case above, which still shows the default.
    #[test]
    fn resolve_composer_placeholder_empty_string_opts_out() {
        assert_eq!(resolve_composer_placeholder(Some(String::new())), None);
    }

    // ─── composer_ime_caret_anchor ──────────────────

    /// With NO published layout the IME anchor falls back to the node interior
    /// (region origin + inset), NOT the window origin — the whole point of the
    /// fix (a candidate window must never float at (0,0)).
    #[test]
    fn ime_anchor_falls_back_to_node_interior_without_layout() {
        let a = composer_ime_caret_anchor(100.0, 200.0, 400.0, 40.0, 8.0, None, 3);
        assert_eq!(a.x, 108.0, "x = region_x + inset");
        assert_eq!(a.y, 232.0, "y = region_y + (region_h - inset)");
        assert!(a.height >= 1.0);
    }

    /// A single-line-style layout (glyph_x, no input_box) anchors the caret at
    /// the SHAPED x for the cursor byte, offset by the content inset.
    #[test]
    fn ime_anchor_uses_shaped_caret_x_single_line() {
        let layout = tze_hud_input::ComposerVisualLayout {
            lines: vec![tze_hud_input::ComposerVisualLine {
                start_byte: 0,
                end_byte: 3,
                // 'a','b','c' glyph boundaries + trailing width sentinel.
                glyph_x: vec![(0, 0.0), (1, 10.0), (2, 20.0), (3, 30.0)],
            }],
            text_len: 3,
            input_box: None,
            h_scroll_px: 0.0,
        };
        // Caret before byte 2 → shaped x 20.0; + inset 8 → 28; + region_x 100 → 128.
        let a = composer_ime_caret_anchor(100.0, 200.0, 400.0, 40.0, 8.0, Some(&layout), 2);
        assert_eq!(a.x, 128.0);
        assert_eq!(a.y, 208.0, "single-line caret top = region_y + inset");
    }

    /// A single-line layout with an active caret-follow horizontal scroll
    /// (`h_scroll_px`) must anchor the IME candidate window at the caret's
    /// ACTUAL rendered screen x — `x_at_cursor − h_scroll_px` — the same
    /// correction the chrome-layer caret quad applies
    /// (`append_composer_caret_vertices`'s `caret_x - h_scroll_px`). Before this
    /// fix the anchor used the raw unscrolled `x_at_cursor`, misplacing the
    /// candidate window for any horizontally-scrolled single-line composer.
    #[test]
    fn ime_anchor_corrects_for_single_line_h_scroll() {
        let layout = tze_hud_input::ComposerVisualLayout {
            lines: vec![tze_hud_input::ComposerVisualLine {
                start_byte: 0,
                end_byte: 3,
                glyph_x: vec![(0, 0.0), (1, 10.0), (2, 20.0), (3, 30.0)],
            }],
            text_len: 3,
            input_box: None,
            h_scroll_px: 15.0,
        };
        // Caret before byte 2 → shaped x 20.0; − scroll 15 → 5; + inset 8 → 13;
        // + region_x 100 → 113 (vs. 128 with no scroll correction).
        let a = composer_ime_caret_anchor(100.0, 200.0, 400.0, 40.0, 8.0, Some(&layout), 2);
        assert_eq!(a.x, 113.0);
    }

    /// A multi-line layout with input-box geometry anchors the caret at its
    /// VISUAL ROW (row0_top + row*line_height) so the candidate window tracks the
    /// correct wrapped line.
    #[test]
    fn ime_anchor_uses_visual_row_multi_line() {
        let line0 = tze_hud_input::ComposerVisualLine {
            start_byte: 0,
            end_byte: 3,
            glyph_x: vec![(0, 0.0), (1, 10.0), (2, 20.0), (3, 30.0)],
        };
        let line1 = tze_hud_input::ComposerVisualLine {
            start_byte: 3,
            end_byte: 6,
            glyph_x: vec![(3, 0.0), (4, 10.0), (5, 20.0), (6, 30.0)],
        };
        let layout = tze_hud_input::ComposerVisualLayout {
            lines: vec![line0, line1],
            text_len: 6,
            input_box: Some(tze_hud_input::ComposerInputBoxGeometry {
                box_top: 0.0,
                box_height: 40.0,
                row0_top: 4.0,
                line_height: 18.0,
                first_visible_row: 0,
                visible_rows: 2,
            }),
            h_scroll_px: 0.0,
        };
        // Cursor at byte 4 → row 1; y = region_y + row0_top + 1*line_height.
        let a = composer_ime_caret_anchor(100.0, 200.0, 400.0, 60.0, 8.0, Some(&layout), 4);
        assert_eq!(a.y, 200.0 + 4.0 + 18.0);
        assert_eq!(a.height, 18.0, "caret height = row line_height");
    }

    /// The caret x is clamped into the node interior so a long draft (shaped x
    /// past the region) cannot push the IME anchor outside the composer.
    #[test]
    fn ime_anchor_clamps_x_into_region() {
        let layout = tze_hud_input::ComposerVisualLayout {
            lines: vec![tze_hud_input::ComposerVisualLine {
                start_byte: 0,
                end_byte: 1,
                glyph_x: vec![(0, 0.0), (1, 9999.0)],
            }],
            text_len: 1,
            input_box: None,
            h_scroll_px: 0.0,
        };
        let a = composer_ime_caret_anchor(100.0, 200.0, 400.0, 40.0, 8.0, Some(&layout), 1);
        // region_w 400, inset 8 → max x = region_x + (400 - 8) = 492.
        assert_eq!(a.x, 492.0);
    }

    #[test]
    fn ime_anchor_follows_trailing_newline_empty_rows() {
        let layout_one_nl = tze_hud_input::ComposerVisualLayout {
            lines: vec![
                tze_hud_input::ComposerVisualLine {
                    start_byte: 0,
                    end_byte: 5,
                    glyph_x: vec![(0, 0.0), (5, 42.0)],
                },
                tze_hud_input::ComposerVisualLine {
                    start_byte: 6,
                    end_byte: 6,
                    glyph_x: vec![(6, 0.0)],
                },
            ],
            text_len: 6,
            input_box: Some(tze_hud_input::ComposerInputBoxGeometry {
                box_top: 100.0,
                box_height: 52.0,
                row0_top: 106.0,
                line_height: 20.0,
                first_visible_row: 0,
                visible_rows: 2,
            }),
            h_scroll_px: 0.0,
        };
        let a_row0 =
            composer_ime_caret_anchor(10.0, 20.0, 300.0, 160.0, 6.0, Some(&layout_one_nl), 5);
        assert_eq!(
            a_row0,
            ImeCaretAnchor {
                x: 58.0,
                y: 126.0,
                height: 20.0
            }
        );
        let a_row1 =
            composer_ime_caret_anchor(10.0, 20.0, 300.0, 160.0, 6.0, Some(&layout_one_nl), 6);
        assert_eq!(
            a_row1,
            ImeCaretAnchor {
                x: 16.0,
                y: 146.0,
                height: 20.0
            }
        );

        let layout_two_nl = tze_hud_input::ComposerVisualLayout {
            lines: vec![
                layout_one_nl.lines[0].clone(),
                layout_one_nl.lines[1].clone(),
                tze_hud_input::ComposerVisualLine {
                    start_byte: 7,
                    end_byte: 7,
                    glyph_x: vec![(7, 0.0)],
                },
            ],
            text_len: 7,
            input_box: Some(tze_hud_input::ComposerInputBoxGeometry {
                box_top: 80.0,
                box_height: 72.0,
                row0_top: 86.0,
                line_height: 20.0,
                first_visible_row: 0,
                visible_rows: 3,
            }),
            h_scroll_px: 0.0,
        };
        let a_row2 =
            composer_ime_caret_anchor(10.0, 20.0, 300.0, 160.0, 6.0, Some(&layout_two_nl), 7);
        assert_eq!(
            a_row2,
            ImeCaretAnchor {
                x: 16.0,
                y: 146.0,
                height: 20.0
            }
        );
    }

    #[test]
    fn hover_tracker_region_resolves_from_widget_geometry() {
        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).expect("create tab");

        scene
            .widget_registry
            .register_definition(tze_hud_scene::types::WidgetDefinition {
                id: "status-indicator".to_string(),
                name: "status-indicator".to_string(),
                description: "test".to_string(),
                parameter_schema: Vec::new(),
                layers: Vec::new(),
                default_geometry_policy: tze_hud_scene::types::GeometryPolicy::Relative {
                    x_pct: 0.0,
                    y_pct: 0.0,
                    width_pct: 1.0,
                    height_pct: 1.0,
                },
                default_rendering_policy: tze_hud_scene::types::RenderingPolicy::default(),
                default_contention_policy: tze_hud_scene::types::ContentionPolicy::LatestWins,
                max_publishers: tze_hud_scene::types::WidgetDefinition::default_max_publishers(),
                ephemeral: false,
                hover_behavior: Some(tze_hud_scene::types::WidgetHoverBehavior {
                    trigger_rect: tze_hud_scene::types::WidgetNormalizedRect {
                        x_pct: 0.88,
                        y_pct: 0.06,
                        width_pct: 0.08,
                        height_pct: 0.22,
                    },
                    delay_ms: 3_000,
                    visibility_param: "tooltip_visible".to_string(),
                    hidden_value: 0.0,
                    visible_value: 1.0,
                }),
            });
        scene
            .widget_registry
            .register_instance(tze_hud_scene::types::WidgetInstance {
                id: tze_hud_scene::SceneId::new(),
                widget_type_name: "status-indicator".to_string(),
                tab_id,
                geometry_override: Some(tze_hud_scene::types::GeometryPolicy::Relative {
                    x_pct: 1660.0 / 1920.0,
                    y_pct: 8.0 / 1080.0,
                    width_pct: 252.0 / 1920.0,
                    height_pct: 96.0 / 1080.0,
                }),
                contention_override: None,
                instance_name: "main-status".to_string(),
                current_params: std::collections::HashMap::new(),
                auto_clear_ms: None,
            });

        let trackers =
            build_hover_trackers(&scene, 1920.0, 1080.0, &std::collections::HashMap::new());
        let region = trackers
            .get("main-status")
            .map(|t| t.region.clone())
            .expect("main-status hover tracker must resolve");
        assert!(
            region.x >= 1880.0 && region.x <= 1905.0,
            "x should sit near the icon trigger region, got {}",
            region.x
        );
        assert!(
            region.y >= 12.0 && region.y <= 18.0,
            "y should sit near the top trigger margin, got {}",
            region.y
        );
        assert!(
            region.width >= 19.0 && region.width <= 21.0,
            "width should match normalized trigger width"
        );
    }
}
