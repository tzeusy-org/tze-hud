//! The five MCP verbs (`docs/api.md`): `hud_surfaces`, `hud_publish`,
//! `hud_hold`, `hud_clear`, `hud_input`.
//!
//! Every verb acts on a surface string handed out by `hud_surfaces`:
//! `zone:<name>`, `widget:<name>`, or `portal:<id>`. Identity comes from the
//! caller's PSK (the namespace is the agent id), so no call carries a
//! namespace or token. Times are milliseconds. Failures are
//! [`McpError::Tool`] with a stable code and a hint naming the next call.

use crate::publish_wait::{
    PortalWaitClaim, PortalWaitEntry, PortalWaitMap, PublishReply, WaitClaim,
};
use crate::{
    error::McpError,
    server::{InputNotifiers, PortalHandle},
    types::McpResult,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Mutex;
use tze_hud_portal::hub::{
    MAX_NAME_BYTES, PortalError, PortalHub, PortalKey, PortalStatus, Publish,
};
use tze_hud_scene::{
    Publication, Publisher, SceneId, ValidationError,
    config::AgentIdentity,
    dock::DockPublishError,
    graph::{NotificationOutcome, PendingActionKind, SceneGraph},
    render_wake::RenderWakeNotifier,
    types::{
        ACTION_TARGET_HINT, ActionRole, LeaseState, NOTIFICATION_PROGRESS_HINT, NotificationAction,
        NotificationPayload, Rgba, StatusBarPayload, WidgetDefinition, WidgetParamType,
        WidgetParameterValue, ZoneContent, ZoneMediaType,
    },
    widget_deadline::widget_params_at,
};

/// Default content lifetime for a zone publish without `ttl_ms`.
pub const DEFAULT_ZONE_TTL_MS: u64 = 60_000;
/// Longest `delay_ms` accepted (matches the gRPC scheduling horizon).
pub const MAX_DELAY_MS: u64 = 300_000;
/// Lifetime of an MCP agent's lease; every publish and hold renews it. The
/// lease is bookkeeping (lease expiry clears the agent's publications); content
/// lifetime is the per-publication expiry.
pub const MCP_LEASE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// Longest `wait_ms` long-poll for `hud_input`.
pub const MAX_WAIT_MS: u64 = 55_000;
/// Longest `wait_ms` long-poll for a portal publish (10 s inside the adapter's 60 s deadline).
pub const MAX_PORTAL_WAIT_MS: u64 = 50_000;

/// Build a tool error: a stable code plus a hint for the model.
pub fn tool_err(code: &'static str, hint: impl Into<String>) -> McpError {
    McpError::Tool {
        code,
        hint: hint.into(),
    }
}

pub(crate) fn invalid(hint: impl Into<String>) -> McpError {
    tool_err("INVALID_ARGUMENT", hint)
}

// ─── Per-agent MCP state ─────────────────────────────────────────────────────

/// A notification action press or displaced receipt delivered to an agent
/// and not yet acked.
/// Redelivered on every `hud_input` until acked. (Portal input is queued and
/// redelivered by the portal hub.)
#[derive(Clone, Debug, serde::Serialize, Deserialize)]
struct ActionItem {
    id: String,
    zone: String,
    kind: PendingActionKind,
    key: Option<String>,
}

#[derive(Clone, Default, Debug, serde::Serialize, Deserialize)]
pub(crate) struct AgentState {
    /// The agent's MCP lease (renewed by publish and hold).
    lease: Option<SceneId>,
    /// Delivered, unacked action presses, oldest first.
    delivered: Vec<ActionItem>,
}

/// Maximum remembered `(agent, scope_label, portal_id)` reclaimed-portal
/// markers retained across owner row-close (`×`) overrides so dead sessions
/// that never reconnect cannot grow memory unboundedly.
const MAX_RECLAIMED_PORTALS: usize = 256;

/// Server-side MCP state, keyed by owner (agent id, or a session scope's
/// namespace).
#[derive(Default, Debug)]
pub struct McpState {
    agents: std::sync::Mutex<HashMap<String, AgentState>>,
    /// Portals reclaimed by an owner override (`×`) for
    /// `(agent_id, scope_label, portal_id)` so only that session's first
    /// re-attach publish after 404 re-init reports `reattached: true`.
    reclaimed_portals:
        std::sync::Mutex<std::collections::VecDeque<(String, Option<String>, String)>>,
    /// Armed portal `wait_ms` reservations keyed by `(owner, portal_id)`.
    portal_waits: PortalWaitMap,
    next_portal_wait: AtomicU64,
}

impl McpState {
    fn try_with<R>(&self, agent: &str, f: impl FnOnce(&mut AgentState) -> R) -> McpResult<R> {
        let mut agents = match self.agents.try_lock() {
            Ok(agents) => agents,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(tool_err(
                    "INTERNAL",
                    "input state unavailable; retry hud_input",
                ));
            }
        };
        Ok(f(agents.entry(agent.to_string()).or_default()))
    }

    pub(crate) fn agents(&self) -> std::sync::MutexGuard<'_, HashMap<String, AgentState>> {
        self.agents.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn with<R>(&self, agent: &str, f: impl FnOnce(&mut AgentState) -> R) -> R {
        f(self.agents().entry(agent.to_string()).or_default())
    }

    fn lease(&self, owner: &str) -> Option<SceneId> {
        self.agents().get(owner)?.lease
    }

    fn delivered_count(&self, owner: &str) -> usize {
        self.agents().get(owner).map_or(0, |s| s.delivered.len())
    }

    /// Drop a released session's lease record, un-ACKed actions, and portal waits.
    pub(crate) fn forget(&self, owner: &str) {
        self.agents().remove(owner);
        self.portal_waits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(entry_owner, _), _| entry_owner != owner);
    }

    #[allow(clippy::too_many_arguments)]
    fn try_arm_portal_wait(
        &self,
        owner: &str,
        pid: &str,
        incarnation: u64,
        accepted_at_us: u64,
        preexisting_ids: HashSet<String>,
        portals: PortalHandle,
        portal_wake: RenderWakeNotifier,
        input_notifiers: InputNotifiers,
    ) -> Option<PortalWaitClaim> {
        let key = (owner.to_owned(), pid.to_owned());
        let mut waits = self.portal_waits.lock().unwrap_or_else(|p| p.into_inner());
        if waits.contains_key(&key) {
            return None;
        }
        let token = self.next_portal_wait.fetch_add(1, Ordering::Relaxed) + 1;
        let entry = PortalWaitEntry {
            token,
            incarnation,
            accepted_at_us,
            preexisting_ids,
        };
        waits.insert(key, entry.clone());
        drop(waits);
        Some(PortalWaitClaim {
            waits: Arc::clone(&self.portal_waits),
            owner: owner.to_owned(),
            portal_id: pid.to_owned(),
            entry,
            portals,
            portal_wake,
            input_notifiers,
        })
    }

    fn reserved_portal_input_ids(&self, hub: &PortalHub, owner: &str, now_us: u64) -> Vec<String> {
        let waits = self.portal_waits.lock().unwrap_or_else(|p| p.into_inner());
        waits
            .iter()
            .filter(|((entry_owner, _), _)| entry_owner == owner)
            .filter_map(|((_, pid), entry)| {
                entry
                    .claimed_input(hub, owner, pid, now_us)
                    .map(|input| input.id.clone())
            })
            .collect()
    }

    pub(crate) fn mark_portal_reclaimed(
        &self,
        agent: &str,
        scope_label: Option<String>,
        portal_id: &str,
    ) {
        let key = (agent.to_owned(), scope_label, portal_id.to_owned());
        let mut guard = self
            .reclaimed_portals
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = guard.iter().position(|entry| entry == &key) {
            guard.remove(pos);
        }
        if guard.len() >= MAX_RECLAIMED_PORTALS {
            guard.pop_front();
        }
        guard.push_back(key);
    }

    pub(crate) fn take_portal_reclaimed(
        &self,
        agent: &str,
        scope_label: Option<&str>,
        portal_id: &str,
    ) -> bool {
        let mut guard = self
            .reclaimed_portals
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = guard
            .iter()
            .position(|(a, l, p)| a == agent && l.as_deref() == scope_label && p == portal_id)
        {
            guard.remove(pos);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn knows(&self, owner: &str) -> bool {
        self.agents().contains_key(owner)
    }
}

/// Everything a verb needs for one call.
pub struct ToolCtx<'a> {
    pub scene: &'a Arc<Mutex<SceneGraph>>,
    pub portals: Option<&'a PortalHandle>,
    pub input_notifiers: &'a InputNotifiers,
    #[cfg(any(test, feature = "test-harness"))]
    pub input_wait_probe: Option<&'a tokio::sync::watch::Sender<bool>>,
    pub portal_wake: &'a RenderWakeNotifier,
    pub render_wake: &'a RenderWakeNotifier,
    pub state: &'a McpState,
    /// The runtime's safe-mode flag, shared with gRPC. While set, every
    /// mutating verb is refused.
    pub safe_mode: &'a AtomicBool,
    pub agent: &'a AgentIdentity,
    /// Who owns what this call touches: the agent id, or its session
    /// scope's namespace. Permissions still come from `agent`.
    pub owner: &'a str,
    /// The caller's session scope, if it named one.
    pub scope: Option<&'a crate::scopes::Scope>,
    /// Every live session, for naming another session's portal.
    pub scopes: &'a crate::scopes::Scopes,
    /// Server-owned implicit widget motion; never a model-visible parameter.
    pub widget_transition_ms: u32,
    pub publication_defaults: &'a tze_hud_scene::PublicationDefaults,
    /// Admission-time text measurement behind `clipped`; `None` reports none.
    pub text_fit: Option<&'a dyn tze_hud_scene::TextFit>,
    /// Foreground-window resolver for `callout:overlay` admission.
    pub foreground_resolver: Option<&'a dyn tze_hud_scene::ForegroundWindowResolver>,
    /// Read-only pairing-verified raster lookup for `image` blocks.
    pub raster_lookup: Option<&'a dyn tze_hud_scene::RasterLookup>,
}

/// The one error every mutating verb returns while the human has paused agents.
fn safe_mode_active() -> McpError {
    tool_err(
        "SAFE_MODE_ACTIVE",
        "the human paused agents; carry on in chat and retry at your next milestone",
    )
}

/// Refuse a call whose session ended while it was in flight. Checked under
/// the scene or hub lock, after release marked the scope, so released
/// content can never be re-added.
pub(crate) fn check_scope_live(ctx: &ToolCtx<'_>) -> McpResult<()> {
    if ctx.scope.is_some_and(crate::scopes::Scope::is_released) {
        return Err(invalid("this MCP session ended; reconnect"));
    }
    Ok(())
}

/// Refuse a mutating verb during safe mode (all surfaces, including portals).
pub(crate) fn check_not_safe_mode(ctx: &ToolCtx<'_>) -> McpResult<()> {
    if ctx.safe_mode.load(Ordering::Acquire) {
        return Err(safe_mode_active());
    }
    Ok(())
}

// ─── Surfaces ────────────────────────────────────────────────────────────────

const DOCK_PERMISSION: &str = "publish_widget:*";
const DOCK_KEY_HINT: &str = "one dock widget per type per session; no key";
// A small byte ceiling also bounds tokenization of arbitrary names.
const DOCK_HINT_MAX_BYTES: usize = 60;

/// A parsed surface string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Surface {
    Zone(String),
    Widget(String),
    Dock(String),
    Callout,
    Portal(String),
}

impl Surface {
    pub fn parse(s: &str) -> McpResult<Self> {
        let bad = || {
            invalid(
                "surface is zone:<name>, widget:<name>, dock:<type>, callout:overlay, or portal:<id>; call hud_surfaces",
            )
        };
        let (kind, name) = s.split_once(':').ok_or_else(bad)?;
        if name.is_empty() {
            return Err(bad());
        }
        match kind {
            "zone" => Ok(Self::Zone(name.into())),
            "widget" => Ok(Self::Widget(name.into())),
            "dock" => Ok(Self::Dock(name.into())),
            "callout" if name == "overlay" => Ok(Self::Callout),
            "callout" => Err(invalid("unknown callout surface; use callout:overlay")),
            "portal" => Ok(Self::Portal(name.into())),
            _ => Err(bad()),
        }
    }

    /// The internal permission this surface needs, and the allow entry that grants it.
    pub fn permission(&self) -> (String, String) {
        match self {
            Self::Zone(n) => (format!("publish_zone:{n}"), format!("zone:{n}")),
            Self::Widget(n) => (format!("publish_widget:{n}"), format!("widget:{n}")),
            Self::Dock(_) => (DOCK_PERMISSION.into(), "widget:*".into()),
            Self::Callout => (tze_hud_scene::CALLOUT_PERMISSION.into(), "callout".into()),
            Self::Portal(_) => ("resident_mcp".into(), "portal".into()),
        }
    }
}

/// Reject a surface the agent's allow list doesn't cover.
fn check_allowed(ctx: &ToolCtx<'_>, surface: &Surface) -> McpResult<()> {
    let (permission, entry) = surface.permission();
    if ctx.agent.allows(&permission) {
        Ok(())
    } else {
        Err(not_allowed(&ctx.agent.agent_id, &entry))
    }
}

pub fn not_allowed(agent_id: &str, allow_entry: &str) -> McpError {
    tool_err(
        "NOT_ALLOWED",
        format!(
            "needs \"{allow_entry}\" in [agents.{agent_id}] allow; call hud_surfaces for what you may use"
        ),
    )
}

/// How long until `ns`'s last publication on `widget` clears, counting the
/// owner's auto-clear limit (which a hold cannot extend).
fn widget_expires_in(scene: &SceneGraph, widget: &str, ns: &str, now: u64) -> Option<u64> {
    scene
        .widget_registry
        .active_for_widget(widget)
        .iter()
        .filter(|r| r.publisher_namespace == ns)
        .map(|r| scene.widget_expiry(r))
        .chain(scene.scheduled_widget_publication_expiries(widget, ns))
        .filter_map(|expiry| remaining_ms(expiry, now))
        .max()
}

fn dock_expiry(scene: &SceneGraph, kind: &str, owner: &str) -> Option<u64> {
    let instance = scene.dock_instance(owner, kind)?;
    scene
        .widget_registry
        .active_for_widget(&instance.instance_name)
        .iter()
        .filter(|record| record.publisher_namespace == owner)
        .filter_map(|record| scene.widget_expiry(record))
        .max()
}

/// How long until the publication `ns` just made on `widget` (under `key`)
/// clears, counting the owner's auto-clear limit. Other publications of
/// `ns` there (other keys, a stack) keep their own expiry.
fn published_expires_in(
    scene: &SceneGraph,
    widget: &str,
    ns: &str,
    key: Option<&str>,
    now: u64,
) -> Option<u64> {
    // Prefer the matching key, then newest, then last stored on a tie.
    let record = scene
        .widget_registry
        .active_for_widget(widget)
        .iter()
        .filter(|r| r.publisher_namespace == ns)
        .max_by_key(|r| (r.merge_key.as_deref() == key, r.published_at_wall_us))?;
    remaining_ms(scene.widget_expiry(record), now)
}

fn remaining_ms(expires_at_us: Option<u64>, now_us: u64) -> Option<u64> {
    expires_at_us.map(|e| e.saturating_sub(now_us) / 1_000)
}

fn accepts(types: &[ZoneMediaType]) -> String {
    types
        .iter()
        .filter_map(|t| match t {
            ZoneMediaType::StreamText => Some("text"),
            ZoneMediaType::ShortTextWithIcon => Some("notification"),
            ZoneMediaType::KeyValuePairs => Some("status_bar"),
            ZoneMediaType::StaticImage => None,
            ZoneMediaType::SolidColor => Some("solid_color"),
            ZoneMediaType::BlockCard => Some("block_card"),
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn named_widget_definition<'a>(
    scene: &'a SceneGraph,
    instance: &str,
) -> Option<&'a WidgetDefinition> {
    let instance = scene.widget_registry.instances.get(instance)?;
    scene
        .widget_registry
        .get_definition(&instance.widget_type_name)
}

fn widget_params(definition: Option<&WidgetDefinition>) -> Value {
    let mut out = Map::new();
    let Some(def) = definition else {
        return Value::Object(out);
    };
    for d in &def.parameter_schema {
        if d.audience != tze_hud_scene::WidgetParamAudience::Model {
            continue;
        }
        let c = d.constraints.as_ref();
        let ty = match d.param_type {
            WidgetParamType::Deadline if d.deadline_counts_up() => "elapsed<=24h".into(),
            WidgetParamType::Deadline => "deadline<=24h".into(),
            WidgetParamType::F32 => match (c.and_then(|c| c.f32_min), c.and_then(|c| c.f32_max)) {
                (Some(lo), Some(hi)) if c.is_some_and(|c| c.f32_integer) => {
                    format!("integer {lo}..{hi}")
                }
                (Some(lo), Some(hi)) => format!("number {lo}..{hi}"),
                _ => "number".into(),
            },
            WidgetParamType::String => {
                match c.and_then(|c| c.string_max_bytes).filter(|n| *n > 0) {
                    Some(n) => format!("string<={n}"),
                    None => "string".into(),
                }
            }
            WidgetParamType::Color => "color".into(),
            WidgetParamType::Enum => match c {
                Some(c) if !c.enum_allowed_values.is_empty() => {
                    format!("enum {}", c.enum_allowed_values.join("|"))
                }
                _ => "enum".into(),
            },
            WidgetParamType::F32Series => {
                let max = c
                    .and_then(|c| c.series_max_len)
                    .filter(|&n| n > 0)
                    .unwrap_or(tze_hud_scene::WIDGET_F32_SERIES_MAX_LEN as u32);
                match (c.and_then(|c| c.f32_min), c.and_then(|c| c.f32_max)) {
                    (Some(lo), Some(hi)) => format!("series<={max} {lo}..{hi}"),
                    _ => format!("series<={max}"),
                }
            }
            WidgetParamType::Items => {
                let max = c
                    .and_then(|c| c.items_max_len)
                    .filter(|&n| n > 0)
                    .unwrap_or(tze_hud_scene::WIDGET_ITEMS_MAX_LEN as u32);
                let states = c
                    .filter(|c| !c.item_allowed_states.is_empty())
                    .map(|c| format!(",state:{}", c.item_allowed_states.join("|")))
                    .unwrap_or_default();
                format!("items<={max}(label,value?{states})")
            }
        };
        out.insert(d.name.clone(), json!(ty));
    }
    Value::Object(out)
}

// ─── hud_surfaces ────────────────────────────────────────────────────────────

async fn measured_scene<'a>(
    ctx: &ToolCtx<'a>,
    operation: &'static str,
) -> tokio::sync::MutexGuard<'a, SceneGraph> {
    let started = tracing::enabled!(target: "tze_hud_mcp_phases", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    if started.is_some() {
        tracing::debug!(target: "tze_hud_mcp_phases", phase = "scene_lock_wait", operation);
    }
    let scene = ctx.scene.lock().await;
    if let Some(started) = started {
        tracing::debug!(target: "tze_hud_mcp_phases", phase = "scene_lock_acquired", operation, elapsed_us = started.elapsed().as_micros());
    }
    scene
}

/// List the surfaces this agent may use and what it holds now.
pub async fn hud_surfaces(ctx: &ToolCtx<'_>) -> McpResult<Value> {
    let ns = ctx.owner;
    let mut surfaces = Vec::new();
    {
        let scene = measured_scene(ctx, "surfaces").await;
        let now = scene.now_wall_us();
        let mut zones: Vec<_> = scene.zone_registry.zones.values().collect();
        zones.sort_by(|a, b| a.name.cmp(&b.name));
        for z in zones {
            let surface = Surface::Zone(z.name.clone());
            if !ctx.agent.allows(&surface.permission().0) {
                continue;
            }
            let mut o = Map::new();
            o.insert("s".into(), json!(format!("zone:{}", z.name)));
            o.insert("accepts".into(), json!(accepts(&z.accepted_media_types)));
            let active = scene.zone_registry.active_for_zone(&z.name);
            match z.contention_policy {
                tze_hud_scene::ContentionPolicy::LatestWins
                | tze_hud_scene::ContentionPolicy::Replace => {
                    o.insert("one".into(), json!(true));
                    if active.iter().any(|item| {
                        item.publisher_namespace != ns
                            && scene
                                .reported_zone_publication_expiry(item)
                                .is_none_or(|expiry| expiry > now)
                    }) {
                        o.insert("busy".into(), json!(true));
                    }
                }
                tze_hud_scene::ContentionPolicy::Stack { max_depth } => {
                    o.insert("max".into(), json!(max_depth));
                }
                _ => {}
            }
            let expiries: Vec<_> = active
                .iter()
                .filter(|r| r.publisher_namespace == ns)
                .map(|r| scene.reported_zone_publication_expiry(r))
                .chain(scene.scheduled_zone_publication_expiries(&z.name, ns))
                .collect();
            if !expiries.is_empty() {
                o.insert("held".into(), json!(true));
            }
            if let Some(ms) = expiries
                .iter()
                .filter_map(|expiry| remaining_ms(*expiry, now))
                .max()
            {
                o.insert("expires_in_ms".into(), json!(ms));
            }
            surfaces.push(Value::Object(o));
        }
        let mut widgets: Vec<_> = scene
            .widget_registry
            .instances
            .keys()
            .filter(|name| !scene.is_dock_widget(name))
            .cloned()
            .collect();
        widgets.sort();
        for w in widgets {
            let surface = Surface::Widget(w.clone());
            if !ctx.agent.allows(&surface.permission().0) {
                continue;
            }
            let mut o = Map::new();
            o.insert("s".into(), json!(format!("widget:{w}")));
            o.insert(
                "params".into(),
                widget_params(named_widget_definition(&scene, &w)),
            );
            let active = scene.widget_registry.active_for_widget(&w);
            if active.iter().any(|r| r.publisher_namespace == ns) {
                o.insert("held".into(), json!(true));
                if let Some(ms) = widget_expires_in(&scene, &w, ns, now) {
                    o.insert("expires_in_ms".into(), json!(ms));
                }
            }
            surfaces.push(Value::Object(o));
        }
        if ctx.agent.allows(DOCK_PERMISSION) {
            let owner_live = check_scope_live(ctx).is_ok();
            for (kind, def) in scene.dock_types() {
                let mut entry =
                    json!({ "s": format!("dock:{kind}"), "params": widget_params(Some(def)) });
                if owner_live
                    && let Some(expiry) =
                        dock_expiry(&scene, kind, ns).filter(|expiry| *expiry > now)
                {
                    entry["held"] = json!(true);
                    entry["expires_in_ms"] = json!(remaining_ms(Some(expiry), now));
                }
                surfaces.push(entry);
            }
        }
        if ctx.agent.allows(tze_hud_scene::CALLOUT_PERMISSION) {
            let mut o = Map::new();
            o.insert("s".into(), json!(tze_hud_scene::CALLOUT_SURFACE));
            o.insert("max".into(), json!(tze_hud_scene::MAX_CALLOUTS_PER_SESSION));
            o.insert(
                "max_ttl_ms".into(),
                json!(tze_hud_scene::MAX_CALLOUT_TTL_MS),
            );
            if let Some(ms) = scene.callout_holding_expires_in_ms(ns) {
                o.insert("held".into(), json!(true));
                o.insert("expires_in_ms".into(), json!(ms));
            }
            surfaces.push(Value::Object(o));
        }
    }
    if portals_enabled(ctx) {
        // Absent service stays undiscoverable; a present failed Hub refuses.
        let portals = with_portals(ctx, |hub, _| (Ok(hub.list(ns)), false))?;
        for p in portals {
            let mut o = Map::new();
            o.insert("s".into(), json!(format!("portal:{}", p.id)));
            o.insert("state".into(), json!(p.status.as_str()));
            if p.pending_input > 0 {
                o.insert("pending_input".into(), json!(p.pending_input));
            }
            if p.unread > 0 {
                o.insert("unread".into(), json!(p.unread));
            }
            surfaces.push(Value::Object(o));
        }
    }
    Ok(json!({ "surfaces": surfaces }))
}

// ─── hud_publish ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishParams {
    pub surface: String,
    pub content: Option<Value>,
    pub params: Option<Map<String, Value>>,
    pub ttl_ms: Option<u64>,
    pub delay_ms: Option<u64>,
    pub wait_ms: Option<u64>,
    pub key: Option<String>,
    pub status: Option<String>,
    pub expects_reply: Option<bool>,
    pub display_name: Option<String>,
}

pub fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> McpResult<T> {
    serde_json::from_value(args).map_err(|e| invalid(e.to_string()))
}

/// Publish to a surface: zone content, widget params, or portal output.
pub(crate) async fn hud_publish<'a>(
    ctx: &ToolCtx<'a>,
    args: Value,
    project: Option<&Value>,
) -> McpResult<PublishReply<'a>> {
    let started = tokio::time::Instant::now();
    let has_key = args.get("key").is_some();
    let has_display_name = args.get("display_name").is_some();
    let p: PublishParams = parse_args(args)?;
    let surface = Surface::parse(&p.surface)?;
    check_allowed(ctx, &surface)?;
    check_not_safe_mode(ctx)?;
    if matches!(surface, Surface::Dock(_)) {
        if has_key {
            return Err(invalid(DOCK_KEY_HINT));
        }
        if has_display_name {
            return Err(invalid("display_name doesn't apply to dock widgets"));
        }
    }
    check_fields(&surface, &p, ctx.scope.is_some())?;
    match surface {
        Surface::Zone(zone) => publish_zone(ctx, &zone, p, started).await,
        Surface::Widget(widget) => publish_widget(ctx, &widget, p)
            .await
            .map(PublishReply::plain),
        Surface::Dock(kind) => publish_dock(ctx, &kind, p).await.map(PublishReply::plain),
        Surface::Callout => crate::callout::publish_callout(ctx, p)
            .await
            .map(PublishReply::plain),
        Surface::Portal(pid) => publish_portal(ctx, &pid, p, project, started).await,
    }
}

/// Reject fields that don't apply to the surface kind, so a mistaken call
/// fails loudly instead of silently dropping intent.
/// A session (`scoped`) may name its zone cards with `display_name`.
fn check_fields(surface: &Surface, p: &PublishParams, scoped: bool) -> McpResult<()> {
    let zone = matches!(surface, Surface::Zone(_));
    let callout = matches!(surface, Surface::Callout);
    let portal = matches!(surface, Surface::Portal(_));
    let fields = [
        ("wait_ms", !(zone || portal) && p.wait_ms.is_some()),
        (
            "content",
            !(zone || portal || callout) && p.content.is_some(),
        ),
        ("params", (zone || portal || callout) && p.params.is_some()),
        ("delay_ms", portal && p.delay_ms.is_some()),
        ("status", !portal && p.status.is_some()),
        ("expects_reply", !portal && p.expects_reply.is_some()),
        (
            "display_name",
            !(portal || zone && scoped) && p.display_name.is_some(),
        ),
    ];
    let target = if matches!(surface, Surface::Dock(_)) {
        "dock widgets"
    } else {
        &p.surface
    };
    if let Some((field, _)) = fields.into_iter().find(|(_, set)| *set) {
        return Err(invalid(format!("{field} doesn't apply to {target}")));
    }
    if portal && p.wait_ms.is_some() && p.expects_reply != Some(true) {
        return Err(invalid("wait_ms on a portal needs expects_reply:true"));
    }
    Ok(())
}

/// Check the current lease without renewing or granting one. Hold must refuse
/// a suspended lease before changing content, even if the pause atomic is stale.
pub(crate) fn existing_lease(ctx: &ToolCtx<'_>, scene: &SceneGraph) -> McpResult<Option<SceneId>> {
    let existing = ctx.state.lease(ctx.owner);
    if existing
        .and_then(|id| scene.leases.get(&id))
        .is_some_and(|lease| lease.state == LeaseState::Suspended)
    {
        return Err(safe_mode_active());
    }
    Ok(existing)
}

/// The agent's MCP lease: reuse (and renew) it while active, else grant one.
/// A Suspended lease means safe mode: never grant around it.
pub(crate) fn ensure_lease(ctx: &ToolCtx<'_>, scene: &mut SceneGraph) -> McpResult<SceneId> {
    let ns = ctx.owner;
    if let Some(id) = existing_lease(ctx, scene)?
        && scene.lease_is_active(&id)
        && scene.renew_lease(id, MCP_LEASE_TTL_MS).is_ok()
    {
        return Ok(id);
    }
    let id = scene.grant_lease(ns, MCP_LEASE_TTL_MS);
    ctx.state.with(ns, |s| s.lease = Some(id));
    Ok(id)
}

/// Report the cut fields in a publish reply as `{name: characters drawn}`;
/// absent (identical bytes) when everything fits.
fn with_clipped<K: AsRef<str>>(mut reply: Value, clipped: &[(K, usize)]) -> Value {
    if !clipped.is_empty() {
        reply["clipped"] = clipped
            .iter()
            .map(|(name, drawn)| (name.as_ref().to_owned(), json!(drawn)))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    reply
}

pub(crate) fn ok_with_expiry(expires_in_ms: Option<u64>) -> Value {
    match expires_in_ms {
        Some(ms) => json!({ "ok": true, "expires_in_ms": ms }),
        None => json!({ "ok": true }),
    }
}

fn zone_names(scene: &SceneGraph) -> String {
    let mut names: Vec<_> = scene.zone_registry.zones.keys().cloned().collect();
    names.sort();
    names.join(", ")
}

/// Map a scene rejection to a stable code and hint.
pub fn scene_error(e: &ValidationError) -> McpError {
    use ValidationError as V;
    match e {
        V::ZoneNotFound { name } => tool_err(
            "ZONE_NOT_FOUND",
            format!("no zone {name}; call hud_surfaces"),
        ),
        V::ZoneMediaTypeMismatch { zone } => tool_err(
            "CONTENT_REJECTED",
            format!("zone {zone} doesn't accept this content type; see accepts in hud_surfaces"),
        ),
        V::ZoneMaxPublishersReached { zone, .. } | V::ZoneMaxKeysReached { zone, .. } => tool_err(
            "CONTENT_REJECTED",
            format!("zone {zone} is full; hud_clear your older publication or reuse its key"),
        ),
        V::ZonePublishSafeModeActive { .. } => safe_mode_active(),
        V::ZonePublishLeaseOrphaned { .. }
        | V::ZonePublishLeaseNotActive { .. }
        | V::ZonePublishLeaseNotFound { .. } => tool_err("LEASE_NOT_ACTIVE", "retry hud_publish"),
        V::WidgetNotFound { name } => tool_err(
            "WIDGET_NOT_FOUND",
            format!("no widget {name}; call hud_surfaces"),
        ),
        V::WidgetUnknownParameter { widget, param } => tool_err(
            "WIDGET_PARAMETER_INVALID",
            format!("{widget} has no param {param}; see params in hud_surfaces"),
        ),
        V::WidgetParameterTypeMismatch {
            widget,
            param,
            expected,
        } => tool_err(
            "WIDGET_PARAMETER_INVALID",
            format!("{widget}.{param} must be {expected}"),
        ),
        V::WidgetParameterInvalidValue {
            widget,
            param,
            reason,
        } => tool_err(
            "WIDGET_PARAMETER_INVALID",
            format!("{widget}.{param}: {reason}"),
        ),
        V::WidgetMaxPublishersReached { widget, .. } => tool_err(
            "CONTENT_REJECTED",
            format!("widget {widget} is full; retry later"),
        ),
        // The two MCP-reachable `key` reasons and raster-unavailable hints are
        // complete hints already.
        V::InvalidField { field, reason }
            if (field == "key" && KEY_REASONS.contains(&reason.as_str()))
                || field == "resource" =>
        {
            tool_err("INVALID_ARGUMENT", reason.clone())
        }
        // Other scene text can carry ids or internal nouns: one fixed hint
        // per code.
        other => {
            let code = tze_hud_scene::error_codes::validation_error_code(other);
            tool_err(code, fallback_hint(code))
        }
    }
}

/// `InvalidField` reasons on `key` that are returned as the hint verbatim.
const KEY_REASONS: [&str; 2] = [
    "notification key must be at most 256 UTF-8 bytes",
    "keyed clear requires a notification zone",
];

/// The hint for a scene refusal whose own text is not model-facing.
fn fallback_hint(code: &str) -> &'static str {
    match code {
        "LEASE_NOT_ACTIVE" => "retry hud_publish",
        "NOT_HELD" => "you hold nothing there; hud_publish first",
        "BUDGET_EXCEEDED" => "too much content; hud_clear older content, then retry",
        "CONTENT_REJECTED" => "zone refused this publish; call hud_surfaces",
        _ => "request not accepted; call hud_surfaces and resend",
    }
}

/// Infer the content `type` from what the zone accepts when an object omits it.
fn with_inferred_type(content: Value, accepted: &[ZoneMediaType]) -> Value {
    match content {
        Value::Object(mut o) if !o.contains_key("type") => {
            let ty = if o.contains_key("blocks") && accepted.contains(&ZoneMediaType::BlockCard) {
                "block_card"
            } else {
                match accepted.first() {
                    Some(ZoneMediaType::ShortTextWithIcon) => "notification",
                    Some(ZoneMediaType::KeyValuePairs) => "status_bar",
                    Some(ZoneMediaType::SolidColor) => "solid_color",
                    Some(ZoneMediaType::StaticImage) => "static_image",
                    Some(ZoneMediaType::BlockCard) => "block_card",
                    _ => "stream_text",
                }
            };
            o.insert("type".into(), json!(ty));
            Value::Object(o)
        }
        other => other,
    }
}

async fn publish_zone<'a>(
    ctx: &ToolCtx<'a>,
    zone: &str,
    p: PublishParams,
    started: tokio::time::Instant,
) -> McpResult<PublishReply<'a>> {
    let ns = ctx.owner.to_owned();
    let raw = p
        .content
        .filter(|c| !c.is_null() && c.as_str() != Some(""))
        .ok_or_else(|| {
            invalid("zone publish needs content (a string, or an object for structured zones)")
        })?;
    let delay_ms = p.delay_ms.unwrap_or(0);
    if delay_ms > MAX_DELAY_MS {
        return Err(tool_err(
            "TIMESTAMP_TOO_FUTURE",
            format!("delay_ms is at most {MAX_DELAY_MS}"),
        ));
    }
    // Only a session gets here with a name: once this publish is accepted it
    // labels this and later cards.
    let relabel = match (p.display_name.as_deref(), ctx.scope) {
        (Some(name), Some(scope)) => Some((
            scope,
            crate::scopes::sanitize_label(name)
                .ok_or_else(|| invalid("display_name needs a visible character"))?,
        )),
        _ => None,
    };
    let mut scene = measured_scene(ctx, "publish_zone").await;
    check_scope_live(ctx)?;
    let Some(def) = scene.zone_registry.zones.get(zone) else {
        return Err(tool_err(
            "ZONE_NOT_FOUND",
            format!("no zone {zone}; known: {}", zone_names(&scene)),
        ));
    };
    let content = parse_zone_content(&with_inferred_type(raw, &def.accepted_media_types))?;
    if p.wait_ms.is_some()
        && !matches!(&content, ZoneContent::Notification(n) if !n.actions.is_empty())
    {
        return Err(invalid(
            "wait_ms needs a notification with actions; omit it for other content",
        ));
    }
    if matches!(&content, ZoneContent::Notification(_)) {
        SceneGraph::validate_notification_key(p.key.as_deref()).map_err(|e| scene_error(&e))?;
    }
    let resident_raster = if let Some(id) = content.image_resource_id() {
        let Some(source) = ctx.raster_lookup.and_then(|lookup| {
            lookup.lookup_validated_raster(&id, ctx.agent.authorization.clone())
        }) else {
            let error = SceneGraph::raster_unavailable();
            return Err(scene_error(&error));
        };
        Some(Arc::new(source))
    } else {
        None
    };
    if !SceneGraph::zone_accepts_content(def, &content) {
        return Err(scene_error(&ValidationError::ZoneMediaTypeMismatch {
            zone: zone.to_string(),
        }));
    }
    // Measured at admission with the renderer's shaper and current tokens.
    // Stream text scrolls and tail-anchors by design, so only cards and
    // status entries report.
    let mut clipped = Vec::new();
    let mut measure = |scene: &SceneGraph,
                       content: &ZoneContent,
                       key: Option<&str>,
                       display: Option<&str>,
                       image_size: Option<(u32, u32)>| {
        clipped = match (content, ctx.text_fit) {
            (ZoneContent::Notification(payload), Some(fit)) => {
                fit.notification(scene, zone, payload, display, image_size)
            }
            (ZoneContent::BlockCard(payload), Some(fit)) => {
                fit.block_card(scene, zone, payload, image_size)
            }
            (ZoneContent::StatusBar(payload), Some(fit)) => {
                fit.status_bar(scene, zone, payload, key)
            }
            _ => Vec::new(),
        };
    };
    if delay_ms > 0 {
        measure(
            &scene,
            &content,
            p.key.as_deref(),
            None,
            resident_raster.as_ref().map(|r| r.dimensions()),
        );
    }
    // Read the owner default exactly once, after resolving the content. Explicit
    // zero remains held; ordinary zone content keeps its historical default.
    let answer_window = p.ttl_ms.is_none()
        && matches!(&content, ZoneContent::Notification(n) if !n.actions.is_empty());
    let ttl_ms = p.ttl_ms.unwrap_or_else(|| {
        if answer_window {
            u64::from(ctx.publication_defaults.answer_window_ms())
        } else {
            DEFAULT_ZONE_TTL_MS
        }
    });
    let lease_id = ensure_lease(ctx, &mut scene)?;
    let deadline =
        started + std::time::Duration::from_millis(p.wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
    let claim = if p.wait_ms.is_some_and(|ms| ms > 0) {
        let ready = ctx.input_notifiers.try_for_agent(&ns)?;
        let active = Arc::new(AtomicBool::new(true));
        let id = SceneId::new();
        let signal = RenderWakeNotifier::new(move || ready.notify_waiters());
        scene.register_action_notifier(&ns, signal.clone());
        // The scene classifies acceptance independently of this task being
        // polled. Preserve the original call window, including admission time.
        let remaining_us = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_micros() as u64; // bounded by MAX_WAIT_MS
        let deadline_mono_us = scene.now_monotonic_us().saturating_add(remaining_us);
        scene.arm_notification_wait(
            id,
            &ns,
            Arc::clone(&active),
            deadline_mono_us,
            signal.clone(),
        );
        Some(WaitClaim {
            scene: Arc::clone(ctx.scene),
            id,
            namespace: ns.clone(),
            active,
            ready: signal,
        })
    } else {
        None
    };
    // The new label captions this card too; a refused publish restores it.
    let version_before_relabel = scene.version;
    let previous_label = relabel.as_ref().map(|(scope, label)| {
        scene.set_scoped_session_label(&ns, Some(label.clone()));
        scope.session_label()
    });
    let refused = |scene: &mut SceneGraph, error: &ValidationError| {
        if let Some(previous) = previous_label.clone() {
            scene.set_scoped_session_label(&ns, previous);
            scene.version = version_before_relabel;
        }
        scene_error(error)
    };
    let ttl_us = (ttl_ms > 0).then(|| ttl_ms.saturating_mul(1_000));
    let (now, expires_at) = if delay_ms > 0 {
        let now = scene.now_wall_us();
        let present_at = now.saturating_add(delay_ms.saturating_mul(1_000));
        let expires_at = ttl_us.map(|ttl| present_at.saturating_add(ttl));
        let has_raster = resident_raster.is_some() || content.image_resource_id().is_some();
        let publisher = Publisher {
            namespace: ns.clone(),
            lease_id: Some(lease_id),
            resident_raster,
            resident_authorization: None,
            origin: None,
        };
        let publication = Publication::Zone {
            zone_name: zone.to_string(),
            content,
            merge_key: p.key.filter(|key| !key.is_empty()),
            expires_at_wall_us: expires_at,
            content_classification: None,
            breakpoints: Vec::new(),
            held: expires_at.is_none(),
            answer_window,
        };
        let batch_id = if has_raster {
            if let Some(claim) = &claim {
                scene
                    .schedule_resident_notification(present_at, publisher, publication, claim.id)
                    .map_err(|error| refused(&mut scene, &error))?
            } else {
                scene
                    .schedule_resident_publication(present_at, publisher, publication)
                    .map_err(|error| refused(&mut scene, &error))?
            }
        } else if let Some(claim) = &claim {
            scene.schedule_notification(present_at, publisher, publication, claim.id)
        } else {
            scene.schedule_publication(present_at, publisher, publication)
        };
        if zone == "subtitle"
            && tracing::enabled!(target: "tze_hud_delay_diagnostic", tracing::Level::DEBUG)
        {
            let span = tracing::Span::current();
            if span
                .metadata()
                .is_some_and(|m| m.name() == "mcp_request" && m.target() == "tze_hud_mcp_phases")
                && let Some(span_id) = span.id()
            {
                let (batch_hi, batch_lo) = batch_id.as_uuid().as_u64_pair();
                tracing::debug!(target: "tze_hud_delay_diagnostic",
                    event = "delayed_enqueued", request_span_id = span_id.into_u64(),
                    batch_hi, batch_lo, scheduled_at_wall_us = now, present_at_wall_us = present_at,
                    expires_at_wall_us = expires_at, is_subtitle = true);
            }
        }
        (now, expires_at)
    } else {
        scene
            .publish_to_zone_with_measurement(
                zone,
                content,
                &ns,
                lease_id,
                p.key,
                ttl_us,
                claim.as_ref().map(|claim| claim.id),
                answer_window,
                resident_raster,
                &mut measure,
            )
            .map_err(|error| refused(&mut scene, &error))?
    };
    if let Some((scope, label)) = relabel {
        scope.set_label(label);
    }
    let wakes = scene.take_notification_wait_notifiers();
    drop(scene);
    for wake in wakes {
        wake.notify();
    }
    // A quiescent renderer must present/schedule this question before its call waits.
    ctx.render_wake.notify();
    let Some(claim) = claim else {
        return Ok(PublishReply::plain(with_clipped(
            ok_with_expiry(expires_at.map(|at| at.saturating_sub(now) / 1_000)),
            &clipped,
        )));
    };
    let activity = InputPollLease::start(ctx, &ns, deadline).await?;
    let ready = ctx.input_notifiers.try_for_agent(&ns)?;
    loop {
        let mut notified = std::pin::pin!(ready.notified());
        notified.as_mut().enable();
        let mut scene = lock_scene(ctx, deadline).await?;
        match scene.notification_wait_outcome(claim.id) {
            Some(NotificationOutcome::Answered) => {
                let action = scene
                    .notification_wait_answer(claim.id, &ns)
                    .expect("accepted claimed answer stays in FIFO");
                let mut reply = ok_with_expiry(
                    expires_at.map(|at| at.saturating_sub(scene.now_wall_us()) / 1_000),
                );
                match &action.kind {
                    PendingActionKind::Callback(callback) => {
                        reply["action"] = json!(callback);
                    }
                    PendingActionKind::Reply { callback_id, text } => {
                        reply["action"] = json!(callback_id);
                        reply["text"] = json!(text);
                    }
                    PendingActionKind::Dismiss => {
                        reply["action"] = json!("dismiss");
                        reply["kind"] = json!("dismiss");
                    }
                    PendingActionKind::Displaced => {
                        unreachable!("a claimed answer is a human action, never a trim")
                    }
                }
                let reply = with_clipped(reply, &clipped);
                return Ok(PublishReply::answered(reply, scene, claim, activity));
            }
            Some(NotificationOutcome::Gone(reason)) => {
                let reply = PublishReply::plain(with_clipped(
                    json!({"ok":true,"gone":reason.as_str()}),
                    &clipped,
                ));
                scene.release_notification_wait(claim.id);
                drop(scene);
                return Ok(reply);
            }
            None => {}
        }
        if tokio::time::Instant::now() >= deadline {
            // Read a live retimed holding, including a still-scheduled admission.
            let expiry = scene
                .zone_registry
                .active_for_zone(zone)
                .iter()
                .find(|r| r.publication_id == claim.id)
                .map(|r| scene.reported_zone_publication_expiry(r))
                .or_else(|| {
                    scene
                        .scheduled_publications
                        .iter()
                        .find(|s| s.notification_publication == Some(claim.id))
                        .map(|s| scene.reported_scheduled_zone_expiry(s))
                })
                .unwrap_or(expires_at);
            scene.release_notification_wait(claim.id);
            let reply = with_clipped(
                ok_with_expiry(expiry.map(|at| at.saturating_sub(scene.now_wall_us()) / 1_000)),
                &clipped,
            );
            drop(scene);
            return Ok(PublishReply::plain(reply));
        }
        drop(scene);
        #[cfg(any(test, feature = "test-harness"))]
        let _waiting = ctx.input_wait_probe.map(crate::server::InputWaitGuard::arm);
        tokio::select! {
            _ = notified.as_mut() => {},
            _ = tokio::time::sleep_until(deadline) => {},
        }
    }
}

/// The configured widget transition (`motion.state.ms`, read at startup),
/// snapped to 0 while Windows "Show animations" is off as of the last config
/// reload (hud-ljhku.13), matching gRPC publishes.
fn widget_transition_ms(scene: &SceneGraph, ctx: &ToolCtx<'_>) -> u32 {
    if scene.widget_registry.reduce_motion {
        0
    } else {
        ctx.widget_transition_ms
    }
}

async fn publish_widget(ctx: &ToolCtx<'_>, widget: &str, p: PublishParams) -> McpResult<Value> {
    let ns = ctx.owner.to_owned();
    let delay_ms = p.delay_ms.unwrap_or(0);
    if delay_ms > MAX_DELAY_MS {
        return Err(tool_err(
            "TIMESTAMP_TOO_FUTURE",
            format!("delay_ms is at most {MAX_DELAY_MS}"),
        ));
    }
    let params = p
        .params
        .ok_or_else(|| invalid("widget publish needs params; see params in hud_surfaces"))?;
    let mut scene = ctx.scene.lock().await;
    check_scope_live(ctx)?;
    if scene.is_dock_widget(widget) || !scene.widget_registry.instances.contains_key(widget) {
        return Err(tool_err(
            "WIDGET_NOT_FOUND",
            format!("no widget {widget}; call hud_surfaces"),
        ));
    }
    let typed = typed_widget_params(&params, named_widget_definition(&scene, widget), widget)?;
    let typed = scene
        .validate_widget_params(widget, &typed)
        .map_err(|e| scene_error(&e))?;
    // Measure the widget as it will draw (current params under this call's),
    // but report only params this call set.
    let clipped: Vec<(String, usize)> = ctx
        .text_fit
        .map(|fit| {
            let mut drawn = scene
                .widget_registry
                .instances
                .get(widget)
                .map(|instance| instance.current_params.clone())
                .unwrap_or_default();
            drawn.extend(typed.clone());
            fit.widget(&scene, widget, &drawn)
                .into_iter()
                .filter(|(param, _)| typed.contains_key(param))
                .collect()
        })
        .unwrap_or_default();
    let lease_id = ensure_lease(ctx, &mut scene)?;
    let ttl_ms = p.ttl_ms.unwrap_or(0);
    let now = scene.now_wall_us();
    let ttl_us = (ttl_ms > 0).then(|| ttl_ms.saturating_mul(1_000));
    if delay_ms > 0 {
        let present_at = now.saturating_add(delay_ms.saturating_mul(1_000));
        let owner_ttl = scene
            .widget_registry
            .instances
            .get(widget)
            .and_then(|instance| instance.auto_clear_ms)
            .map(|ms| ms.saturating_mul(1_000));
        let expiry = match (ttl_us, owner_ttl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
        .map(|ttl| present_at.saturating_add(ttl));
        let transition_ms = widget_transition_ms(&scene, ctx);
        scene.schedule_publication(
            present_at,
            Publisher {
                namespace: ns,
                lease_id: Some(lease_id),
                resident_raster: None,
                resident_authorization: None,
                origin: None,
            },
            Publication::Widget {
                widget_name: widget.into(),
                params: typed,
                merge_key: p.key,
                transition_ms,
                ttl_us,
                expires_at_wall_us: None,
            },
        );
        return Ok(with_clipped(
            ok_with_expiry(remaining_ms(expiry, now)),
            &clipped,
        ));
    }
    let expires = ttl_us.map(|ttl| now.saturating_add(ttl));
    let key = p.key.clone();
    let transition_ms = widget_transition_ms(&scene, ctx);
    scene
        .publish_to_widget_for_lease(
            widget,
            typed,
            &ns,
            p.key,
            transition_ms,
            expires,
            Some(lease_id),
        )
        .map_err(|e| scene_error(&e))?;
    let now = scene.now_wall_us();
    Ok(with_clipped(
        ok_with_expiry(published_expires_in(
            &scene,
            widget,
            &ns,
            key.as_deref(),
            now,
        )),
        &clipped,
    ))
}

fn unknown_dock_type(scene: &SceneGraph) -> McpError {
    let accepts = scene
        .dock_types()
        .map(|(kind, _)| kind)
        .collect::<Vec<_>>()
        .join(", ");
    let hint = format!("dock accepts: {accepts}");
    if accepts.is_empty() || hint.len() > DOCK_HINT_MAX_BYTES {
        tool_err(
            "WIDGET_NOT_FOUND",
            "dock type unavailable; see dock types in hud_surfaces",
        )
    } else {
        tool_err("WIDGET_NOT_FOUND", hint)
    }
}

fn dock_param_error(error: McpError) -> McpError {
    let McpError::Tool { code, hint } = &error;
    if *code == "WIDGET_PARAMETER_INVALID" && hint.len() > DOCK_HINT_MAX_BYTES {
        tool_err(
            "WIDGET_PARAMETER_INVALID",
            "check the parameter names and types in hud_surfaces",
        )
    } else {
        error
    }
}

fn dock_publish_error(scene: &SceneGraph, error: DockPublishError) -> McpError {
    match error {
        DockPublishError::Full => tool_err("CONTENT_REJECTED", "dock full; show this in a card"),
        DockPublishError::Widget(ValidationError::WidgetNotFound { .. }) => {
            unknown_dock_type(scene)
        }
        DockPublishError::Widget(error) => dock_param_error(scene_error(&error)),
    }
}

async fn publish_dock(ctx: &ToolCtx<'_>, kind: &str, p: PublishParams) -> McpResult<Value> {
    if p.delay_ms.unwrap_or(0) > 0 {
        return Err(invalid("dock widgets publish immediately; omit delay_ms"));
    }
    let params = p
        .params
        .ok_or_else(|| invalid("dock publish needs params; see hud_surfaces"))?;
    let mut scene = ctx.scene.lock().await;
    check_scope_live(ctx)?;
    check_not_safe_mode(ctx)?;
    existing_lease(ctx, &scene)?;
    let definition = scene
        .dock_definition(kind)
        .ok_or_else(|| unknown_dock_type(&scene))?;
    let typed =
        typed_widget_params(&params, Some(definition), &p.surface).map_err(dock_param_error)?;
    let admitted = scene
        .validate_dock_publish(kind, &typed, ctx.owner)
        .map_err(|e| dock_publish_error(&scene, e))?;
    let lease_id = ensure_lease(ctx, &mut scene)?;
    let transition_ms = widget_transition_ms(&scene, ctx);
    scene
        .publish_admitted_to_dock(
            Some(admitted),
            kind,
            typed,
            ctx.owner,
            Some(lease_id),
            transition_ms,
            p.ttl_ms.unwrap_or(0),
        )
        .map_err(|e| dock_publish_error(&scene, e))?;
    let instance = scene
        .dock_instance(ctx.owner, kind)
        .expect("accepted dock widget");
    let clipped = ctx
        .text_fit
        .filter(|_| !params.is_empty() && scene.widget_visible(instance))
        .map(|fit| {
            let drawn = widget_params_at(&instance.current_params, scene.now_wall_us());
            fit.widget(&scene, &instance.instance_name, &drawn)
                .into_iter()
                .filter(|(param, _)| params.contains_key(param))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let expires = published_expires_in(
        &scene,
        &instance.instance_name,
        ctx.owner,
        None,
        scene.now_wall_us(),
    );
    Ok(with_clipped(ok_with_expiry(expires), &clipped))
}

/// Whether this agent may hold portals and the portal driver is wired, so
/// discovery and input polling ask it.
fn portals_enabled(ctx: &ToolCtx<'_>) -> bool {
    ctx.portals.is_some()
        && ctx
            .agent
            .allows(&Surface::Portal(String::new()).permission().0)
}

/// Complete one synchronous Hub operation, then wake eligible work unlocked.
fn with_portals<T>(
    ctx: &ToolCtx<'_>,
    apply: impl FnOnce(&mut PortalHub, u64) -> (McpResult<T>, bool),
) -> McpResult<T> {
    let portals = ctx.portals.ok_or_else(|| {
        tool_err(
            "UNAVAILABLE",
            "the portal service isn't running; retry later",
        )
    })?;
    let portal_started = tracing::enabled!(target: "tze_hud_mcp_phases", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    if portal_started.is_some() {
        tracing::debug!(target: "tze_hud_mcp_phases", phase = "portal_lock_wait");
    }
    let (result, changed) = {
        let mut hub = portals.hub.lock().map_err(|_| {
            if let Some(started) = &portal_started {
                tracing::debug!(target: "tze_hud_mcp_phases", phase = "portal_lock_error",
                    code = "INTERNAL", elapsed_us = started.elapsed().as_micros());
            }
            tool_err(
                "INTERNAL",
                "the portal service failed; retry after it restarts",
            )
        })?;
        if let Some(started) = &portal_started {
            tracing::debug!(target: "tze_hud_mcp_phases", phase = "portal_lock_acquired",
                elapsed_us = started.elapsed().as_micros());
        }
        apply(&mut hub, portals.clock.now_us())
    };
    if let Some(started) = &portal_started {
        // The current Hub returns synchronously; this is not a remote acknowledgement.
        tracing::debug!(
            target: "tze_hud_mcp_phases",
            phase = "portal_reply",
            code = match &result {
                Ok(_) => "OK",
                Err(error) => error.code(),
            },
            elapsed_us = started.elapsed().as_micros()
        );
    }
    if result.is_ok() && changed {
        ctx.portal_wake.notify();
    }
    result
}

/// A portal refusal in the shared error set; `NotHeld` names the surface.
fn portal_err(e: PortalError, surface: &str) -> McpError {
    match e {
        PortalError::NotHeld => not_held(surface),
        e => {
            let (code, hint) = crate::error::map_portal(e);
            tool_err(code, hint)
        }
    }
}

pub(crate) fn project_name(value: &Value) -> Result<&str, &'static str> {
    value
        .as_str()
        .filter(|s| s.len() <= MAX_NAME_BYTES && !s.chars().any(char::is_control))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("tze-hud/project needs a nonblank name of at most 128 bytes without controls")
}

fn unreserved_portal_pending(hub: &PortalHub, state: &McpState, owner: &str, now_us: u64) -> usize {
    let total: usize = hub.list(owner).iter().map(|p| p.pending_input).sum();
    let reserved = state.reserved_portal_input_ids(hub, owner, now_us).len();
    total.saturating_sub(reserved)
}

async fn publish_portal<'a>(
    ctx: &ToolCtx<'a>,
    pid: &str,
    p: PublishParams,
    project: Option<&Value>,
    started: tokio::time::Instant,
) -> McpResult<PublishReply<'a>> {
    let project = match ctx.scope {
        Some(scope) => scope.project.as_deref(),
        None => project.map(project_name).transpose().map_err(invalid)?,
    };
    // The hub refuses these without saying which field; name it here.
    let name_ok = |s: &str| !s.is_empty() && s.len() <= MAX_NAME_BYTES;
    if !name_ok(pid) {
        return Err(invalid(format!("portal id is 1..{MAX_NAME_BYTES} bytes")));
    }
    if !p.display_name.as_deref().is_none_or(name_ok) {
        return Err(invalid(format!(
            "display_name is 1..{MAX_NAME_BYTES} bytes"
        )));
    }
    if !p.key.as_deref().is_none_or(name_ok) {
        return Err(invalid(format!(
            "portal key is 1..{MAX_NAME_BYTES} bytes; omit key to append"
        )));
    }
    let text = match p.content {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => return Err(invalid("portal content is the output text (a string)")),
    };
    let status = p
        .status
        .as_deref()
        .map(PortalStatus::parse)
        .transpose()
        .map_err(|_| invalid("portal status must be active or degraded; hud_clear detaches"))?;
    let wait_ms = p
        .wait_ms
        .unwrap_or(0)
        .min(MAX_WAIT_MS)
        .min(MAX_PORTAL_WAIT_MS);
    let deadline = started + std::time::Duration::from_millis(wait_ms);
    let (was_live, outcome, portal_pending, claim) = with_portals(ctx, |hub, now| {
        if let Err(error) = check_not_safe_mode(ctx).and_then(|()| check_scope_live(ctx)) {
            return (Err(error), false);
        }
        if let Some(error) = another_sessions_portal(ctx, hub, pid) {
            return (Err(error), false);
        }
        let key = PortalKey::new(ctx.owner, pid);
        let was_live = hub.get(&key).is_some();
        // Older adapters only supply a session label. Use its original
        // caption for the project, before duplicate roster suffixes.
        let legacy = if project.is_none() && !was_live {
            ctx.scope.and_then(crate::scopes::Scope::session_label)
        } else {
            None
        };
        let project = project
            .or_else(|| {
                legacy
                    .as_ref()
                    .map(|l| l.window_token.as_deref().unwrap_or(&l.caption))
            })
            .unwrap_or(pid);
        (
            hub.publish_in_project(
                &key,
                project,
                Publish {
                    display_name: p
                        .display_name
                        .or_else(|| legacy.as_ref().map(|l| l.caption.clone())),
                    text,
                    key: p.key,
                    expects_reply: p.expects_reply.unwrap_or(false),
                    status,
                },
                p.ttl_ms,
                now,
            )
            .map(|outcome| {
                let claim = if wait_ms > 0 {
                    let incarnation = hub.incarnation(&key).expect("live portal after publish");
                    let preexisting_ids: HashSet<String> = hub
                        .get(&key)
                        .map(|portal| portal.inputs.iter().map(|i| i.id.clone()).collect())
                        .unwrap_or_default();
                    ctx.state.try_arm_portal_wait(
                        ctx.owner,
                        pid,
                        incarnation,
                        now,
                        preexisting_ids,
                        ctx.portals.expect("enabled portal handle").clone(),
                        ctx.portal_wake.clone(),
                        ctx.input_notifiers.clone(),
                    )
                } else {
                    None
                };
                let portal_pending = unreserved_portal_pending(hub, ctx.state, ctx.owner, now);
                (was_live, outcome, portal_pending, claim)
            })
            .map_err(|e| portal_err(e, &p.surface)),
            true,
        )
    })?;
    let scope_label = ctx.scope.and_then(crate::scopes::Scope::label);
    let reattached = outcome.reattached
        || (!was_live
            && ctx
                .state
                .take_portal_reclaimed(&ctx.agent.agent_id, scope_label.as_deref(), pid));
    let build_reply = |pending_input: usize| {
        let mut result = ok_with_expiry(p.ttl_ms.filter(|ms| *ms > 0));
        result["reattached"] = json!(reattached);
        result["pending_input"] = json!(pending_input);
        if outcome.unread > 0 {
            result["unread"] = json!(outcome.unread);
        }
        result
    };
    let Some(claim) = claim else {
        let zone_pending = {
            let scene = ctx.scene.lock().await;
            scene.pending_action_count(ctx.owner) + ctx.state.delivered_count(ctx.owner)
        };
        return Ok(PublishReply::plain(build_reply(
            portal_pending + zone_pending,
        )));
    };
    let ns = ctx.owner.to_owned();
    let released = || ctx.scope.is_some_and(crate::scopes::Scope::is_released);
    let portals = ctx.portals.expect("enabled portal handle");
    let ready = {
        let _scene = lock_scene(ctx, deadline).await?;
        if released() {
            return Ok(PublishReply::plain(json!({"ok": true, "gone": "cleared"})));
        }
        ctx.input_notifiers.try_for_agent(&ns)?
    };
    let activity = InputPollLease::start(ctx, &ns, deadline).await?;
    loop {
        let mut notified = std::pin::pin!(ready.notified());
        notified.as_mut().enable();
        if released() {
            return Ok(PublishReply::plain(json!({"ok": true, "gone": "cleared"})));
        }
        let matched = with_input_hub(portals, deadline, |hub| {
            let now_us = portals.clock.now_us();
            if let Some(input) = claim.claimed_input(hub, now_us) {
                let id = input.id.clone();
                let text = input.text.clone();
                let portal_pending = unreserved_portal_pending(hub, ctx.state, &ns, now_us);
                Ok(Some((id, text, portal_pending)))
            } else {
                Ok(None)
            }
        })
        .await?;
        if let Some((input_id, text, portal_pending)) = matched {
            let zone_pending = {
                let scene = lock_scene(ctx, deadline).await?;
                if released() {
                    return Ok(PublishReply::plain(json!({"ok": true, "gone": "cleared"})));
                }
                scene.pending_action_count(&ns) + ctx.state.delivered_count(&ns)
            };
            let mut reply = build_reply(portal_pending + zone_pending);
            reply["reply"] = json!(text);
            return Ok(PublishReply::portal_answered(
                reply, claim, input_id, activity,
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            drop(claim);
            let portal_pending = with_input_hub(portals, deadline, |hub| {
                Ok(unreserved_portal_pending(
                    hub,
                    ctx.state,
                    &ns,
                    portals.clock.now_us(),
                ))
            })
            .await?;
            let zone_pending = {
                let scene = lock_scene(ctx, deadline).await?;
                if released() {
                    return Ok(PublishReply::plain(json!({"ok": true, "gone": "cleared"})));
                }
                scene.pending_action_count(&ns) + ctx.state.delivered_count(&ns)
            };
            return Ok(PublishReply::plain(build_reply(
                portal_pending + zone_pending,
            )));
        }
        {
            #[cfg(any(test, feature = "test-harness"))]
            let _waiting = ctx.input_wait_probe.map(crate::server::InputWaitGuard::arm);
            tokio::select! {
                _ = notified.as_mut() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }
}

/// A portal id belongs to the session that attached it until it detaches
/// or the runtime reclaims it; another session of the agent is refused.
fn another_sessions_portal(ctx: &ToolCtx<'_>, hub: &PortalHub, pid: &str) -> Option<McpError> {
    let mut owner = None;
    hub.visit_holdings(|key, _, _| {
        if key.id == pid
            && key.agent != ctx.owner
            && tze_hud_scene::scope::owner_agent(&key.agent) == ctx.agent.agent_id
        {
            owner = Some(key.agent.clone());
        }
    });
    let label = ctx.scopes.by_namespace(&owner?).and_then(|s| s.label());
    let who = label.map_or_else(
        || "another session".to_owned(),
        |l| format!("session \"{l}\""),
    );
    Some(tool_err(
        "NOT_ALLOWED",
        format!("portal:{pid} belongs to your {who}; publish to another portal id"),
    ))
}

// ─── hud_hold ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldParams {
    pub surface: String,
    pub ttl_ms: u64,
}

fn not_held(surface: &str) -> McpError {
    tool_err(
        "NOT_HELD",
        format!("you hold nothing on {surface}; hud_publish first"),
    )
}

/// Extend a holding without resending content. `ttl_ms` 0 holds until cleared.
pub async fn hud_hold(ctx: &ToolCtx<'_>, args: Value) -> McpResult<Value> {
    let p: HoldParams = parse_args(args)?;
    let surface = Surface::parse(&p.surface)?;
    check_allowed(ctx, &surface)?;
    check_not_safe_mode(ctx)?;
    let ns = ctx.owner.to_owned();
    let ttl = (p.ttl_ms > 0).then_some(p.ttl_ms);
    if let Surface::Portal(pid) = surface {
        with_portals(ctx, |hub, now| {
            let result = check_not_safe_mode(ctx)
                .and_then(|()| check_scope_live(ctx))
                .and_then(|()| {
                    hub.hold(&PortalKey::new(ns, pid), p.ttl_ms, now)
                        .map_err(|e| portal_err(e, &p.surface))
                });
            (result, true)
        })?;
        return Ok(ok_with_expiry(ttl));
    }
    let mut scene = ctx.scene.lock().await;
    check_not_safe_mode(ctx)?;
    check_scope_live(ctx)?;
    existing_lease(ctx, &scene)?;
    let now = scene.now_wall_us();
    let ttl_us = ttl.map(|ms| ms.saturating_mul(1_000));
    let expires = ttl_us.map(|t| now.saturating_add(t));
    let expiry = match surface {
        Surface::Zone(zone) if scene.hold_zone_publications(&zone, &ns, ttl_us) => ttl,
        Surface::Widget(widget) if scene.hold_widget_publications(&widget, &ns, expires) => {
            widget_expires_in(&scene, &widget, &ns, scene.now_wall_us())
        }
        Surface::Dock(kind) => {
            scene
                .dock_definition(&kind)
                .ok_or_else(|| unknown_dock_type(&scene))?;
            if dock_expiry(&scene, &kind, &ns).is_none_or(|expiry| expiry <= now)
                || !scene.hold_dock_widget(&ns, &kind, p.ttl_ms)
            {
                return Err(tool_err(
                    "NOT_HELD",
                    "you hold no such dock widget; hud_publish first",
                ));
            }
            remaining_ms(dock_expiry(&scene, &kind, &ns), scene.now_wall_us())
        }
        Surface::Callout => {
            let ms = scene
                .hold_callouts(&ns, p.ttl_ms)
                .map_err(crate::callout::callout_err)?;
            Some(ms)
        }
        _ => return Err(not_held(&p.surface)),
    };
    ensure_lease(ctx, &mut scene)?;
    drop(scene);
    ctx.render_wake.notify();
    Ok(ok_with_expiry(expiry))
}

// ─── hud_clear ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClearParams {
    pub surface: String,
    pub key: Option<String>,
}

/// Release a zone publication, a widget publication, or a portal (detach).
pub async fn hud_clear(ctx: &ToolCtx<'_>, args: Value) -> McpResult<Value> {
    let has_key = args.get("key").is_some();
    let p: ClearParams = parse_args(args)?;
    let surface = Surface::parse(&p.surface)?;
    check_allowed(ctx, &surface)?;
    if has_key && matches!(surface, Surface::Dock(_)) {
        return Err(invalid(DOCK_KEY_HINT));
    }
    let key = p.key.as_deref().filter(|key| !key.is_empty());
    if key.is_some() && !matches!(&surface, Surface::Zone(_) | Surface::Callout) {
        return Err(invalid(
            "keyed clear requires a notification zone or callout:overlay",
        ));
    }
    let ns = ctx.owner.to_owned();
    match surface {
        Surface::Zone(zone) => {
            let mut scene = ctx.scene.lock().await;
            match key {
                Some(key) => scene.clear_notification_key(&zone, &ns, key),
                None => scene.clear_zone_and_cancel_pending(&zone, &ns),
            }
            .map_err(|e| scene_error(&e))?;
        }
        Surface::Widget(widget) => {
            let mut scene = ctx.scene.lock().await;
            scene
                .clear_widget_for_publisher(&widget, &ns)
                .map_err(|e| scene_error(&e))?;
        }
        Surface::Dock(kind) => {
            let mut scene = ctx.scene.lock().await;
            check_scope_live(ctx)?;
            scene
                .dock_definition(&kind)
                .ok_or_else(|| unknown_dock_type(&scene))?;
            scene.clear_dock_widget(&ns, &kind);
        }
        Surface::Callout => {
            {
                let mut scene = ctx.scene.lock().await;
                scene
                    .clear_callouts(&ns, key)
                    .map_err(crate::callout::callout_err)?;
            }
            ctx.render_wake.notify();
        }
        Surface::Portal(pid) => {
            with_portals(ctx, |hub, _| {
                (
                    hub.clear(&PortalKey::new(ns, pid))
                        .map_err(|e| portal_err(e, &p.surface)),
                    true,
                )
            })?;
        }
    }
    Ok(json!({ "ok": true }))
}

// ─── hud_input ───────────────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputParams {
    #[serde(default)]
    pub ack: Vec<String>,
    pub wait_ms: Option<u64>,
    pub max_items: Option<usize>,
}

pub(crate) static NEXT_ACTION_ID: AtomicU64 = AtomicU64::new(1);

/// How long one wait for the shared scene or portal Hub may outlast the
/// call's input deadline. Their holders (a frame turn, the runtime's
/// scene-availability waiter, another call) keep them for milliseconds, more
/// when preempted under load; a poll with no `wait_ms` has no deadline to
/// spend, so without this a single overlapping holder failed the call. Only
/// a lock held past it fails.
const LOCK_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// The latest a lock wait may end: the input deadline, or the grace from now
/// when that is later.
fn lock_deadline(deadline: tokio::time::Instant) -> tokio::time::Instant {
    deadline.max(tokio::time::Instant::now() + LOCK_GRACE)
}

/// The scene, waited for until [`lock_deadline`].
async fn lock_scene<'a>(
    ctx: &ToolCtx<'a>,
    deadline: tokio::time::Instant,
) -> McpResult<tokio::sync::MutexGuard<'a, SceneGraph>> {
    match ctx.scene.try_lock() {
        Ok(scene) => Ok(scene),
        Err(_) => tokio::time::timeout_at(lock_deadline(deadline), ctx.scene.lock())
            .await
            .map_err(|_| tool_err("INTERNAL", "input state busy; retry hud_input")),
    }
}

/// The runtime shares a synchronous Hub mutex. Cooperatively wait only while
/// it is contended, without blocking an executor or leaving a detached owner
/// after cancellation. Ordinary empty input waits still use readiness below.
async fn with_input_hub<T>(
    portals: &PortalHandle,
    deadline: tokio::time::Instant,
    apply: impl FnOnce(&mut PortalHub) -> McpResult<T>,
) -> McpResult<T> {
    let deadline = lock_deadline(deadline);
    loop {
        match portals.hub.try_lock() {
            Ok(mut hub) => return apply(&mut hub),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(tool_err(
                    "INTERNAL",
                    "input state unavailable; retry hud_input",
                ));
            }
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(tool_err("INTERNAL", "input state busy; retry hud_input"));
        }
        tokio::time::sleep_until(deadline.min(now + std::time::Duration::from_millis(1))).await;
    }
}

/// Own one finite active poll. Drop releases ownership without inventing
/// activity, including cancellation before the first portal attachment.
pub(crate) struct InputPollLease {
    portals: PortalHandle,
    namespace: String,
    request: u64,
    active: Arc<AtomicBool>,
    wake: RenderWakeNotifier,
}

impl InputPollLease {
    async fn start(
        ctx: &ToolCtx<'_>,
        namespace: &str,
        deadline: tokio::time::Instant,
    ) -> McpResult<Option<Self>> {
        if !portals_enabled(ctx) || tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        let portals = ctx.portals.expect("enabled portal handle");
        let active = Arc::new(AtomicBool::new(true));
        let (request, changed) = with_input_hub(portals, deadline, |hub| {
            let before = hub.next_deadline();
            let remaining_us = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_micros()
                .min(u64::MAX as u128) as u64;
            let request = hub
                .begin_input_poll(
                    namespace,
                    remaining_us,
                    portals.clock.now_us(),
                    Arc::clone(&active),
                )
                .map_err(|_| {
                    tool_err("INTERNAL", "input ownership unavailable; retry hud_input")
                })?;
            let changed = !hub.list(namespace).is_empty() && before != hub.next_deadline();
            Ok((request, changed))
        })
        .await?;
        if changed {
            ctx.portal_wake.notify();
        }
        Ok(request.map(|request| Self {
            portals: portals.clone(),
            namespace: namespace.to_string(),
            request,
            active,
            wake: ctx.portal_wake.clone(),
        }))
    }
}

impl Drop for InputPollLease {
    fn drop(&mut self) {
        let changed = match self.portals.hub.try_lock() {
            Ok(mut hub) => {
                let before = hub.next_deadline();
                self.active.store(false, Ordering::Release);
                hub.end_input_poll(&self.namespace, self.request);
                !hub.list(&self.namespace).is_empty() && before != hub.next_deadline()
            }
            Err(_) => {
                // Logical cancellation never waits for the Hub. Its next
                // deadline/sweep ignores this entry; a single availability
                // wake re-evaluates any previously deferred idle deadline.
                self.active.store(false, Ordering::Release);
                true
            }
        };
        if changed {
            self.wake.notify();
        }
    }
}

/// Ack earlier items, then return input from every held surface, oldest
/// first. Unacked items are redelivered.
pub async fn hud_input(ctx: &ToolCtx<'_>, args: Value) -> McpResult<Value> {
    hud_input_with_meta(ctx, args, None).await
}

pub(crate) async fn hud_input_with_meta(
    ctx: &ToolCtx<'_>,
    args: Value,
    meta: Option<&Value>,
) -> McpResult<Value> {
    let p: InputParams = parse_args(args)?;
    let turn = meta
        .and_then(|m| m.get("tze-hud/turn"))
        .and_then(Value::as_u64);
    let dock_only = turn.is_some() && meta.is_some_and(|m| m["tze-hud/dock-only"] == true);
    let ns = ctx.owner.to_owned();

    let mut ack = p.ack;
    let wait_ms = p.wait_ms.unwrap_or(0).min(MAX_WAIT_MS);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    let max_items = p.max_items.unwrap_or(usize::MAX);
    let _active_poll = InputPollLease::start(ctx, &ns, deadline).await?;
    let released = || ctx.scope.is_some_and(crate::scopes::Scope::is_released);
    let empty = || json!({"items": [], "remaining": 0});
    let input_ready = {
        // Serialize registration and each poll with scope cleanup. A released
        // waiter must not recreate its forgotten state or notification entry.
        let mut scene = lock_scene(ctx, deadline).await?;
        if released() {
            return Ok(empty());
        }
        ctx.state
            .try_with(&ns, |s| s.delivered.retain(|i| !ack.contains(&i.id)))?;
        let ready = ctx.input_notifiers.try_for_agent(&ns)?;
        let action_ready = Arc::clone(&ready);
        scene.register_action_notifier(
            &ns,
            RenderWakeNotifier::new(move || action_ready.notify_waiters()),
        );
        ready
    };
    loop {
        // Register before both authoritative predicates: a producer between
        // the check and await then leaves this waiter ready, not a lost wake.
        let mut notified = std::pin::pin!(input_ready.notified());
        notified.as_mut().enable();
        let (mut items, mut backlog, instruction) = {
            let mut scene = lock_scene(ctx, deadline).await?;
            if released() {
                return Ok(empty());
            }
            let prior = scene.version;
            let instruction = scene.poll_dock_reply(&ns, turn, &ack);
            if scene.version != prior {
                ctx.render_wake.notify()
            }
            let max_items = max_items.saturating_sub(usize::from(instruction.is_some()));
            let (items, backlog) = if dock_only {
                (Vec::new(), 0)
            } else {
                ctx.state.try_with(&ns, |s| {
                // Both guards exist before removal. No await occurs between
                // destructive take and retained-until-ack state commit.
                for a in scene.take_pending_actions(&ns) {
                    s.delivered.push(ActionItem {
                        id: format!("a{}", NEXT_ACTION_ID.fetch_add(1, Ordering::Relaxed)),
                        zone: a.zone_name,
                        kind: a.kind,
                        key: a.key,
                    });
                }
                let items: Vec<Value> = s.delivered.iter().take(max_items)
                    .map(|a| {
                        let mut item = match &a.kind {
                        PendingActionKind::Callback(callback) => {
                            json!({"id":a.id,"s":format!("zone:{}",a.zone),"action":callback})
                        }
                        PendingActionKind::Reply { callback_id, text } => {
                            json!({"id":a.id,"s":format!("zone:{}",a.zone),"action":callback_id,"text":text})
                        }
                        PendingActionKind::Dismiss => {
                            json!({"id":a.id,"s":format!("zone:{}",a.zone),"action":"dismiss","kind":"dismiss"})
                        }
                        PendingActionKind::Displaced => {
                            json!({"id":a.id,"s":format!("zone:{}",a.zone),"kind":"displaced"})
                        }
                        };
                        if let Some(key) = &a.key {
                            item["key"] = json!(key);
                        }
                        item
                    })
                    .collect();
                let backlog = s.delivered.len() - items.len();
                (items, backlog)
            })?
            };
            (items, backlog, instruction)
        };
        if !dock_only && portals_enabled(ctx) {
            let portals = ctx.portals.expect("enabled portal handle");
            let portal_max =
                (max_items - items.len()).saturating_sub(usize::from(instruction.is_some()));
            let (batch, changed) = with_input_hub(portals, deadline, |hub| {
                let now_us = portals.clock.now_us();
                let mut poll_ack = std::mem::take(&mut ack);
                let reserved = ctx.state.reserved_portal_input_ids(hub, &ns, now_us);
                if reserved.is_empty() {
                    return Ok(hub.poll_input_with_changes(
                        &ns,
                        &poll_ack,
                        Some(portal_max),
                        now_us,
                    ));
                }
                poll_ack.retain(|id| !reserved.contains(id));
                let (mut batch, changed) = hub.poll_input_with_changes(
                    &ns,
                    &poll_ack,
                    Some(portal_max.saturating_add(reserved.len())),
                    now_us,
                );
                let before = batch.items.len();
                batch.items.retain(|item| !reserved.contains(&item.id));
                let filtered = before - batch.items.len();
                let reserved_in_remaining = reserved.len() - filtered;
                let extra = batch.items.len().saturating_sub(portal_max);
                batch.items.truncate(portal_max);
                batch.remaining = batch
                    .remaining
                    .saturating_sub(reserved_in_remaining)
                    .saturating_add(extra);
                Ok((batch, changed))
            })
            .await?;
            if changed {
                ctx.portal_wake.notify();
            }
            backlog += batch.remaining;
            items.extend(batch.items.into_iter().map(
                |i| json!({ "id": i.id, "s": format!("portal:{}", i.portal), "text": i.text }),
            ));
        }
        let now = tokio::time::Instant::now();
        if let Some((id, text)) = instruction {
            if max_items > 0 {
                items.insert(0, json!({"id":id,"s":"dock:session","text":text}));
            } else {
                backlog += 1;
            }
        }
        // A released session's wait ends at once with its deadline reply.
        if !items.is_empty() || backlog > 0 || now >= deadline || released() {
            return Ok(json!({ "items": items, "remaining": backlog }));
        }
        {
            // Observe only the armed wait after both authoritative predicates.
            // Every wake or dispatch cancellation clears it before any recheck.
            #[cfg(any(test, feature = "test-harness"))]
            let _waiting = ctx.input_wait_probe.map(crate::server::InputWaitGuard::arm);
            tokio::select! {
                _ = notified.as_mut() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
        // A deadline wake takes one final predicate pass; it never resets the
        // request deadline or repeatedly touches the Hub while idle.
    }
}

// ─── Content parsing ─────────────────────────────────────────────────────────

/// Keys each typed content object may carry, with the shape a nested wrapper
/// (`{"notification":{..}}`) should have been sent as.
const CONTENT_KEYS: &[(&str, &[&str], &str)] = &[
    ("stream_text", &["type", "text"], r#"{"text":..}"#),
    (
        "notification",
        &[
            "type", "title", "body", "text", "icon", "urgency", "ttl_ms", "actions", "progress",
            "blocks",
        ],
        r#"{"title":..,"body":..}"#,
    ),
    ("status_bar", &["type", "entries"], r#"{"entries":{..}}"#),
    (
        "solid_color",
        &["type", "r", "g", "b", "a"],
        r#"{"r":..,"g":..,"b":..}"#,
    ),
    (
        "static_image",
        &["type", "resource_id"],
        r#"{"resource_id":..}"#,
    ),
    (
        "block_card",
        &["type", "title", "blocks"],
        r#"{"title":..,"blocks":[..]}"#,
    ),
];

/// Reject any key `ty` content does not read, so a wrong shape fails loudly
/// instead of rendering defaults.
fn reject_unknown_keys(obj: &serde_json::Map<String, Value>, ty: &str) -> Result<(), McpError> {
    let Some((_, allowed, _)) = CONTENT_KEYS.iter().find(|(t, ..)| *t == ty) else {
        return Ok(());
    };
    let Some(key) = obj.keys().find(|k| !allowed.contains(&k.as_str())) else {
        return Ok(());
    };
    if let Some((_, _, shape)) = CONTENT_KEYS.iter().find(|(t, ..)| t == key) {
        return Err(invalid(format!(
            "content is not nested; send {key} fields directly: {shape}"
        )));
    }
    Err(invalid(format!(
        "unknown field `{key}` in {ty} content; allowed: {}",
        allowed.join(", ")
    )))
}

/// Parse the polymorphic `content` field into a `ZoneContent`.
///
/// - Plain string → `StreamText`
/// - Object with `"type"` → dispatched by variant name
fn parse_zone_content(content: &Value) -> Result<ZoneContent, McpError> {
    match content {
        Value::String(s) => Ok(ZoneContent::StreamText(s.clone())),
        Value::Object(obj) => {
            let type_str = obj
                .get("type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    invalid(
                        "object content must have a \"type\" field (one of: stream_text, notification, status_bar, solid_color, static_image)".to_string(),
                    )
                })?;
            reject_unknown_keys(obj, type_str)?;
            match type_str {
                "stream_text" => {
                    let text = obj
                        .get("text")
                        .and_then(|v| v.as_str())
                        .filter(|t| !t.is_empty())
                        .ok_or_else(|| invalid("stream_text content needs a non-empty \"text\""))?
                        .to_string();
                    Ok(ZoneContent::StreamText(text))
                }
                "notification" => {
                    let text = obj
                        .get("text")
                        .or_else(|| obj.get("body"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let icon = obj
                        .get("icon")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let urgency = match obj.get("urgency") {
                        None => 1,
                        Some(value) => value.as_u64().filter(|v| *v <= 3).ok_or_else(|| {
                            invalid("notification.urgency must be an integer in 0..3")
                        })? as u32,
                    };
                    if obj.contains_key("ttl_ms") {
                        return Err(invalid(
                            "notification.content.ttl_ms is not supported; use top-level hud_publish ttl_ms",
                        ));
                    }
                    let title = obj
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let progress = obj
                        .get("progress")
                        .map(|value| {
                            value
                                .as_f64()
                                .filter(|n| (0.0..=1.0).contains(n))
                                .map(|n| n as f32)
                                .ok_or_else(|| invalid(NOTIFICATION_PROGRESS_HINT))
                        })
                        .transpose()?;
                    let mut actions: Vec<NotificationAction> = match obj.get("actions") {
                        None => Vec::new(),
                        Some(Value::Array(arr)) => arr
                            .iter()
                            .enumerate()
                            .map(|(index, item)| {
                                let o = item.as_object().ok_or_else(|| {
                                    invalid(format!(
                                        "notification.actions[{index}] must be an object"
                                    ))
                                })?;
                                let label = o
                                    .get("label")
                                    .and_then(|v| v.as_str())
                                    .filter(|v| !v.is_empty())
                                    .ok_or_else(|| {
                                        invalid(format!(
                                            "notification.actions[{index}].label must be a non-empty string"
                                        ))
                                    })?
                                    .to_string();
                                let target = |name: &str| -> Result<Option<String>, McpError> {
                                    o.get(name).map(|value| value.as_str().map(str::to_owned)
                                        .ok_or_else(|| invalid(format!(
                                            "notification.actions[{index}].{name} must be a string"))))
                                        .transpose()
                                };
                                let mut action = NotificationAction {
                                    label,
                                    callback_id: target("callback_id")?,
                                    url: target("url")?,
                                    copy: target("copy")?,
                                    reply: target("reply")?,
                                    role: None,
                                };
                                if action.target_count() > 1 {
                                    return Err(invalid(ACTION_TARGET_HINT));
                                }
                                action.role = match o.get("role") {
                                    None => None,
                                    Some(value) if value.as_str() == Some("destructive") => {
                                        if action.url.is_some() || action.copy.is_some() || action.reply.is_some() {
                                            return Err(invalid(format!(
                                                "notification.actions[{index}].role needs a callback action")));
                                        }
                                        Some(ActionRole::Destructive)
                                    }
                                    Some(_) => return Err(invalid(format!(
                                        "notification.actions[{index}].role must be destructive"))),
                                };
                                if action.callback_id.as_deref() == Some("") {
                                    return Err(invalid(format!(
                                        "notification.actions[{index}].callback_id must be a non-empty string")));
                                }
                                Ok(action)
                            })
                            .collect::<Result<Vec<_>, McpError>>()?,
                        Some(_) => {
                            return Err(invalid(
                                "notification.actions must be an array".to_string(),
                            ))
                        }
                    };
                    NotificationAction::resolve_label_callbacks(&mut actions).map_err(invalid)?;
                    let blocks: Vec<tze_hud_scene::CardBlock> = match obj.get("blocks") {
                        None => Vec::new(),
                        Some(Value::Array(arr)) => arr
                            .iter()
                            .enumerate()
                            .map(|(idx, item)| {
                                serde_json::from_value::<tze_hud_scene::CardBlock>(item.clone())
                                    .map_err(|e| {
                                        invalid(format!("notification.blocks[{idx}]: {e}"))
                                    })
                            })
                            .collect::<Result<Vec<_>, McpError>>()?,
                        Some(_) => {
                            return Err(invalid(
                                "notification.blocks must be an array".to_string(),
                            ));
                        }
                    };
                    let n = NotificationPayload {
                        text,
                        icon,
                        urgency,
                        ttl_ms: None,
                        title,
                        progress,
                        actions,
                        blocks,
                    };
                    n.validate_strict()
                        .map_err(|e| tool_err(e.code(), e.hint()))?;
                    Ok(ZoneContent::Notification(n))
                }
                "status_bar" => {
                    let values = obj.get("entries").and_then(Value::as_object)
                        .filter(|m| !m.is_empty())
                        .ok_or_else(|| invalid("status_bar content must have a non-empty entries object with string values"))?;
                    let entries = values
                        .iter()
                        .map(|(key, value)| {
                            value
                                .as_str()
                                .map(|v| (key.clone(), v.to_string()))
                                .ok_or_else(|| {
                                    invalid(format!("status_bar.entries.{key} must be a string"))
                                })
                        })
                        .collect::<McpResult<HashMap<_, _>>>()?;
                    Ok(ZoneContent::StatusBar(StatusBarPayload { entries }))
                }
                "solid_color" => {
                    let channel = |k: &str| {
                        obj.get(k)
                            .and_then(Value::as_f64)
                            .map(|v| v as f32)
                            .ok_or_else(|| {
                                invalid("solid_color content needs numeric r, g and b (a optional)")
                            })
                    };
                    let (r, g, b) = (channel("r")?, channel("g")?, channel("b")?);
                    let a = obj.get("a").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
                    Ok(ZoneContent::SolidColor(Rgba { r, g, b, a }))
                }
                "static_image" => {
                    use tze_hud_scene::types::ResourceId;
                    let hex = obj
                        .get("resource_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            invalid(
                                "static_image content must have a \"resource_id\" field (hex-encoded 32-byte BLAKE3 hash)".to_string(),
                            )
                        })?;
                    // Decode hex without an external crate: parse pairs of chars as u8.
                    if hex.len() != 64 {
                        return Err(invalid(format!(
                            "static_image \"resource_id\" must be 64 hex chars (32 bytes), got {}",
                            hex.len()
                        )));
                    }
                    let mut raw = [0u8; 32];
                    for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
                        let hi = char::from(chunk[0]).to_digit(16);
                        let lo = char::from(chunk[1]).to_digit(16);
                        if let (Some(hi), Some(lo)) = (hi, lo) {
                            raw[i] = (hi * 16 + lo) as u8;
                        } else {
                            return Err(invalid(format!(
                                "static_image \"resource_id\" is not valid hex: \"{hex}\""
                            )));
                        }
                    }
                    Ok(ZoneContent::StaticImage(ResourceId::from_bytes(raw)))
                }
                "block_card" => {
                    let title = match obj.get("title") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(_) => {
                            return Err(invalid("block_card.title must be a string".to_string()));
                        }
                    };
                    let blocks: Vec<tze_hud_scene::CardBlock> = match obj.get("blocks") {
                        Some(Value::Array(arr)) => arr
                            .iter()
                            .enumerate()
                            .map(|(idx, item)| {
                                serde_json::from_value::<tze_hud_scene::CardBlock>(item.clone())
                                    .map_err(|e| invalid(format!("block_card.blocks[{idx}]: {e}")))
                            })
                            .collect::<Result<Vec<_>, McpError>>()?,
                        _ => {
                            return Err(invalid(
                                "block_card content needs a \"blocks\" array (1..=8 blocks)"
                                    .to_string(),
                            ));
                        }
                    };
                    let payload = tze_hud_scene::BlockCardPayload { title, blocks };
                    payload
                        .validate()
                        .map_err(|e| tool_err(e.code(), e.hint()))?;
                    Ok(ZoneContent::BlockCard(payload))
                }
                other => Err(invalid(format!(
                    "unknown content type \"{other}\"; expected one of: stream_text, notification, status_bar, solid_color, static_image, block_card"
                ))),
            }
        }
        _ => Err(invalid(
            "content must be a string or an object with a \"type\" field".to_string(),
        )),
    }
}

fn typed_widget_params(
    params: &Map<String, Value>,
    definition: Option<&WidgetDefinition>,
    widget_name: &str,
) -> McpResult<HashMap<String, WidgetParameterValue>> {
    params
        .iter()
        .map(|(name, value)| {
            json_to_widget_param_value(value, name, definition, widget_name)
                .map(|typed| (name.clone(), typed))
        })
        .collect()
}

/// Convert a JSON value to a typed widget parameter per the installed schema.
fn json_to_widget_param_value(
    v: &Value,
    param_name: &str,
    definition: Option<&WidgetDefinition>,
    widget_name: &str,
) -> McpResult<WidgetParameterValue> {
    let bad = |want: &str| {
        tool_err(
            "WIDGET_PARAMETER_INVALID",
            format!("{widget_name}.{param_name} must be {want}"),
        )
    };
    let decl = definition
        .and_then(|d| d.parameter_schema.iter().find(|d| d.name == param_name))
        .ok_or_else(|| {
            tool_err(
                "WIDGET_PARAMETER_INVALID",
                format!("{widget_name} has no param {param_name}; see params in hud_surfaces"),
            )
        })?;
    SceneGraph::validate_widget_param_audience(widget_name, decl).map_err(|e| scene_error(&e))?;
    Ok(match decl.param_type {
        WidgetParamType::Deadline => {
            WidgetParameterValue::Deadline(tze_hud_scene::WidgetDeadline::relative(
                v.as_i64().ok_or_else(|| bad(&decl.value_hint()))?,
            ))
        }
        WidgetParamType::F32 => {
            let number = v.as_f64().ok_or_else(|| bad(&decl.value_hint()))?;
            WidgetParameterValue::F32(
                SceneGraph::validate_widget_f32_value(widget_name, param_name, decl, number)
                    .map_err(|e| scene_error(&e))?,
            )
        }
        WidgetParamType::String => WidgetParameterValue::String(
            v.as_str()
                .ok_or_else(|| bad(&decl.value_hint()))?
                .to_string(),
        ),
        WidgetParamType::Color => {
            let shape = "#RRGGBB or {r,g,b,a?} with finite numeric channels in 0..1";
            if let Some(hex) = v.as_str() {
                let bytes = hex.as_bytes();
                if bytes.len() != 7
                    || bytes[0] != b'#'
                    || !bytes[1..].iter().all(u8::is_ascii_hexdigit)
                {
                    return Err(bad(shape));
                }
                let channel =
                    |start| u8::from_str_radix(&hex[start..start + 2], 16).unwrap() as f32 / 255.0;
                return Ok(WidgetParameterValue::Color(Rgba::new(
                    channel(1),
                    channel(3),
                    channel(5),
                    1.0,
                )));
            }
            let o = v.as_object().ok_or_else(|| bad(shape))?;
            let c = |k: &str| {
                let value = match o.get(k) {
                    None if k == "a" => return Ok(1.0),
                    Some(value) => value.as_f64(),
                    None => None,
                }
                .ok_or_else(|| bad(&format!("{shape}; {k} must be numeric")))?;
                if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                    return Err(bad(&format!("{shape}; {k} is outside 0..1")));
                }
                Ok(value as f32)
            };
            WidgetParameterValue::Color(Rgba {
                r: c("r")?,
                g: c("g")?,
                b: c("b")?,
                a: c("a")?,
            })
        }
        WidgetParamType::Enum => WidgetParameterValue::Enum(
            v.as_str()
                .ok_or_else(|| bad(&decl.value_hint()))?
                .to_string(),
        ),
        WidgetParamType::F32Series => {
            let arr = v.as_array().ok_or_else(|| bad(&decl.value_hint()))?;
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                let n = elem.as_f64().ok_or_else(|| bad(&decl.value_hint()))?;
                if !n.is_finite() || n.abs() > f64::from(f32::MAX) {
                    return Err(bad(&decl.value_hint()));
                }
                out.push(n as f32);
            }
            WidgetParameterValue::F32Series(out)
        }
        WidgetParamType::Items => {
            let arr = v.as_array().ok_or_else(|| bad(&decl.value_hint()))?;
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                let obj = elem.as_object().ok_or_else(|| bad(&decl.value_hint()))?;
                if let Some(unknown) = obj
                    .keys()
                    .find(|k| !matches!(k.as_str(), "label" | "value" | "state"))
                {
                    return Err(bad(&format!(
                        "{}; unknown item field {unknown:?}",
                        decl.value_hint()
                    )));
                }
                let label = obj
                    .get("label")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad(&decl.value_hint()))?
                    .to_string();
                let value = match obj.get("value") {
                    None | Some(Value::Null) => None,
                    Some(val) => {
                        let n = val.as_f64().ok_or_else(|| bad(&decl.value_hint()))?;
                        if !n.is_finite() || n.abs() > f64::from(f32::MAX) {
                            return Err(bad(&decl.value_hint()));
                        }
                        Some(n as f32)
                    }
                };
                let state = match obj.get("state") {
                    None | Some(Value::Null) => None,
                    Some(val) => Some(
                        val.as_str()
                            .ok_or_else(|| bad(&decl.value_hint()))?
                            .to_string(),
                    ),
                };
                out.push(tze_hud_scene::WidgetItem {
                    label,
                    value,
                    state,
                });
            }
            WidgetParameterValue::Items(out)
        }
    })
}
