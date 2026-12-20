//! Lifecycle verbs on the resident session stream (`docs/api.md`):
//! `Publish`, `Clear`, and `Hold`, plus the one reply shape,
//! `RequestResult`.
//!
//! Surfaces are the strings MCP uses (`zone:<name>`, `widget:<name>`).
//! Failures carry a code from the shared closed set (`tze_hud_scene::error_codes::ERROR_CODES`) and a hint.
//!
//! `Hold` and `Clear` replies are cached by client sequence so a
//! retransmit replays the reply without applying the operation twice.

use std::sync::Arc;

use tokio::sync::Mutex;
use tonic::Status;
use tze_hud_scene::ValidationError;
use tze_hud_scene::element_store::ElementType;
use tze_hud_scene::error_codes::{ERROR_CODES, validation_error_code};

use crate::proto::session::server_message::Payload as ServerPayload;
use crate::proto::session::*;
use crate::session::SharedState;

use super::stream_session::StreamSession;
use super::{
    capability_set_covers, now_ms, now_wall_us, persist_element_store,
    touch_element_store_entry_by_namespace,
};

// ─── RequestResult ───────────────────────────────────────────────────────────

pub(super) fn ok(seq: u64) -> RequestResult {
    RequestResult {
        seq,
        ok: true,
        ..Default::default()
    }
}

/// A failed request. `code` must be in the shared closed set.
pub(super) fn fail(seq: u64, code: &str, hint: impl Into<String>) -> RequestResult {
    debug_assert!(ERROR_CODES.contains(&code), "{code} not in ERROR_CODES");
    RequestResult {
        seq,
        ok: false,
        code: code.to_string(),
        hint: rejection_hint(code, hint.into()),
        ..Default::default()
    }
}

/// Keep the rejection reason and add the next action for its existing category.
/// Request replays pass the same cached reason through this deterministic map.
fn rejection_hint(code: &str, reason: String) -> String {
    let action = match code {
        "INVALID_ARGUMENT" => "Correct the rejected request fields and resend as a new request",
        "NOT_ALLOWED" => {
            "Ask the operator to grant the required allow entry, then reconnect with a fresh SessionInit, then retry"
        }
        "NOT_HELD" => "Publish to obtain a holding before retrying",
        "SAFE_MODE_ACTIVE" => "Wait for SessionResumed before retrying",
        "ZONE_NOT_FOUND" => "Use a configured zone name, then resend Publish",
        "WIDGET_NOT_FOUND" => "Use a registered widget name, then resend Publish",
        "WIDGET_PARAMETER_INVALID" => {
            "Use parameter names, types and values from the widget definition, then resend Publish"
        }
        "CONTENT_REJECTED" => {
            "Use allowed content and a valid publication token; reduce publication/key counts or reuse an existing key before retrying"
        }
        "LEASE_NOT_ACTIVE" => "Wait for an active session before retrying",
        "BUDGET_EXCEEDED" => {
            "Reduce the request or clear unused holdings, then retry as a new request when capacity is available"
        }
        "TIMESTAMP_TOO_OLD" => {
            "Use a timestamp within the current session and resend as a new request"
        }
        "TIMESTAMP_TOO_FUTURE" => {
            "Move the presentation timestamp within the scheduling horizon and resend as a new request"
        }
        "TIMESTAMP_EXPIRY_BEFORE_PRESENT" => {
            "Set expiry after presentation or remove expiry, then resend as a new request"
        }
        "UNAVAILABLE" => "Wait for capacity before retrying with a new request sequence",
        _ => "Retry as a new request; if the failure persists, report it to the operator",
    };
    format!("{reason}; {action}")
}

pub(super) async fn send_result(
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    result: RequestResult,
) {
    let seq = session.next_server_seq();
    let _ = tx
        .send(Ok(ServerMessage {
            sequence: seq,
            timestamp_wall_us: now_wall_us(),
            payload: Some(ServerPayload::RequestResult(result)),
        }))
        .await;
}

/// Send `result` and cache it under `seq` for retransmit replay.
async fn send_cached(
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    result: RequestResult,
) {
    if result.seq > 0 {
        session
            .lease_correlation_cache
            .insert(result.seq, result.clone());
    }
    send_result(session, tx, result).await;
}

/// Replay a cached reply for a retransmitted request. Returns whether it did.
async fn replay_cached(
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    seq: u64,
) -> bool {
    if seq == 0 {
        return false;
    }
    let Some(cached) = session.lease_correlation_cache.get(seq).cloned() else {
        return false;
    };
    send_result(session, tx, cached).await;
    true
}

// ─── Surfaces ────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Surface {
    Zone(String),
    Widget(String),
}

impl Surface {
    pub(super) fn parse(s: &str) -> Result<Self, &'static str> {
        const BAD: &str = "surface is zone:<name> or widget:<name>";
        let (kind, name) = s.split_once(':').ok_or(BAD)?;
        if name.is_empty() {
            return Err(BAD);
        }
        match kind {
            "zone" => Ok(Self::Zone(name.to_string())),
            "widget" => Ok(Self::Widget(name.to_string())),
            _ => Err(BAD),
        }
    }

    /// The internal permission this surface needs, and the allow entry that grants it.
    fn permission(&self) -> (String, String) {
        match self {
            Self::Zone(n) => (format!("publish_zone:{n}"), format!("zone:{n}")),
            Self::Widget(n) => (format!("publish_widget:{n}"), format!("widget:{n}")),
        }
    }
}

/// Parse `surface` and check the agent's allow list covers it.
fn allowed_surface(
    session: &StreamSession,
    seq: u64,
    s: &str,
) -> Result<Surface, Box<RequestResult>> {
    let surface =
        Surface::parse(s).map_err(|hint| Box::new(fail(seq, "INVALID_ARGUMENT", hint)))?;
    let (permission, entry) = surface.permission();
    if capability_set_covers(&session.capabilities, &permission) {
        Ok(surface)
    } else {
        Err(Box::new(not_allowed(seq, &session.agent_name, &entry)))
    }
}

fn not_allowed(seq: u64, agent: &str, entry: &str) -> RequestResult {
    fail(
        seq,
        "NOT_ALLOWED",
        format!("needs \"{entry}\" in [agents.{agent}] allow"),
    )
}

fn revoked(seq: u64) -> RequestResult {
    fail(
        seq,
        "NOT_ALLOWED",
        "pairing was revoked; pair again and reconnect with a fresh SessionInit",
    )
}

fn safe_mode(seq: u64) -> RequestResult {
    fail(
        seq,
        "SAFE_MODE_ACTIVE",
        "the human paused agents; retry after SessionResumed",
    )
}

fn not_held(seq: u64, surface: &str) -> RequestResult {
    fail(
        seq,
        "NOT_HELD",
        format!("you hold nothing on {surface}; Publish first"),
    )
}

// ─── Publish ─────────────────────────────────────────────────────────────────

pub(super) fn can_produce(session: &StreamSession) -> bool {
    capability_set_covers(&session.capabilities, "upload_resource")
        && capability_set_covers(&session.capabilities, "publish_zone:pip")
}

pub(super) async fn live_control(
    state: &Arc<Mutex<SharedState>>,
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    seq: u64,
    request: super::ClientPayload,
    wake: &tze_hud_scene::render_wake::RenderWakeNotifier,
) {
    use super::ClientPayload::*;
    use tze_hud_scene::live::LiveError;
    if replay_cached(session, tx, seq).await {
        return;
    }
    if !can_produce(session) {
        return send_cached(
            session,
            tx,
            fail(seq, "NOT_ALLOWED", "requires both upload and pip grants"),
        )
        .await;
    }
    let unavailable = || {
        fail(
            seq,
            "INVALID_ARGUMENT",
            "open a live stream and wait for readiness",
        )
    };
    let result = match request {
        OpenLiveSurface(open) => {
            let (live, paused) = {
                let st = state.lock().await;
                let scene = st.scene.lock().await;
                (
                    scene.live.clone(),
                    st.safe_mode_atomic
                        .load(std::sync::atomic::Ordering::Acquire),
                )
            };
            if paused || session.safe_mode_active {
                safe_mode(seq)
            } else {
                match super::live::open(session, &live, open, wake) {
                    Ok(status) => {
                        session.live = Some(live);
                        RequestResult {
                            live: Some(status),
                            ..ok(seq)
                        }
                    }
                    Err(LiveError::Busy) => fail(seq, "BUDGET_EXCEEDED", "wait for live capacity"),
                    Err(LiveError::Invalid) => fail(
                        seq,
                        "INVALID_ARGUMENT",
                        "check live dimensions, rate and encoding",
                    ),
                }
            }
        }
        QueryLiveSurface(id) => {
            if let Some((ready, admitted_sequence)) = session
                .live
                .as_ref()
                .and_then(|l| l.query(&session.session_id, &id))
            {
                RequestResult {
                    live: Some(LiveSurfaceStatus {
                        ready,
                        admitted_sequence,
                        stream_id: id,
                        ..Default::default()
                    }),
                    ..ok(seq)
                }
            } else {
                unavailable()
            }
        }
        CloseLiveSurface(id) => {
            if session
                .live
                .as_ref()
                .is_some_and(|l| l.close(&session.session_id, &id))
            {
                state.lock().await.scene.lock().await.sync_live_surface();
                wake.notify();
                ok(seq)
            } else {
                unavailable()
            }
        }
        _ => unreachable!(),
    };
    send_cached(session, tx, result).await;
}

/// Publish to a zone or widget. Durable surfaces reply with `RequestResult`;
/// ephemeral ones are fire-and-forget, success or failure (invariant 2).
pub(super) async fn handle_publish(
    state: &Arc<Mutex<SharedState>>,
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    seq: u64,
    publish: Publish,
    render_wake: &tze_hud_scene::render_wake::RenderWakeNotifier,
) {
    let live = matches!(
        publish.content.as_ref().and_then(|c| c.payload.as_ref()),
        Some(crate::proto::zone_content::Payload::LiveSurface(_))
    );
    if live && replay_cached(session, tx, seq).await {
        return;
    }
    let surface = match allowed_surface(session, seq, &publish.surface) {
        Ok(s) => s,
        Err(r) if live => return send_cached(session, tx, *r).await,
        Err(r) => return send_result(session, tx, *r).await,
    };
    if live
        && (publish.surface != "zone:pip"
            || publish.ttl_ms > 60_000
            || publish.present_at_us != 0
            || publish.expires_at_us != 0)
    {
        return send_cached(
            session,
            tx,
            fail(
                seq,
                "INVALID_ARGUMENT",
                "use live_surface immediately on zone:pip with ttl_ms <= 60000",
            ),
        )
        .await;
    }
    let mut publish = publish;
    if live && publish.ttl_ms == 0 {
        publish.ttl_ms = 30_000;
    }
    let (result, ephemeral, persist, question_wakes) = {
        let mut st = state.lock().await;
        let paused = session.safe_mode_active
            || st
                .safe_mode_atomic
                .load(std::sync::atomic::Ordering::Acquire);
        let mut scene = st.scene.lock().await;
        scene.drain_revoked_resident_rasters();
        let (result, ephemeral, touched) = match &surface {
            Surface::Zone(zone) => {
                let ephemeral = scene
                    .zone_registry
                    .get_by_name(zone)
                    .is_some_and(|d| d.ephemeral);
                let r = if paused {
                    safe_mode(seq)
                } else {
                    publish_zone(&mut scene, &st.resource_store, session, seq, zone, &publish)
                };
                (r, ephemeral, Some((ElementType::Zone, zone.clone())))
            }
            Surface::Widget(widget) => {
                let ephemeral = scene
                    .widget_registry
                    .instances
                    .get(widget)
                    .and_then(|i| scene.widget_registry.definitions.get(&i.widget_type_name))
                    .is_some_and(|d| d.ephemeral);
                let r = if paused {
                    safe_mode(seq)
                } else {
                    publish_widget(&mut scene, session, seq, widget, &publish)
                };
                (r, ephemeral, Some((ElementType::Widget, widget.clone())))
            }
        };
        let question_wakes = scene.take_notification_wait_notifiers();
        drop(scene);
        let persist = match touched {
            Some((ty, name)) if result.ok => {
                touch_element_store_entry_by_namespace(&mut st, ty, &name, now_ms())
            }
            _ => None,
        };
        (result, ephemeral, persist, question_wakes)
    };
    for wake in question_wakes {
        wake.notify();
    }
    if result.ok {
        render_wake.notify();
    }
    persist_element_store(persist).await;
    if live {
        send_cached(session, tx, result).await;
    } else if !ephemeral {
        send_result(session, tx, result).await;
    }
}

fn publish_zone(
    scene: &mut tze_hud_scene::graph::SceneGraph,
    resource_store: &tze_hud_resource::ResourceStore,
    session: &StreamSession,
    seq: u64,
    zone: &str,
    publish: &Publish,
) -> RequestResult {
    let Some(content) = publish
        .content
        .as_ref()
        .and_then(crate::convert::proto_zone_content_to_scene)
    else {
        return fail(seq, "INVALID_ARGUMENT", "zone publish needs content");
    };
    if let tze_hud_scene::types::ZoneContent::Notification(n) = &content
        && let Err(hint) = n.validate()
    {
        return fail(seq, "INVALID_ARGUMENT", hint);
    }
    if matches!(&content, tze_hud_scene::types::ZoneContent::Notification(_))
        && let Err(error) =
            tze_hud_scene::graph::SceneGraph::validate_notification_key(Some(&publish.key))
    {
        return fail(seq, "INVALID_ARGUMENT", error.to_string());
    }
    if !publish.breakpoints.is_empty()
        && !matches!(content, tze_hud_scene::types::ZoneContent::StreamText(_))
    {
        return fail(
            seq,
            "INVALID_ARGUMENT",
            "breakpoints are only valid for stream_text content",
        );
    }
    let now = scene.now_wall_us();
    let zone_exists = scene.zone_registry.get_by_name(zone).is_some();
    if let Some((code, hint)) = timing_error(publish, now, zone, zone_exists) {
        return fail(seq, code, hint);
    }
    let explicit_expiry = expires_at_wall_us(publish, now);
    let expiry = explicit_expiry.or_else(|| {
        matches!(&content, tze_hud_scene::ZoneContent::Notification(n) if !n.actions.is_empty())
            .then(|| {
                publish.present_at_us.max(now).saturating_add(
                    u64::from(session.publication_defaults.answer_window_ms()) * 1_000,
                )
            })
    });
    let resident_raster = if let tze_hud_scene::ZoneContent::StaticImage(id) = &content {
        let stored_id = tze_hud_resource::ResourceId::from_bytes(*id.as_bytes());
        let Some(raster) = resource_store.validated_raster(&stored_id) else {
            let error = tze_hud_scene::SceneGraph::raster_unavailable();
            return fail(seq, validation_error_code(&error), error.to_string());
        };
        Some(std::sync::Arc::new(
            tze_hud_scene::ResidentRasterSource::new(
                *id,
                raster.width,
                raster.height,
                std::sync::Arc::clone(&raster.pixels),
                session.authorization.clone(),
            ),
        ))
    } else {
        None
    };
    let publication = tze_hud_scene::Publication::Zone {
        zone_name: zone.to_string(),
        content,
        merge_key: (!publish.key.is_empty()).then(|| publish.key.clone()),
        // Content expiry (invariant 1): expires_at wins, else ttl_ms
        // counts from presentation.
        expires_at_wall_us: expiry,
        content_classification: None,
        breakpoints: publish.breakpoints.clone(),
        held: false,
        // The owner's answer window, not an agent expiry.
        answer_window: explicit_expiry.is_none() && expiry.is_some(),
    };
    // present_at in the future: hold the publish until due (invariant 1).
    present_or_schedule(
        scene,
        session,
        seq,
        publish.present_at_us,
        now,
        publication,
        resident_raster,
    )
}

/// Commit now, or hold until `present_at_us` (invariant 1).
fn present_or_schedule(
    scene: &mut tze_hud_scene::graph::SceneGraph,
    session: &StreamSession,
    seq: u64,
    present_at_us: u64,
    now: u64,
    publication: tze_hud_scene::Publication,
    resident_raster: Option<std::sync::Arc<tze_hud_scene::ResidentRasterSource>>,
) -> RequestResult {
    let publisher = tze_hud_scene::Publisher {
        namespace: session.namespace.clone(),
        lease_id: None,
        resident_raster,
        resident_authorization: Some(session.authorization.clone()),
        origin: Some(session.publication_origin),
    };
    if present_at_us > now {
        return match scene.schedule_resident_publication(present_at_us, publisher, publication) {
            Ok(_) => ok(seq),
            Err(e) => fail(seq, validation_error_code(&e), e.to_string()),
        };
    }
    match scene.publish(&publisher, &publication) {
        Ok(_) => ok(seq),
        Err(e) => fail(seq, validation_error_code(&e), e.to_string()),
    }
}

fn publish_widget(
    scene: &mut tze_hud_scene::graph::SceneGraph,
    session: &StreamSession,
    seq: u64,
    widget: &str,
    publish: &Publish,
) -> RequestResult {
    // Check original wire names before conversion: an absent/unknown oneof must
    // not silently drop a hidden parameter and admit its valid peers.
    let definition = scene
        .widget_registry
        .instances
        .get(widget)
        .and_then(|instance| {
            scene
                .widget_registry
                .definitions
                .get(&instance.widget_type_name)
        });
    let mut params = std::collections::HashMap::new();
    for parameter in &publish.params {
        let declaration = definition.and_then(|definition| {
            definition
                .parameter_schema
                .iter()
                .find(|declaration| declaration.name == parameter.param_name)
        });
        if let Some(declaration) = declaration {
            if let Err(error) =
                tze_hud_scene::SceneGraph::validate_widget_param_audience(widget, declaration)
            {
                return fail(seq, validation_error_code(&error), error.to_string());
            }
        }
        let Some((name, value)) = crate::convert::proto_to_widget_param_value(parameter) else {
            let expected = declaration
                .map(|declaration| declaration.value_hint())
                .unwrap_or_else(|| "a declared typed value; see hud_surfaces".into());
            return fail(
                seq,
                "WIDGET_PARAMETER_INVALID",
                format!("{widget}.{} must be {expected}", parameter.param_name),
            );
        };
        params.insert(name, value);
    }
    // Reject malformed parameters before scheduling, then validate again on
    // atomic application against the current declaration and lease state.
    let params = match scene.validate_widget_params(widget, &params) {
        Ok(params) => params,
        Err(error) => return fail(seq, validation_error_code(&error), error.to_string()),
    };
    let now = scene.now_wall_us();
    // Widget existence was already checked by typed admission above.
    if let Some((code, message)) = timing_error(publish, now, widget, true) {
        return fail(seq, code, message);
    }
    let publication = tze_hud_scene::Publication::Widget {
        widget_name: widget.into(),
        params,
        merge_key: (!publish.key.is_empty()).then(|| publish.key.clone()),
        // Windows "Show animations" off snaps explicit transitions
        // (hud-ljhku.13).
        transition_ms: if scene.widget_registry.reduce_motion {
            0
        } else {
            publish.transition_ms
        },
        ttl_us: (publish.ttl_ms > 0).then(|| publish.ttl_ms.saturating_mul(1_000)),
        expires_at_wall_us: (publish.expires_at_us > 0).then_some(publish.expires_at_us),
    };
    present_or_schedule(
        scene,
        session,
        seq,
        publish.present_at_us,
        now,
        publication,
        None,
    )
}

/// Absolute content expiry: `expires_at_us` if set, else `ttl_ms` counted
/// from presentation (now, or `present_at_us` if later), else none.
fn expires_at_wall_us(publish: &Publish, now_wall_us: u64) -> Option<u64> {
    if publish.expires_at_us > 0 {
        Some(publish.expires_at_us)
    } else if publish.ttl_ms > 0 {
        let shown_at = publish.present_at_us.max(now_wall_us);
        Some(shown_at.saturating_add(publish.ttl_ms.saturating_mul(1_000)))
    } else {
        None
    }
}

/// Reject timing that can never display, and scheduled publishes to unknown
/// zones (they would otherwise fail silently when due).
fn timing_error(
    publish: &Publish,
    now_wall_us: u64,
    zone: &str,
    zone_exists: bool,
) -> Option<(&'static str, String)> {
    let present = publish.present_at_us;
    if present > now_wall_us.saturating_add(super::DEFAULT_MAX_FUTURE_SCHEDULE_US) {
        return Some((
            "TIMESTAMP_TOO_FUTURE",
            format!("present_at_us ({present}) is beyond the scheduling horizon"),
        ));
    }
    if let Some(expires) = expires_at_wall_us(publish, now_wall_us)
        && expires <= present.max(now_wall_us)
    {
        return Some((
            "TIMESTAMP_EXPIRY_BEFORE_PRESENT",
            format!("expiry ({expires}) must be after the presentation time"),
        ));
    }
    if present > now_wall_us && !zone_exists {
        return Some(("ZONE_NOT_FOUND", format!("no zone {zone}")));
    }
    None
}

// ─── Clear ───────────────────────────────────────────────────────────────────

/// Release a zone or widget publication.
pub(super) async fn handle_clear(
    state: &Arc<Mutex<SharedState>>,
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    seq: u64,
    clear: Clear,
    render_wake: &tze_hud_scene::render_wake::RenderWakeNotifier,
) {
    if replay_cached(session, tx, seq).await {
        return;
    }
    let surface = match allowed_surface(session, seq, &clear.surface) {
        Ok(s) => s,
        Err(r) => return send_result(session, tx, *r).await,
    };
    let (result, question_wakes) = {
        let st = state.lock().await;
        let mut scene = st.scene.lock().await;
        let r = session.authorization.with_live_grants(|_| match &surface {
            Surface::Zone(zone) if !clear.key.is_empty() => {
                scene.clear_notification_key(zone, &session.namespace, &clear.key)
            }
            Surface::Zone(zone) => scene.clear_zone_and_cancel_pending(zone, &session.namespace),
            Surface::Widget(_) if !clear.key.is_empty() => Err(ValidationError::InvalidField {
                field: "key".into(),
                reason: "keyed clear requires a notification zone".into(),
            }),
            Surface::Widget(widget) => scene.clear_widget_for_publisher(widget, &session.namespace),
        });
        let result = match r {
            None => revoked(seq),
            Some(Ok(())) => ok(seq),
            Some(Err(e)) => fail(seq, validation_error_code(&e), e.to_string()),
        };
        if result.ok {
            scene.sync_live_surface();
        }
        (result, scene.take_notification_wait_notifiers())
    };
    for wake in question_wakes {
        wake.notify();
    }
    if result.ok {
        render_wake.notify();
    }
    send_cached(session, tx, result).await;
}

// ─── Hold ────────────────────────────────────────────────────────────────────

/// Extend a holding without resending content.
pub(super) async fn handle_hold(
    state: &Arc<Mutex<SharedState>>,
    session: &mut StreamSession,
    tx: &tokio::sync::mpsc::Sender<Result<ServerMessage, Status>>,
    seq: u64,
    hold: Hold,
    render_wake: &tze_hud_scene::render_wake::RenderWakeNotifier,
) {
    if replay_cached(session, tx, seq).await {
        return;
    }
    let surface = match allowed_surface(session, seq, &hold.surface) {
        Ok(s) => s,
        Err(r) => return send_result(session, tx, *r).await,
    };
    let result = {
        let st = state.lock().await;
        let mut scene = st.scene.lock().await;
        // Pause commits under this same scene owner. Read admission only after
        // both awaits, before touching active or scheduled publications.
        if session.safe_mode_active
            || st
                .safe_mode_atomic
                .load(std::sync::atomic::Ordering::Acquire)
        {
            safe_mode(seq)
        } else {
            session
                .authorization
                .with_live_grants(|_| {
                    let expires = (hold.ttl_ms > 0).then(|| {
                        scene
                            .now_wall_us()
                            .saturating_add(hold.ttl_ms.saturating_mul(1_000))
                    });
                    let held_ttl = RequestResult {
                        ttl_ms: hold.ttl_ms,
                        ..ok(seq)
                    };
                    match &surface {
                        Surface::Zone(zone) => {
                            let ttl_us =
                                (hold.ttl_ms > 0).then(|| hold.ttl_ms.saturating_mul(1_000));
                            if scene.live_hold_invalid(zone, &session.namespace, ttl_us) {
                                return fail(
                                    seq,
                                    "INVALID_ARGUMENT",
                                    "use live Hold ttl_ms in 1..60000",
                                );
                            }
                            if scene.hold_zone_publications(zone, &session.namespace, ttl_us) {
                                held_ttl
                            } else {
                                not_held(seq, &hold.surface)
                            }
                        }
                        Surface::Widget(widget) => {
                            if scene.hold_widget_publications(widget, &session.namespace, expires) {
                                held_ttl
                            } else {
                                not_held(seq, &hold.surface)
                            }
                        }
                    }
                })
                .unwrap_or_else(|| revoked(seq))
        }
    };
    if result.ok {
        render_wake.notify();
    }
    send_cached(session, tx, result).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfaces_parse_like_mcp() {
        assert_eq!(
            Surface::parse("zone:subtitle"),
            Ok(Surface::Zone("subtitle".into()))
        );
        assert_eq!(
            Surface::parse("widget:gauge"),
            Ok(Surface::Widget("gauge".into()))
        );
        let id = tze_hud_scene::types::SceneId::new();
        assert!(Surface::parse(&format!("tile:{}", id.as_uuid())).is_err());
        assert!(Surface::parse("tile:nope").is_err());
        assert!(Surface::parse("zone:").is_err());
        assert!(Surface::parse("portal:x").is_err());
    }

    /// Every code the session server can put in a `RequestResult` is in the
    /// shared closed set (invariant 8).
    #[test]
    fn grpc_codes_are_in_the_shared_set() {
        let sources = [include_str!("verbs.rs")];
        let re = regex_lite_codes();
        for src in sources {
            for code in re(src) {
                assert!(
                    ERROR_CODES.contains(&code.as_str()),
                    "{code} not in ERROR_CODES"
                );
            }
        }
    }

    /// Quoted SHOUTY_SNAKE strings passed as codes: `fail(seq, "X"`, a
    /// `("X", …)` error tuple, or `"X".to_string()` in a code position.
    fn regex_lite_codes() -> impl Fn(&str) -> Vec<String> {
        |src: &str| {
            let mut out = Vec::new();
            for line in src.lines() {
                let t = line.trim_start();
                if t.starts_with("//") || t.starts_with("assert") {
                    continue;
                }
                let mut rest = line;
                while let Some(i) = rest.find('"') {
                    let after = &rest[i + 1..];
                    let Some(j) = after.find('"') else { break };
                    let lit = &after[..j];
                    let is_code = lit.len() > 3
                        && lit.contains('_')
                        && lit.chars().all(|c| c.is_ascii_uppercase() || c == '_');
                    let next = &after[j + 1..];
                    if is_code
                        && (next.starts_with(".to_string()")
                            || next.starts_with(',')
                            || next.starts_with(')'))
                    {
                        out.push(lit.to_string());
                    }
                    rest = next;
                }
            }
            out
        }
    }
}
