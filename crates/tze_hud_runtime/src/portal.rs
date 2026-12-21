//! In-process portal driver: owns the [`PortalHub`] and renders its portals.
//!
//! The event-loop driver shares the MCP Hub, sweeps liveness/input expiry,
//! applies due views under checked scene leases, and mirrors degrade/reconnect.
//! FrameReady consumes shaped INPUT/OUTPUT metrics and output read watermarks.
//! `drain` runs under the caller's scene lock; panic recovery resets bindings.

use std::collections::HashMap;
use std::sync::MutexGuard;

use tze_hud_config::{resolve_portal_tokens, tokens::DesignTokenMap};
use tze_hud_input::InputProcessor;
pub use tze_hud_mcp::PortalHandle;
pub use tze_hud_portal::hub::{PortalHub, PortalKey};
use tze_hud_portal::{
    ComposerStatus, InputDeliveryState, OutputKind, PortalInputFeedback, PortalInputFeedbackState,
    PortalView, ProjectedPortalPresentation, ProjectionLifecycleState, TranscriptUnit,
    hub::{DeadlineKind, DrawerPlacement, Due, Portal, PortalStatus, Transition, Unit},
    render::{DEFAULT_PORTAL_SIZE, PortalRender, Size, render},
    tokens::{PortalVisualTokens, portal_visual_tokens_from_map},
};
use tze_hud_scene::{
    Rect, SceneGraph,
    types::{InputMode, LeaseState, PortalSurface, SceneId, TileScrollConfig},
};

use crate::idle_efficiency::RuntimeWakeupSource;

/// Two timed providers. Immediate reconciliation is represented separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PortalTimedAuthority {
    Hub(DeadlineKind),
    Scene,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PortalWakeDeadline {
    pub(super) wall_us: u64,
    pub(super) authority: Option<PortalTimedAuthority>,
}

impl PortalWakeDeadline {
    pub(super) const fn wakeup_source(self) -> RuntimeWakeupSource {
        match self.authority {
            None => RuntimeWakeupSource::SceneChange,
            Some(PortalTimedAuthority::Hub(DeadlineKind::Render | DeadlineKind::ActivityCue)) => {
                RuntimeWakeupSource::AnimationDeadline
            }
            Some(
                PortalTimedAuthority::Hub(DeadlineKind::Liveness | DeadlineKind::InputExpiry)
                | PortalTimedAuthority::Scene,
            ) => RuntimeWakeupSource::TtlDeadline,
        }
    }
}

/// Namespace of the scene leases and tiles the driver creates for portals.
/// It is distinct from any agent-facing namespace.
pub(crate) const PORTAL_DRIVER_NAMESPACE: &str = "tze_hud_portal_driver";

/// Default z-order for portal tiles created by the in-process driver.
const PORTAL_Z_ORDER: u32 = 160;

/// Scene lease TTL for a portal tile (long-lived resident surface).
const PORTAL_LEASE_TTL_MS: u64 = 86_400_000;

/// One-shot wall-clock repaint to clear a currently visible activity cue.
fn activity_cue_clear_due_us(state: &PortalView, now_us: u64) -> Option<u64> {
    tze_hud_portal::render::agent_activity_clear_deadline_us(state)
        .filter(|deadline| *deadline >= now_us)
        .map(|deadline| deadline.saturating_add(1))
}

/// Assign a strictly increasing z-order above existing portal tiles on `tab_id`
/// (staying below `ZONE_TILE_Z_MIN`) so stacking and hit-testing are deterministic.
fn next_portal_z_order(scene: &SceneGraph, tab_id: SceneId) -> u32 {
    let max_z = scene
        .tiles
        .values()
        .filter(|t| t.tab_id == tab_id && t.z_order < tze_hud_scene::types::ZONE_TILE_Z_MIN)
        .map(|t| t.z_order)
        .max();
    match max_z {
        Some(z) if z >= PORTAL_Z_ORDER => z
            .saturating_add(1)
            .min(tze_hud_scene::types::ZONE_TILE_Z_MIN - 1),
        _ => PORTAL_Z_ORDER,
    }
}

mod drawer;
pub(crate) use drawer::DrawerAction;

/// Centred default rect: [`DEFAULT_PORTAL_SIZE`] is logical dp, scaled by
/// physical px per dp and clamped to the work area. `work_area` is the
/// primary display's taskbar-excluding area in scene px; without one (or one
/// that misses the display) the whole display area is used.
fn fresh_portal_bounds(scene: &SceneGraph, px_scale: f32, work_area: Option<Rect>) -> Rect {
    let display = scene.display_area;
    let area = work_area
        .and_then(|work| {
            let x = work.x.max(display.x);
            let y = work.y.max(display.y);
            let w = (work.x + work.width).min(display.x + display.width) - x;
            let h = (work.y + work.height).min(display.y + display.height) - y;
            (w > 0.0 && h > 0.0).then(|| Rect::new(x, y, w, h))
        })
        .unwrap_or(display);
    let width = (DEFAULT_PORTAL_SIZE.width * px_scale).min(area.width);
    let height = (DEFAULT_PORTAL_SIZE.height * px_scale).min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2.,
        area.y + (area.height - height) / 2.,
        width,
        height,
    )
}

/// Runtime binding and local presentation data for one Hub attachment.
struct Binding {
    incarnation: Option<u64>,
    tokens: PortalVisualTokens,
    declared_surface: Option<PortalSurface>,
    /// Scene lease the portal tile lives under; its orphan/reconnect state
    /// mirrors the portal's liveness.
    scene_lease_id: Option<SceneId>,
    tile_scene_id: Option<SceneId>,
    /// Outcome of the viewer's last composer submit.
    last_input_feedback: Option<PortalInputFeedback>,
    composer_status: ComposerStatus,
}

impl Binding {
    fn lost(&self, scene: &SceneGraph) -> bool {
        self.scene_lease_id
            .is_some_and(|id| scene.leases.get(&id).is_none_or(|l| l.state.is_terminal()))
    }

    fn new(tokens: PortalVisualTokens) -> Self {
        Self {
            incarnation: None,
            tokens,
            declared_surface: None,
            scene_lease_id: None,
            tile_scene_id: None,
            last_input_feedback: None,
            composer_status: ComposerStatus::Ready,
        }
    }
}

/// Distinguishes raw tiles from portal submissions, including service refusal.
#[derive(Debug)]
pub(crate) enum PortalReplyOutcome {
    NotPortal,
    Handled(Option<PortalInputFeedback>),
}

/// Scene/composer metadata is bounded, while the full key remains the routing
/// identity. A slash in the agent also makes the legacy delimiter ambiguous.
fn portal_scene_identity(key: &PortalKey, tile_id: SceneId) -> String {
    let legacy = format!("text-stream://portal/{}/{}", key.agent, key.id);
    if !key.agent.contains('/') && legacy.len() <= tze_hud_scene::types::PORTAL_SESSION_ID_MAX_BYTES
    {
        legacy
    } else {
        format!("text-stream://portal-tile/{tile_id}")
    }
}

/// Snapshot presentation data under the Hub lock.
fn portal_state(
    key: &PortalKey,
    tile_id: SceneId,
    portal: &Portal,
    entry: &Binding,
    visible_bytes: usize,
    scrolled_up: bool,
) -> PortalView {
    let unit = |u: &Unit, output_kind| TranscriptUnit {
        sequence: u.seq,
        output_text: u.text.clone(),
        output_kind,
        expects_reply: u.expects_reply,
        appended_at_wall_us: u.at_us,
    };
    let visible_transcript: Vec<TranscriptUnit> = portal
        .visible_transcript(visible_bytes)
        .map(|u| unit(u, OutputKind::Assistant))
        .collect();
    let latest_assistant_turn = portal
        .transcript
        .back()
        .map(|u| unit(u, OutputKind::Assistant));
    let latest_viewer_turn = portal.replies.back().map(|u| unit(u, OutputKind::Viewer));
    let degraded = portal.degraded_since_us.is_some();
    PortalView {
        portal_id: portal_scene_identity(key, tile_id),
        presentation: ProjectedPortalPresentation::Expanded,
        connection_degraded: degraded,
        // The portal exists because its agent published: it is connected.
        has_ever_connected: true,
        interaction_enabled: !degraded,
        composer: entry.composer_status,
        display_name: Some(portal.display_name.clone()),
        lifecycle_state: Some(match portal.status {
            PortalStatus::Attached => ProjectionLifecycleState::Attached,
            PortalStatus::Active => ProjectionLifecycleState::Active,
            PortalStatus::Degraded => ProjectionLifecycleState::Degraded,
            PortalStatus::Detached => ProjectionLifecycleState::Detached,
        }),
        status_text: None,
        unread_output_count: Some(portal.unread_output_count()),
        visible_unread_output_count: Some(
            portal.unread_output_count().min(visible_transcript.len()),
        ),
        visible_transcript,
        input_history: portal
            .replies
            .iter()
            .map(|u| unit(u, OutputKind::Viewer))
            .collect(),
        latest_assistant_turn,
        latest_viewer_turn,
        scrolled_up,
        pending_input_count: Some(portal.inputs.len()),
        latest_viewer_delivery_state: if portal.latest_reply_acked {
            Some(InputDeliveryState::Delivered)
        } else if portal.inputs.back().is_some_and(|i| i.delivered) {
            Some(InputDeliveryState::Polled)
        } else {
            None
        },
        last_input_feedback: entry.last_input_feedback.clone(),
    }
}

/// Install the renderer's native tree and overlay state under the driver's lease.
fn apply_render(
    scene: &mut SceneGraph,
    binding: &mut Binding,
    tile_id: SceneId,
    rendered: PortalRender,
) -> Result<(), tze_hud_scene::validation::ValidationError> {
    let ns = PORTAL_DRIVER_NAMESPACE;
    let surface = rendered.surface;
    let redeclare = binding.declared_surface.as_ref().is_none_or(|old| {
        old.parts != surface.parts
            || old.identity != surface.identity
            || old.display_state != surface.display_state
    });
    if redeclare {
        match scene.set_portal_surface(tile_id, surface.clone(), ns) {
            Ok(()) => binding.declared_surface = Some(surface),
            // Descriptor rejection must not hide accepted Hub content.
            Err(error @ tze_hud_scene::ValidationError::InvalidPortalSurface { .. }) => {
                tracing::warn!(
                    ?error,
                    "portal descriptor rejected; retaining native tile content"
                );
            }
            Err(error) => return Err(error),
        }
    } else {
        scene.update_portal_surface_state(
            tile_id,
            Some(surface.lifecycle),
            Some(surface.display_state),
            ns,
        )?;
    }
    scene.set_tile_root_tree_checked(tile_id, rendered.root, rendered.children, ns)?;
    scene.update_tile_input_mode(
        tile_id,
        if rendered.composer.is_some() {
            InputMode::Capture
        } else {
            InputMode::LocalOnly
        },
        ns,
    )?;
    match rendered.accent {
        Some(accent) => scene.set_tile_lifecycle_accent_checked(tile_id, accent, ns)?,
        None => scene.clear_tile_lifecycle_accent_checked(tile_id, ns)?,
    }
    scene.set_tile_unread_count_checked(tile_id, rendered.unread, ns)?;
    match rendered.composer {
        Some(composer) => scene.set_tile_composer_interaction_checked(tile_id, composer, ns)?,
        None => scene.clear_tile_composer_interaction_checked(tile_id, ns)?,
    }
    Ok(())
}

/// Drives the shared [`PortalHub`] onto the scene.
pub struct PortalDriver {
    /// Authoritative hub, clock and input-readiness identity shared with MCP.
    portals: PortalHandle,
    entries: HashMap<PortalKey, Binding>,
    drawer: drawer::Drawer,
    token_overrides: DesignTokenMap,
    /// Primary display work area in scene px, when the platform reports one.
    work_area: Option<Rect>,
}

impl PortalDriver {
    pub fn new(portals: PortalHandle) -> Self {
        Self {
            portals,
            entries: HashMap::new(),
            drawer: drawer::Drawer::default(),
            token_overrides: DesignTokenMap::new(),
            work_area: None,
        }
    }

    fn resolve_visual_tokens(&self) -> PortalVisualTokens {
        let resolved =
            tze_hud_config::tokens::resolve_tokens(&DesignTokenMap::new(), &self.token_overrides);
        portal_visual_tokens_from_map(&resolved)
    }

    fn entry(&mut self, key: &PortalKey) -> &mut Binding {
        if !self.entries.contains_key(key) {
            let tokens = self.resolve_visual_tokens();
            self.entries.insert(key.clone(), Binding::new(tokens));
        }
        self.entries.get_mut(key).expect("inserted above")
    }

    /// Detach while the caller owns the scene; no second cleanup queue is needed.
    fn detach(&mut self, key: &PortalKey, scene: &mut SceneGraph) {
        if let Some(lease_id) = self.entries.remove(key).and_then(|e| e.scene_lease_id)
            && let Err(error) = scene.revoke_lease(lease_id)
        {
            tracing::debug!(?lease_id, ?error, "portal: lease already gone");
        }
    }

    pub(crate) fn key_for_tile(&self, tile_id: SceneId) -> Option<PortalKey> {
        self.entries
            .iter()
            .find(|(_, entry)| entry.tile_scene_id == Some(tile_id))
            .map(|(key, _)| key.clone())
    }

    /// Record the primary display's taskbar-excluding work area (scene px)
    /// that fresh portals fit into; `None` falls back to the display area.
    pub(crate) fn set_work_area(&mut self, work_area: Option<Rect>) {
        self.work_area = work_area;
    }

    /// Physical px per logical dp for the portal's display.
    fn px_scale(&self) -> f32 {
        tze_hud_config::tokens::px_scale(&self.token_overrides)
    }

    fn update_binding_tokens(&mut self, overrides: DesignTokenMap) {
        self.token_overrides = overrides;
        let tokens = self.resolve_visual_tokens();
        for entry in self.entries.values_mut() {
            entry.tokens = tokens.clone();
        }
    }

    pub(crate) fn portal_handle(&self) -> PortalHandle {
        self.portals.clone()
    }

    fn lock_hub(&self) -> Option<MutexGuard<'_, PortalHub>> {
        match self.portals.hub.lock() {
            Ok(hub) => Some(hub),
            Err(_) => {
                tracing::error!("portal hub poisoned; refusing this driver turn");
                None
            }
        }
    }

    /// Earliest Hub render/liveness/input or scene-lease deadline.
    pub(super) fn next_wake_deadline(&self, scene: &SceneGraph) -> Option<PortalWakeDeadline> {
        if self.portals.hub.is_poisoned() {
            return None;
        }
        let now_us = self.now_wall_us();
        // Queued cleanup must win over any stale timed deadline: a missed
        // scene-lock turn needs an immediate retry.
        if self.has_immediate_work(scene) {
            return Some(PortalWakeDeadline {
                wall_us: now_us,
                authority: None,
            });
        }
        let hub = self
            .lock_hub()?
            .next_deadline()
            .map(|d| PortalWakeDeadline {
                wall_us: d.at_us,
                authority: Some(PortalTimedAuthority::Hub(d.kind)),
            });
        let lease = self
            .entries
            .values()
            .filter_map(|entry| scene.leases.get(&entry.scene_lease_id?))
            .filter_map(|lease| {
                let ttl =
                    (lease.ttl_ms > 0).then(|| lease.granted_at_ms.saturating_add(lease.ttl_ms));
                match lease.state {
                    LeaseState::Active | LeaseState::Requested => ttl,
                    LeaseState::Orphaned => {
                        let grace = lease
                            .disconnected_at_ms
                            .map(|at| at.saturating_add(lease.grace_period_ms));
                        ttl.into_iter().chain(grace).min()
                    }
                    LeaseState::Suspended => lease
                        .suspended_at_ms
                        .map(|at| at.saturating_add(SceneGraph::DEFAULT_MAX_SUSPENSION_MS)),
                    LeaseState::Denied
                    | LeaseState::Revoked
                    | LeaseState::Expired
                    | LeaseState::Released => None,
                }
            })
            .min()
            .map(|ms| PortalWakeDeadline {
                wall_us: ms.saturating_mul(1_000),
                authority: Some(PortalTimedAuthority::Scene),
            });
        [hub, lease]
            .into_iter()
            .flatten()
            .min_by_key(|deadline| (deadline.wall_us, deadline.authority))
    }

    /// Stale attachments and reaped scene leases require an immediate drain.
    fn has_immediate_work(&self, scene: &SceneGraph) -> bool {
        self.lock_hub().is_some_and(|hub| {
            self.entries
                .iter()
                .any(|(key, entry)| hub.incarnation(key) != entry.incarnation)
        }) || self.entries.values().any(|e| e.lost(scene))
    }

    /// Human close reclaims the portal and scene lease immediately. A later
    /// publish reattaches; hold is NOT_HELD and clear is an idempotent no-op.
    pub(crate) fn viewer_dismiss_tile(
        &mut self,
        scene: &mut SceneGraph,
        tile_id: SceneId,
    ) -> crate::shell::DismissTileResult {
        if let Some(key) = self.key_for_tile(tile_id) {
            let Some(mut hub) = self.lock_hub() else {
                // A failed agent service never vetoes the human's override.
                return crate::shell::dismiss_tile(scene, tile_id);
            };
            hub.reclaim(&key);
            drop(hub);
            self.entries.remove(&key);
            tracing::info!(portal = %key.id, "portal: viewer dismissed surface — reclaimed");
        }
        crate::shell::dismiss_tile(scene, tile_id)
    }

    /// Clear stale rejection feedback on a tile after the user edits their draft.
    pub(crate) fn clear_input_feedback_for_tile(
        &mut self,
        tile_id: SceneId,
        scene: &mut SceneGraph,
    ) {
        let Some(key) = self.key_for_tile(tile_id) else {
            return;
        };
        if self
            .entries
            .get_mut(&key)
            .is_some_and(|e| e.last_input_feedback.take().is_some())
        {
            self.render(&key, scene, self.now_wall_us());
        }
    }

    fn sync_composer_statuses(
        &mut self,
        scene: &mut SceneGraph,
        input_processor: &InputProcessor,
        now_us: u64,
    ) {
        let focused = input_processor
            .composer_draft_snapshot()
            .map(|(_, _, _, at_capacity, node_id, _)| (node_id, at_capacity));
        let mut changed = Vec::new();
        for (key, entry) in &mut self.entries {
            let next = entry
                .tile_scene_id
                .and_then(|tile_id| scene.overlay.tile_composer_nodes.get(&tile_id))
                .and_then(|composer_node| {
                    focused.and_then(|(node_id, at_cap)| {
                        (*composer_node == node_id).then_some(if at_cap {
                            ComposerStatus::AtCapacity
                        } else {
                            ComposerStatus::Composing
                        })
                    })
                })
                .unwrap_or(ComposerStatus::Ready);
            if entry.composer_status != next {
                entry.composer_status = next;
                changed.push(key.clone());
            }
        }
        for key in changed {
            self.render(&key, scene, now_us);
        }
    }

    /// Current wall-clock time (µs since the Unix epoch) from the driver's clock.
    pub(crate) fn now_wall_us(&self) -> u64 {
        self.portals.clock.now_us()
    }

    /// Submit to the bound full identity; service refusal never falls back to raw echo.
    pub(crate) fn submit_reply_for_tile(
        &mut self,
        tile_id: SceneId,
        text: String,
        submitted_at_wall_us: u64,
    ) -> PortalReplyOutcome {
        let Some(key) = self.key_for_tile(tile_id) else {
            return PortalReplyOutcome::NotPortal;
        };
        let Some(submission) = self.portals.submit_reply(&key, text, submitted_at_wall_us) else {
            return PortalReplyOutcome::Handled(None);
        };
        let result = submission.result;
        let pending_input_count = submission.pending_input_count;
        let pending_input_bytes = submission.pending_input_bytes;
        let feedback = match result {
            Ok(input_id) => PortalInputFeedback {
                projection_id: key.id.clone(),
                input_id,
                feedback_state: PortalInputFeedbackState::Accepted,
                error_code: None,
                pending_input_count,
                pending_input_bytes,
                status_summary: "portal input accepted".to_string(),
            },
            Err(error) => PortalInputFeedback {
                projection_id: key.id.clone(),
                input_id: String::new(),
                feedback_state: PortalInputFeedbackState::Rejected,
                error_code: Some(error),
                pending_input_count,
                pending_input_bytes,
                status_summary: "portal input rejected".to_string(),
            },
        };
        self.entry(&key).last_input_feedback = Some(feedback.clone());
        if feedback.feedback_state == PortalInputFeedbackState::Rejected
            && let Some(incarnation) = self.entries.get(&key).and_then(|entry| entry.incarnation)
            && let Some(mut hub) = self.lock_hub()
        {
            hub.mark_local_feedback(&key, incarnation);
        }
        PortalReplyOutcome::Handled(Some(feedback))
    }

    /// Restyle live bindings and repaint attached portals on the next drain.
    pub(crate) fn apply_token_map(&mut self, overrides: DesignTokenMap) {
        self.update_binding_tokens(overrides);
        if let Some(mut hub) = self.lock_hub() {
            hub.restyle_all();
        }
    }

    /// Queue the token-footprint calibration's fixed input.
    #[doc(hidden)]
    pub fn inject_input(&mut self, key: &PortalKey, id: &str, text: &str) -> bool {
        self.lock_hub()
            .is_some_and(|mut hub| hub.inject_input(key, id, text).is_ok())
    }

    #[cfg(test)]
    pub(crate) fn hub_mut(&self) -> MutexGuard<'_, PortalHub> {
        self.portals.hub.lock().expect("test hub")
    }

    /// Sweep and render under the caller's scene lock. New portals use the
    /// active tab, otherwise the first existing tab or a newly created Main tab.
    pub fn drain(
        &mut self,
        scene: &mut SceneGraph,
        input_processor: &mut InputProcessor,
        tab_id: Option<SceneId>,
    ) {
        if self.portals.hub.is_poisoned() {
            tracing::error!("portal hub poisoned; refusing drain without resetting drive state");
            return;
        }
        let now_us = self.now_wall_us();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.drain_inner(scene, input_processor, tab_id, now_us)
        }));
        if let Err(payload) = result {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic payload".to_string()
            };
            tracing::error!(
                error = %msg,
                "portal projection driver drain panicked — drive state reset"
            );
            if !self.portals.hub.is_poisoned() {
                self.entries.clear();
            }
        }
    }

    /// Default host tab; activation waits for successful tile creation.
    fn find_portal_host_tab(scene: &SceneGraph) -> Option<SceneId> {
        scene
            .tabs
            .values()
            .min_by_key(|t| t.display_order)
            .map(|t| t.id)
    }

    /// `drain` at a caller-supplied wall-clock instant, so tests are
    /// deterministic.
    fn drain_inner(
        &mut self,
        scene: &mut SceneGraph,
        input_processor: &mut InputProcessor,
        tab_id: Option<SceneId>,
        now_us: u64,
    ) {
        self.drawer.remember(scene);
        let (stale, transitions, due, placement) = {
            let Some(mut hub) = self.lock_hub() else {
                return;
            };
            let stale: Vec<_> = self
                .entries
                .iter()
                .filter(|(key, entry)| hub.incarnation(key) != entry.incarnation)
                .map(|(key, _)| key.clone())
                .collect();
            for (key, entry) in &self.entries {
                if let Some(read) = entry
                    .tile_scene_id
                    .and_then(|id| scene.overlay.portal_output_reads.get(&id))
                    && let Some(incarnation) = entry.incarnation
                {
                    hub.mark_read_through(key, incarnation, read.read_through);
                }
            }
            let transitions = hub.sweep(now_us);
            let due: Vec<_> = hub
                .take_due(now_us)
                .into_iter()
                .map(|due| {
                    let incarnation = hub
                        .incarnation(&due.key)
                        .expect("due portal is live under the same Hub guard");
                    (due, incarnation)
                })
                .collect();
            let placement = self.drawer.handoff(&mut hub, !due.is_empty());
            (stale, transitions, due, placement)
        };
        for key in stale {
            self.detach(&key, scene);
        }
        for transition in transitions {
            match transition {
                Transition::Degraded(key) => {
                    tracing::info!(portal = %key.id, "portal: agent idle — degraded");
                }
                Transition::Reclaimed(key) => {
                    tracing::info!(portal = %key.id, "portal: reclaimed after degraded window");
                    self.detach(&key, scene);
                }
            }
        }
        // A returning agent's orphaned lease must be Active again before
        // rendering: a render under an orphaned lease is rejected.
        self.sync_degradation(scene, false);

        for due in due {
            self.apply_due(due, scene, tab_id, now_us);
        }

        if let Some(saved) = placement {
            self.restore_drawer(saved);
        }
        self.sync_drawer(scene, now_us);
        self.sync_composer_statuses(scene, input_processor, now_us);
        input_processor.reconcile_portal_document_layouts(scene);
        self.sync_scroll_context_at(scene, now_us);

        // Orphan after rendering, so the degraded repaint lands first.
        self.sync_degradation(scene, true);
        self.forget_lost_surfaces(scene);
    }

    /// Reject a due batch replaced by clear/reattach before scene paint.
    fn apply_due(
        &mut self,
        (due, incarnation): (Due, u64),
        scene: &mut SceneGraph,
        tab_id: Option<SceneId>,
        now_us: u64,
    ) {
        let current = {
            let Some(hub) = self.lock_hub() else {
                return;
            };
            hub.incarnation(&due.key)
        };
        if current != Some(incarnation) {
            self.detach(&due.key, scene);
            return;
        }
        let entry = self.entry(&due.key);
        entry.incarnation = Some(incarnation);
        if entry.tile_scene_id.is_none() && !self.create_tile(&due.key, scene, tab_id) {
            return;
        }
        self.observe_conversation(&due.key, incarnation);
        // sync_drawer paints the selected conversation once after the batch.
        if self.active_conversation() != self.entries[&due.key].tile_scene_id {
            self.render(&due.key, scene, now_us);
        }
    }

    /// Snapshot the binding and its matching attachment under a single hub lock.
    fn render(&mut self, key: &PortalKey, scene: &mut SceneGraph, now_us: u64) {
        let Some(entry) = self.entries.get(key) else {
            return;
        };
        let (Some(tile_id), Some(incarnation)) = (entry.tile_scene_id, entry.incarnation) else {
            return;
        };
        let scrolled_up = scene.overlay.tile_follow_tail_at_tail.get(&tile_id) == Some(&false);
        if self.active_conversation() == Some(tile_id) {
            self.drawer.last_scrolled_up = Some((tile_id, scrolled_up));
        }
        let (state, published_outputs) = {
            let Some(hub) = self.lock_hub() else { return };
            if hub.incarnation(key) != Some(incarnation) {
                drop(hub);
                self.detach(key, scene);
                return;
            }
            let portal = hub.get(key).expect("incarnation checked above");
            let state = portal_state(
                key,
                tile_id,
                portal,
                entry,
                hub.limits().visible_bytes,
                scrolled_up,
            );
            (state, portal.published_outputs)
        };
        let entry = self.entries.get_mut(key).expect("entry ensured above");
        let Some(tile) = scene.tiles.get(&tile_id) else {
            return;
        };
        let viewport = Size {
            width: tile.bounds.width,
            height: tile.bounds.height,
        };
        let viewport = if viewport.width > 0.0 && viewport.height > 0.0 {
            viewport
        } else {
            DEFAULT_PORTAL_SIZE
        };
        let mut tokens = entry.tokens.clone();
        self.drawer.style(&mut tokens);
        let mut rendered = render(&state, &tokens, viewport, now_us);
        self.drawer
            .decorate(key, &state, &tokens, viewport, &mut rendered);
        if let Err(error) = apply_render(scene, entry, tile_id, rendered) {
            tracing::warn!(portal = %key.id, ?error, "portal scene render failed");
            return;
        }
        scene
            .overlay
            .portal_output_reads
            .entry(tile_id)
            .or_default()
            .latest = published_outputs;
        // The hub owns the wake and consumes it through the same due path as dirty content.
        if let Ok(mut hub) = self.portals.hub.lock() {
            hub.set_activity_cue_deadline(
                key,
                incarnation,
                activity_cue_clear_due_us(&state, now_us),
            );
        }
    }

    /// Create under a private lease. Failure preserves the Hub for a later retry.
    fn create_tile(
        &mut self,
        key: &PortalKey,
        scene: &mut SceneGraph,
        tab_id: Option<SceneId>,
    ) -> bool {
        let (host_tab, activate) = match tab_id {
            Some(tab) => (Some(tab), None),
            None => match Self::find_portal_host_tab(scene) {
                Some(tab) => (Some(tab), Some(tab)),
                // `create_tab` auto-activates when no tab is active.
                None => (scene.create_tab("Main", 0).ok(), None),
            },
        };
        let Some(host_tab) = host_tab else {
            tracing::warn!(portal = %key.id, "portal: no tab for a new portal tile");
            return false;
        };
        let Some(lease_id) = self.ensure_portal_lease(key, scene) else {
            tracing::warn!(portal = %key.id, "portal: no lease for a new portal tile");
            return false;
        };
        let min = resolve_portal_tokens(&self.token_overrides);
        if scene.display_area.width < min.window_min_width_px
            || scene.display_area.height < min.window_min_height_px
        {
            return false;
        }
        let bounds = self
            .drawer
            .bounds(scene)
            .unwrap_or_else(|| fresh_portal_bounds(scene, self.px_scale(), self.work_area));
        let z_order = next_portal_z_order(scene, host_tab);
        let entry = self.entry(key);
        match scene.create_tile(host_tab, PORTAL_DRIVER_NAMESPACE, lease_id, bounds, z_order) {
            Ok(tile_id) => {
                let _ = scene.register_tile_scroll_config(
                    tile_id,
                    TileScrollConfig {
                        scrollable_x: false,
                        scrollable_y: true,
                        content_width: None,
                        content_height: None,
                    },
                );
                entry.tile_scene_id = Some(tile_id);
                if let Some(tab) = activate {
                    let _ = scene.switch_active_tab(tab);
                }
                true
            }
            Err(e) => {
                tracing::warn!(portal = %key.id, error = ?e, "portal: tile creation failed");
                false
            }
        }
    }

    /// Grant only fresh bindings; inactive leases await terminal reconciliation.
    fn ensure_portal_lease(&mut self, key: &PortalKey, scene: &mut SceneGraph) -> Option<SceneId> {
        let entry = self.entry(key);
        if let Some(lease_id) = entry.scene_lease_id {
            if scene.lease_is_active(&lease_id) {
                return Some(lease_id);
            }
            return None;
        }
        let lease_id = scene.grant_lease(PORTAL_DRIVER_NAMESPACE, PORTAL_LEASE_TTL_MS);
        entry.scene_lease_id = Some(lease_id);
        Some(lease_id)
    }

    #[cfg(test)]
    fn degraded(&self, key: &PortalKey) -> bool {
        self.lock_hub()
            .is_some_and(|hub| hub.get(key).is_some_and(|p| p.degraded_since_us.is_some()))
    }

    /// Reconnect before painting a healthy portal, orphan after its degraded repaint.
    fn sync_degradation(&self, scene: &mut SceneGraph, degraded: bool) {
        let Some(hub) = self.lock_hub() else { return };
        if !degraded && hub.liveness_suspended() {
            return;
        }
        let changes: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                let lease = entry.scene_lease_id?;
                let portal = hub.get(key)?;
                (hub.incarnation(key) == entry.incarnation
                    && portal.degraded_since_us.is_some() == degraded)
                    .then_some((key, lease))
            })
            .collect();
        drop(hub);
        let now_ms = scene.now_millis();
        for (key, lease) in changes {
            if degraded && scene.lease_is_active(&lease) {
                if let Err(error) = scene.disconnect_lease(&lease, now_ms) {
                    tracing::warn!(portal = %key.id, ?error, "portal: lease orphan failed");
                }
            } else if !degraded && scene.lease_is_orphaned(&lease) {
                match scene.reconnect_lease(&lease, now_ms) {
                    Ok(()) => {
                        tracing::info!(portal = %key.id, "portal: lease reconnected — resumed")
                    }
                    Err(error) => {
                        tracing::warn!(portal = %key.id, ?error, "portal: lease reconnect failed")
                    }
                }
            }
        }
    }

    /// A portal whose lease the scene already ended (orphan grace or TTL
    /// expiry swept elsewhere) has lost its surface: reclaim it in the hub.
    fn forget_lost_surfaces(&mut self, scene: &SceneGraph) {
        let lost: Vec<PortalKey> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.lost(scene))
            .map(|(key, _)| key.clone())
            .collect();
        for key in lost {
            tracing::info!(portal = %key.id, "portal: surface lease ended — reclaimed");
            let Some(mut hub) = self.lock_hub() else {
                return;
            };
            // Do not reclaim a new attachment because the old surface expired.
            if hub.incarnation(&key) == self.entries[&key].incarnation {
                hub.reclaim(&key);
            }
            drop(hub);
            self.entries.remove(&key);
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use tze_hud_portal::hub::{PortalError, Publish};
    use tze_hud_scene::{Clock, NodeData, TestClock};

    /// The header marker line the scene renderer paints while the agent is
    /// actively appending (mirrors `render::PORTAL_ACTIVITY_MARKER_LINE`).
    const PORTAL_ACTIVITY_MARKER_TEXT: &str = "⋯ writing";
    const AGENT: &str = "agent";
    /// One hub render interval: drains this far apart always render.
    const FRAME_US: u64 = 100_000;

    fn key(id: &str) -> PortalKey {
        PortalKey::new(AGENT, id)
    }

    /// Direct `hud_publish` state transition at `now_us`.
    fn publish(driver: &mut PortalDriver, id: &str, text: &str, now_us: u64) {
        publish_for(driver, &key(id), text, now_us);
    }

    fn publish_for(driver: &PortalDriver, key: &PortalKey, text: &str, now_us: u64) {
        let unit = Publish {
            text: Some(text.into()),
            ..Publish::default()
        };
        driver
            .hub_mut()
            .publish(key, unit, now_us)
            .expect("publish accepted");
    }

    fn hold(
        driver: &mut PortalDriver,
        agent: &str,
        id: &str,
        ttl_ms: u64,
        now_us: u64,
    ) -> Result<(), PortalError> {
        driver
            .hub_mut()
            .hold(&PortalKey::new(agent, id), ttl_ms, now_us)
    }

    fn scene() -> (PortalDriver, SceneGraph, SceneId, InputProcessor) {
        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab = scene.create_tab("Main", 0).unwrap();
        (
            PortalDriver::new(PortalHandle::default()),
            scene,
            tab,
            InputProcessor::new(),
        )
    }

    /// Driver and scene sharing one `TestClock`, as the harnesses run them.
    fn clocked() -> (PortalDriver, SceneGraph, SceneId, InputProcessor, TestClock) {
        let clock = TestClock::new(1_000);
        let driver = PortalDriver::new(PortalHandle::new(
            PortalHub::default(),
            Arc::new(clock.clone()),
        ));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, Arc::new(clock.clone()));
        let tab = scene.create_tab("Main", 0).unwrap();
        (driver, scene, tab, InputProcessor::new(), clock)
    }

    fn tile(driver: &PortalDriver, id: &str) -> SceneId {
        driver.entries[&key(id)]
            .tile_scene_id
            .expect("drain created the portal tile")
    }

    fn lease(driver: &PortalDriver, id: &str) -> SceneId {
        driver.entries[&key(id)]
            .scene_lease_id
            .expect("portal lease")
    }

    fn submit(
        driver: &mut PortalDriver,
        tile_id: SceneId,
        text: &str,
        now_us: u64,
    ) -> PortalInputFeedback {
        match driver.submit_reply_for_tile(tile_id, text.to_string(), now_us) {
            PortalReplyOutcome::Handled(Some(feedback)) => feedback,
            outcome => panic!("expected portal feedback, got {outcome:?}"),
        }
    }

    /// All painted text in the portal subtree.
    fn tile_markdown(scene: &SceneGraph, tile_id: SceneId) -> String {
        fn collect(scene: &SceneGraph, node_id: SceneId, output: &mut String) {
            let node = scene.nodes.get(&node_id).expect("node id must resolve");
            if let NodeData::TextMarkdown(text) = &node.data {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&text.content);
            }
            for child in &node.children {
                collect(scene, *child, output);
            }
        }
        let root_id = scene.tiles[&tile_id]
            .root_node
            .expect("portal tile must have a painted root node");
        let mut output = String::new();
        collect(scene, root_id, &mut output);
        assert!(!output.is_empty(), "portal subtree must paint text content");
        output
    }

    #[test]
    fn portal_composer_submission_enters_pending_input_queue_and_can_be_acknowledged() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "assistant is ready", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        let handle = driver.portal_handle();
        let clone = driver.portal_handle();
        assert!(Arc::ptr_eq(&handle.hub, &clone.hub));
        assert!(Arc::ptr_eq(&handle.clock, &clone.clock));
        let ready = handle.input_notify(AGENT).unwrap();
        assert!(Arc::ptr_eq(&ready, &clone.input_notify(AGENT).unwrap()));
        let other_ready = handle.input_notify("another-agent").unwrap();
        assert!(!Arc::ptr_eq(&ready, &other_ready));
        let mut notified = std::pin::pin!(ready.notified());
        assert!(!notified.as_mut().enable());
        let mut other_notified = std::pin::pin!(other_ready.notified());
        assert!(!other_notified.as_mut().enable());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(notified.as_mut(), &mut context).is_pending());

        let feedback = submit(
            &mut driver,
            tile_id,
            "please summarize the current diff",
            1_000,
        );
        assert_eq!(feedback.feedback_state, PortalInputFeedbackState::Accepted);
        assert_eq!(feedback.pending_input_count, 1);
        assert!(std::future::Future::poll(notified.as_mut(), &mut context).is_ready());
        assert!(std::future::Future::poll(other_notified.as_mut(), &mut context).is_pending());
        {
            let hub = handle
                .hub
                .try_lock()
                .expect("notified input can be inspected after submission");
            let portal = hub.get(&key("p")).unwrap();
            assert_eq!(portal.inputs.len(), 1);
            assert_eq!(
                portal.replies.back().unwrap().text,
                "please summarize the current diff"
            );
        }

        let poll = |driver: &mut PortalDriver, ack: Vec<String>, now_us| {
            driver.hub_mut().poll_input(AGENT, &ack, None, now_us)
        };
        let batch = poll(&mut driver, Vec::new(), 1_100);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].text, "please summarize the current diff");
        assert_eq!(batch.items[0].portal, "p");
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + FRAME_US - 1);
        let polled_content = tile_markdown(&scene, tile_id);
        assert!(
            polled_content.contains("Sent · awaiting ack") && !polled_content.contains("Delivered"),
            "polled-but-unacked must not claim Delivered: {polled_content}"
        );
        assert!(
            poll(&mut driver, vec![batch.items[0].id.clone()], 1_200)
                .items
                .is_empty()
        );

        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + 2 * FRAME_US);
        let content = tile_markdown(&scene, tile_id);
        assert!(content.contains("Delivered"), "{content}");
        assert!(
            content.contains("please summarize"),
            "the reply is echoed: {content}"
        );

        let mut rejected_notify = std::pin::pin!(ready.notified());
        assert!(!rejected_notify.as_mut().enable());
        let input_limit = driver.hub_mut().limits().input_item_bytes;
        let too_large = "x".repeat(input_limit + 1);
        let rejected_at = 200 + 3 * FRAME_US;
        let rejected = submit(&mut driver, tile_id, &too_large, rejected_at);
        assert_eq!(rejected.feedback_state, PortalInputFeedbackState::Rejected);
        assert_eq!(
            rejected.error_code,
            Some(tze_hud_portal::PortalError::TooLarge { limit: input_limit })
        );
        assert_eq!(rejected.pending_input_count, 0);
        assert!(std::future::Future::poll(rejected_notify.as_mut(), &mut context).is_pending());
        let hub = handle
            .hub
            .try_lock()
            .expect("rejected submission releases hub");
        assert_eq!(hub.get(&key("p")).unwrap().replies.len(), 1);
        assert!(hub.get(&key("p")).unwrap().inputs.is_empty());
        assert!(hub.next_deadline().unwrap().at_us <= rejected_at);
        drop(hub);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), rejected_at);
        let content = tile_markdown(&scene, tile_id);
        assert!(
            content.contains("not sent") && content.contains("message too long"),
            "{content}"
        );
        assert!(
            !content.contains(&too_large),
            "a refused reply has no success echo"
        );
        let painted_at = || {
            handle
                .hub
                .lock()
                .unwrap()
                .get(&key("p"))
                .unwrap()
                .last_render_us
        };
        assert_eq!(painted_at(), Some(rejected_at));
        driver.drain_inner(&mut scene, &mut processor, Some(tab), rejected_at + 1);
        assert_eq!(
            painted_at(),
            Some(rejected_at),
            "local feedback urgency is consumed once"
        );

        // Nearby keys must retain independent tile routing and public input
        // identities through updates, ACKs, selective clear and reconnect.
        let pairs = [
            [
                PortalKey::new(format!("{}x", "a".repeat(256)), "p".repeat(128)),
                PortalKey::new(format!("{}y", "a".repeat(256)), "p".repeat(128)),
            ],
            [
                PortalKey::new("a".repeat(128), format!("{}x", "p".repeat(127))),
                PortalKey::new("a".repeat(128), format!("{}y", "p".repeat(127))),
            ],
            [PortalKey::new("a/b", "c"), PortalKey::new("a", "b/c")],
        ];
        for keys in pairs {
            let (mut driver, mut scene, tab, mut processor, _clock) = clocked();
            for (i, key) in keys.iter().enumerate() {
                publish_for(&driver, key, &format!("initial-{i}"), 100);
            }
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
            let tiles: [_; 2] =
                std::array::from_fn(|i| driver.entries[&keys[i]].tile_scene_id.unwrap());
            let identities: [_; 2] = std::array::from_fn(|i| {
                scene
                    .portal_surface(tiles[i])
                    .unwrap()
                    .identity
                    .session_id
                    .clone()
            });
            let cleared_lease = driver.entries[&keys[0]].scene_lease_id.unwrap();
            let original_incarnation = driver.hub_mut().incarnation(&keys[0]);
            assert_ne!(tiles[0], tiles[1]);
            assert_ne!(identities[0], identities[1]);
            for (i, key) in keys.iter().enumerate() {
                publish_for(&driver, key, &format!("updated-{i}"), 300);
            }
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + FRAME_US);
            let mut input_ids = Vec::new();
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(driver.entries[key].tile_scene_id, Some(tiles[i]));
                assert_eq!(
                    scene.portal_surface(tiles[i]).unwrap().identity.session_id,
                    identities[i]
                );
                let content = tile_markdown(&scene, tiles[i]);
                assert!(content.contains(&format!("updated-{i}")));
                assert!(!content.contains(&format!("updated-{}", 1 - i)));
                let feedback = submit(
                    &mut driver,
                    tiles[i],
                    &format!("reply-{i}"),
                    200 + FRAME_US + 1,
                );
                assert_eq!(feedback.feedback_state, PortalInputFeedbackState::Accepted);
                assert_eq!(feedback.projection_id, key.id);
                input_ids.push(feedback.input_id);
            }
            assert_ne!(input_ids[0], input_ids[1]);
            for (i, key) in keys.iter().enumerate() {
                let foreign_ack = if key.agent != keys[1 - i].agent {
                    vec![input_ids[1 - i].clone()]
                } else {
                    Vec::new()
                };
                let batch =
                    driver
                        .hub_mut()
                        .poll_input(&key.agent, &foreign_ack, None, 200 + FRAME_US + 2);
                assert_eq!(
                    batch.items.len(),
                    keys.iter().filter(|k| k.agent == key.agent).count()
                );
                for item in batch.items {
                    let owner = keys
                        .iter()
                        .position(|k| k.agent == key.agent && k.id == item.portal)
                        .expect("poll returns the full public portal id for this agent");
                    assert_eq!(item.text, format!("reply-{owner}"));
                    assert_eq!(item.id, input_ids[owner]);
                }
            }
            assert!(
                driver
                    .hub_mut()
                    .poll_input("unrelated-agent", &input_ids, None, 200 + FRAME_US + 3)
                    .items
                    .is_empty()
            );
            driver
                .hub_mut()
                .poll_input(&keys[0].agent, &input_ids[..1], None, 200 + FRAME_US + 4);
            {
                let hub = driver.hub_mut();
                assert!(hub.get(&keys[0]).unwrap().inputs.is_empty());
                assert_eq!(hub.get(&keys[1]).unwrap().inputs.len(), 1);
            }

            driver.hub_mut().clear(&keys[0]).unwrap();
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + 2 * FRAME_US);
            assert!(!driver.entries.contains_key(&keys[0]));
            assert!(!scene.tiles.contains_key(&tiles[0]));
            assert!(scene.portal_surface(tiles[0]).is_none());
            assert!(!scene.lease_is_active(&cleared_lease));
            assert_eq!(driver.entries[&keys[1]].tile_scene_id, Some(tiles[1]));
            assert_eq!(
                scene.portal_surface(tiles[1]).unwrap().identity.session_id,
                identities[1]
            );
            let peer_content = tile_markdown(&scene, tiles[1]);
            assert!(peer_content.contains("updated-1"));
            assert!(peer_content.contains("reply-1"));
            assert!(!peer_content.contains("reply-0"));
            assert_eq!(driver.hub_mut().get(&keys[1]).unwrap().inputs.len(), 1);

            // A reconnect inside grace retains its existing tile and alias.
            assert!(driver.hub_mut().degrade(&keys[1], 200 + 2 * FRAME_US + 1));
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + 3 * FRAME_US);
            assert_eq!(
                scene.portal_surface(tiles[1]).unwrap().identity.session_id,
                identities[1]
            );
            publish_for(&driver, &keys[1], "reconnected", 200 + 3 * FRAME_US + 1);
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + 4 * FRAME_US);
            assert_eq!(driver.entries[&keys[1]].tile_scene_id, Some(tiles[1]));
            assert_eq!(
                scene.portal_surface(tiles[1]).unwrap().identity.session_id,
                identities[1]
            );
            assert!(tile_markdown(&scene, tiles[1]).contains("reconnected"));
            let pending =
                driver
                    .hub_mut()
                    .poll_input(&keys[1].agent, &[], None, 200 + 4 * FRAME_US + 1);
            assert_eq!(pending.items.len(), 1);
            assert_eq!(pending.items[0].portal, keys[1].id);
            assert_eq!(pending.items[0].text, "reply-1");
            assert!(
                driver
                    .hub_mut()
                    .poll_input(
                        &keys[1].agent,
                        &input_ids[1..],
                        None,
                        200 + 4 * FRAME_US + 2
                    )
                    .items
                    .is_empty()
            );

            publish_for(
                &driver,
                &keys[0],
                "fresh-attachment",
                200 + 4 * FRAME_US + 3,
            );
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + 5 * FRAME_US);
            let fresh_tile = driver.entries[&keys[0]].tile_scene_id.unwrap();
            assert_ne!(fresh_tile, tiles[0]);
            assert_ne!(driver.hub_mut().incarnation(&keys[0]), original_incarnation);
            let fresh_surface = scene.portal_surface(fresh_tile).unwrap();
            fresh_surface.validate_structure().unwrap();
            assert_ne!(fresh_surface.identity.session_id, identities[0]);
            assert!(tile_markdown(&scene, fresh_tile).contains("fresh-attachment"));
            assert!(!tile_markdown(&scene, fresh_tile).contains("updated-0"));
            assert!(driver.hub_mut().get(&keys[0]).unwrap().inputs.is_empty());
            assert!(driver.key_for_tile(tiles[0]).is_none());
            assert_eq!(
                scene.portal_surface(tiles[1]).unwrap().identity.session_id,
                identities[1]
            );
        }
    }

    /// FrameReady carries actual shaped metrics; tests below inject that seam.
    /// The compositor regression proves the metrics against its actual buffer.
    pub(crate) fn measured_panes(scene: &mut SceneGraph, tile: SceneId, output: f32, input: f32) {
        let size = (
            scene.tiles[&tile].bounds.width,
            scene.tiles[&tile].bounds.height,
        );
        let docs: Vec<_> = scene
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                let pane = scene.portal_document_kind(tile, *id)?;
                let tze_hud_scene::NodeData::TextMarkdown(source) = &node.data else {
                    return None;
                };
                Some((*id, pane, source.clone()))
            })
            .collect();
        for (id, pane, source) in docs {
            let input_pane = pane == tze_hud_scene::PortalPartKind::Composer;
            let height = if input_pane { input } else { output };
            scene.overlay.portal_document_layouts.insert(
                (tile, pane),
                tze_hud_scene::PortalDocumentLayout {
                    node_id: id,
                    signature: [if input_pane { 1 } else { 2 }; 32],
                    content: source.content.clone().into(),
                    source,
                    tile_size: size,
                    font_scale: scene.tile_font_scale(tile),
                    height,
                    viewport: Rect::new(0.0, 0.0, 100.0, 100.0),
                    line_height: 20.0,
                    rows: Default::default(),
                    reading: Default::default(),
                },
            );
        }
    }

    /// Layout arrives on a later drain without another publish. Stale snapshots
    /// and repeated identical measurements must never move the reading position.
    #[test]
    fn drain_render_portal_notify_tile_content_appended_wiring() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "line-0", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        assert!(scene.tile_scroll_config(tile_id).is_some());
        assert_eq!(scene.tile_scroll_offset_local(tile_id).1, 0.0);
        measured_panes(&mut scene, tile_id, 900.0, 500.0);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 300);
        assert_eq!(scene.tile_scroll_offset_local(tile_id).1, 800.0);
        assert_eq!(scene.portal_input_scroll_offset(tile_id).1, 400.0);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 350);
        measured_panes(&mut scene, tile_id, 900.0, 500.0);
        let epoch = scene.geometry_epoch;
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 400);
        assert_eq!(
            scene.geometry_epoch, epoch,
            "settled metrics schedule no frame"
        );
        // A current node ID alone is insufficient: same-node style changes
        // invalidate an older measured frame before the next render arrives.
        let output = (tile_id, tze_hud_scene::PortalPartKind::Transcript);
        let saved = scene.overlay.portal_document_layouts[&output].clone();
        let stale = scene
            .overlay
            .portal_document_layouts
            .get_mut(&output)
            .unwrap();
        stale.signature = [9; 32];
        stale.height = 200.0;
        let NodeData::TextMarkdown(text) = &mut scene.nodes.get_mut(&saved.node_id).unwrap().data
        else {
            unreachable!()
        };
        text.font_size_px += 1.0;
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 450);
        assert_eq!(
            scene.tile_scroll_offset_local(tile_id).1,
            800.0,
            "stale same-node style rejected"
        );
        scene.nodes.get_mut(&saved.node_id).unwrap().data =
            NodeData::TextMarkdown(saved.source.clone());
        scene.overlay.portal_document_layouts.insert(output, saved);
        publish(&mut driver, "p", "new source", 500);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 350 + FRAME_US);
        assert_eq!(scene.tile_unread_count(tile_id), 1);
        assert_eq!(
            scene.tile_scroll_offset_local(tile_id).1,
            800.0,
            "old node metrics rejected"
        );
        for (i, (width, height)) in [(513.25, 337.75), (401.5, 322.125)].into_iter().enumerate() {
            scene
                .update_tile_bounds(
                    tile_id,
                    Rect::new(0.0, 0.0, width, height),
                    PORTAL_DRIVER_NAMESPACE,
                )
                .unwrap();
            publish(&mut driver, "p", "reflow", 300_000 + i as u64 * FRAME_US);
            driver.drain_inner(
                &mut scene,
                &mut processor,
                Some(tab),
                400_000 + i as u64 * FRAME_US,
            );
            let surface = scene.portal_surface(tile_id).unwrap();
            assert_eq!(surface.parts[0].bounds.width, width);
            assert_eq!(surface.parts[0].bounds.height, height);
        }
    }

    /// INPUT history has its own range; typing reset cannot move OUTPUT.
    #[test]
    fn drain_render_portal_height_accounting_includes_input_history() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "output", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        for i in 0..10 {
            submit(&mut driver, tile_id, &format!("reply {i}"), 300 + i);
        }
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + FRAME_US);
        measured_panes(&mut scene, tile_id, 100.0, 900.0);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 201 + FRAME_US);
        assert_eq!(scene.tile_scroll_offset_local(tile_id).1, 0.0);
        assert_eq!(scene.portal_input_scroll_offset(tile_id).1, 800.0);
        processor.reset_portal_input_scroll_to_tail(tile_id, &mut scene);
        assert_eq!(scene.tile_scroll_offset_local(tile_id).1, 0.0);
    }

    /// 3.3 — `notify_tile_content_appended` on a scrolled-back tile must
    /// NOT change the scroll offset (InputProcessor enforces this; driver just calls it).
    #[test]
    fn scrolled_back_tile_offset_is_stable_on_append() {
        use tze_hud_input::ScrollEvent;

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("portal-agent", 60_000);
        let viewport_h = 200.0_f32;
        let tile_id = scene
            .create_tile(
                tab_id,
                "portal-agent",
                lease_id,
                Rect::new(0.0, 0.0, 600.0, viewport_h),
                1,
            )
            .unwrap();
        scene
            .register_tile_scroll_config(
                tile_id,
                TileScrollConfig {
                    scrollable_x: false,
                    scrollable_y: true,
                    content_width: None,
                    content_height: None,
                },
            )
            .unwrap();

        let mut processor = InputProcessor::new();

        // Prime at-tail with large content.
        let line_h = 18.2_f32;
        let large_content = viewport_h * 5.0;
        processor.notify_tile_content_appended(
            tile_id,
            large_content,
            viewport_h,
            line_h,
            &mut scene,
        );

        // User scrolls back.  The tile occupies (0,0)→(600,200); use (300,100)
        // as the event coordinate so hit-testing resolves to this tile.
        let scroll_ev = ScrollEvent {
            x: 300.0,
            y: 100.0,
            delta_x: 0.0,
            delta_y: -50.0,
        };
        processor.process_scroll_event(&scroll_ev, &mut scene);

        let (_, pre_y) = scene.tile_scroll_offset_local(tile_id);

        // 3.3: another append must NOT change the scrolled-back position.
        let changed = processor.notify_tile_content_appended(
            tile_id,
            large_content + line_h,
            viewport_h,
            line_h,
            &mut scene,
        );

        let (_, post_y) = scene.tile_scroll_offset_local(tile_id);

        assert!(!changed, "scrolled-back tile must not advance after append");
        assert!(
            (post_y - pre_y).abs() < f32::EPSILON,
            "scroll offset must be unchanged; pre={pre_y} post={post_y}"
        );
    }

    #[test]
    fn apply_token_map_propagates_to_drive_state() {
        let font = |driver: &PortalDriver, id: &str| {
            driver.entries[&key(id)].tokens.transcript_font_size_px
        };
        let tokens = |size: &str| {
            let mut map = DesignTokenMap::new();
            map.insert("portal.transcript.font_size".to_string(), size.to_string());
            map
        };
        let (mut driver, mut scene, tab, mut processor) = scene();
        driver.apply_token_map(tokens("32"));
        publish(&mut driver, "pre", "x", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        assert_eq!(
            font(&driver, "pre"),
            32.0,
            "a new portal takes the current tokens"
        );

        let _ = driver.hub_mut().take_due(300);
        assert!(driver.hub_mut().take_due(301).is_empty(), "idle");
        driver.apply_token_map(tokens("48"));
        assert_eq!(
            font(&driver, "pre"),
            48.0,
            "a live portal picks up new tokens"
        );
        assert_eq!(
            driver.hub_mut().take_due(302).len(),
            1,
            "and repaints at once, without new content"
        );
    }

    #[test]
    fn handoff_keeps_selection_geometry_transcript_and_unacked_reply_for_retained_owners() {
        let (mut old, mut scene, tab, mut input) = scene();
        publish(&mut old, "a", "background", 1);
        publish(&mut old, "z", "selected", 2);
        publish_for(&old, &PortalKey::new("revoked", "c"), "excluded", 3);
        hold(&mut old, AGENT, "z", 90_000, 4).unwrap();
        old.drain_inner(&mut scene, &mut input, Some(tab), 5);
        let id = tile(&old, "z");
        old.drawer_action(&mut scene, DrawerAction::Select(id));
        let moved = Rect::new(23., 51., 930., 740.);
        scene.tiles.get_mut(&id).unwrap().bounds = moved;
        old.drain_inner(&mut scene, &mut input, Some(tab), 6);
        let owners = [AGENT.to_owned(), "revoked".to_owned()].into();
        let wire = {
            let mut hub = old.hub_mut();
            hub.submit_reply(&key("z"), "original".into(), 7).unwrap();
            assert_eq!(hub.poll_input(AGENT, &[], None, 8).items.len(), 1);
            serde_json::to_vec(&hub.handoff(&owners)).unwrap()
        };
        let (mut new, mut scene, tab, mut input) = self::scene();
        let data = serde_json::from_slice(&wire).unwrap();
        let owners = [AGENT.to_owned()].into();
        new.hub_mut().restore_handoff(&owners, data, 9);
        new.drain_inner(&mut scene, &mut input, Some(tab), 10);
        let selected = tile(&new, "z");
        assert_eq!(new.active_conversation(), Some(selected));
        assert_eq!(scene.tiles[&selected].bounds, moved);
        assert!(tile_markdown(&scene, selected).contains("selected"));
        let mut hub = new.hub_mut();
        assert!(hub.list("revoked").is_empty());
        assert_eq!(hub.get(&key("z")).unwrap().hold_until_us, Some(90_000_004));
        let reply = hub.poll_input(AGENT, &[], None, 11).items.remove(0);
        assert_eq!(reply.text, "original");
        let fresh = hub.submit_reply(&key("z"), "next".into(), 12).unwrap();
        let remaining = hub.poll_input(AGENT, &[reply.id], None, 13);
        assert_eq!(remaining.items.len(), 1);
        assert_eq!(remaining.items[0].id, fresh);
    }

    #[test]
    fn drain_paints_published_transcript_onto_tile() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "UNIQUE-TRANSCRIPT-MARKER-42", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        assert!(
            tile_markdown(&scene, tile_id).contains("UNIQUE-TRANSCRIPT-MARKER-42"),
            "the create drain paints the first publish (the grey-tile bug)"
        );

        publish(&mut driver, "p", "SECOND-TRANSCRIPT-MARKER-99", 300);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + FRAME_US);
        assert!(tile_markdown(&scene, tile_id).contains("SECOND-TRANSCRIPT-MARKER-99"));
        assert_eq!(scene.tile_count(), 1);

        // Both names are valid Hub inputs, even when their prefixed descriptor
        // identity exceeds the scene's separate 256-byte limit.
        let long_key = PortalKey::new("a".repeat(128), "p".repeat(128));
        publish_for(&driver, &long_key, "LONG-IDENTITY-TRANSCRIPT", 300);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + 2 * FRAME_US);
        let long_tile = driver.entries[&long_key].tile_scene_id.unwrap();
        assert!(tile_markdown(&scene, long_tile).contains("LONG-IDENTITY-TRANSCRIPT"));
    }

    #[test]
    fn drain_declares_first_class_portal_surface_on_tile() {
        use tze_hud_scene::types::{PortalDisplayState, PortalPartKind};

        // Byte boundaries, configured agents (which have no pairing-name cap),
        // and the formerly ambiguous delimiter pair all use the real drain.
        let cases = [
            (key("p"), false),
            (PortalKey::new("a".repeat(106), "p".repeat(128)), false),
            (PortalKey::new("a".repeat(107), "p".repeat(128)), true),
            (PortalKey::new("a".repeat(128), "p".repeat(128)), true),
            (
                PortalKey::new("é".repeat(64), format!("{}é", "界".repeat(42))),
                true,
            ),
            (PortalKey::new("configured-agent".repeat(32), "p"), true),
            (PortalKey::new("a/b", "c"), true),
            (PortalKey::new("a", "b/c"), false),
        ];
        let mut identities = std::collections::HashSet::new();
        for (portal_key, alias) in cases {
            let (mut driver, mut scene, tab, mut processor) = scene();
            publish_for(&driver, &portal_key, "hello surface", 100);
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
            let tile_id = driver.entries[&portal_key].tile_scene_id.unwrap();

            let surface = scene
                .portal_surface(tile_id)
                .expect("drain must declare a first-class portal surface on the tile");
            surface
                .validate_structure()
                .expect("bounded identity is a valid surface");
            let legacy = format!(
                "text-stream://portal/{}/{}",
                portal_key.agent, portal_key.id
            );
            let expected_identity = if alias {
                format!("text-stream://portal-tile/{tile_id}")
            } else {
                legacy
            };
            assert_eq!(surface.identity.session_id, expected_identity);
            assert_eq!(surface.identity.display_name, portal_key.id);
            assert!(surface.identity.session_id.len() <= 256);
            assert!(identities.insert(surface.identity.session_id.clone()));
            for expected in [
                PortalPartKind::Frame,
                PortalPartKind::Header,
                PortalPartKind::Composer,
                PortalPartKind::Transcript,
                PortalPartKind::Divider,
            ] {
                assert!(
                    surface.parts.iter().any(|part| part.kind == expected),
                    "native expanded surface must declare {expected:?}"
                );
            }
            assert_eq!(surface.display_state, PortalDisplayState::Expanded);

            let root_id = scene.tiles[&tile_id].root_node.expect("root painted");
            let root = &scene.nodes[&root_id];
            assert!(
                matches!(root.data, NodeData::SolidColor(_)),
                "production drain must materialize the native frame root"
            );
            let child_text: Vec<&str> = root
                .children
                .iter()
                .filter_map(|id| match &scene.nodes.get(id)?.data {
                    NodeData::TextMarkdown(text) => Some(text.content.as_str()),
                    _ => None,
                })
                .collect();
            assert!(!child_text.contains(&"INPUT") && !child_text.contains(&"OUTPUT"));
            assert!(child_text.iter().any(|text| text.contains("hello surface")));
            let composer = root
                .children
                .iter()
                .find_map(|id| match &scene.nodes[id].data {
                    NodeData::HitRegion(region) if region.accepts_composer_input => {
                        Some((*id, region))
                    }
                    _ => None,
                })
                .expect("native composer hit region is attached to the root");
            assert!(composer.1.accepts_focus && composer.1.accepts_pointer);
            assert_eq!(
                composer.1.interaction_id,
                format!("{expected_identity}-composer")
            );
            let bounds = composer.1.bounds;
            assert!(
                matches!(scene.hit_test(scene.tiles[&tile_id].bounds.x+bounds.x + 1.0, scene.tiles[&tile_id].bounds.y+bounds.y + 1.0), tze_hud_scene::HitResult::NodeHit { node_id, .. } if node_id == composer.0)
            );
        }

        let driver = PortalDriver::new(PortalHandle::default());
        for invalid_id in ["p".repeat(129), "界".repeat(43)] {
            assert_eq!(
                driver.hub_mut().publish(
                    &PortalKey::new("configured-agent".repeat(32), invalid_id),
                    Publish {
                        display_name: None,
                        text: Some("rejected".into()),
                        key: None,
                        expects_reply: false,
                        status: None
                    },
                    100,
                ),
                Err(PortalError::InvalidArgument),
                "aliasing does not relax the public portal-id byte limit"
            );
        }
    }

    /// Unread survives local/degraded repaints until the viewer reads output.
    #[test]
    fn drain_then_render_surfaces_live_unread_count() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        for i in 0..3 {
            publish(&mut driver, "p", &format!("line-{i}"), 100 + i);
        }
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        let content = tile_markdown(&scene, tile_id);
        assert!(content.contains("3 unread"), "{content}");
        assert!(content.contains("─── unread ───"), "{content}");

        assert!(driver.hub_mut().degrade(&key("p"), 300));
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + FRAME_US);
        let content = tile_markdown(&scene, tile_id);
        assert!(
            content.contains("3 unread"),
            "degraded repaint keeps it: {content}"
        );
        measured_panes(&mut scene, tile_id, 100.0, 100.0);
        processor.reconcile_portal_document_layouts(&mut scene);
        publish(&mut driver, "p", "racing unseen output", 400);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 400 + FRAME_US);
        assert_eq!(scene.tile_unread_count(tile_id), 1);
        measured_panes(&mut scene, tile_id, 100.0, 100.0);
        processor.reconcile_portal_document_layouts(&mut scene);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 401 + FRAME_US);
        assert_eq!(scene.tile_unread_count(tile_id), 0);
        scene.set_tile_follow_tail_at_tail(tile_id, false);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 402 + FRAME_US);
        assert_eq!(
            scene.tile_unread_count(tile_id),
            0,
            "backscroll cannot resurrect read output"
        );
    }

    /// A portal renders even with no active tab: into the first
    /// tab, activated only once the tile exists, or into a new "Main" tab.
    #[test]
    fn drain_with_no_active_tab_activates_tab_and_paints() {
        for (width, height, expected) in [
            (1920.0, 1080.0, (1440.0, 1080.0)),
            (1280.0, 720.0, (1280.0, 720.0)),
            (2560.0, 1440.0, (1440.0, 1080.0)),
        ] {
            for (id, marker, existing_tab) in [
                ("p1", "NO-ACTIVE-TAB-MARKER-1", true),
                ("p2", "NO-TABS-MARKER-2", false),
            ] {
                let mut driver = PortalDriver::new(PortalHandle::default());
                let mut scene = SceneGraph::new(width, height);
                let main = existing_tab.then(|| scene.create_tab("Main", 0).unwrap());
                scene.active_tab = None; // a widget-less default tab boots inactive
                let mut processor = InputProcessor::new();
                publish(&mut driver, id, marker, 100);
                driver.drain_inner(&mut scene, &mut processor, None, 200);
                assert!(scene.active_tab.is_some());
                if let Some(main) = main {
                    assert_eq!(scene.active_tab, Some(main));
                }
                assert_eq!(scene.tabs.len(), 1, "exactly one default tab created");
                let tile_id = tile(&driver, id);
                assert!(tile_markdown(&scene, tile_id).contains(marker));
                let bounds = scene.tiles[&tile_id].bounds;
                assert_eq!((bounds.width, bounds.height), expected);
                assert!(bounds.is_within(&scene.display_area));
                assert_eq!(scene.tile_font_scale(tile_id), 1.0);
            }
        }
    }

    #[test]
    fn create_portal_tile_failure_does_not_mutate_active_tab() {
        for (width, height, scale, min_width, min_height) in [
            (1.0, 1.0, "1", "240", "160"),
            (479.0, 319.0, "2", "240", "160"),
            (600.0, 360.0, "2", "320", "200"),
        ] {
            let mut driver = PortalDriver::new(PortalHandle::default());
            driver.update_binding_tokens(DesignTokenMap::from([
                ("runtime.px_scale".into(), scale.into()),
                ("portal.window.min_width_px".into(), min_width.into()),
                ("portal.window.min_height_px".into(), min_height.into()),
            ]));
            let mut scene = SceneGraph::new(width, height);
            scene.create_tab("Main", 0).unwrap();
            scene.active_tab = None;
            let mut processor = InputProcessor::new();
            publish(&mut driver, "p", "hello", 100);
            driver.drain_inner(&mut scene, &mut processor, None, 200);
            assert_eq!(scene.active_tab, None, "a publish must not activate a tab");
            assert!(driver.entries[&key("p")].tile_scene_id.is_none());
            assert_eq!(scene.tile_count(), 0);
            let original_lease = lease(&driver, "p");
            scene.display_area = Rect::new(10.0, 20.0, 1920.0, 1080.0);
            publish(&mut driver, "p", "retry", 200 + FRAME_US);
            driver.drain_inner(&mut scene, &mut processor, None, 200 + FRAME_US);
            assert_eq!(scene.tile_count(), 1);
            assert_eq!(lease(&driver, "p"), original_lease);
            // 1440x1080 dp at 2 px/dp clamps to the whole 1920x1080 work area.
            let expected = if scale == "1" {
                Rect::new(250.0, 20.0, 1440.0, 1080.0)
            } else {
                Rect::new(10.0, 20.0, 1920.0, 1080.0)
            };
            assert_eq!(scene.tiles[&tile(&driver, "p")].bounds, expected);
        }
    }

    /// The default portal size is logical dp: it scales with physical px per
    /// dp and clamps to the work area; a saved drawer rect is kept as is.
    #[test]
    fn default_portal_rect_is_dp_scaled_and_clamped_to_work_area() {
        for (scale, area, expected) in [
            ("1", (3840.0, 2160.0), (1440.0, 1080.0)),
            ("1.5", (3840.0, 2160.0), (2160.0, 1620.0)),
            ("2", (3840.0, 2160.0), (2880.0, 2160.0)),
            ("2", (5120.0, 2880.0), (2880.0, 2160.0)),
            ("1.5", (1366.0, 728.0), (1366.0, 728.0)),
            ("1", (1280.0, 720.0), (1280.0, 720.0)),
        ] {
            let mut driver = PortalDriver::new(PortalHandle::default());
            driver.update_binding_tokens(DesignTokenMap::from([(
                "runtime.px_scale".into(),
                scale.into(),
            )]));
            let mut scene = SceneGraph::new(area.0, area.1);
            let tab = scene.create_tab("Main", 0).unwrap();
            let mut processor = InputProcessor::new();
            publish(&mut driver, "p", "hello", 100);
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
            let bounds = scene.tiles[&tile(&driver, "p")].bounds;
            assert_eq!((bounds.width, bounds.height), expected, "scale {scale}");
            assert!(bounds.is_within(&scene.display_area));
            assert_eq!(bounds.x, (area.0 - expected.0) / 2.0, "centred");
        }
        // A taskbar-excluding work area smaller than the display bounds and
        // centres the default; the composer stays above the taskbar.
        for (scale, area, work, expected) in [
            (
                "1.5",
                (2560.0, 1440.0),
                Rect::new(0.0, 0.0, 2560.0, 1392.0),
                Rect::new(200.0, 0.0, 2160.0, 1392.0),
            ),
            (
                "2",
                (3840.0, 2160.0),
                Rect::new(0.0, 0.0, 3840.0, 2064.0),
                Rect::new(480.0, 0.0, 2880.0, 2064.0),
            ),
            (
                "1",
                (1920.0, 1080.0),
                Rect::new(96.0, 0.0, 1824.0, 1032.0),
                Rect::new(288.0, 0.0, 1440.0, 1032.0),
            ),
        ] {
            let mut driver = PortalDriver::new(PortalHandle::default());
            driver.update_binding_tokens(DesignTokenMap::from([(
                "runtime.px_scale".into(),
                scale.into(),
            )]));
            driver.set_work_area(Some(work));
            let mut scene = SceneGraph::new(area.0, area.1);
            let tab = scene.create_tab("Main", 0).unwrap();
            let mut processor = InputProcessor::new();
            publish(&mut driver, "p", "hello", 100);
            driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
            let bounds = scene.tiles[&tile(&driver, "p")].bounds;
            assert_eq!(bounds, expected, "scale {scale} work area");
            assert!(bounds.is_within(&work));
        }
        let mut driver = PortalDriver::new(PortalHandle::default());
        driver.update_binding_tokens(DesignTokenMap::from([(
            "runtime.px_scale".into(),
            "2".into(),
        )]));
        let saved = Rect::new(40.0, 50.0, 700.0, 500.0);
        driver.restore_drawer(DrawerPlacement {
            selected: 0,
            bounds: saved,
            closed: false,
            minimized: false,
        });
        let mut scene = SceneGraph::new(3840.0, 2160.0);
        let tab = scene.create_tab("Main", 0).unwrap();
        let mut processor = InputProcessor::new();
        publish(&mut driver, "p", "hello", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        assert_eq!(
            scene.tiles[&tile(&driver, "p")].bounds,
            saved,
            "saved size wins"
        );
    }

    /// A measured range shrink clamps reading position even when the source
    /// has unchanged byte length; raw newline counts are not layout authority.
    #[test]
    fn head_trim_fires_on_height_shrink_without_byte_shrink_runtime_path() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "retained", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        measured_panes(&mut scene, tile_id, 900.0, 100.0);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 300);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 350);
        measured_panes(&mut scene, tile_id, 900.0, 100.0);
        processor.process_keyboard_scroll(tile_id, -20.0, &mut scene);
        assert!(scene.tile_scroll_offset_local(tile_id).1 > 0.0);
        let layout = scene
            .overlay
            .portal_document_layouts
            .get_mut(&(tile_id, tze_hud_scene::PortalPartKind::Transcript))
            .unwrap();
        layout.signature = [3; 32];
        layout.height = 100.0;
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 400);
        assert_eq!(scene.tile_scroll_offset_local(tile_id).1, 0.0);
        assert!(!scene.tile_follow_tail_at_tail(tile_id));
    }

    /// `hud_clear` takes the surface down on the next drain; that drain is
    /// immediate work even if a scene-lock miss deferred it.
    #[test]
    fn cleanup_work_remains_immediate_after_a_simulated_lock_miss() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "surface", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 100);
        let lease_id = lease(&driver, "p");
        assert_eq!(scene.tile_count(), 1);

        assert_eq!(driver.hub_mut().clear(&key("p")), Ok(()));
        assert_eq!(driver.next_wake_deadline(&scene).unwrap().authority, None);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        assert_eq!(scene.tile_count(), 0);
        assert!(!scene.lease_is_active(&lease_id));
        assert_eq!(
            driver.next_wake_deadline(&scene),
            None,
            "nothing left to do"
        );

        let cleaned_version = scene.version;
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 201);
        assert_eq!(
            scene.version, cleaned_version,
            "detached lease cleanup is exactly once"
        );
        assert!(!driver.entries.contains_key(&key("p")));

        // Clear and reattach before a drain: transient absence must not reuse
        // the previous incarnation's tile or leave its lease orphaned.
        publish(&mut driver, "p", "old incarnation", 300);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 300);
        let (old_tile, old_lease) = (tile(&driver, "p"), lease(&driver, "p"));
        let old_incarnation = driver.hub_mut().incarnation(&key("p")).unwrap();
        assert_eq!(driver.hub_mut().clear(&key("p")), Ok(()));
        publish(&mut driver, "p", "latest incarnation", 350);
        assert_ne!(
            driver.hub_mut().incarnation(&key("p")),
            Some(old_incarnation)
        );
        assert_eq!(driver.next_wake_deadline(&scene).unwrap().authority, None);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 400);
        assert_eq!(scene.tile_count(), 1);
        assert!(!scene.tiles.contains_key(&old_tile));
        assert!(scene.leases[&old_lease].state.is_terminal());
        assert_ne!(tile(&driver, "p"), old_tile);
        assert_ne!(lease(&driver, "p"), old_lease);
        let content = tile_markdown(&scene, tile(&driver, "p"));
        assert!(content.contains("latest incarnation") && !content.contains("old incarnation"));

        let live_tile = tile(&driver, "p");
        let live_lease = lease(&driver, "p");
        let handle = driver.portal_handle();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = handle.hub.lock().unwrap();
                panic!("fixture poison");
            }))
            .is_err()
        );
        let scene_version = scene.version;
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(
            scene.version, scene_version,
            "poison refuses without effects"
        );
        assert_eq!(tile(&driver, "p"), live_tile, "drive identity is preserved");
        assert_eq!(lease(&driver, "p"), live_lease);
        assert!(scene.lease_is_active(&live_lease));
        assert_eq!(
            driver.next_wake_deadline(&scene),
            None,
            "poison never busy-retries"
        );

        // Collect old unread work, then clear and replace the key before its
        // first paint. Applying that old due batch must not paint the new one.
        let (mut first_paint_driver, mut first_scene, first_tab, mut first_processor) =
            self::scene();
        publish(&mut first_paint_driver, "p", "old first", 100);
        publish(&mut first_paint_driver, "p", "old second", 101);
        let pending = {
            let mut hub = first_paint_driver.hub_mut();
            let due = hub.take_due(200).into_iter().next().unwrap();
            let incarnation = hub.incarnation(&due.key).unwrap();
            (due, incarnation)
        };
        assert_eq!(pending.0.unread, 2);
        assert!(first_paint_driver.entries.is_empty());
        assert_eq!(first_paint_driver.hub_mut().clear(&key("p")), Ok(()));
        publish(&mut first_paint_driver, "p", "fresh replacement", 300);
        let replacement_before = {
            let hub = first_paint_driver.hub_mut();
            let replacement = hub.get(&key("p")).unwrap();
            assert_eq!(replacement.unread, 1);
            assert!(replacement.dirty);
            assert_ne!(hub.incarnation(&key("p")), Some(pending.1));
            format!("{replacement:?}")
        };
        let version_before = first_scene.version;
        first_paint_driver.apply_due(pending, &mut first_scene, Some(first_tab), 400);
        assert!(first_paint_driver.entries.is_empty());
        assert_eq!(first_scene.tile_count(), 0);
        assert!(first_scene.leases.is_empty());
        assert_eq!(
            first_scene.version, version_before,
            "stale due paints nothing"
        );
        assert_eq!(
            format!("{:?}", first_paint_driver.hub_mut().get(&key("p")).unwrap()),
            replacement_before,
            "replacement dirty/unread/content remains authoritative and unconsumed"
        );
        first_paint_driver.drain_inner(
            &mut first_scene,
            &mut first_processor,
            Some(first_tab),
            500,
        );
        let fresh_tile = tile(&first_paint_driver, "p");
        let fresh_content = tile_markdown(&first_scene, fresh_tile);
        assert!(fresh_content.contains("fresh replacement"));
        assert!(!fresh_content.contains("old first") && !fresh_content.contains("old second"));
        assert!(fresh_content.contains("1 unread"));
        assert_eq!(first_scene.tile_unread_count(fresh_tile), 1);
        assert!(first_scene.lease_is_active(&lease(&first_paint_driver, "p")));
        let hub = first_paint_driver.hub_mut();
        assert_eq!(hub.get(&key("p")).unwrap().unread, 0);
        assert!(!hub.get(&key("p")).unwrap().dirty);
    }

    /// Invariant 3: the viewer's dismiss reclaims the portal on the spot;
    /// `hud_hold` is then NOT_HELD and the next publish attaches fresh.
    #[test]
    fn viewer_dismiss_portal_detaches_and_next_publish_reattaches() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "live transcript", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 100);
        let old_lease = lease(&driver, "p");

        let dismissed = driver.viewer_dismiss_tile(&mut scene, tile(&driver, "p"));
        assert_eq!(
            dismissed.expiry.expect("lease reclaimed").lease_id,
            old_lease
        );
        assert_eq!(scene.tile_count(), 0, "tile removed immediately");
        assert!(!driver.entries.contains_key(&key("p")));
        assert_eq!(
            hold(&mut driver, AGENT, "p", 1_000, 150),
            Err(PortalError::NotHeld)
        );

        publish(&mut driver, "p", "fresh", 200);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        assert_eq!(scene.tile_count(), 1, "re-attach paints a fresh portal");
        assert_ne!(lease(&driver, "p"), old_lease);
        let content = tile_markdown(&scene, tile(&driver, "p"));
        assert!(content.contains("fresh") && !content.contains("live transcript"));

        driver.hub_mut().suspend_liveness(250);
        scene.suspend_all_leases(scene.now_millis());
        let paused_tile = tile(&driver, "p");
        driver.viewer_dismiss_tile(&mut scene, paused_tile);
        assert_eq!(scene.tile_count(), 0);
        assert_eq!(driver.hub_mut().clear(&key("p")), Ok(()));
        driver.hub_mut().resume_liveness(300);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 300);
        assert_eq!(driver.next_wake_deadline(&scene), None);
        publish(&mut driver, "p", "poison fallback", 400);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 400);
        let fallback_tile = tile(&driver, "p");
        let hub = Arc::clone(&driver.portals.hub);
        let _ = std::thread::spawn(move || {
            let _guard = hub.lock().unwrap();
            panic!("poison fixture");
        })
        .join();
        driver.viewer_dismiss_tile(&mut scene, fallback_tile);
        assert_eq!(scene.tile_count(), 0, "poison never vetoes viewer dismiss");
        assert_eq!(driver.next_wake_deadline(&scene), None);
    }

    /// The scene reaped a portal's lease on its own (grace or TTL sweep):
    /// one immediate drain reclaims the portal without spinning on the past
    /// deadline, and a later publish starts fresh under a new lease.
    #[test]
    fn reattach_after_grace_expiry_starts_fresh_portal_under_new_lease() {
        let (mut driver, mut scene, tab, mut processor, clock) = clocked();
        publish(&mut driver, "p", "session-one content", clock.now_us());
        driver.drain(&mut scene, &mut processor, Some(tab));
        let (lease1, tile1) = (lease(&driver, "p"), tile(&driver, "p"));

        scene.disconnect_lease(&lease1, clock.now_millis()).unwrap();
        clock.advance(SceneGraph::DEFAULT_GRACE_PERIOD_MS + 1);
        assert_eq!(scene.expire_leases().len(), 1);
        assert_eq!(scene.tile_count(), 0);
        assert_eq!(driver.next_wake_deadline(&scene).unwrap().authority, None);
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert!(
            driver.hub_mut().get(&key("p")).is_none(),
            "the lost portal is reclaimed"
        );
        assert_eq!(driver.next_wake_deadline(&scene), None);

        publish(&mut driver, "p", "session-two content", clock.now_us());
        driver.drain(&mut scene, &mut processor, Some(tab));
        let lease2 = lease(&driver, "p");
        assert_ne!(lease2, lease1, "a fresh lease, not the dead one");
        assert!(scene.lease_is_active(&lease2));
        assert_ne!(tile(&driver, "p"), tile1);
        assert_eq!(scene.tile_count(), 1);
    }

    #[test]
    fn parked_portal_repaints_pending_count_at_input_expiry() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "waiting", 0);
        hold(&mut driver, AGENT, "p", 0, 0).unwrap();
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 0);
        let tile_id = tile(&driver, "p");
        submit(&mut driver, tile_id, "will expire", 1);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), FRAME_US);
        assert!(tile_markdown(&scene, tile_id).contains("Queued · 1"));

        // Past the activity cue, only the input expiry is left to wake for.
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 3_000_000);
        let expires_us = 1 + driver.hub_mut().limits().input_ttl_us;
        assert_eq!(
            driver.next_wake_deadline(&scene),
            Some(PortalWakeDeadline {
                wall_us: expires_us,
                authority: Some(PortalTimedAuthority::Hub(DeadlineKind::InputExpiry)),
            })
        );
        driver.drain_inner(&mut scene, &mut processor, Some(tab), expires_us);
        assert!(tile_markdown(&scene, tile_id).contains("Alt+I to reply"));
        assert_ne!(
            driver.next_wake_deadline(&scene).map(|d| d.authority),
            Some(Some(PortalTimedAuthority::Hub(DeadlineKind::InputExpiry))),
            "the expiry deadline is one-shot"
        );
    }

    /// The "⋯ writing" cue quiesces on an idle portal with one repaint, keeps
    /// the unread count, and is not repainted again.
    #[test]
    fn activity_cue_quiesces_after_deadline_without_new_update() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "streaming line", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        let painted = tile_markdown(&scene, tile_id);
        assert!(painted.contains(PORTAL_ACTIVITY_MARKER_TEXT));
        assert!(painted.contains("1 unread"));

        let due = driver
            .hub_mut()
            .get(&key("p"))
            .unwrap()
            .activity_cue_due_us
            .expect("a fresh tail schedules a quiesce repaint");
        driver.drain_inner(&mut scene, &mut processor, Some(tab), due);
        let quiesced = tile_markdown(&scene, tile_id);
        assert!(!quiesced.contains(PORTAL_ACTIVITY_MARKER_TEXT));
        assert!(quiesced.contains("1 unread"), "no viewer action cleared it");
        assert!(
            driver
                .hub_mut()
                .get(&key("p"))
                .unwrap()
                .activity_cue_due_us
                .is_none()
        );

        let version = scene.version;
        driver.drain_inner(&mut scene, &mut processor, Some(tab), due + 1_000_000);
        assert_eq!(
            scene.version, version,
            "a quiesced idle portal is not repainted"
        );
    }

    #[test]
    fn fresh_append_extends_activity_cue_deadline() {
        let (mut driver, mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "line one", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let tile_id = tile(&driver, "p");
        let due1 = driver
            .hub_mut()
            .get(&key("p"))
            .unwrap()
            .activity_cue_due_us
            .unwrap();

        publish(&mut driver, "p", "line two", FRAME_US);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 2 * FRAME_US);
        let due2 = driver
            .hub_mut()
            .get(&key("p"))
            .unwrap()
            .activity_cue_due_us
            .unwrap();
        assert!(due2 > due1);

        driver.drain_inner(&mut scene, &mut processor, Some(tab), due1);
        assert!(tile_markdown(&scene, tile_id).contains(PORTAL_ACTIVITY_MARKER_TEXT));
        assert_eq!(
            driver.hub_mut().get(&key("p")).unwrap().activity_cue_due_us,
            Some(due2)
        );
    }

    /// Invariant 4: an upstream drop orphans the portal (badge, content
    /// kept); the agent returning within grace resumes the SAME tile with
    /// its transcript intact and nothing duplicated.
    #[test]
    fn portal_degrade_then_publish_within_grace_resumes_same_tile() {
        const FIRST: &str = "ALPHA-committed-before-drop";
        const SECOND: &str = "BETA-continued-after-resume";
        let (mut driver, mut scene, tab, mut processor, clock) = clocked();
        publish(&mut driver, "p", FIRST, clock.now_us());
        driver.drain(&mut scene, &mut processor, Some(tab));
        let (tile_id, lease_id) = (tile(&driver, "p"), lease(&driver, "p"));

        clock.advance(driver.hub_mut().limits().degrade_after_us / 1_000);
        clock.advance(100);
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert!(
            scene.lease_is_orphaned(&lease_id),
            "badge shown, grace running"
        );
        assert!(driver.degraded(&key("p")));

        let input_id = driver
            .hub_mut()
            .submit_reply(&key("p"), "viewer reply".into(), clock.now_us())
            .unwrap();
        let before = driver.hub_mut().get(&key("p")).unwrap().clone();
        clock.advance(5_000);
        publish(&mut driver, "p", SECOND, clock.now_us());
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(
            tile(&driver, "p"),
            tile_id,
            "resume reuses the original surface"
        );
        assert_eq!(scene.tile_count(), 1);
        assert!(scene.lease_is_active(&lease_id));
        assert!(!driver.degraded(&key("p")));
        let content = tile_markdown(&scene, tile_id);
        assert_eq!(content.matches(FIRST).count(), 1, "{content}");
        assert_eq!(content.matches(SECOND).count(), 1, "{content}");
        let hub = driver.hub_mut();
        let recovered = hub.get(&key("p")).unwrap();
        assert_eq!(recovered.replies, before.replies);
        assert_eq!(recovered.inputs, before.inputs);
        assert_eq!(recovered.inputs[0].id, input_id);
    }

    /// Production idle sweeps degrade the portal and, 30 s later, remove it.
    #[test]
    fn reclaimed_portal_removes_tile_and_state() {
        let (mut driver, mut scene, tab, mut processor, clock) = clocked();
        publish(&mut driver, "p", "committed before drop", clock.now_us());
        driver.drain(&mut scene, &mut processor, Some(tab));
        let lease_id = lease(&driver, "p");
        assert!(scene.lease_is_active(&lease_id));

        clock.advance(driver.hub_mut().limits().degrade_after_us / 1_000);
        clock.advance(100);
        let version = scene.version;
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(scene.tile_count(), 1, "degraded, not removed");
        assert!(scene.lease_is_orphaned(&lease_id));
        assert!(scene.version > version, "the dim repaints");

        clock.advance(driver.hub_mut().limits().reclaim_after_us / 1_000);
        let version = scene.version;
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(scene.tile_count(), 0, "reclaimed with no agent help");
        assert!(scene.version > version);
        assert!(!scene.lease_is_active(&lease_id));
        assert!(!driver.entries.contains_key(&key("p")));
        assert!(driver.hub_mut().get(&key("p")).is_none());

        driver.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(scene.tile_count(), 0, "nothing revives");

        // Idle can arrive after accepted publishes but before the
        // first render. The hub owns these identities; renderer entries do not.
        for returning_agent in [false, true] {
            let (mut driver, mut scene, tab, mut processor, clock) = clocked();
            publish(
                &mut driver,
                "dismissed",
                "RECLAIMED-control",
                clock.now_us(),
            );
            driver.drain(&mut scene, &mut processor, Some(tab));
            let dismissed_tile = tile(&driver, "dismissed");
            driver.viewer_dismiss_tile(&mut scene, dismissed_tile);
            assert!(driver.hub_mut().get(&key("dismissed")).is_none());
            assert!(driver.entries.is_empty());
            assert_eq!(scene.tile_count(), 0);

            let publications = [
                (
                    PortalKey::new("unrendered-a", "shared"),
                    "ALPHA-before-render",
                ),
                (
                    PortalKey::new("unrendered-b", "shared"),
                    "BETA-before-render",
                ),
            ];
            for (identity, text) in &publications {
                publish_for(&driver, identity, text, clock.now_us());
            }
            let alpha = &publications[0].0;
            let beta = &publications[1].0;
            assert_eq!(
                hold(&mut driver, &alpha.agent, &alpha.id, 1, clock.now_us()),
                Ok(())
            );
            driver
                .hub_mut()
                .submit_reply(alpha, "pending human input".into(), clock.now_us())
                .unwrap();
            let before: Vec<_> = publications
                .iter()
                .map(|(identity, _)| driver.hub_mut().get(identity).unwrap().clone())
                .collect();
            assert!(before.iter().all(|portal| portal.last_render_us.is_none()));
            assert!(driver.entries.is_empty());
            assert_eq!(
                scene.tile_count(),
                0,
                "neither accepted publish has rendered"
            );

            // Finite hold retains content but eventually permits natural idle.
            // Indefinite hold is covered unchanged by the retained hold parent;
            // forced transport-loss degradation of it no longer exists.
            clock.advance(driver.hub_mut().limits().degrade_after_us / 1_000);
            let dropped_at_us = clock.now_us();
            let reclaim_at_us = dropped_at_us + driver.hub_mut().limits().reclaim_after_us;
            driver.drain(&mut scene, &mut processor, Some(tab));
            for ((identity, _), old) in publications.iter().zip(&before) {
                let hub = driver.hub_mut();
                let portal = hub.get(identity).unwrap();
                assert_eq!(portal.degraded_since_us, Some(dropped_at_us));
                assert_eq!(portal.status, PortalStatus::Degraded);
                assert!(!portal.dirty, "the first render consumes the idle repaint");
                assert_eq!(portal.transcript, old.transcript);
                assert_eq!(portal.replies, old.replies);
                assert_eq!(portal.inputs, old.inputs);
                assert_eq!(portal.hold_until_us, old.hold_until_us);
            }
            assert_eq!(
                driver.hub_mut().get(alpha).unwrap().hold_until_us,
                Some(before[0].last_seen_us + 1_000)
            );
            let surfaces: Vec<_> = publications
                .iter()
                .map(|(identity, _)| {
                    let entry = &driver.entries[identity];
                    (entry.tile_scene_id.unwrap(), entry.scene_lease_id.unwrap())
                })
                .collect();
            assert_ne!(surfaces[0].0, surfaces[1].0);
            assert_ne!(surfaces[0].1, surfaces[1].1);
            assert_eq!(scene.tile_count(), 2);
            for ((_, marker), (tile_id, lease_id)) in publications.iter().zip(&surfaces) {
                assert!(
                    scene.lease_is_orphaned(lease_id),
                    "first drain already orphans"
                );
                let content = tile_markdown(&scene, *tile_id);
                assert_eq!(content.matches(marker).count(), 1, "{content}");
                assert!(
                    content.contains("⊘ disconnected — waiting to reconnect"),
                    "{content}"
                );
            }
            assert!(driver.hub_mut().get(&key("dismissed")).is_none());
            assert!(!scene.tiles.contains_key(&dismissed_tile));

            clock.advance(1_000);
            driver.drain(&mut scene, &mut processor, Some(tab));
            for ((identity, _), (tile_id, lease_id)) in publications.iter().zip(&surfaces) {
                assert_eq!(
                    driver.hub_mut().get(identity).unwrap().degraded_since_us,
                    Some(dropped_at_us)
                );
                assert!(
                    !driver.hub_mut().get(identity).unwrap().dirty,
                    "repeat idle drain does not dirty"
                );
                let entry = &driver.entries[identity];
                assert_eq!(entry.tile_scene_id, Some(*tile_id));
                assert_eq!(entry.scene_lease_id, Some(*lease_id));
            }
            if returning_agent {
                publish_for(&driver, alpha, "ALPHA-after-resume", clock.now_us());
                driver.drain(&mut scene, &mut processor, Some(tab));
                let entry = &driver.entries[alpha];
                assert_eq!(entry.tile_scene_id, Some(surfaces[0].0));
                assert_eq!(entry.scene_lease_id, Some(surfaces[0].1));
                assert!(scene.lease_is_active(&surfaces[0].1));
                assert_eq!(driver.hub_mut().get(alpha).unwrap().degraded_since_us, None);
                let content = tile_markdown(&scene, surfaces[0].0);
                assert_eq!(
                    content.matches("ALPHA-before-render").count(),
                    1,
                    "{content}"
                );
                assert_eq!(
                    content.matches("ALPHA-after-resume").count(),
                    1,
                    "{content}"
                );
                assert!(
                    !content.contains("⊘ disconnected — waiting to reconnect"),
                    "{content}"
                );
                assert!(scene.lease_is_orphaned(&surfaces[1].1));
                assert_eq!(
                    driver.hub_mut().get(beta).unwrap().degraded_since_us,
                    Some(dropped_at_us)
                );
            }

            clock.set_us(reclaim_at_us - 1);
            driver.drain(&mut scene, &mut processor, Some(tab));
            assert_eq!(
                scene.tile_count(),
                2,
                "content lasts through original grace"
            );
            for (tile_id, _) in &surfaces {
                assert!(scene.tiles.contains_key(tile_id));
            }
            assert!(scene.lease_is_orphaned(&surfaces[1].1));
            clock.set_us(reclaim_at_us);
            driver.drain(&mut scene, &mut processor, Some(tab));
            assert_eq!(scene.tile_count(), usize::from(returning_agent));
            for (index, ((identity, _), (tile_id, lease_id))) in
                publications.iter().zip(&surfaces).enumerate()
            {
                if returning_agent && index == 0 {
                    assert!(scene.tiles.contains_key(tile_id));
                    assert!(scene.lease_is_active(lease_id));
                    assert!(driver.hub_mut().get(identity).is_some());
                } else {
                    assert!(!scene.tiles.contains_key(tile_id));
                    assert!(scene.leases[lease_id].state.is_terminal());
                    assert!(!driver.entries.contains_key(identity));
                    assert!(driver.hub_mut().get(identity).is_none());
                }
            }
            if !returning_agent {
                let version = scene.version;
                driver.drain(&mut scene, &mut processor, Some(tab));
                driver.drain(&mut scene, &mut processor, Some(tab));
                assert_eq!(scene.version, version, "reclaimed identities do not revive");
                assert_eq!(scene.tile_count(), 0);
                assert!(driver.entries.is_empty());
                assert!(driver.hub_mut().list(AGENT).is_empty());
            }
        }
        let (mut empty, mut scene, tab, mut processor, _) = clocked();
        empty.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(scene.tile_count(), 0);
        assert!(empty.entries.is_empty());
    }

    /// `hud_hold` keeps a portal past the idle reap window (degrade + reclaim)
    /// with its transcript; once the hold lapses the usual path reclaims it.
    #[test]
    fn portal_hold_outlives_idle_reap_window_then_reclaims() {
        const HOLD_MS: u64 = 300_000;
        let (mut driver, mut scene, tab, mut processor, clock) = clocked();
        publish(&mut driver, "p", "kept transcript", clock.now_us());
        driver.drain(&mut scene, &mut processor, Some(tab));
        clock.advance(3_000); // past the activity cue
        driver.drain(&mut scene, &mut processor, Some(tab));
        let lease_id = lease(&driver, "p");

        let hold_end_us = clock.now_us() + HOLD_MS * 1_000;
        hold(&mut driver, AGENT, "p", HOLD_MS, clock.now_us()).unwrap();
        assert_eq!(
            driver.next_wake_deadline(&scene),
            Some(PortalWakeDeadline {
                wall_us: hold_end_us,
                authority: Some(PortalTimedAuthority::Hub(DeadlineKind::Liveness)),
            })
        );

        let limits = driver.hub_mut().limits().clone();
        let idle_reap_ms = (limits.degrade_after_us + limits.reclaim_after_us) / 1_000;
        clock.advance(2 * idle_reap_ms);
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert!(scene.lease_is_active(&lease_id));
        assert!(!driver.degraded(&key("p")));
        assert!(tile_markdown(&scene, tile(&driver, "p")).contains("kept transcript"));

        clock.set_us(hold_end_us);
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert!(driver.degraded(&key("p")));
        assert!(scene.lease_is_orphaned(&lease_id));
        clock.advance(limits.reclaim_after_us / 1_000);
        driver.drain(&mut scene, &mut processor, Some(tab));
        assert_eq!(scene.tile_count(), 0, "expired hold is reclaimed");
        assert!(driver.hub_mut().get(&key("p")).is_none());
    }

    /// `ttl_ms: 0` holds a portal until cleared; holds are per agent.
    #[test]
    fn portal_hold_without_ttl_never_degrades() {
        let mut driver = PortalDriver::new(PortalHandle::default());
        publish(&mut driver, "p", "x", 1_000);
        assert_eq!(hold(&mut driver, AGENT, "p", 0, 1_000), Ok(()));
        driver.hub_mut().take_due(1_000);
        assert_eq!(driver.hub_mut().next_deadline(), None);
        assert!(driver.hub_mut().sweep(u64::MAX - 1).is_empty());
        assert_eq!(
            hold(&mut driver, "someone-else", "p", 0, 2_000),
            Err(PortalError::NotHeld),
            "another agent's portal:p is not this one"
        );
    }

    #[test]
    fn drawer_keeps_independent_sessions_and_reopens_only_for_new_output() {
        let (mut driver, mut scene, tab, mut processor, _clock) = clocked();
        let a = PortalKey::new("session-a", "same");
        let b = PortalKey::new("session-b", "same");
        let drain =
            |driver: &mut PortalDriver,
             scene: &mut SceneGraph,
             processor: &mut InputProcessor,
             time| driver.drain_inner(scene, processor, Some(tab), time);
        publish_for(&driver, &a, "first", 100);
        drain(&mut driver, &mut scene, &mut processor, 100);
        let first = driver.active_conversation().unwrap();
        let moved = Rect::new(80., 40., 700., 600.);
        scene.tiles.get_mut(&first).unwrap().bounds = moved;
        publish_for(&driver, &b, "second", 200);
        drain(&mut driver, &mut scene, &mut processor, 200);
        let second = driver.entries[&b].tile_scene_id.unwrap();
        assert!(scene.tile_id_shown(first) && !scene.tile_id_shown(second));
        assert_eq!(
            driver.drawer_action(&mut scene, DrawerAction::Next),
            Some(second)
        );
        assert_eq!(scene.tiles[&second].bounds, moved);
        assert!(!scene.tile_id_shown(first) && scene.tile_id_shown(second));
        assert!(tile_markdown(&scene, second).contains("second"));
        submit(&mut driver, second, "only B", 300);
        assert!(driver.hub_mut().get(&a).unwrap().inputs.is_empty());
        let node = scene.overlay.tile_composer_nodes[&second];
        driver.drawer_action(&mut scene, DrawerAction::Minimize);
        assert!(scene.tiles[&second].bounds.height < moved.height);
        driver.drawer_action(&mut scene, DrawerAction::Close);
        driver.hub_mut().restyle_all();
        drain(&mut driver, &mut scene, &mut processor, FRAME_US + 500);
        assert!(!scene.tile_id_shown(first) && !scene.tile_id_shown(second));
        publish_for(&driver, &b, "more", FRAME_US * 2 + 600);
        drain(&mut driver, &mut scene, &mut processor, FRAME_US * 2 + 600);
        assert_eq!(driver.active_conversation(), Some(second));
        assert_eq!(scene.overlay.tile_composer_nodes[&second], node);
        assert_eq!(scene.tiles[&second].bounds, moved);
        let content = tile_markdown(&scene, second);
        for text in ["only B", "second", "more"] {
            assert!(content.contains(text), "{content}")
        }
        assert!(!content.contains("first"));
        driver.hub_mut().clear(&b).unwrap();
        drain(&mut driver, &mut scene, &mut processor, FRAME_US * 3);
        assert!(scene.tile_id_shown(first) && !scene.tiles.contains_key(&second));
    }

    #[test]
    fn drawer_ux_hierarchy_offpage_unread_aa_narrow_and_feedback() {
        let (mut driver, mut scene, tab, mut processor, _clock) = clocked();
        let hit_ids = |s: &SceneGraph, tid| -> Vec<(String, Rect, bool)> {
            let root = s.tiles[&tid].root_node.unwrap();
            s.nodes[&root]
                .children
                .iter()
                .filter_map(|c| match &s.nodes[c].data {
                    NodeData::HitRegion(h) if h.interaction_id.starts_with("drawer:") => {
                        Some((h.interaction_id.clone(), h.bounds, h.accepts_focus))
                    }
                    _ => None,
                })
                .collect()
        };
        let p0 = PortalKey::new("agent-0", "same");
        publish_for(&driver, &p0, "hi", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 100);
        let t0 = driver.active_conversation().unwrap();
        // Single tab hides `›`, emits aligned Aa / − / × with >=24dp width at 240dp.
        scene.tiles.get_mut(&t0).unwrap().bounds = Rect::new(20., 20., 240., 360.);
        driver.drawer_action(&mut scene, DrawerAction::Settings);
        let find_hit = |hits: &[(String, Rect, bool)], k: &str| {
            hits.iter().find(|(id, _, _)| id == k).unwrap().1
        };
        let hits = hit_ids(&scene, t0);
        assert!(!hits.iter().any(|(id, _, _)| id == "drawer:next"));
        let (min_b, cls_b) = (
            find_hit(&hits, "drawer:minimize"),
            find_hit(&hits, "drawer:close"),
        );
        assert!(
            cls_b.width >= 24.0 && cls_b.height >= 24.0 && cls_b.x >= min_b.x + min_b.width - 0.5
        );
        // Aa bar: dp readout, Compact sets real compact_line_height & >=8dp inset, manual resize clears restore.
        assert!(tile_markdown(&scene, t0).contains("dp"));
        driver.drawer_action(&mut scene, DrawerAction::Compact);
        assert!(
            scene
                .overlay
                .portal_compact_line_height
                .is_some_and(|lh| lh < 1.4)
        );
        driver.drawer_action(&mut scene, DrawerAction::Fill);
        assert!(tile_markdown(&scene, t0).contains("Restore"));
        scene.tiles.get_mut(&t0).unwrap().bounds.width = 500.0;
        driver.drawer.remember(&scene);
        driver.drawer_action(&mut scene, DrawerAction::Compact);
        assert!(tile_markdown(&scene, t0).contains("Fill"));
        // 10 tabs with identical (project, topic): disambiguated + off-page unread '+N ›'.
        for i in 1..10 {
            let k = PortalKey::new(format!("agent-{i}"), "same");
            publish_for(&driver, &k, &format!("msg {i}"), 200 + i * 10);
        }
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 500);
        let md = tile_markdown(&scene, t0);
        assert!(md.contains("›") && md.contains("+") && md.contains("#1"));
        let hits10 = hit_ids(&scene, t0);
        assert!(find_hit(&hits10, "drawer:next").width > find_hit(&hits10, "drawer:close").width);
        // Minimize keeps font size constant (4.3 divisor) and disables composer pointer capture.
        driver.drawer_action(&mut scene, DrawerAction::Minimize);
        let comp_id = scene.overlay.tile_composer_nodes[&t0];
        assert!(matches!(
            &scene.nodes[&comp_id].data,
            NodeData::HitRegion(h) if !h.accepts_pointer && h.bounds.width == 0.0
        ));
        let root = scene.tiles[&t0].root_node.unwrap();
        let tab_font = scene.nodes[&root]
            .children
            .iter()
            .find_map(|c| match &scene.nodes[c].data {
                NodeData::TextMarkdown(tm) if tm.content.contains("**same**") => {
                    Some(tm.font_size_px)
                }
                _ => None,
            })
            .unwrap();
        assert!((tab_font - driver.entries[&p0].tokens.header_font_size_px).abs() < 0.1);
        // TooLarge names 4 KB and clear_input_feedback_for_tile clears it on edit.
        driver.drawer_action(&mut scene, DrawerAction::Minimize);
        let big = "x".repeat(driver.hub_mut().limits().input_item_bytes + 1);
        submit(&mut driver, t0, &big, FRAME_US * 2);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), FRAME_US * 2);
        assert!(tile_markdown(&scene, t0).contains("4 KB"));
        driver.clear_input_feedback_for_tile(t0, &mut scene);
        assert!(!tile_markdown(&scene, t0).contains("not sent"));
    }

    #[test]
    fn drawer_picker_filtering_quote_and_expanded_preview_retention() {
        let (mut driver, mut scene, tab, mut processor, _clock) = clocked();
        let make_portal = |driver: &PortalDriver,
                           agent: &str,
                           id: &str,
                           project: &str,
                           title: &str,
                           body: &str,
                           now: u64| {
            let k = PortalKey::new(agent, id);
            driver
                .hub_mut()
                .publish_in_project(
                    &k,
                    project,
                    Publish {
                        display_name: Some(title.into()),
                        text: Some(body.into()),
                        ..Publish::default()
                    },
                    None,
                    now,
                )
                .unwrap();
            k
        };
        let k_alpha = make_portal(
            &driver,
            "agent-a",
            "p-a",
            "SharedProj",
            "Windows build",
            "```python\ndef run():\n    if True:\n        return 'ok'\n```",
            100,
        );
        let k_beta = make_portal(
            &driver,
            "agent-b",
            "p-b",
            "SharedProj",
            "中文 検索 topic",
            "Beta reply",
            200,
        );
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 300);
        let t_alpha = driver.entries[&k_alpha].tile_scene_id.unwrap();
        let t_beta = driver.entries[&k_beta].tile_scene_id.unwrap();
        assert_eq!(driver.active_conversation(), Some(t_alpha));

        // Minimize, open picker, filter by CJK topic, and verify Escape restores minimized state.
        driver.drawer_action(&mut scene, DrawerAction::Minimize);
        let min_h = scene.tiles[&t_alpha].bounds.height;
        driver.drawer_action(&mut scene, DrawerAction::TogglePicker);
        assert!(driver.drawer_picker_open());
        assert!(scene.tiles[&t_alpha].bounds.height > min_h);
        assert!(driver.drawer_picker_input(&mut scene, "検索"));
        let md = tile_markdown(&scene, t_alpha);
        assert!(md.contains("1/2") && md.contains("中文 検索 topic") && md.contains("agent-b"));
        // Escape closes picker and restores minimized state without switching tabs.
        driver.drawer_action(&mut scene, DrawerAction::ClosePicker);
        assert!(!driver.drawer_picker_open());
        assert_eq!(driver.active_conversation(), Some(t_alpha));
        assert_eq!(scene.tiles[&t_alpha].bounds.height, min_h);

        // Open picker again, filter, and accept selects Beta and expands drawer.
        driver.drawer_action(&mut scene, DrawerAction::TogglePicker);
        driver.drawer_picker_input(&mut scene, "agent-b");
        assert_eq!(
            driver.drawer_action(&mut scene, DrawerAction::PickerAccept),
            Some(t_beta)
        );
        assert_eq!(driver.active_conversation(), Some(t_beta));
        assert!(!driver.drawer_picker_open());
        assert!(scene.tiles[&t_beta].bounds.height > min_h);

        // Switch back to Alpha: quote preserves 4/8-space Python indentation and sends zero MCP items.
        driver.drawer_action(&mut scene, DrawerAction::Select(t_alpha));
        let quoted = driver
            .quote_markdown(t_alpha, Some(OutputKind::Assistant))
            .expect("quoted markdown");
        assert!(quoted.contains(">     if True:\n>         return 'ok'"));
        assert!(driver.hub_mut().get(&k_alpha).unwrap().inputs.is_empty());
        assert!(driver.hub_mut().get(&k_beta).unwrap().inputs.is_empty());

        // Retain latest viewer turn even after >16 KiB of assistant output pushes it outside visible_transcript.
        submit(&mut driver, t_alpha, "Owner long-retained question", 400);
        let chunk = format!("```python\n{}\n```", "    x = 1\n".repeat(800));
        for i in 0..3_u64 {
            publish_for(&driver, &k_alpha, &chunk, 500 + i * 10);
        }
        driver.drain_inner(&mut scene, &mut processor, Some(tab), FRAME_US * 2);
        // Open picker, verify Transcript surface part is removed so NO picker text
        // is classified as a scrollable Transcript document by the compositor.
        driver.drawer_action(&mut scene, DrawerAction::TogglePicker);
        {
            let root = scene.tiles[&t_alpha].root_node.unwrap();
            for cid in &scene.nodes[&root].children {
                if let NodeData::TextMarkdown(tm) = &scene.nodes[cid].data {
                    assert_ne!(
                        scene.portal_document_kind(t_alpha, *cid),
                        Some(tze_hud_scene::PortalPartKind::Transcript),
                        "picker text {:?} must not be classified as scrollable Transcript",
                        tm.content
                    );
                }
            }
        }
        driver.drawer_action(&mut scene, DrawerAction::ClosePicker);

        // Backscroll Alpha and verify BOTH context strips sit outside Transcript document kind,
        // and inside expanded preview only the preview body (not header bar labels) scrolls.
        let _ = scene.set_tile_scroll_offset_local(t_alpha, 0.0, 275.5);
        scene.set_tile_follow_tail_at_tail(t_alpha, false);
        driver.sync_scroll_context(&mut scene);
        {
            let root = scene.tiles[&t_alpha].root_node.unwrap();
            let mut transcript_docs = 0usize;
            for cid in &scene.nodes[&root].children {
                if let NodeData::TextMarkdown(tm) = &scene.nodes[cid].data {
                    let kind = scene.portal_document_kind(t_alpha, *cid);
                    if tm.content.starts_with("You · ")
                        || tm.content.starts_with("Assistant · ")
                        || tm.content == "Quote"
                    {
                        assert_eq!(
                            kind, None,
                            "context strip {:?} must not scroll with Transcript",
                            tm.content
                        );
                    } else if kind == Some(tze_hud_scene::PortalPartKind::Transcript) {
                        transcript_docs += 1;
                    }
                }
            }
            assert_eq!(transcript_docs, 1, "exactly one scrollable transcript node");
        }
        assert!(driver.open_drawer_preview(&mut scene, OutputKind::Viewer, true));
        assert!(driver.drawer_preview_open());
        assert_eq!(scene.tile_scroll_offset_local(t_alpha), (0.0, 0.0));
        {
            let root = scene.tiles[&t_alpha].root_node.unwrap();
            let mut transcript_docs = 0usize;
            for cid in &scene.nodes[&root].children {
                if let NodeData::TextMarkdown(tm) = &scene.nodes[cid].data {
                    let kind = scene.portal_document_kind(t_alpha, *cid);
                    if tm.content.contains("Latest message")
                        || tm.content == "Quote"
                        || tm.content == "Close · Esc"
                    {
                        assert_eq!(
                            kind, None,
                            "preview bar label {:?} must not scroll with preview body",
                            tm.content
                        );
                    } else if kind == Some(tze_hud_scene::PortalPartKind::Transcript) {
                        transcript_docs += 1;
                    }
                }
            }
            assert_eq!(transcript_docs, 1, "only preview body scrolls");
        }
        let preview_md = tile_markdown(&scene, t_alpha);
        assert!(
            preview_md.contains("Latest message · You")
                && preview_md.contains("Owner long-retained question"),
            "{preview_md}"
        );
        let restore = driver.close_drawer_preview(&mut scene).expect("restore");
        assert!(!driver.drawer_preview_open());
        assert_eq!(restore.tile_id, t_alpha);
        assert_eq!(restore.scroll, (0.0, 275.5));
        assert_eq!(restore.follow_tail, Some(false));
        assert!(restore.was_composer_focused);
        assert_eq!(scene.tile_scroll_offset_local(t_alpha), (0.0, 275.5));
        assert_eq!(
            scene.overlay.tile_follow_tail_at_tail.get(&t_alpha),
            Some(&false)
        );
    }
}
