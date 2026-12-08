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
    hub::{DeadlineKind, Due, Portal, PortalStatus, Transition, Unit},
    render::{DEFAULT_PORTAL_SIZE, PortalRender, Size, render},
    tokens::{PortalVisualTokens, portal_visual_tokens_from_part_tokens},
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

/// Place a fresh portal inside `scene.display_area`, cascading away from live
/// portals on `tab_id` while leaving moved or overridden portals untouched.
fn fresh_portal_bounds(
    scene: &SceneGraph,
    tab_id: SceneId,
    tokens: &tze_hud_config::PortalPartTokens,
) -> Rect {
    let area = scene.display_area;
    let base_w = DEFAULT_PORTAL_SIZE
        .width
        .min(area.width)
        .max(tokens.window_min_width_px);
    let base_h = DEFAULT_PORTAL_SIZE
        .height
        .min(area.height)
        .max(tokens.window_min_height_px);
    let base = Rect::new(area.x, area.y, base_w, base_h);
    if base_w > area.width || base_h > area.height {
        return base;
    }

    let existing: Vec<Rect> = scene
        .tiles
        .values()
        .filter(|t| {
            t.tab_id == tab_id
                && (t.namespace == PORTAL_DRIVER_NAMESPACE
                    || scene.overlay.portal_surfaces.contains_key(&t.id))
        })
        .map(|t| t.bounds)
        .collect();
    if existing.is_empty() {
        return base;
    }

    let step = tokens.header_height_px.max(32.0);
    let avail_x = (area.width - base_w).max(0.0);
    let avail_y = (area.height - base_h).max(0.0);
    let tol = (step * 0.5).min(8.0).min(avail_x.max(avail_y).max(1.0));
    let occupied = |cand: Rect, eps: f32| {
        existing
            .iter()
            .any(|r| (r.x - cand.x).abs() < eps && (r.y - cand.y).abs() < eps)
    };
    let wrap_axis = |raw: f32, avail: f32, axis_step: f32| -> f32 {
        if raw <= avail {
            raw
        } else {
            let wraps = (raw / avail).floor();
            ((raw % avail) + wraps * (axis_step * 0.5)) % avail
        }
    };

    if avail_x >= 1.0 || avail_y >= 1.0 {
        let step_x = step.min(avail_x.max(1.0));
        let step_y = step.min(avail_y.max(1.0));
        let rows = if avail_y >= 1.0 {
            (avail_y / step_y).floor() as usize + 1
        } else {
            1
        };
        for idx in 0..=64usize {
            let (dx, dy) = if avail_x >= 1.0 && avail_y >= 1.0 {
                let col = idx / rows;
                let row = idx % rows;
                let dy = (row as f32 * step_y).min(avail_y);
                let dx = wrap_axis(
                    row as f32 * step_x + col as f32 * step_x * 2.0,
                    avail_x,
                    step_x,
                );
                (dx, dy)
            } else if avail_x >= 1.0 {
                (wrap_axis(idx as f32 * step_x, avail_x, step_x), 0.0)
            } else {
                (0.0, wrap_axis(idx as f32 * step_y, avail_y, step_y))
            };
            let cand = Rect::new(
                area.x + dx.clamp(0.0, avail_x),
                area.y + dy.clamp(0.0, avail_y),
                base_w,
                base_h,
            );
            if cand.is_within(&area) && !occupied(cand, tol) {
                return cand;
            }
        }
    } else if !occupied(base, 1.0) {
        return base;
    } else {
        let max_inset_x = (base_w - tokens.window_min_width_px).max(0.0);
        let max_inset_y = (base_h - tokens.window_min_height_px).max(0.0);
        for idx in 1..=16usize {
            let dx = (idx as f32 * step).min(max_inset_x);
            let dy = (idx as f32 * step).min(max_inset_y);
            let cand = Rect::new(area.x + dx, area.y + dy, base_w - dx, base_h - dy);
            if cand.is_within(&area) && !occupied(cand, 1.0) {
                return cand;
            }
        }
    }
    base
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
}

impl Binding {
    fn new(tokens: PortalVisualTokens) -> Self {
        Self {
            incarnation: None,
            tokens,
            declared_surface: None,
            scene_lease_id: None,
            tile_scene_id: None,
            last_input_feedback: None,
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
    let degraded = portal.degraded_since_us.is_some();
    PortalView {
        portal_id: portal_scene_identity(key, tile_id),
        presentation: ProjectedPortalPresentation::Expanded,
        connection_degraded: degraded,
        // The portal exists because its agent published: it is connected.
        has_ever_connected: true,
        interaction_enabled: !degraded,
        composer: ComposerStatus::Ready,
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
        pending_input_count: Some(portal.inputs.len()),
        latest_viewer_delivery_state: portal
            .inputs
            .back()
            .filter(|i| i.delivered)
            .map(|_| InputDeliveryState::Delivered),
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
    token_overrides: DesignTokenMap,
}

impl PortalDriver {
    pub fn new(portals: PortalHandle) -> Self {
        Self {
            portals,
            entries: HashMap::new(),
            token_overrides: DesignTokenMap::new(),
        }
    }

    fn resolve_visual_tokens(&self) -> PortalVisualTokens {
        let resolved =
            tze_hud_config::tokens::resolve_tokens(&DesignTokenMap::new(), &self.token_overrides);
        portal_visual_tokens_from_part_tokens(&resolve_portal_tokens(&resolved))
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
        }) || self.entries.values().any(|entry| {
            entry.scene_lease_id.is_some_and(|lease_id| {
                scene
                    .leases
                    .get(&lease_id)
                    .is_none_or(|lease| lease.state.is_terminal())
            })
        })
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
        let (stale, transitions, due) = {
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
            (stale, transitions, due)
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
        self.reconnect_recovered_leases(scene);

        for due in due {
            self.apply_due(due, scene, tab_id, now_us);
        }

        input_processor.reconcile_portal_document_layouts(scene);

        // Orphan after rendering, so the degraded repaint lands first.
        self.orphan_degraded_leases(scene);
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
        self.render(&due.key, scene, tab_id, now_us);
    }

    /// Paint a current snapshot, creating its tile on first render.
    fn render(
        &mut self,
        key: &PortalKey,
        scene: &mut SceneGraph,
        tab_id: Option<SceneId>,
        now_us: u64,
    ) {
        let incarnation = {
            let Some(hub) = self.lock_hub() else {
                return;
            };
            let Some(incarnation) = hub.incarnation(key) else {
                return;
            };
            incarnation
        };
        if self
            .entries
            .get(key)
            .is_some_and(|entry| entry.incarnation != Some(incarnation))
        {
            self.detach(key, scene);
            return;
        }
        self.entry(key).incarnation = Some(incarnation);
        let created = self.entry(key).tile_scene_id.is_none();
        if created && !self.create_tile(key, scene, tab_id) {
            return;
        }
        let Some(tile_id) = self.entries[key].tile_scene_id else {
            return;
        };
        let (state, published_outputs) = {
            let Some(hub) = self.lock_hub() else {
                return;
            };
            // A direct clear or replacement may race tile creation. Leave its
            // stale lease as immediate work rather than render an old snapshot.
            if hub.incarnation(key) != Some(incarnation) {
                return;
            }
            let portal = hub.get(key).expect("incarnation checked above");
            (
                portal_state(
                    key,
                    tile_id,
                    portal,
                    &self.entries[key],
                    hub.limits().visible_bytes,
                ),
                portal.published_outputs,
            )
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
        let rendered = render(&state, &entry.tokens, viewport, now_us);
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
        let tokens = resolve_portal_tokens(&self.token_overrides);
        let bounds = fresh_portal_bounds(scene, host_tab, &tokens);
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

    /// Resume within grace (invariant 4): a portal whose agent came back gets
    /// its orphaned lease reconnected, keeping the same tile.
    fn reconnect_recovered_leases(&mut self, scene: &mut SceneGraph) {
        let recovered = {
            let Some(hub) = self.lock_hub() else {
                return;
            };
            if hub.liveness_suspended() {
                return;
            }
            self.entries
                .iter()
                .filter_map(|(key, entry)| {
                    let portal = hub.get(key)?;
                    if hub.incarnation(key) == entry.incarnation
                        && portal.degraded_since_us.is_none()
                    {
                        Some((key.clone(), entry.scene_lease_id?))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let now_ms = scene.now_millis();
        for (key, lease_id) in recovered {
            if !scene.lease_is_orphaned(&lease_id) {
                continue;
            }
            match scene.reconnect_lease(&lease_id, now_ms) {
                Ok(()) => tracing::info!(portal = %key.id, "portal: lease reconnected — resumed"),
                Err(error) => {
                    tracing::warn!(portal = %key.id, ?error, "portal: lease reconnect failed")
                }
            }
        }
    }

    /// A degraded portal's lease keeps its content until reconnect or reclaim.
    fn orphan_degraded_leases(&mut self, scene: &mut SceneGraph) {
        let degraded = {
            let Some(hub) = self.lock_hub() else {
                return;
            };
            self.entries
                .iter()
                .filter_map(|(key, entry)| {
                    let portal = hub.get(key)?;
                    if hub.incarnation(key) == entry.incarnation
                        && portal.degraded_since_us.is_some()
                    {
                        Some((key.clone(), entry.scene_lease_id?))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let now_ms = scene.now_millis();
        for (key, lease_id) in degraded {
            if !scene.lease_is_active(&lease_id) {
                continue;
            }
            if let Err(error) = scene.disconnect_lease(&lease_id, now_ms) {
                tracing::warn!(portal = %key.id, ?error, "portal: lease orphan failed");
            }
        }
    }

    /// A portal whose lease the scene already ended (orphan grace or TTL
    /// expiry swept elsewhere) has lost its surface: reclaim it in the hub.
    fn forget_lost_surfaces(&mut self, scene: &SceneGraph) {
        let lost: Vec<PortalKey> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.scene_lease_id.is_some_and(|lease_id| {
                    scene
                        .leases
                        .get(&lease_id)
                        .is_none_or(|lease| lease.state.is_terminal())
                })
            })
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
        driver
            .hub_mut()
            .publish(
                key,
                tze_hud_portal::hub::Publish {
                    display_name: None,
                    text: Some(text.into()),
                    key: None,
                    expects_reply: false,
                    status: None,
                },
                now_us,
            )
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

    fn scene() -> (SceneGraph, SceneId, InputProcessor) {
        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab = scene.create_tab("Main", 0).unwrap();
        (scene, tab, InputProcessor::new())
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        assert!(
            poll(&mut driver, vec![batch.items[0].id.clone()], 1_200)
                .items
                .is_empty()
        );

        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + FRAME_US);
        let content = tile_markdown(&scene, tile_id);
        assert!(content.contains("pending HUD input: 0"), "{content}");
        assert!(
            content.contains("please summarize"),
            "the reply is echoed: {content}"
        );

        let mut rejected_notify = std::pin::pin!(ready.notified());
        assert!(!rejected_notify.as_mut().enable());
        let input_limit = driver.hub_mut().limits().input_item_bytes;
        let too_large = "x".repeat(input_limit + 1);
        let rejected = submit(&mut driver, tile_id, &too_large, 200 + FRAME_US + 1);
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
        assert!(hub.next_deadline().unwrap().at_us <= 200 + FRAME_US + 1);
        drop(hub);
        let rejected_at = 200 + FRAME_US + 1;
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
        assert_eq!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&key("p"))
                .unwrap()
                .last_render_us,
            Some(rejected_at)
        );
        driver.drain_inner(&mut scene, &mut processor, Some(tab), rejected_at + 1);
        assert_eq!(
            handle
                .hub
                .lock()
                .unwrap()
                .get(&key("p"))
                .unwrap()
                .last_render_us,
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
    fn drain_paints_published_transcript_onto_tile() {
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
            let mut driver = PortalDriver::new(PortalHandle::default());
            let (mut scene, tab, mut processor) = scene();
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
            assert!(child_text.contains(&"INPUT"));
            assert!(child_text.contains(&"OUTPUT"));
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
                matches!(scene.hit_test(bounds.x + 1.0, bounds.y + 1.0), tze_hud_scene::HitResult::NodeHit { node_id, .. } if node_id == composer.0)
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
            assert_eq!(
                scene.tiles[&tile(&driver, "p")].bounds,
                Rect::new(10.0, 20.0, 1440.0, 1080.0)
            );
        }
    }

    /// A measured range shrink clamps reading position even when the source
    /// has unchanged byte length; raw newline counts are not layout authority.
    #[test]
    fn head_trim_fires_on_height_shrink_without_byte_shrink_runtime_path() {
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        let mut first_paint_driver = PortalDriver::new(PortalHandle::default());
        let (mut first_scene, first_tab, mut first_processor) = self::scene();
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
        publish(&mut driver, "p", "waiting", 0);
        hold(&mut driver, AGENT, "p", 0, 0).unwrap();
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 0);
        let tile_id = tile(&driver, "p");
        submit(&mut driver, tile_id, "will expire", 1);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), FRAME_US);
        assert!(tile_markdown(&scene, tile_id).contains("pending HUD input: 1"));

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
        assert!(tile_markdown(&scene, tile_id).contains("pending HUD input: 0"));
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
        let mut driver = PortalDriver::new(PortalHandle::default());
        let (mut scene, tab, mut processor) = scene();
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
                    content.contains("⊘ disconnected — stream stale"),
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
                    !content.contains("⊘ disconnected — stream stale"),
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
    fn fresh_portals_cascade_without_exact_overlap_across_sessions_and_display_sizes() {
        for (w, h) in [(3840.0, 2160.0), (1920.0, 1080.0), (1280.0, 720.0)] {
            let mut driver = PortalDriver::new(PortalHandle::default());
            let mut scene = SceneGraph::new(w, h);
            let tab = scene.create_tab("Main", 0).unwrap();
            let mut processor = InputProcessor::new();

            let keys = [
                PortalKey::new("session-a", "stream"),
                PortalKey::new("session-a", "reply"),
                PortalKey::new("session-b", "hold"),
            ];
            for (i, k) in keys.iter().enumerate() {
                publish_for(&driver, k, &format!("portal-{i}"), 100 + i as u64 * 10);
                driver.drain_inner(&mut scene, &mut processor, Some(tab), 200 + i as u64 * 10);
            }

            let rects: Vec<Rect> = keys
                .iter()
                .map(|k| scene.tiles[&driver.entries[k].tile_scene_id.unwrap()].bounds)
                .collect();
            let zs: Vec<u32> = keys
                .iter()
                .map(|k| scene.tiles[&driver.entries[k].tile_scene_id.unwrap()].z_order)
                .collect();

            for r in &rects {
                assert!(r.is_within(&scene.display_area), "{r:?} outside {w}x{h}");
            }
            assert_ne!(
                rects[0], rects[1],
                "2nd portal must not land on 1st ({w}x{h})"
            );
            assert_ne!(
                rects[0], rects[2],
                "3rd portal must not land on 1st ({w}x{h})"
            );
            assert_ne!(
                rects[1], rects[2],
                "3rd portal must not land on 2nd ({w}x{h})"
            );
            assert!(
                zs[0] < zs[1] && zs[1] < zs[2],
                "z-order must strictly rise: {zs:?}"
            );
        }
    }

    #[test]
    fn fresh_portal_placement_preserves_moved_and_overridden_portals() {
        let mut driver = PortalDriver::new(PortalHandle::default());
        let mut scene = SceneGraph::new(3840.0, 2160.0);
        let tab = scene.create_tab("Main", 0).unwrap();
        let mut processor = InputProcessor::new();

        // Attach portal 1, then move + viewer-lock it (as a drag / saved geometry override does).
        let k1 = PortalKey::new("session-a", "check");
        publish_for(&driver, &k1, "first", 100);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 200);
        let t1 = driver.entries[&k1].tile_scene_id.unwrap();
        let moved_rect = Rect::new(2227.0, 346.0, 1440.0, 1080.0);
        scene.tiles.get_mut(&t1).unwrap().bounds = moved_rect;
        scene.lock_viewer_geometry(t1);

        // Attach portal 2 and move/lock it onto cascade slot 1 with a saved override.
        let step = resolve_portal_tokens(&DesignTokenMap::new())
            .header_height_px
            .max(32.0);
        let k2 = PortalKey::new("session-a", "moved-slot");
        publish_for(&driver, &k2, "second", 300);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 400);
        let t2 = driver.entries[&k2].tile_scene_id.unwrap();
        let slot1_rect = Rect::new(step, step, 1440.0, 1080.0);
        scene.tiles.get_mut(&t2).unwrap().bounds = slot1_rect;
        scene.lock_viewer_geometry(t2);
        let mut store = tze_hud_scene::element_store::ElementStore::default();
        store.entries.insert(
            t2,
            tze_hud_scene::element_store::ElementStoreEntry {
                element_type: tze_hud_scene::element_store::ElementType::Tile,
                namespace: PORTAL_DRIVER_NAMESPACE.to_string(),
                created_at: 1,
                last_published_at: 1,
                z_order: scene.tiles[&t2].z_order,
                unseen_restarts: 0,
                geometry_override: Some(tze_hud_scene::types::rect_to_relative_geometry_policy(
                    slot1_rect, 3840.0, 2160.0,
                )),
            },
        );

        // Attach portal 3 + republish moved portal 1, then attach portal 4.
        let k3 = PortalKey::new("session-b", "stream");
        let k4 = PortalKey::new("session-b", "reply");
        publish_for(&driver, &k1, "first-updated", 500);
        publish_for(&driver, &k3, "third", 500);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 600);
        publish_for(&driver, &k4, "fourth", 650);
        driver.drain_inner(&mut scene, &mut processor, Some(tab), 750);

        let r1 = scene.tiles[&t1].bounds;
        let r2 = scene.tiles[&t2].bounds;
        let r3 = scene.tiles[&driver.entries[&k3].tile_scene_id.unwrap()].bounds;
        let r4 = scene.tiles[&driver.entries[&k4].tile_scene_id.unwrap()].bounds;
        assert_eq!(
            r1, moved_rect,
            "moved portal 1 must keep its position across updates"
        );
        assert_eq!(r2, slot1_rect, "overridden portal 2 must keep its position");
        assert!(store.entries[&t2].geometry_override.is_some());
        assert_eq!((r3.x, r3.y), (0.0, 0.0), "fresh portal 3 takes free origin");
        assert_eq!(
            (r4.x, r4.y),
            (step * 2.0, step * 2.0),
            "fresh portal 4 skips occupied cascade slot 1"
        );
        assert!(r4.is_within(&scene.display_area));
    }
}
