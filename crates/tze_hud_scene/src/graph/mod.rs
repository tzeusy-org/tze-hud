//! Scene graph: the core data structure holding all tabs, tiles, nodes, leases.
//! Pure data — no GPU, no async, no I/O.

use crate::clock::{Clock, SystemClock};
use crate::render_wake::RenderWakeNotifier;
use crate::types::*;
use crate::validation::ValidationError;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// An accepted notification outcome, delivered only after unlocking the scene.
pub enum NotificationActivation {
    Callback(RenderWakeNotifier),
    /// Open the exact action's local inline editor.
    Reply(ZoneHitRegion),
    /// A real owner input requested a match recheck and window activation.
    GoTo {
        publication_id: SceneId,
        token: String,
        attempted_at_mono_us: u64,
        bounds: Rect,
    },
    /// Open `url`, the encoded target of action `index` of `publication_id`.
    OpenUrl {
        url: String,
        publication_id: SceneId,
        index: usize,
    },
    /// Copy this action's text on the owner host without consuming the card.
    Copy {
        text: String,
        publication_id: SceneId,
        index: usize,
    },
}

/// Returns a `SystemClock` wrapped in `Arc<dyn Clock>`.
/// Used as the serde default for the `clock` field so that deserialized
/// graphs behave like freshly constructed ones.
fn default_clock() -> Arc<dyn Clock> {
    Arc::new(SystemClock::new())
}

/// Process-wide counter handing out unique [`SceneGraph::instance_id`] values.
static NEXT_SCENE_INSTANCE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Allocate a fresh, process-unique scene instance id.
///
/// Used both by [`SceneGraph::new_with_clock`] and as the serde default for
/// [`SceneGraph::instance_id`] (a deserialized/replayed graph is a DIFFERENT
/// live instance from whatever produced the snapshot, so it gets its own id
/// rather than carrying one over the wire).
fn next_scene_instance_id() -> u64 {
    NEXT_SCENE_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The root scene graph.
///
/// Time-dependent operations (lease grant, tab creation timestamps, expiry
/// checks) are routed through the injected [`Clock`].  Use
/// [`SceneGraph::new`] for production code — it installs a [`SystemClock`].
/// Use [`SceneGraph::new_with_clock`] in tests to inject a [`TestClock`](crate::clock::TestClock).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SceneGraph {
    /// Clock used for all `now_millis()` calls inside the graph.
    /// Skipped during serialization; restored to `SystemClock` on
    /// deserialization.
    #[serde(skip, default = "default_clock")]
    clock: Arc<dyn Clock>,
    /// Process-unique identity of THIS in-memory `SceneGraph` object, distinct
    /// from [`Self::version`].
    ///
    /// `version` is a per-instance mutation counter that restarts at 0 for
    /// every new `SceneGraph` — it is NOT a reliable "have I already seen this
    /// exact scene" signal across different instances, because two unrelated
    /// `SceneGraph`s can easily reach the identical `version` number (e.g. the
    /// same setup sequence run twice). A long-lived `Compositor` that gets
    /// handed a DIFFERENT `SceneGraph` (a fresh instance, not just a mutation of
    /// the one it already saw) needs a signal that changes on EVERY new
    /// instance regardless of its `version` value, so a stale "already primed"
    /// guard (e.g. `Compositor::markdown_cache_scene_version`) cannot silently
    /// skip priming for the new instance forever. Skipped during serialization
    /// (a deserialized/replayed graph is a distinct live instance, not a
    /// continuation of whatever produced the snapshot) — restored via a fresh
    /// process-unique id on deserialize, same as a freshly constructed graph.
    #[serde(skip, default = "next_scene_instance_id")]
    pub instance_id: u64,
    /// All tabs, keyed by ID.
    pub tabs: HashMap<SceneId, Tab>,
    /// The currently active tab.
    pub active_tab: Option<SceneId>,
    /// All tiles, keyed by ID.
    pub tiles: HashMap<SceneId, Tile>,
    /// All nodes, keyed by ID.
    pub nodes: HashMap<SceneId, Node>,
    /// Active leases, keyed by ID.
    pub leases: HashMap<SceneId, Lease>,
    /// Hit region local state, keyed by node ID.
    pub hit_region_states: HashMap<SceneId, HitRegionLocalState>,
    /// Zone registry.
    pub zone_registry: ZoneRegistry,
    /// Widget registry.
    pub widget_registry: WidgetRegistry,
    /// Dock policy and ownership in arrival order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dock: Option<crate::dock::DockState>,
    /// Display area (the viewport dimensions).
    pub display_area: Rect,
    /// Monotonic version counter, incremented on every mutation.
    pub version: u64,
    /// Monotonic epoch for **position-only** geometry mutations (portal/tile
    /// drag-move).
    ///
    /// A pure translation moves surfaces without changing their size or content,
    /// so it must NOT invalidate the compositor's content-shaped caches
    /// (markdown parse, ellipsis truncation) — those are gated on
    /// [`Self::version`] and keyed on content + size, never on x/y position.
    /// Bumping `version` on every drag-move pointer delta forced a full
    /// re-hash / re-shape per frame, which showed up live as low-fps, flickery
    /// drag.
    ///
    /// Instead the drag-move path calls [`Self::bump_geometry_epoch`], which
    /// advances this counter (re-arming the idle present-gate so the new
    /// position paints every frame) while leaving `version` — and therefore the
    /// content caches — untouched. The render dirty-gate treats a change in
    /// EITHER `version` or `geometry_epoch` as "needs a frame".
    ///
    /// Position-only: `version` still increments on size/content/structural
    /// mutations (resize, add/remove, content edit), so those correctly
    /// re-prime the caches.
    #[serde(default)]
    pub geometry_epoch: u64,
    /// Monotonically increasing sequence number assigned to each committed publication.
    ///
    /// Incremented by `SceneGraph::next_sequence_number` on every successful
    /// [`SceneGraph::publish`] commit.
    pub sequence_number: u64,
    /// Publications held until their `present_at` time (see [`timed`]).
    #[serde(skip, default)]
    pub scheduled_publications: Vec<timed::ScheduledPublication>,
    /// Existing resume-grace deadlines for disconnected, unleased publications.
    /// Entries exist only while current content or scheduled publications own the origin.
    #[serde(skip, default)]
    publication_orphans: HashMap<SceneId, u64>,
    /// Notification action presses and displaced receipts waiting for their
    /// publisher to collect them (MCP `hud_input`), FIFO per namespace.
    #[serde(skip, default)]
    pub pending_actions: HashMap<String, Vec<PendingAction>>,
    /// Input readiness callbacks, invoked by the producer only after scene unlock.
    #[serde(skip, default)]
    pending_action_notifiers: HashMap<String, RenderWakeNotifier>,
    /// Caption for each labeled MCP session's new publications, by namespace.
    #[serde(skip, default)]
    session_labels: HashMap<String, crate::scope::SessionLabel>,
    /// Live scoped MCP sessions in arrival order (primary and linked sibling).
    #[serde(skip, default)]
    pub(crate) live_scopes: Vec<crate::dock::LiveScope>,
    #[serde(skip, default)]
    next_scope_arrival: u64,
    #[serde(skip, default)]
    notification_waits: HashMap<SceneId, notification_wait::NotificationWait>,
    /// Readiness owed for displaced receipts; drained with the wait debt.
    #[serde(skip, default)]
    pending_input_wakes: Vec<RenderWakeNotifier>,
    /// Map of ResourceIds to their scene-node reference counts.
    ///
    /// A resource is available for use in [`NodeData::StaticImage`] nodes when it
    /// has an entry in this map (regardless of the count value).  The count tracks
    /// how many live scene nodes currently reference the resource:
    ///
    /// - `register_resource` inserts the entry (count = 0) if not already present.
    /// - Inserting a `StaticImageNode` into the scene increments the count.
    /// - Removing a `StaticImageNode` from the scene decrements the count; when the
    ///   count reaches zero the entry is removed, freeing the resource from the
    ///   registry.
    ///
    /// An agent-submitted AddNode or SetTileRoot with a StaticImageNode is rejected
    /// if the ResourceId is not present in this map.
    ///
    /// Ephemeral: skipped during serialization (resources are in-memory only,
    /// and V1 ephemerality).
    #[serde(skip, default)]
    pub registered_resources: HashMap<ResourceId, u32>,

    /// Transient per-frame state owned by the runtime and compositor layers.
    ///
    /// Groups all render-scratch and input-feedback fields that must not pollute
    /// the pure scene-model public surface.  See [`RuntimeOverlayState`] for the
    /// full field inventory and lifetime semantics.
    #[serde(skip, default)]
    pub overlay: RuntimeOverlayState,
}

/// Maximum number of tabs in a scene.
const MAX_TABS: usize = 256;

/// Maximum number of tiles per tab.
const MAX_TILES_PER_TAB: usize = 1024;

/// Maximum number of nodes per tile.
pub const MAX_NODES_PER_TILE: usize = 64;

/// Maximum name length for tabs, in UTF-8 bytes.
const MAX_TAB_NAME_BYTES: usize = 128;

/// Maximum content size for TextMarkdownNode, in UTF-8 bytes.
pub const MAX_MARKDOWN_BYTES: usize = 65_535;

/// The z-order threshold below which agent-owned tiles must fall.
/// Tiles with z_order >= ZONE_TILE_Z_MIN are reserved for runtime-managed
/// zone tiles.
pub const ZONE_TILE_Z_MIN: u32 = 0x8000_0000;

// ─── Contention policy helper ────────────────────────────────────────────────

pub mod agents;
pub mod contention;
pub use contention::apply_contention;

pub mod overlay;
pub use agents::{AgentHoldings, AgentReclaim};
pub use overlay::{
    NotificationHold, NotificationHoldDrain, NotificationPress, RuntimeOverlayState,
};
pub mod press_hold;
pub use press_hold::NOTIFICATION_PRESS_HOLD_MAX_US;

pub mod budget;
pub mod holdings;
pub mod leases;
pub mod node_tree;
mod notification_reply;
pub mod publish;
pub use publish::{Publication, Publisher};
pub mod queries;
pub mod resources;
pub mod snapshot;
pub mod tabs;
pub mod tiles;
pub mod timed;
pub use tiles::validate_text_markdown_node_data;
pub mod notification_wait;
pub mod visibility;
pub mod zone_ops;
pub use notification_wait::{DISPLACED_RECEIPT_CAP, NotificationGone, NotificationOutcome};
pub use visibility::SurfaceClasses;

/// A publisher callback, a runtime-authored human close, and a stack trim
/// that removed the card unanswered are distinct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingActionKind {
    Callback(String),
    Reply { callback_id: String, text: String },
    Dismiss,
    Displaced,
}

/// A transactional notification event addressed to its publishing agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAction {
    /// Exact publication identity; synthetic/non-card input may omit it.
    pub publication_id: Option<SceneId>,
    pub publisher_namespace: String,
    pub zone_name: String,
    pub kind: PendingActionKind,
    /// Snapshot of the exact accepted notification, never a live-card lookup.
    pub key: Option<String>,
}

impl SceneGraph {
    // ─── Notification auto-dismiss TTL constants ─────────────────────────
    /// Default auto-dismiss TTL (µs) for low/normal notifications (urgency 0, 1).
    const NOTIFICATION_TTL_INFO_US: u64 = 8_000_000; // 8 seconds
    /// Default auto-dismiss TTL (µs) for urgent notifications (urgency 2).
    const NOTIFICATION_TTL_WARNING_US: u64 = 15_000_000; // 15 seconds
    /// Default auto-dismiss TTL (µs) for critical notifications (urgency 3+).
    const NOTIFICATION_TTL_CRITICAL_US: u64 = 30_000_000; // 30 seconds

    /// Create a new empty scene graph using the real system clock.
    pub fn new(width: f32, height: f32) -> Self {
        Self::new_with_clock(width, height, Arc::new(SystemClock::new()))
    }

    /// Share this scene's injected time source with runtime composition.
    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    /// Replace the time source of an already-initialized scene, before any
    /// time-dependent state exists. The token-footprint calibration freezes
    /// time this way so expiry bytes in its replies are reproducible.
    pub fn set_clock(&mut self, clock: Arc<dyn Clock>) {
        self.clock = clock;
    }

    /// Create an empty scene with injected time for deterministic lease behavior.
    pub fn new_with_clock(width: f32, height: f32, clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            instance_id: next_scene_instance_id(),
            tabs: HashMap::new(),
            active_tab: None,
            tiles: HashMap::new(),
            nodes: HashMap::new(),
            leases: HashMap::new(),
            hit_region_states: HashMap::new(),
            zone_registry: ZoneRegistry::new(),
            widget_registry: WidgetRegistry::new(),
            dock: None,
            display_area: Rect::new(0.0, 0.0, width, height),
            version: 0,
            geometry_epoch: 0,
            sequence_number: 0,
            scheduled_publications: Vec::new(),
            publication_orphans: HashMap::new(),
            pending_actions: HashMap::new(),
            pending_action_notifiers: HashMap::new(),
            session_labels: HashMap::new(),
            live_scopes: Vec::new(),
            next_scope_arrival: 0,
            notification_waits: HashMap::new(),
            pending_input_wakes: Vec::new(),
            registered_resources: HashMap::new(),
            overlay: RuntimeOverlayState::default(),
        }
    }

    /// Caption `namespace`'s later publications with `label` (`None`: none).
    /// Publications already shown keep theirs.
    pub fn set_session_label(&mut self, namespace: &str, label: Option<String>) {
        self.set_scoped_session_label(
            namespace,
            label.map(|caption| crate::scope::SessionLabel {
                caption,
                window_token: None,
            }),
        );
    }

    /// Retain the unsuffixed, untruncated window token with the caption.
    pub fn set_scoped_session_label(
        &mut self,
        namespace: &str,
        label: Option<crate::scope::SessionLabel>,
    ) {
        let changed = self
            .session_labels
            .get(namespace)
            .map(|l| l.caption.as_str())
            != label.as_ref().map(|l| l.caption.as_str());
        match label {
            Some(label) => self.session_labels.insert(namespace.to_owned(), label),
            None => self.session_labels.remove(namespace),
        };
        if changed
            && self.dock.as_ref().is_some_and(|dock| {
                dock.rows.iter().any(|r| r.namespace == namespace)
                    || (dock.roster_enabled()
                        && dock.roster_rows.iter().any(|r| r.namespace == namespace))
            })
        {
            self.version += 1;
        }
    }

    /// Record a live scoped MCP session in arrival order. Linked siblings carry
    /// `parent_namespace` and fold onto their parent instead of taking a row.
    pub fn register_scope(
        &mut self,
        namespace: &str,
        parent_namespace: Option<String>,
        label: Option<crate::scope::SessionLabel>,
        last_call_ms: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) {
        if !namespace.contains(crate::scope::SCOPE_SEPARATOR) {
            return;
        }
        self.set_scoped_session_label(namespace, label);
        if self.live_scopes.iter().any(|s| s.namespace == namespace) {
            return;
        }
        let arrival_order = self.next_scope_arrival;
        self.next_scope_arrival = self.next_scope_arrival.saturating_add(1);
        let last_call_ms = last_call_ms.unwrap_or_else(|| {
            Arc::new(std::sync::atomic::AtomicU64::new(
                self.now_wall_us() / 1_000,
            ))
        });
        let is_primary = parent_namespace.is_none();
        let hue_index = if is_primary {
            (1u8..=8)
                .find(|n| !self.live_scopes.iter().any(|s| s.hue_index == Some(*n)))
                .or_else(|| Some(((arrival_order % 8) as u8) + 1))
        } else {
            None
        };
        self.live_scopes.push(crate::dock::LiveScope {
            namespace: namespace.to_owned(),
            parent_namespace,
            arrival_order,
            last_call_ms,
            hue_index,
            presence: None,
        });
        if is_primary && self.sync_dock_roster() {
            self.version += 1;
        }
    }

    /// Update the hovered dock row namespace that reveals its trailing `×`.
    pub fn set_dock_hovered_row(&mut self, namespace: Option<String>) -> bool {
        let next = namespace.filter(|_| self.dock_roster_enabled() && self.widgets_shown());
        if self.overlay.dock_hovered_row == next {
            return false;
        }
        self.overlay.dock_hovered_row = next;
        self.version += 1;
        true
    }

    /// Current scoped session caption. Unscoped dock rows reserve the same space without text.
    pub fn dock_caption(&self, namespace: &str) -> Option<&str> {
        if !namespace.contains(crate::scope::SCOPE_SEPARATOR) {
            return None;
        }
        let caption = &self.session_labels.get(namespace)?.caption;
        (!caption.trim().is_empty()).then_some(caption.as_str())
    }

    /// Register input readiness for a publisher before checking its pending queue.
    pub fn register_action_notifier(&mut self, namespace: &str, notifier: RenderWakeNotifier) {
        self.pending_action_notifiers
            .insert(namespace.to_string(), notifier);
    }

    /// Commit a notification action, returning its post-unlock readiness callback.
    /// The queue remains authoritative when no input waiter has registered yet.
    pub fn push_pending_action(&mut self, action: PendingAction) -> RenderWakeNotifier {
        let notifier = self
            .pending_action_notifiers
            .get(&action.publisher_namespace)
            .cloned()
            .unwrap_or_default();
        self.pending_actions
            .entry(action.publisher_namespace.clone())
            .or_default()
            .push(action);
        notifier
    }

    /// Remove and return the queued action presses for `namespace`, oldest first.
    pub fn take_pending_actions(&mut self, namespace: &str) -> Vec<PendingAction> {
        let actions = self.pending_actions.remove(namespace).unwrap_or_default();
        let (claimed, available): (Vec<_>, Vec<_>) = actions
            .into_iter()
            .partition(|action| self.notification_answer_is_claimed(action));
        if !claimed.is_empty() {
            self.pending_actions.insert(namespace.to_owned(), claimed);
        }
        available
    }

    // ─── Sequence number ────────────────────────────────

    /// Advance the sequence counter and return the new value.
    ///
    /// Called by the mutation pipeline on every successful batch commit.
    /// Sequence numbers are strictly monotonically increasing u64 values.
    pub(crate) fn next_sequence_number(&mut self) -> u64 {
        self.sequence_number += 1;
        self.sequence_number
    }

    // ─── Position-only geometry epoch ───────────────────────

    /// Signal a **position-only** geometry mutation (drag-move translation).
    ///
    /// Advances [`Self::geometry_epoch`] so the runtime's idle present-gate
    /// repaints the moved surfaces on the next frame, WITHOUT bumping
    /// [`Self::version`]. Because the compositor's markdown-parse and
    /// ellipsis-truncation caches are gated on `version` (content + size, never
    /// x/y), skipping the version bump means a smooth drag never triggers a
    /// per-frame re-hash / re-shape during dragging.
    ///
    /// Use this ONLY for pure translations (bounds x/y change, width/height and
    /// content unchanged). Any mutation that changes size, content, or scene
    /// structure MUST bump `version` so the caches re-prime.
    #[inline]
    pub fn bump_geometry_epoch(&mut self) {
        self.geometry_epoch += 1;
    }

    /// Set the pressed link's feedback; repaints only on change.
    pub fn set_link_feedback(
        &mut self,
        feedback: Option<(crate::LinkFeedbackTarget, crate::LinkFeedbackState)>,
    ) {
        if self.overlay.link_feedback != feedback {
            self.overlay.link_feedback = feedback;
            self.bump_geometry_epoch();
        }
    }

    /// Set one portal's OUTPUT reading decoration; repaints only on change.
    pub fn set_portal_reading(&mut self, tile: SceneId, decor: crate::PortalReadingDecor) {
        let current = self.overlay.portal_reading.get(&tile);
        if current.unwrap_or(&crate::PortalReadingDecor::default()) == &decor {
            return;
        }
        if decor == crate::PortalReadingDecor::default() {
            self.overlay.portal_reading.remove(&tile);
        } else {
            self.overlay.portal_reading.insert(tile, decor);
        }
        self.bump_geometry_epoch();
    }

    // ─── Clock accessor ──────────────────────────────────────────────────

    /// Return the current time in milliseconds from the injected clock.
    ///
    /// Public so callers that stamp lease lifecycle transitions
    /// (`disconnect_lease`/`reconnect_lease`) use the SAME clock domain the
    /// lease expiry/grace checks compare against — a
    /// wall-clock value from a different source would make grace bounds
    /// inconsistent.
    pub fn now_millis(&self) -> u64 {
        self.clock.now_millis()
    }

    /// Current wall-clock time in microseconds from the injected clock, the
    /// domain `present_at` / `expires_at` deadlines are compared in.
    pub fn now_wall_us(&self) -> u64 {
        self.clock.now_us()
    }

    /// Monotonic microseconds from the injected clock, for measuring elapsed
    /// time (animations); never steps backward on a real clock.
    pub fn now_monotonic_us(&self) -> u64 {
        self.clock.monotonic_us()
    }
}

#[cfg(test)]
mod tests;

// Behavior suites share fixtures only in lib-test builds.
#[cfg(test)]
mod behavior_tests;
#[cfg(test)]
mod dock_tests;
#[cfg(test)]
mod limits_tests;
#[cfg(test)]
mod portal_tests;
#[cfg(test)]
mod press_hold_tests;
#[cfg(test)]
mod stack_trim_tests;
#[cfg(test)]
mod test_helpers;
#[cfg(test)]
mod widget_tests;
