//! Scene-owned dock instances and geometry for admission, presentation and pointer routing.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::graph::SceneGraph;
use crate::types::{
    ContentionPolicy, Rect, SceneId, WidgetDefinition, WidgetHoverBehavior, WidgetInstance,
    WidgetParamAudience, WidgetParameterValue, WidgetPublishRecord, WidgetSvgLayer, ZoneRegistry,
    resolve_zone_geometry,
};
use crate::validation::ValidationError;

/// Settle delay before a collapsed-mode roster folds back after waits clear and
/// the pointer leaves the dock column (R10.10 S3).
pub const ROSTER_COLLAPSE_SETTLE_US: u64 = 3_000_000;
/// Duration a reported `done` mark stays shown before clearing (10 min, R10.11 S2).
pub const ROSTER_DONE_EXPIRY_US: u64 = 10 * 60 * 1_000_000;
/// Logical-pixel size of the dock row close button (`×`, matching card `×`).
pub const CLOSE_BUTTON_DP: f32 = 30.0;
/// Minimum logical width of a roster summary line so `"9 sessions · 2 unread"`
/// fits even when no dock widget types are configured.
const ROSTER_SUMMARY_MIN_WIDTH_DP: f32 = 270.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockMetrics {
    pub row_height: f32,
    pub caption_width: f32,
    pub gap: f32,
}

/// Owner-loaded alternate artwork and hover metadata for an existing widget type.
#[derive(Clone, Debug, PartialEq)]
pub struct DockPresentation {
    pub layers: Vec<WidgetSvgLayer>,
    pub gpu_layers: Vec<crate::WidgetGpuLayer>,
    pub width: f32,
    pub height: f32,
    pub hover_behavior: Option<WidgetHoverBehavior>,
    sources: HashMap<String, blake3::Hash>,
    builtin_countdown_layout: bool,
}

impl DockPresentation {
    pub fn new(
        layers: Vec<WidgetSvgLayer>,
        width: f32,
        height: f32,
        hover_behavior: Option<WidgetHoverBehavior>,
        svg_contents: &HashMap<String, Vec<u8>>,
    ) -> Self {
        let sources = layers
            .iter()
            .filter_map(|layer| {
                let file = &layer.svg_file;
                svg_contents
                    .get(file)
                    .map(|bytes| (file.clone(), blake3::hash(bytes)))
            })
            .collect();
        Self {
            layers,
            gpu_layers: Vec::new(),
            width,
            height,
            hover_behavior,
            sources,
            builtin_countdown_layout: false,
        }
    }

    pub fn with_gpu_layers(mut self, gpu_layers: Vec<crate::WidgetGpuLayer>) -> Self {
        self.gpu_layers = gpu_layers;
        self
    }

    /// Only runtime-selected embedded countdown artwork uses the compact text
    /// layout. Custom bundles keep their authored SVG layout unchanged.
    pub fn with_builtin_countdown_layout(mut self) -> Self {
        self.builtin_countdown_layout = true;
        self
    }

    pub fn uses_builtin_countdown_layout(&self) -> bool {
        self.builtin_countdown_layout
    }

    /// SVG registration may be denied by the renderer's resident budget.
    /// Never bind this descriptor against an older version left at the same filename.
    pub fn matches_source(&self, file: &str, bytes: &[u8]) -> bool {
        self.sources
            .get(file)
            .is_some_and(|expected| *expected == blake3::hash(bytes))
    }
}

/// Internal comparison identity of the selected startup/reload bundle.
#[derive(Clone, PartialEq, Eq)]
pub struct WidgetBundleOrigin(BundleSource);

#[derive(Clone, PartialEq, Eq)]
enum BundleSource {
    Directory(PathBuf),
    Embedded(String),
}

impl WidgetBundleOrigin {
    pub fn directory(path: &Path) -> Self {
        Self(BundleSource::Directory(path.into()))
    }

    pub fn embedded(label: &str) -> Self {
        Self(BundleSource::Embedded(label.into()))
    }
}

impl std::fmt::Debug for WidgetBundleOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WidgetBundleOrigin").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DockPresentationEntry {
    pub origin: WidgetBundleOrigin,
    pub presentation: Arc<DockPresentation>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockLayout {
    pub display: Rect,
    pub column: Rect,
    default_column: Rect,
    pub capacity: usize,
    pub scale: f32,
    max_rows: usize,
    physical_capacity: usize,
    metrics: DockMetrics,
    roster_row_height: f32,
    mark_size: f32,
}

impl DockLayout {
    /// Metrics are already converted to physical pixels for this display.
    /// Aspect ratios are from eligible bundles in owner-configured order.
    pub fn new(
        display: Rect,
        max_rows: usize,
        metrics: DockMetrics,
        aspect_ratios: impl IntoIterator<Item = f64>,
    ) -> Self {
        let widest_row = aspect_ratios
            .into_iter()
            .fold(f64::from(metrics.caption_width), |width, aspect| {
                width + f64::from(metrics.gap) + f64::from(metrics.row_height) * aspect
            });
        let (x, y, width_limit, height) = resolve_zone_geometry(
            &ZoneRegistry::dock_aperture(),
            display.width,
            display.height,
        );
        let scale = if widest_row > f64::from(width_limit) {
            f64::from(width_limit) / widest_row
        } else {
            1.0
        };
        let metrics = DockMetrics {
            row_height: (f64::from(metrics.row_height) * scale) as f32,
            caption_width: (f64::from(metrics.caption_width) * scale) as f32,
            gap: (f64::from(metrics.gap) * scale) as f32,
        };
        let column = Rect::new(
            display.x + x,
            display.y + y,
            (widest_row * scale) as f32,
            height,
        );
        let pitch = metrics.row_height + metrics.gap;
        let physical_capacity = if metrics.row_height > 0.0 {
            ((column.height + metrics.gap) / pitch).floor() as usize
        } else {
            0
        };
        Self {
            display,
            column,
            default_column: column,
            capacity: max_rows.min(physical_capacity),
            scale: scale as f32,
            max_rows,
            physical_capacity,
            roster_row_height: metrics.row_height * (42.0 / 52.0),
            mark_size: metrics.row_height * (15.0 / 52.0),
            metrics,
        }
    }

    fn physical_capacity_for(height: f32, metrics: DockMetrics) -> usize {
        let pitch = metrics.row_height + metrics.gap;
        if metrics.row_height > 0.0 && pitch > 0.0 && height >= 0.0 {
            (((height + metrics.gap) / pitch) + 1e-4).floor().max(0.0) as usize
        } else {
            0
        }
    }

    /// Return a copy of this layout with its column anchored at `(x_pct, y_pct)`
    /// within `self.display`, keeping the full accepted row width and at least
    /// `min_h` inside the display and capping available height at the display bottom.
    fn placed_at(self, x_pct: f32, y_pct: f32, min_h: f32) -> Self {
        let keep_w = self.default_column.width.min(self.display.width).max(0.0);
        let max_x = self.display.x + (self.display.width - keep_w).max(0.0);
        let max_y = self.display.y + (self.display.height - min_h.max(0.0)).max(0.0);
        let x = (self.display.x + x_pct.clamp(0.0, 1.0) * self.display.width)
            .clamp(self.display.x, max_x);
        let y = (self.display.y + y_pct.clamp(0.0, 1.0) * self.display.height)
            .clamp(self.display.y, max_y);
        let height = self
            .default_column
            .height
            .min((self.display.y + self.display.height - y).max(0.0));
        let physical_capacity = Self::physical_capacity_for(height, self.metrics);
        Self {
            column: Rect::new(x, y, self.default_column.width, height),
            physical_capacity,
            capacity: self.max_rows.min(physical_capacity),
            ..self
        }
    }

    /// Restore the default dock aperture origin and height.
    fn reset_placement(self) -> Self {
        let physical_capacity =
            Self::physical_capacity_for(self.default_column.height, self.metrics);
        Self {
            column: self.default_column,
            physical_capacity,
            capacity: self.max_rows.min(physical_capacity),
            ..self
        }
    }

    /// Override compact roster row height and mark size (unscaled physical px).
    pub fn with_roster_metrics(mut self, roster_row_height: f32, mark_size: f32) -> Self {
        let scale = f64::from(self.scale);
        self.roster_row_height = (f64::from(roster_row_height) * scale) as f32;
        self.mark_size = (f64::from(mark_size) * scale) as f32;
        self
    }

    pub fn roster_row_height(&self) -> f32 {
        self.roster_row_height
    }

    pub fn row_height(&self) -> f32 {
        self.metrics.row_height
    }

    pub fn caption_width(&self) -> f32 {
        self.metrics.caption_width
    }

    pub fn mark_size(&self) -> f32 {
        self.mark_size
    }

    pub fn gap(&self) -> f32 {
        self.metrics.gap
    }

    pub fn roster_top(&self, widget_rows_units: f32) -> f32 {
        self.column.y + widget_rows_units * (self.metrics.row_height + self.metrics.gap)
    }

    pub fn roster_capacity_below(&self, widget_rows_units: f32) -> usize {
        let top = self.roster_top(widget_rows_units);
        let remaining = self.column.y + self.column.height - top;
        let pitch = self.roster_row_height + self.metrics.gap;
        if self.roster_row_height <= 0.0
            || !remaining.is_finite()
            || remaining + 1e-3 < self.roster_row_height
            || pitch <= 0.0
        {
            return 0;
        }
        (((remaining + self.metrics.gap) / pitch) + 1e-4)
            .floor()
            .max(0.0) as usize
    }

    pub fn roster_caption_at(&self, top: f32, row: f32) -> Rect {
        Rect::new(
            self.column.x,
            top + row * (self.roster_row_height + self.metrics.gap),
            self.metrics.caption_width,
            self.roster_row_height,
        )
    }

    pub fn roster_summary_at(&self, top: f32, slot: usize) -> Rect {
        self.roster_summary_at_scaled(top, slot, 1.0)
    }

    pub fn roster_summary_at_scaled(&self, top: f32, slot: usize, pixels_per_dp: f32) -> Rect {
        let min_w = ROSTER_SUMMARY_MIN_WIDTH_DP * pixels_per_dp * self.scale;
        let max_w = (self.display.x + self.display.width - self.column.x).max(0.0);
        Rect::new(
            self.column.x,
            top + slot as f32 * (self.roster_row_height + self.metrics.gap),
            self.column.width.max(min_w).min(max_w),
            self.roster_row_height,
        )
    }

    pub fn close_button_size(&self, pixels_per_dp: f32) -> f32 {
        CLOSE_BUTTON_DP * pixels_per_dp * self.scale
    }

    pub fn reply_button_width(&self, pixels_per_dp: f32) -> f32 {
        68.0 * pixels_per_dp * self.scale
    }

    pub fn roster_passive_column(&self, pixels_per_dp: f32) -> Rect {
        let close = self.close_button_size(pixels_per_dp);
        let reply = self.reply_button_width(pixels_per_dp);
        let min_w = ROSTER_SUMMARY_MIN_WIDTH_DP * pixels_per_dp * self.scale;
        let max_w = (self.display.x + self.display.width - self.column.x).max(0.0);
        let width = (self.column.width + self.metrics.gap * 1.5 + reply + close)
            .max(min_w)
            .min(max_w);
        Rect::new(self.column.x, self.column.y, width, self.column.height)
    }

    pub fn caption(&self, row: usize) -> Rect {
        self.caption_at(row as f32)
    }

    fn caption_at(&self, row: f32) -> Rect {
        Rect::new(
            self.column.x,
            self.column.y + row * (self.metrics.row_height + self.metrics.gap),
            self.metrics.caption_width,
            self.metrics.row_height,
        )
    }

    /// Place a widget after its live predecessors without moving earlier items.
    pub fn widget(
        &self,
        row: usize,
        preceding: impl IntoIterator<Item = f64>,
        aspect_ratio: f64,
    ) -> Rect {
        let caption = self.caption(row);
        let row_height = f64::from(self.metrics.row_height);
        let x = preceding.into_iter().fold(
            f64::from(caption.x + caption.width + self.metrics.gap),
            |x, aspect| x + row_height * aspect + f64::from(self.metrics.gap),
        );
        Rect::new(
            x as f32,
            caption.y,
            (row_height * aspect_ratio) as f32,
            self.metrics.row_height,
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DockWidget {
    pub widget_type: String,
    pub instance_name: String,
    #[serde(skip)]
    x: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DockRow {
    /// Exact publication owner, including the session scope when present.
    pub namespace: String,
    /// Live instances, oldest first.
    pub widgets: Vec<DockWidget>,
    #[serde(skip)]
    slot: usize,
    #[serde(skip)]
    position: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DockProjection {
    pub target: Option<String>,
    pub layout: DockLayout,
    /// Physical pixels per logical pixel on the selected display, before fitting the row.
    pub pixels_per_dp: f32,
    /// Committed fit inputs in owner roster order, shared by draw and hit consumers.
    pub aspect_ratios: Vec<(String, f64)>,
}

/// The placement of an instance relative to the accepted dock projection.
pub enum DockWidgetSlot {
    /// Standalone instances and layout-only callers use registry geometry.
    Registry,
    Hidden,
    Placed(Rect),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockPointer {
    Unknown = 0,
    Inside = 1,
    Outside = 2,
}

/// A certified passive column shared with one window-loop producer. The
/// contact and latest hold edge occupy one atomic word. Revoking a column
/// drops Scene's reference, so a late write can only update the old snapshot.
#[derive(Clone, Debug)]
pub struct DockPassiveColumn {
    pub target: String,
    pub display: Rect,
    pub column: Rect,
    contact: Arc<AtomicU64>,
}

impl DockPassiveColumn {
    pub fn shares_attachment(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.contact, &other.contact)
    }

    pub fn observe(&self, pointer: DockPointer) -> bool {
        let old = self.contact.load(Ordering::Relaxed);
        let contact = pointer as u64;
        if old & 3 == contact {
            return false;
        }
        let hold = (old & !3)
            + if pointer == DockPointer::Outside {
                0
            } else {
                4
            };
        self.contact.store(hold | contact, Ordering::Relaxed);
        true
    }

    fn sample(&self) -> (bool, u64) {
        let state = self.contact.load(Ordering::Relaxed);
        (state & 3 == DockPointer::Outside as u64, state >> 2)
    }
}

#[derive(Clone, Copy, Debug)]
struct DockMotion {
    started_us: u64,
    duration_us: u64,
    ease: fn(f32) -> f32,
    progress: f32,
    hold_edge: u64,
}

/// Why a session reported `blocked` in its terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockBlockedReason {
    Question,
    Permission,
    Input,
}

impl DockBlockedReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Permission => "permission",
            Self::Input => "input",
        }
    }
}

/// Hook-fed session state stored per primary scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockReportedState {
    Working,
    Blocked(DockBlockedReason),
    Done,
}

impl DockReportedState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked(_) => "blocked",
            Self::Done => "done",
        }
    }
}

/// Stored reported session state with its wall-clock `since` (for tooltip age)
/// and monotonic `since` (for the 10-minute `Done` expiry wake).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockScopePresence {
    pub state: DockReportedState,
    pub since_wall_ms: u64,
    pub since_mono_us: u64,
}

/// Resolved single-slot mark for a scoped dock row.
/// Precedence: `Waiting` overrides any reported state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockRowMark {
    /// Unanswered HUD question card (filled dot, `color.caution`).
    Waiting,
    /// Reported terminal wait (ring, `color.caution`).
    Blocked(DockBlockedReason),
    /// Reported active work (ring, `color.on_surface.variant`, static).
    Working,
    /// Reported finished turn (check, `color.on_surface.variant`, expires after 10 min).
    Done,
}

impl DockRowMark {
    pub const fn is_amber(self) -> bool {
        matches!(self, Self::Waiting | Self::Blocked(_))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LiveScope {
    pub namespace: String,
    pub parent_namespace: Option<String>,
    pub arrival_order: u64,
    pub last_call_ms: Arc<AtomicU64>,
    pub hue_index: Option<u8>,
    pub instruction: Option<Instruction>,
    pub presence: Option<DockScopePresence>,
    pub progress: Option<[u16; 2]>,
}

pub const INSTRUCTION_BYTES: usize = 512;

/// At most one unacknowledged line per primary turn. The local id keeps
/// pointer presses and drafts distinct even if two clients use the same turn.
#[derive(Clone, Debug)]
pub(crate) struct Instruction {
    turn: u64,
    waiting: bool,
    local: SceneId,
    pending: Option<(String, String)>,
}

impl SceneGraph {
    pub fn set_reply_turn(&mut self, ns: &str, turn: Option<(u64, bool)>) -> bool {
        let Some(scope) = self
            .live_scopes
            .iter_mut()
            .find(|s| s.namespace == ns && s.parent_namespace.is_none())
            .filter(|s| s.instruction.as_ref().map(|i| (i.turn, i.waiting)) != turn)
        else {
            return false;
        };
        let previous = scope.instruction.take();
        scope.instruction = turn.map(|(turn, waiting)| Instruction {
            turn,
            waiting,
            local: SceneId::new(),
            pending: previous
                .filter(|old| old.turn == turn)
                .and_then(|o| o.pending),
        });
        self.version += 1;
        true
    }

    /// Only individually labelled, active primary rows are actionable.
    pub fn dock_reply_target(&self, ns: &str) -> Result<SceneId, &'static str> {
        let scope = self
            .live_scopes
            .iter()
            .find(|s| s.namespace == ns)
            .ok_or("Gone")?;
        if scope.parent_namespace.is_some() || self.dock_caption(ns).is_none() {
            return Err("No target");
        }
        if self.scope_is_waiting(ns) || scope.instruction.as_ref().is_some_and(|i| i.waiting) {
            return Err("Waiting");
        }
        match scope.presence.map(|p| p.state) {
            Some(DockReportedState::Working) => (),
            Some(DockReportedState::Blocked(_)) => return Err("Waiting"),
            _ => return Err("Idle"),
        }
        let slot = scope.instruction.as_ref().ok_or("Reply unavailable")?;
        slot.pending.is_none().then_some(slot.local).ok_or("Queued")
    }

    pub fn dock_reply_turn_live(&self, local: SceneId) -> bool {
        self.live_scopes
            .iter()
            .any(|s| self.dock_reply_target(&s.namespace) == Ok(local))
    }

    /// Keep this line out of ordinary model and background-waiter input.
    /// Recheck both the turn and the pressed row at commit time.
    pub fn send_dock_reply(
        &mut self,
        ns: &str,
        local: SceneId,
    ) -> Option<crate::render_wake::RenderWakeNotifier> {
        let view = self.overlay.dock_reply.as_ref()?;
        if view.publication_id != local
            || self.dock_reply_target(ns) != Ok(local)
            || view.text.trim().is_empty()
            || view.text.len() > INSTRUCTION_BYTES
            || view
                .text
                .contains(crate::types::NOTIFICATION_REPLY_LINE_BREAKS)
            || view.text.chars().any(char::is_control)
        {
            return None;
        }
        let slot = self
            .live_scopes
            .iter_mut()
            .find(|s| s.namespace == ns)?
            .instruction
            .as_mut()?;
        slot.pending = Some((format!("d{}", SceneId::new()), view.text.clone()));
        self.overlay.dock_reply = None;
        self.version += 1;
        Some(
            self.pending_action_notifiers
                .get(ns)
                .cloned()
                .unwrap_or_default(),
        )
    }

    pub fn poll_dock_reply(
        &mut self,
        ns: &str,
        turn: Option<u64>,
        ack: &[String],
    ) -> Option<(String, String)> {
        let slot = self
            .live_scopes
            .iter_mut()
            .find(|s| s.namespace == ns)?
            .instruction
            .as_mut()?;
        // A concurrent model call can piggyback a confirmed ACK without
        // participating in the hook's private read.
        let (id, _) = slot.pending.as_ref()?;
        if ack.contains(id) {
            slot.pending = None;
            self.version += 1;
            return None;
        }
        if Some(slot.turn) != turn || slot.waiting {
            return None;
        }
        slot.pending.clone()
    }
}

/// Owner mode for caption-only session rows in the dock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockRosterMode {
    #[default]
    Off,
    Collapsed,
    Expanded,
}

/// Which dock section a live scoped session currently occupies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockRowSection {
    Widget,
    Roster,
}

impl DockRowSection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Widget => "widget",
            Self::Roster => "roster",
        }
    }
}

/// Runtime view of one live non-sibling scoped session in the dock.
#[derive(Clone, Debug)]
pub struct DockRosterRowView {
    pub namespace: String,
    pub agent: String,
    pub session: Option<String>,
    pub section: DockRowSection,
    pub waiting: bool,
    pub mark: Option<DockRowMark>,
    pub reported: Option<DockScopePresence>,
    pub progress: Option<[u16; 2]>,
    pub unread: usize,
    pub drawn: bool,
    pub caption_rect: Option<Rect>,
    pub row_rect: Option<Rect>,
    pub reply_rect: Option<Rect>,
    pub close_rect: Option<Rect>,
    pub hue_index: Option<u8>,
    pub last_call_ms: Option<Arc<AtomicU64>>,
}

impl DockRosterRowView {
    /// Keep the count ahead of an ellipsized label without changing session identity.
    pub fn caption(&self) -> Option<std::borrow::Cow<'_, str>> {
        match self.progress {
            Some([done, total]) => {
                let label = self.session.as_ref().unwrap_or(&self.agent);
                Some(format!("{done}/{total} {label}").into())
            }
            None => self.session.as_deref().map(Into::into),
        }
    }
}

/// Summary line drawn for either a collapsed roster (`expandable: true`) or
/// overflow rows (`expandable: false`).
#[derive(Clone, Debug, PartialEq)]
pub struct DockRosterSummary {
    pub text: String,
    pub rect: Rect,
    pub expandable: bool,
}

/// Snapshot of the dock roster section and marks across both sections.
#[derive(Clone, Debug)]
pub struct DockRosterView {
    pub expanded: bool,
    pub rows: Vec<DockRosterRowView>,
    pub summary: Option<DockRosterSummary>,
}

#[derive(Clone, Debug)]
pub(crate) struct DockRosterSlot {
    pub(crate) namespace: String,
    slot: usize,
    position: f32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct DockState {
    #[serde(default = "SceneId::new")]
    pub(crate) id: SceneId,
    accepts: Vec<String>,
    capacity: usize,
    auto_clear_ms: NonZeroU64,
    pub(crate) rows: Vec<DockRow>,
    /// A restored scene must wait for the current runtime's actual display.
    #[serde(skip)]
    projection: Option<DockProjection>,
    /// Session-only normalized `(x_pct, y_pct)` override within `layout.display`.
    #[serde(skip)]
    placement_override: Option<(f32, f32)>,
    #[serde(skip)]
    pointer: Option<DockPassiveColumn>,
    #[serde(skip)]
    needs_compaction: bool,
    #[serde(skip)]
    motion: Option<DockMotion>,
    #[serde(skip)]
    pub(crate) roster_mode: DockRosterMode,
    #[serde(skip)]
    roster_expanded: bool,
    #[serde(skip)]
    roster_collapse_due_us: Option<u64>,
    #[serde(skip)]
    session_hue: bool,
    #[serde(skip)]
    pub(crate) roster_rows: Vec<DockRosterSlot>,
    #[serde(skip)]
    roster_top_hold: Option<f32>,
}

impl DockState {
    pub(crate) fn roster_enabled(&self) -> bool {
        self.roster_mode != DockRosterMode::Off
    }
    pub(crate) fn remove_instance(&mut self, instance_name: &str) -> bool {
        let Some((row_index, widget_index)) = self.rows.iter().enumerate().find_map(|(i, row)| {
            row.widgets
                .iter()
                .position(|widget| widget.instance_name == instance_name)
                .map(|j| (i, j))
        }) else {
            return false;
        };
        let row = &mut self.rows[row_index];
        row.widgets.remove(widget_index);
        let removed_row_pos = row.position;
        let removed_row_slot = row.slot;
        let gap = if row.widgets.is_empty() {
            self.rows.remove(row_index);
            let was_drawn = self.projection.as_ref().is_some_and(|p| {
                p.target.is_some()
                    && row_index < p.layout.capacity
                    && removed_row_slot < p.layout.physical_capacity
            });
            let remaining_units = self.drawn_widget_height_units();
            let removed_bottom = removed_row_pos + 1.0;
            let hold_roster = self.roster_enabled()
                && !self.roster_rows.is_empty()
                && was_drawn
                && removed_bottom > remaining_units;
            if hold_roster {
                self.roster_top_hold =
                    Some(self.roster_top_hold.unwrap_or(0.0).max(removed_bottom));
            }
            hold_roster || row_index < self.rows.len()
        } else {
            widget_index < row.widgets.len()
        };
        if self.rows.is_empty() && (!self.roster_enabled() || self.roster_rows.is_empty()) {
            self.reset_motion();
        } else if gap && self.projection.as_ref().is_some_and(|p| p.target.is_some()) {
            self.needs_compaction = true;
            self.motion = None;
        }
        true
    }

    fn drawn_widget_height_units(&self) -> f32 {
        let Some(projection) = &self.projection else {
            return 0.0;
        };
        self.rows
            .iter()
            .enumerate()
            .filter(|(index, row)| SceneGraph::dock_row_fits(projection, *index, row))
            .map(|(_, row)| row.position + 1.0)
            .fold(0.0_f32, f32::max)
    }

    fn reset_motion(&mut self) {
        self.reset_motion_keep_pointer();
        self.pointer = None;
    }

    fn reset_motion_keep_pointer(&mut self) {
        self.needs_compaction = false;
        self.motion = None;
        self.roster_top_hold = None;
    }

    fn normalize(&mut self) {
        if self.projection.is_some() {
            self.compact(1.0, true);
        } else {
            for (index, row) in self.roster_rows.iter_mut().enumerate() {
                row.slot = index;
                row.position = index as f32;
            }
        }
        self.reset_motion();
    }

    /// Reconcile caption-only roster slots with `desired` (live primary scopes
    /// without a widget row, in ascending arrival order). Returns true when
    /// membership or order changed.
    fn sync_roster(&mut self, desired: &[String]) -> bool {
        if !self.roster_enabled() {
            let had = !self.roster_rows.is_empty();
            self.roster_rows.clear();
            self.roster_top_hold = None;
            return had;
        }
        if self.roster_rows.len() == desired.len()
            && self
                .roster_rows
                .iter()
                .zip(desired)
                .all(|(row, ns)| row.namespace == *ns)
        {
            return false;
        }
        let projected = self.projection.as_ref().is_some_and(|p| p.target.is_some());
        let old: HashMap<String, (usize, f32)> = self
            .roster_rows
            .drain(..)
            .map(|r| (r.namespace, (r.slot, r.position)))
            .collect();
        let mut next_min_slot = 0usize;
        let mut gap = false;
        for (index, ns) in desired.iter().enumerate() {
            let (slot, position) = match old.get(ns) {
                Some(&(old_slot, old_pos)) if old_slot >= next_min_slot => {
                    gap |= old_slot != index || old_pos != index as f32;
                    (old_slot, old_pos)
                }
                _ => {
                    let slot = next_min_slot;
                    gap |= slot != index;
                    (slot, slot as f32)
                }
            };
            next_min_slot = slot + 1;
            self.roster_rows.push(DockRosterSlot {
                namespace: ns.clone(),
                slot,
                position,
            });
        }
        if self.rows.is_empty() && self.roster_rows.is_empty() {
            self.reset_motion();
        } else if gap && projected {
            self.needs_compaction = true;
            self.motion = None;
        }
        true
    }

    fn next_row_slot(&self) -> Option<usize> {
        let projection = self.projection.as_ref()?;
        if projection.target.is_none() {
            return (self.rows.len() < self.capacity).then_some(self.rows.len());
        }
        let layout = &projection.layout;
        if self.rows.len() >= layout.max_rows {
            return None;
        }
        let slot = self.rows.last().map_or(0, |row| row.slot + 1);
        if slot < layout.physical_capacity {
            return Some(slot);
        }
        // Held gaps must not refuse a row the column has room for. Close them
        // at admission unless the pointer is known to be inside the column,
        // where rows may not move under it (R10.3 S3).
        (self.rows.len() < layout.physical_capacity && !self.pointer_inside())
            .then_some(self.rows.len())
    }

    fn pointer_inside(&self) -> bool {
        self.pointer.as_ref().is_some_and(|column| {
            column.contact.load(Ordering::Relaxed) & 3 == DockPointer::Inside as u64
        })
    }

    /// Returns true when admission first closed held gaps, moving rows.
    fn append(
        &mut self,
        admission: DockRowAdmission,
        namespace: &str,
        mut widget: DockWidget,
    ) -> bool {
        let mut compacted = false;
        match admission {
            DockRowAdmission::Existing(index) => {
                let row = &mut self.rows[index];
                let previous = row.widgets.last().expect("live row");
                widget.x = self.projection.as_ref().and_then(|projection| {
                    previous
                        .x
                        .and_then(|x| projection.after(x, &previous.widget_type))
                        .filter(|x| projection.fits(*x, &widget.widget_type))
                });
                row.widgets.push(widget);
            }
            DockRowAdmission::New(slot) => {
                if self.rows.last().is_some_and(|row| row.slot >= slot) {
                    compacted = self.compact(1.0, true);
                    self.reset_motion_keep_pointer();
                }
                let projection = self.projection.as_ref().expect("admitted dock projection");
                let first = projection.first_widget_x();
                widget.x = projection.fits(first, &widget.widget_type).then_some(first);
                self.rows.push(DockRow {
                    namespace: namespace.into(),
                    widgets: vec![widget],
                    slot,
                    position: slot as f32,
                });
                if self
                    .roster_top_hold
                    .is_some_and(|hold| self.drawn_widget_height_units() >= hold)
                {
                    self.roster_top_hold = None;
                }
            }
        }
        compacted
    }

    fn has_gap(&self) -> bool {
        let Some(projection) = &self.projection else {
            return false;
        };
        let widget_gap = self.rows.iter().enumerate().any(|(index, row)| {
            if row.slot != index || row.position != index as f32 {
                return true;
            }
            let mut x = Some(projection.first_widget_x());
            row.widgets.iter().any(|widget| {
                let goal = x.filter(|x| projection.fits(*x, &widget.widget_type));
                x = goal.and_then(|x| projection.after(x, &widget.widget_type));
                widget.x != goal
            })
        });
        widget_gap
            || (self.roster_enabled()
                && (self.roster_top_hold.is_some()
                    || self
                        .roster_rows
                        .iter()
                        .enumerate()
                        .any(|(index, row)| row.slot != index || row.position != index as f32)))
    }

    fn compact(&mut self, fraction: f32, terminal: bool) -> bool {
        let projection = self.projection.as_ref().expect("projected dock");
        let mut changed = false;
        for (index, row) in self.rows.iter_mut().enumerate() {
            let position = if terminal {
                row.slot = index;
                index as f32
            } else {
                row.position + (index as f32 - row.position) * fraction
            };
            changed |= row.position != position;
            row.position = position;
            let mut x = Some(projection.first_widget_x());
            for widget in &mut row.widgets {
                let goal = x.filter(|x| projection.fits(*x, &widget.widget_type));
                let position = if terminal {
                    goal
                } else {
                    widget
                        .x
                        .zip(goal)
                        .map(|(from, to)| from + (to - from) * f64::from(fraction))
                };
                changed |= widget.x != position;
                widget.x = position;
                x = goal.and_then(|x| projection.after(x, &widget.widget_type));
            }
        }
        if self.roster_enabled() {
            if let Some(hold) = self.roster_top_hold {
                let target_units = self.rows.len().min(projection.layout.capacity) as f32;
                if terminal || hold <= target_units {
                    self.roster_top_hold = None;
                    changed = true;
                } else {
                    let next = hold + (target_units - hold) * fraction;
                    changed |= next != hold;
                    self.roster_top_hold = (next > target_units).then_some(next);
                }
            }
            for (index, row) in self.roster_rows.iter_mut().enumerate() {
                let position = if terminal {
                    row.slot = index;
                    index as f32
                } else {
                    row.position + (index as f32 - row.position) * fraction
                };
                changed |= row.position != position;
                row.position = position;
            }
        }
        changed
    }
}

impl DockProjection {
    fn first_widget_x(&self) -> f64 {
        f64::from(
            self.layout.column.x + self.layout.metrics.caption_width + self.layout.metrics.gap,
        )
    }

    fn widget_width(&self, widget_type: &str) -> Option<f64> {
        self.aspect_ratios
            .iter()
            .find(|(name, _)| name == widget_type)
            .map(|(_, ratio)| f64::from(self.layout.metrics.row_height) * *ratio)
            .filter(|width| *width > 0.0 && width.is_finite())
    }

    fn after(&self, x: f64, widget_type: &str) -> Option<f64> {
        Some(x + self.widget_width(widget_type)? + f64::from(self.layout.metrics.gap))
    }

    fn fits(&self, x: f64, widget_type: &str) -> bool {
        self.widget_width(widget_type).is_some_and(|width| {
            let aperture = f64::from(self.layout.column.width);
            let used = x - self.first_widget_x()
                + width
                + f64::from(self.layout.metrics.caption_width)
                + f64::from(self.layout.metrics.gap);
            // The fitted aperture and metrics are f32. Accommodate rounding
            // at their shared edge without admitting another physical item.
            used <= aperture + aperture * f64::from(2.0 * f32::EPSILON)
        })
    }
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum DockPublishError {
    #[error("dock full; show this in a card")]
    Full,
    #[error(transparent)]
    Widget(#[from] ValidationError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockRowAdmission {
    Existing(usize),
    New(usize),
}

/// The row a validated publish was admitted to. Admission can read the
/// window loop's pointer contact, so a publish that follows validation under
/// the same scene lock reuses this instead of deciding again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockAdmission(DockRowAdmission);

struct DockPublishPlan {
    params: HashMap<String, WidgetParameterValue>,
    row: DockRowAdmission,
    auto_clear_ms: u64,
}

impl SceneGraph {
    /// Install owner policy after bundle validation. A smaller display only
    /// limits new rows. The new lifetime applies to the next accepted publish.
    pub fn configure_dock(
        &mut self,
        accepts: Vec<String>,
        layout: DockLayout,
        auto_clear_ms: NonZeroU64,
    ) {
        self.set_dock_projection(
            &accepts,
            Some(DockProjection {
                target: None,
                layout,
                pixels_per_dp: 1.0,
                aspect_ratios: Vec::new(),
            }),
            auto_clear_ms,
        );
    }

    /// Install validated policy even before display geometry is available.
    /// Updating the projection keeps existing rows and publication lifetimes.
    pub fn set_dock_projection(
        &mut self,
        accepts: &[String],
        mut projection: Option<DockProjection>,
        auto_clear_ms: NonZeroU64,
    ) -> bool {
        if let Some(dock) = &mut self.dock {
            let same_target = match (&dock.projection, &projection) {
                (Some(old), Some(new)) => old.target == new.target,
                _ => false,
            };
            if same_target {
                if let (Some((x_pct, y_pct)), Some(proj)) =
                    (dock.placement_override, projection.as_mut())
                {
                    let min_h = proj
                        .layout
                        .row_height()
                        .max(proj.layout.roster_row_height())
                        .min(proj.layout.display.height);
                    proj.layout = proj.layout.placed_at(x_pct, y_pct, min_h);
                }
            } else {
                dock.placement_override = None;
            }
            let capacity = projection.as_ref().map_or(0, |p| p.layout.capacity);
            if dock.accepts == accepts
                && dock.projection == projection
                && dock.auto_clear_ms == auto_clear_ms
            {
                return false;
            }
            let placement_changed = match (&dock.projection, &projection) {
                (Some(old), Some(new)) => {
                    old.target != new.target
                        || old.layout.display != new.layout.display
                        || old.layout.column != new.layout.column
                        || old.layout.metrics != new.layout.metrics
                        || old.aspect_ratios != new.aspect_ratios
                }
                _ => true,
            };
            dock.accepts = accepts.to_vec();
            dock.capacity = capacity;
            dock.auto_clear_ms = auto_clear_ms;
            dock.projection = projection;
            if placement_changed {
                dock.normalize();
            }
        } else {
            let capacity = projection.as_ref().map_or(0, |p| p.layout.capacity);
            self.dock = Some(DockState {
                id: SceneId::new(),
                accepts: accepts.to_vec(),
                capacity,
                auto_clear_ms,
                rows: Vec::new(),
                projection,
                placement_override: None,
                pointer: None,
                needs_compaction: false,
                motion: None,
                roster_mode: DockRosterMode::Off,
                roster_expanded: false,
                roster_collapse_due_us: None,
                session_hue: false,
                roster_rows: Vec::new(),
                roster_top_hold: None,
            });
        }
        self.sync_dock_roster();
        self.version += 1;
        true
    }

    /// Stable runtime element identity for the whole-dock move handle.
    pub fn dock_element_id(&self) -> Option<SceneId> {
        self.dock.as_ref().map(|dock| dock.id)
    }

    /// Tight bounding rectangle of all currently painted dock elements
    /// (widget captions, placed dock widgets, drawn roster rows, and summary).
    pub fn dock_visual_bounds(&self) -> Option<Rect> {
        if !self.widgets_shown() {
            return None;
        }
        let dock = self.dock.as_ref()?;
        let projection = dock.projection.as_ref()?;
        let mut bounds: Option<Rect> = None;
        let mut extend = |rect: Rect| {
            if rect.width <= 0.0 || rect.height <= 0.0 {
                return;
            }
            bounds = Some(match bounds {
                None => rect,
                Some(acc) => {
                    let x1 = acc.x.min(rect.x);
                    let y1 = acc.y.min(rect.y);
                    let x2 = (acc.x + acc.width).max(rect.x + rect.width);
                    let y2 = (acc.y + acc.height).max(rect.y + rect.height);
                    Rect::new(x1, y1, x2 - x1, y2 - y1)
                }
            });
        };
        for (index, row) in dock.rows.iter().enumerate() {
            if !Self::dock_row_fits(projection, index, row) {
                continue;
            }
            if self.dock_caption(&row.namespace).is_some() {
                extend(projection.layout.caption_at(row.position));
            }
            for widget in &row.widgets {
                if let DockWidgetSlot::Placed(rect) = self.dock_widget_slot(&widget.instance_name) {
                    extend(rect);
                }
            }
        }
        if let Some(roster) = self.dock_roster_view() {
            for row in &roster.rows {
                if row.drawn
                    && let Some(rect) = row.caption_rect
                {
                    extend(rect);
                }
            }
            if let Some(summary) = &roster.summary {
                extend(summary.rect);
            }
        }
        bounds
    }

    /// Apply a session-only relative origin for the whole dock within its
    /// current display. Shifts live widget x-positions in lockstep and bumps
    /// `geometry_epoch` without mutating `version` or persisted config.
    pub fn set_dock_placement(&mut self, x_pct: f32, y_pct: f32) -> bool {
        if !x_pct.is_finite() || !y_pct.is_finite() {
            return false;
        }
        let painted = self.dock_visual_bounds();
        let Some(dock) = &mut self.dock else {
            return false;
        };
        let Some(projection) = &mut dock.projection else {
            return false;
        };
        let display = projection.layout.display;
        if display.width <= 0.0 || display.height <= 0.0 {
            return false;
        }
        let old_col = projection.layout.column;
        let painted_h = painted.map_or(0.0, |r| {
            ((r.y + r.height) - old_col.y).max(0.0).min(display.height)
        });
        let slot_h = dock
            .rows
            .iter()
            .enumerate()
            .filter(|(index, row)| Self::dock_row_fits(projection, *index, row))
            .map(|(_, row)| {
                let n = (row.slot + 1) as f32;
                n * projection.layout.row_height() + (n - 1.0).max(0.0) * projection.layout.gap()
            })
            .fold(0.0_f32, f32::max)
            .min(display.height);
        let min_h = painted_h.max(slot_h);
        let next_layout = projection.layout.placed_at(x_pct, y_pct, min_h);
        let dx = next_layout.column.x - old_col.x;
        let dy = next_layout.column.y - old_col.y;
        let norm_x = (next_layout.column.x - display.x) / display.width;
        let norm_y = (next_layout.column.y - display.y) / display.height;
        if dx.abs() < 1e-4
            && dy.abs() < 1e-4
            && next_layout.column.height == old_col.height
            && dock.placement_override == Some((norm_x, norm_y))
        {
            return false;
        }
        for row in &mut dock.rows {
            for widget in &mut row.widgets {
                if let Some(wx) = &mut widget.x {
                    *wx += f64::from(dx);
                }
            }
        }
        projection.layout = next_layout;
        dock.capacity = next_layout.capacity;
        dock.placement_override = Some((norm_x, norm_y));
        dock.pointer = None;
        self.bump_geometry_epoch();
        true
    }

    /// Restore the dock to its default display aperture for this session.
    pub fn reset_dock_placement(&mut self) -> bool {
        let Some(dock) = &mut self.dock else {
            return false;
        };
        if dock.placement_override.take().is_none() {
            return false;
        }
        if let Some(projection) = &mut dock.projection {
            let old_x = projection.layout.column.x;
            let next_layout = projection.layout.reset_placement();
            let dx = next_layout.column.x - old_x;
            for row in &mut dock.rows {
                for widget in &mut row.widgets {
                    if let Some(wx) = &mut widget.x {
                        *wx += f64::from(dx);
                    }
                }
            }
            projection.layout = next_layout;
            dock.capacity = next_layout.capacity;
        }
        dock.pointer = None;
        self.bump_geometry_epoch();
        true
    }

    /// Set the dock roster mode (`Off`, `Collapsed`, `Expanded`).
    pub fn set_dock_roster_mode(&mut self, mode: DockRosterMode) -> bool {
        let Some(dock) = self.dock.as_mut().filter(|d| d.roster_mode != mode) else {
            return false;
        };
        let was_enabled = dock.roster_enabled();
        dock.roster_mode = mode;
        dock.roster_collapse_due_us = None;
        dock.roster_expanded = mode == DockRosterMode::Expanded;
        if mode == DockRosterMode::Off || !was_enabled {
            dock.pointer = None;
        }
        if mode == DockRosterMode::Off {
            self.overlay.dock_hovered_row = None;
        }
        self.sync_dock_roster();
        if mode == DockRosterMode::Collapsed
            && self.any_folded_roster_row_amber()
            && let Some(dock) = &mut self.dock
        {
            dock.roster_expanded = true;
        }
        self.version += 1;
        true
    }

    pub fn dock_roster_mode(&self) -> Option<DockRosterMode> {
        self.dock.as_ref().map(|dock| dock.roster_mode)
    }

    /// Enable (`Expanded`) or disable (`Off`) caption-only roster rows.
    pub fn set_dock_roster_enabled(&mut self, enabled: bool) -> bool {
        self.set_dock_roster_mode(if enabled {
            DockRosterMode::Expanded
        } else {
            DockRosterMode::Off
        })
    }

    pub fn dock_roster_enabled(&self) -> bool {
        self.dock.as_ref().is_some_and(DockState::roster_enabled)
    }

    /// Enable or disable per-session hue swatches (`color.session.1..8`).
    pub fn set_dock_session_hue(&mut self, enabled: bool) -> bool {
        let Some(dock) = self.dock.as_mut().filter(|d| d.session_hue != enabled) else {
            return false;
        };
        dock.session_hue = enabled;
        self.version += 1;
        true
    }

    pub fn dock_session_hue(&self) -> bool {
        self.dock.as_ref().is_some_and(|dock| dock.session_hue)
    }

    /// Owner pressed the collapsed roster summary line (R10.10 S4).
    /// Expands the roster section; it will collapse again by the settle rule.
    pub fn expand_dock_roster(&mut self) -> bool {
        let Some(dock) = self.dock.as_mut().filter(|d| {
            d.roster_mode == DockRosterMode::Collapsed
                && !d.roster_rows.is_empty()
                && !d.roster_expanded
        }) else {
            return false;
        };
        dock.roster_expanded = true;
        dock.roster_collapse_due_us = None;
        self.version += 1;
        true
    }

    fn presence_expired(presence: DockScopePresence, now_mono_us: u64) -> bool {
        presence.state == DockReportedState::Done
            && now_mono_us >= presence.since_mono_us.saturating_add(ROSTER_DONE_EXPIRY_US)
    }

    fn active_scope_presence(&self, namespace: &str) -> Option<DockScopePresence> {
        let now_mono = self.now_monotonic_us();
        self.live_scopes
            .iter()
            .find(|s| s.namespace == namespace && s.parent_namespace.is_none())
            .and_then(|s| s.presence)
            .filter(|p| !Self::presence_expired(*p, now_mono))
    }

    fn resolve_row_mark(waiting: bool, reported: Option<DockScopePresence>) -> Option<DockRowMark> {
        if waiting {
            return Some(DockRowMark::Waiting);
        }
        reported.map(|p| match p.state {
            DockReportedState::Working => DockRowMark::Working,
            DockReportedState::Blocked(reason) => DockRowMark::Blocked(reason),
            DockReportedState::Done => DockRowMark::Done,
        })
    }

    /// Plan counts survive changes of mark, including the expiry of a done check.
    pub fn set_scope_progress(&mut self, namespace: &str, progress: Option<[u16; 2]>) -> bool {
        let Some(scope) = self
            .live_scopes
            .iter_mut()
            .find(|s| s.namespace == namespace && s.parent_namespace.is_none())
            .filter(|s| s.progress != progress)
        else {
            return false;
        };
        scope.progress = progress;
        if !self.dock_roster_enabled() {
            return false;
        }
        self.version += 1;
        true
    }

    /// Record a hook-fed reported session state (`working | blocked | done`) on
    /// a primary live scope (R10.11). Storing the same active
    /// state again is a no-op and does not bump `scene.version`.
    pub fn set_scope_presence(
        &mut self,
        namespace: &str,
        state: DockReportedState,
        since_wall_ms: u64,
    ) -> bool {
        let now_mono = self.now_monotonic_us();
        let Some(scope) = self
            .live_scopes
            .iter_mut()
            .find(|s| s.namespace == namespace && s.parent_namespace.is_none())
        else {
            return false;
        };
        if scope
            .presence
            .is_some_and(|p| p.state == state && !Self::presence_expired(p, now_mono))
        {
            return false;
        }
        scope.presence = Some(DockScopePresence {
            state,
            since_wall_ms,
            since_mono_us: now_mono,
        });
        if matches!(state, DockReportedState::Blocked(_))
            && let Some(dock) = self.dock.as_mut()
            && dock.roster_mode == DockRosterMode::Collapsed
            && dock.roster_rows.iter().any(|r| r.namespace == namespace)
        {
            dock.roster_expanded = true;
            dock.roster_collapse_due_us = None;
        }
        if !self.dock_roster_enabled() {
            return false;
        }
        self.version += 1;
        true
    }

    /// Clear any reported `done` mark whose 10-minute lifetime has elapsed
    /// (R10.11 S2). Returns `true` when at least one mark cleared.
    pub fn expire_dock_roster_done(&mut self) -> bool {
        let now_mono = self.now_monotonic_us();
        let mut changed = false;
        for scope in &mut self.live_scopes {
            if scope
                .presence
                .is_some_and(|p| Self::presence_expired(p, now_mono))
            {
                scope.presence = None;
                changed = true;
            }
        }
        if changed {
            self.version += 1;
        }
        changed
    }

    /// Earliest scheduled monotonic deadline for expiring a live `done` mark.
    pub fn next_dock_roster_done_due_us(&self) -> Option<u64> {
        if !self.dock_roster_enabled() {
            return None;
        }
        self.live_scopes
            .iter()
            .filter_map(|scope| {
                let presence = scope.presence?;
                (presence.state == DockReportedState::Done)
                    .then(|| presence.since_mono_us.saturating_add(ROSTER_DONE_EXPIRY_US))
            })
            .min()
    }

    fn any_folded_roster_row_amber(&self) -> bool {
        self.dock.as_ref().is_some_and(|dock| {
            dock.roster_rows.iter().any(|row| {
                self.scope_is_waiting(&row.namespace)
                    || matches!(
                        self.active_scope_presence(&row.namespace).map(|p| p.state),
                        Some(DockReportedState::Blocked(_))
                    )
            })
        })
    }

    /// Reconcile collapsed-mode auto-expand and 3 s settle timer (R10.10 S2–S4,
    /// R10.11 S1). Returns true when the visible expanded state changed.
    pub fn reconcile_dock_roster_collapse(&mut self, windowed: bool) -> bool {
        let Some(dock) = self.dock.as_ref() else {
            return false;
        };
        if dock.roster_mode != DockRosterMode::Collapsed || dock.roster_rows.is_empty() {
            let expanded = dock.roster_mode == DockRosterMode::Expanded;
            let dock = self.dock.as_mut().expect("checked");
            dock.roster_expanded = expanded;
            dock.roster_collapse_due_us = None;
            return false;
        }
        let any_amber = self.any_folded_roster_row_amber();
        let now = self.now_monotonic_us();
        let dock = self.dock.as_mut().expect("checked");
        if any_amber {
            dock.roster_collapse_due_us = None;
            if !dock.roster_expanded {
                dock.roster_expanded = true;
                self.version += 1;
                return true;
            }
            return false;
        }
        if !dock.roster_expanded {
            dock.roster_collapse_due_us = None;
            return false;
        }
        if self.overlay.dock_reply.is_some() || (windowed && dock.pointer_inside()) {
            dock.roster_collapse_due_us = None;
            return false;
        }
        match dock.roster_collapse_due_us {
            Some(due) if now >= due => {
                dock.roster_expanded = false;
                dock.roster_collapse_due_us = None;
                if let Some(hovered) = &self.overlay.dock_hovered_row
                    && dock.roster_rows.iter().any(|r| &r.namespace == hovered)
                {
                    self.overlay.dock_hovered_row = None;
                }
                self.version += 1;
                true
            }
            Some(_) => false,
            None => {
                dock.roster_collapse_due_us = Some(now.saturating_add(ROSTER_COLLAPSE_SETTLE_US));
                false
            }
        }
    }

    /// Next scheduled monotonic deadline for collapsing the roster section.
    pub fn next_dock_roster_collapse_due_us(&self) -> Option<u64> {
        let dock = self.dock.as_ref()?;
        (dock.roster_mode == DockRosterMode::Collapsed
            && dock.roster_expanded
            && !dock.roster_rows.is_empty())
        .then_some(dock.roster_collapse_due_us)?
    }

    /// True when the dock has at least one row (widget or roster) to display.
    pub fn dock_has_visible_rows(&self) -> bool {
        self.dock.as_ref().is_some_and(|dock| {
            !dock.rows.is_empty() || (dock.roster_enabled() && !dock.roster_rows.is_empty())
        })
    }

    pub(crate) fn sync_dock_roster(&mut self) -> bool {
        let desired: Vec<String> = if self.dock.as_ref().is_some_and(DockState::roster_enabled) {
            let widget_rows = &self.dock.as_ref().expect("checked").rows;
            let mut primaries: Vec<&LiveScope> = self
                .live_scopes
                .iter()
                .filter(|scope| {
                    scope.parent_namespace.is_none()
                        && !widget_rows
                            .iter()
                            .any(|row| row.namespace == scope.namespace)
                })
                .collect();
            primaries.sort_by_key(|scope| scope.arrival_order);
            primaries.into_iter().map(|s| s.namespace.clone()).collect()
        } else {
            Vec::new()
        };
        self.dock
            .as_mut()
            .is_some_and(|dock| dock.sync_roster(&desired))
    }

    fn scope_family_matches(&self, primary_ns: &str, candidate_ns: &str) -> bool {
        candidate_ns == primary_ns
            || self.live_scopes.iter().any(|s| {
                s.namespace == candidate_ns && s.parent_namespace.as_deref() == Some(primary_ns)
            })
    }

    /// True when `namespace` (or a linked sibling) holds a live unanswered
    /// question card, reusing move 5's trim predicate.
    pub fn scope_is_waiting(&self, namespace: &str) -> bool {
        self.zone_registry
            .active_publishes
            .values()
            .flatten()
            .any(|record| {
                self.scope_family_matches(namespace, &record.publisher_namespace)
                    && self.is_unanswered_question(record)
            })
    }

    fn portal_tile_owner(&self, tile_id: SceneId) -> Option<&str> {
        if let Some(owner) = self.overlay.tile_portal_owners.get(&tile_id) {
            return Some(owner.as_str());
        }
        if let Some(owner) = self
            .overlay
            .portal_surfaces
            .get(&tile_id)
            .and_then(|surface| {
                surface
                    .identity
                    .session_id
                    .strip_prefix("text-stream://portal/")
            })
            .and_then(|rest| rest.split_once('/'))
            .map(|(owner, _)| owner)
        {
            return Some(owner);
        }
        self.tiles
            .get(&tile_id)
            .and_then(|tile| self.leases.get(&tile.lease_id))
            .map(|lease| lease.namespace.as_str())
    }

    /// Total unread portal lines across portals owned by `namespace` (or its
    /// linked sibling).
    pub fn scope_unread_count(&self, namespace: &str) -> usize {
        self.overlay
            .tile_unread_counts
            .iter()
            .filter(|(tile_id, count)| {
                **count > 0
                    && self.overlay.portal_surfaces.contains_key(tile_id)
                    && self
                        .portal_tile_owner(**tile_id)
                        .is_some_and(|owner| self.scope_family_matches(namespace, owner))
            })
            .map(|(_, count)| *count)
            .sum()
    }

    fn row_controls(
        p: &DockProjection,
        cap: Rect,
        right_edge: f32,
        can_reply: bool,
    ) -> (Rect, Option<Rect>, Rect) {
        let (l, gap) = (&p.layout, p.layout.gap());
        let size = l.close_button_size(p.pixels_per_dp).min(cap.height);
        let (right, cy, cap_r) = (
            l.display.x + l.display.width,
            cap.y + (cap.height - size) * 0.5,
            cap.x + cap.width,
        );
        let reply = can_reply.then(|| {
            let w = l.reply_button_width(p.pixels_per_dp);
            let x = (right_edge + gap).min((right - size - gap * 0.5 - w).max(cap_r));
            Rect::new(x, cy, w.min((right - x).max(0.0)), size)
        });
        let cx = reply
            .map_or(right_edge + gap, |r| r.x + r.width + gap * 0.5)
            .min(right - size)
            .max(cap_r);
        let close = Rect::new(cx, cy, size, size);
        let band = Rect::new(cap.x, cap.y, (cx + size - cap.x).max(cap.width), cap.height);
        (band, reply, close)
    }

    /// Build the current two-section roster view over live scopes, widget rows,
    /// waiting questions and portal unread counts. Returns `None` when roster is off.
    pub fn dock_roster_view(&self) -> Option<DockRosterView> {
        let dock = self.dock.as_ref()?;
        if !dock.roster_enabled() {
            return None;
        }
        let projection = dock.projection.as_ref();
        let now_mono = self.now_monotonic_us();
        let live_by_ns: HashMap<_, _> = self
            .live_scopes
            .iter()
            .map(|s| (s.namespace.as_str(), s))
            .collect();
        let parent_of = |ns: &str| {
            live_by_ns
                .get(ns)
                .and_then(|s| s.parent_namespace.as_deref())
        };
        let mut waiting_set: HashSet<&str> = HashSet::new();
        if !self.zone_registry.active_publishes.is_empty() {
            let (now_wall, reply_hold, away, choices) = (
                self.now_wall_us(),
                self.overlay.notification_reply_holding_expiry(),
                self.owner_away(),
                &self.overlay.notification_choices,
            );
            for r in self.zone_registry.active_publishes.values().flatten() {
                if crate::graph::notification_wait::is_unanswered_question(
                    r, choices, now_wall, reply_hold, away,
                ) {
                    let ns = r.publisher_namespace.as_str();
                    waiting_set.insert(ns);
                    waiting_set.extend(parent_of(ns));
                }
            }
        }
        let mut unread_by_ns: HashMap<&str, usize> = HashMap::new();
        for (&tile_id, &count) in &self.overlay.tile_unread_counts {
            if count > 0
                && self.overlay.portal_surfaces.contains_key(&tile_id)
                && let Some(owner) = self.portal_tile_owner(tile_id)
            {
                *unread_by_ns.entry(owner).or_insert(0) += count;
                if let Some(p) = parent_of(owner).filter(|&p| p != owner) {
                    *unread_by_ns.entry(p).or_insert(0) += count;
                }
            }
        }
        let active_presence = |ns: &str| {
            live_by_ns
                .get(ns)
                .filter(|s| s.parent_namespace.is_none())
                .and_then(|s| s.presence)
                .filter(|p| !Self::presence_expired(*p, now_mono))
        };
        let make_row =
            |ns: &str, section, waiting, rects: Option<(Rect, Rect, Option<Rect>, Rect)>| {
                let live = live_by_ns.get(ns).copied();
                let reported = active_presence(ns);
                DockRosterRowView {
                    agent: crate::scope::owner_agent(ns).to_owned(),
                    session: self.dock_caption(ns).map(str::to_owned),
                    section,
                    waiting,
                    mark: Self::resolve_row_mark(waiting, reported),
                    reported,
                    progress: live.and_then(|s| s.progress),
                    unread: unread_by_ns.get(ns).copied().unwrap_or(0),
                    drawn: rects.is_some(),
                    caption_rect: rects.map(|r| r.0),
                    row_rect: rects.map(|r| r.1),
                    reply_rect: rects.and_then(|r| r.2),
                    close_rect: rects.map(|r| r.3),
                    hue_index: live.filter(|_| dock.session_hue).and_then(|s| s.hue_index),
                    last_call_ms: live.map(|s| Arc::clone(&s.last_call_ms)),
                    namespace: ns.to_owned(),
                }
            };
        let mut rows = Vec::with_capacity(dock.rows.len() + dock.roster_rows.len());
        for (index, row) in dock.rows.iter().enumerate() {
            if !row.namespace.contains(crate::scope::SCOPE_SEPARATOR) {
                continue;
            }
            let rects = projection
                .zip(self.dock_caption_rect(index))
                .map(|(proj, caption)| {
                    let right = row
                        .widgets
                        .iter()
                        .filter_map(|w| {
                            Some(w.x? as f32 + proj.widget_width(&w.widget_type)? as f32)
                        })
                        .fold(caption.x + caption.width, f32::max);
                    let ok = self.dock_reply_target(&row.namespace).is_ok();
                    let (band, reply, close) = Self::row_controls(proj, caption, right, ok);
                    (caption, band, reply, close)
                });
            let w = waiting_set.contains(row.namespace.as_str());
            rows.push(make_row(&row.namespace, DockRowSection::Widget, w, rects));
        }

        let n = dock.roster_rows.len();
        let (roster_top, roster_slots) = projection.map_or((0.0, 0), |proj| {
            let units = dock
                .drawn_widget_height_units()
                .max(dock.roster_top_hold.unwrap_or(0.0));
            (
                proj.layout.roster_top(units),
                proj.layout.roster_capacity_below(units),
            )
        });
        let expanded = dock.roster_mode == DockRosterMode::Expanded
            || (dock.roster_mode == DockRosterMode::Collapsed
                && (dock.roster_expanded
                    || dock.roster_rows.iter().any(|r| {
                        waiting_set.contains(r.namespace.as_str())
                            || matches!(
                                active_presence(&r.namespace).map(|p| p.state),
                                Some(DockReportedState::Blocked(_))
                            )
                    })));
        if !expanded {
            let mut unread_rows = 0usize;
            for slot_row in &dock.roster_rows {
                let row = make_row(&slot_row.namespace, DockRowSection::Roster, false, None);
                unread_rows += usize::from(row.unread > 0);
                rows.push(row);
            }
            let summary = projection.filter(|_| n > 0 && roster_slots > 0).map(|p| {
                let mut text = format!("{n} session{}", if n == 1 { "" } else { "s" });
                if unread_rows > 0 {
                    let _ = write!(text, " · {unread_rows} unread");
                }
                let rect = p
                    .layout
                    .roster_summary_at_scaled(roster_top, 0, p.pixels_per_dp);
                DockRosterSummary {
                    text,
                    rect,
                    expandable: true,
                }
            });
            return Some(DockRosterView {
                expanded: false,
                rows,
                summary,
            });
        }

        let overflowing = n > roster_slots && roster_slots > 0;
        let drawn_limit = roster_slots - usize::from(overflowing);
        let (mut undrawn_waiting, mut undrawn_count) = (0usize, 0usize);
        for (index, slot) in dock.roster_rows.iter().enumerate() {
            let waiting = waiting_set.contains(slot.namespace.as_str());
            let rects = projection
                .filter(|p| index < drawn_limit && (p.target.is_none() || slot.slot < drawn_limit))
                .map(|p| {
                    let cap = p.layout.roster_caption_at(roster_top, slot.position);
                    let ok = self.dock_reply_target(&slot.namespace).is_ok();
                    let (band, reply, close) = Self::row_controls(p, cap, cap.x + cap.width, ok);
                    (cap, band, reply, close)
                });
            if rects.is_none() {
                undrawn_count += 1;
                undrawn_waiting += usize::from(waiting);
            }
            rows.push(make_row(
                &slot.namespace,
                DockRowSection::Roster,
                waiting,
                rects,
            ));
        }
        let summary = projection
            .filter(|_| overflowing && undrawn_count > 0)
            .map(|p| {
                let rect =
                    p.layout
                        .roster_summary_at_scaled(roster_top, drawn_limit, p.pixels_per_dp);
                DockRosterSummary {
                    text: format!("+{undrawn_count} sessions · {undrawn_waiting} waiting"),
                    rect,
                    expandable: false,
                }
            });
        Some(DockRosterView {
            expanded: true,
            rows,
            summary,
        })
    }

    /// The configured cap for the next publish, even while there is no display.
    pub fn dock_auto_clear_ms(&self) -> Option<NonZeroU64> {
        self.dock.as_ref().map(|dock| dock.auto_clear_ms)
    }

    /// Change the next publish's cap without retiming existing publications.
    pub fn set_dock_auto_clear_ms(&mut self, cap: NonZeroU64) -> bool {
        let Some(dock) = &mut self.dock else {
            return false;
        };
        dock.auto_clear_ms = cap;
        true
    }

    /// Installed dock types in the owner's configured order, even without a display.
    pub fn dock_types(&self) -> impl Iterator<Item = (&str, &WidgetDefinition)> + '_ {
        let accepts = self
            .dock
            .as_ref()
            .map_or(&[][..], |dock| dock.accepts.as_slice());
        accepts.iter().enumerate().filter_map(move |(index, name)| {
            if accepts[..index].contains(name) {
                return None;
            }
            self.widget_registry
                .get_definition(name)
                .map(|def| (name.as_str(), def))
        })
    }

    /// Resolve a configured dock type against its installed bundle definition.
    pub fn dock_definition(&self, widget_type: &str) -> Option<&WidgetDefinition> {
        let dock = self.dock.as_ref()?;
        if !dock.accepts.iter().any(|name| name == widget_type) {
            return None;
        }
        self.widget_registry.get_definition(widget_type)
    }

    pub fn dock_projection(&self) -> Option<&DockProjection> {
        self.dock.as_ref()?.projection.as_ref()
    }

    pub fn dock_rows(&self) -> &[DockRow] {
        self.dock.as_ref().map_or(&[], |dock| dock.rows.as_slice())
    }

    pub fn dock_instance(&self, namespace: &str, widget_type: &str) -> Option<&WidgetInstance> {
        let name = self.dock_instance_name(namespace, widget_type)?;
        self.widget_registry.instances.get(name)
    }

    fn dock_instance_name(&self, namespace: &str, widget_type: &str) -> Option<&str> {
        self.dock_rows()
            .iter()
            .find(|row| row.namespace == namespace)?
            .widgets
            .iter()
            .find(|widget| widget.widget_type == widget_type)
            .map(|widget| widget.instance_name.as_str())
    }

    pub fn is_dock_widget(&self, instance_name: &str) -> bool {
        self.dock_rows()
            .iter()
            .flat_map(|row| &row.widgets)
            .any(|widget| widget.instance_name == instance_name)
    }

    pub fn dock_widget_slot(&self, instance_name: &str) -> DockWidgetSlot {
        use DockWidgetSlot::{Hidden, Placed, Registry};

        let Some((index, row, widget_index)) =
            self.dock_rows()
                .iter()
                .enumerate()
                .find_map(|(index, row)| {
                    row.widgets
                        .iter()
                        .position(|widget| widget.instance_name == instance_name)
                        .map(|widget_index| (index, row, widget_index))
                })
        else {
            return Registry;
        };
        let Some(projection) = self.dock_projection() else {
            return Hidden;
        };
        if !Self::dock_row_fits(projection, index, row) {
            return Hidden;
        }
        if projection.target.is_none() {
            return Registry;
        }
        let widget = &row.widgets[widget_index];
        let Some(x) = widget.x else {
            return Hidden;
        };
        let Some(width) = projection.widget_width(&widget.widget_type) else {
            return Hidden;
        };
        let caption = projection.layout.caption_at(row.position);
        Placed(Rect::new(x as f32, caption.y, width as f32, caption.height))
    }

    fn dock_row_fits(projection: &DockProjection, index: usize, row: &DockRow) -> bool {
        index < projection.layout.capacity
            && (projection.target.is_none() || row.slot < projection.layout.physical_capacity)
    }

    pub fn dock_caption_rect(&self, index: usize) -> Option<Rect> {
        let projection = self.dock_projection()?;
        let row = self.dock_rows().get(index)?;
        Self::dock_row_fits(projection, index, row)
            .then(|| projection.layout.caption_at(row.position))
    }

    /// The compositor certifies the exact display used by dock drawing.
    /// This column is passive and is never added to the hit/capture regions.
    pub fn certify_dock_passive_column(&mut self, target: &str, display: Rect) {
        if !self.widgets_shown() {
            return;
        }
        let Some(dock) = &mut self.dock else { return };
        let Some(projection) = &dock.projection else {
            return;
        };
        let has_rows =
            !dock.rows.is_empty() || (dock.roster_enabled() && !dock.roster_rows.is_empty());
        let has_room = projection.layout.capacity > 0
            || (dock.roster_enabled() && projection.layout.roster_capacity_below(0.0) > 0);
        if dock.pointer.is_none()
            && has_rows
            && projection.target.as_deref() == Some(target)
            && projection.layout.display == display
            && has_room
        {
            let column = if dock.roster_enabled() {
                projection
                    .layout
                    .roster_passive_column(projection.pixels_per_dp)
            } else {
                projection.layout.column
            };
            dock.pointer = Some(DockPassiveColumn {
                target: target.into(),
                display,
                column,
                contact: Arc::default(),
            });
        }
    }

    pub fn dock_passive_column(&self) -> Option<&DockPassiveColumn> {
        self.dock.as_ref()?.pointer.as_ref()
    }

    pub(crate) fn revoke_dock_passive_column(&mut self) {
        if let Some(dock) = &mut self.dock {
            dock.pointer = None;
            dock.motion = None;
        }
    }

    /// Advance the shared draw pose once, before the frame gate. A windowed
    /// surface without a current observation holds the last committed pose.
    pub fn advance_dock_compaction(
        &mut self,
        windowed: bool,
        duration_us: u64,
        ease: fn(f32) -> f32,
    ) -> bool {
        if !self.widgets_shown() || !self.dock.as_ref().is_some_and(|dock| dock.needs_compaction) {
            return false;
        }
        let now = self.now_monotonic_us();
        let dock = self.dock.as_mut().expect("dock compaction pending");
        let (outside, hold_edge) = if windowed {
            dock.pointer
                .as_ref()
                .map_or((false, 0), DockPassiveColumn::sample)
        } else {
            (true, 0)
        };
        if !outside {
            dock.motion = None;
            return false;
        }
        if dock
            .motion
            .is_some_and(|motion| motion.hold_edge != hold_edge)
        {
            dock.motion = None;
        }
        if dock.motion.is_none() && !dock.has_gap() {
            dock.needs_compaction = false;
            return false;
        }
        let motion = dock.motion.get_or_insert(DockMotion {
            started_us: now,
            duration_us,
            ease,
            progress: 0.0,
            hold_edge,
        });
        let elapsed = now.saturating_sub(motion.started_us);
        let terminal = elapsed >= motion.duration_us || duration_us == 0;
        let fraction = if terminal {
            1.0
        } else if motion.progress >= 1.0 {
            // An eased f32 can round to one before the clock reaches the end.
            // Preserve the terminal geometry acknowledgement on a later turn.
            0.0
        } else {
            let progress = (motion.ease)(elapsed as f32 / motion.duration_us as f32);
            let fraction = (progress - motion.progress) / (1.0 - motion.progress);
            motion.progress = progress;
            fraction
        };
        let changed = dock.compact(fraction, terminal);
        if terminal {
            dock.motion = None;
            dock.needs_compaction = false;
        }
        if changed || terminal {
            self.bump_geometry_epoch();
        }
        !terminal
    }

    /// A configured widget always uses its default artwork, even when its
    /// type has a loaded dock alternate.
    pub fn widget_dock_presentation(
        &self,
        instance: &WidgetInstance,
    ) -> Option<&Arc<DockPresentation>> {
        if !self.is_dock_widget(&instance.instance_name) {
            return None;
        }
        self.widget_registry
            .dock_presentation(&instance.widget_type_name)
    }

    fn plan_dock_publish(
        &self,
        widget_type: &str,
        params: &HashMap<String, WidgetParameterValue>,
        namespace: &str,
        admitted: Option<DockAdmission>,
    ) -> Result<DockPublishPlan, DockPublishError> {
        let not_found = || ValidationError::WidgetNotFound {
            name: widget_type.into(),
        };
        let dock = self.dock.as_ref().ok_or_else(not_found)?;
        let definition = self.dock_definition(widget_type).ok_or_else(not_found)?;
        let params = Self::validate_widget_params_for_definition(widget_type, definition, params)?;
        let row = match (
            admitted,
            dock.rows.iter().position(|row| row.namespace == namespace),
        ) {
            (Some(DockAdmission(row)), existing) => {
                debug_assert_eq!(
                    match row {
                        DockRowAdmission::Existing(index) => Some(index),
                        DockRowAdmission::New(_) => None,
                    },
                    existing,
                    "admission reused outside the scene lock it was validated under"
                );
                row
            }
            (None, Some(index)) => DockRowAdmission::Existing(index),
            (None, None) => {
                DockRowAdmission::New(dock.next_row_slot().ok_or(DockPublishError::Full)?)
            }
        };
        Ok(DockPublishPlan {
            params,
            row,
            auto_clear_ms: dock.auto_clear_ms.get(),
        })
    }

    /// Validate dock content and capacity without creating a row or touching a lease.
    /// The caller must still authenticate the scope and supply a valid lease on publish.
    pub fn validate_dock_publish(
        &self,
        widget_type: &str,
        params: &HashMap<String, WidgetParameterValue>,
        namespace: &str,
    ) -> Result<DockAdmission, DockPublishError> {
        self.check_widget_publish_safe_mode(namespace)?;
        self.plan_dock_publish(widget_type, params, namespace, None)
            .map(|plan| DockAdmission(plan.row))
    }

    /// Publish immediately for a live, authenticated scope supplied by the caller.
    /// A zero requested lifetime uses the owner's finite cap.
    pub fn publish_to_dock(
        &mut self,
        widget_type: &str,
        params: HashMap<String, WidgetParameterValue>,
        namespace: &str,
        lease_id: Option<SceneId>,
        transition_ms: u32,
        ttl_ms: u64,
    ) -> Result<SceneId, DockPublishError> {
        self.publish_admitted_to_dock(
            None,
            widget_type,
            params,
            namespace,
            lease_id,
            transition_ms,
            ttl_ms,
        )
    }

    /// Publish to the row [`Self::validate_dock_publish`] admitted, with the
    /// scene lock held since validation, so the two calls cannot disagree.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_admitted_to_dock(
        &mut self,
        admitted: Option<DockAdmission>,
        widget_type: &str,
        params: HashMap<String, WidgetParameterValue>,
        namespace: &str,
        lease_id: Option<SceneId>,
        transition_ms: u32,
        ttl_ms: u64,
    ) -> Result<SceneId, DockPublishError> {
        self.check_widget_publish_safe_mode(namespace)?;
        if let Some(lease_id) = lease_id {
            self.check_zone_publish_lease(namespace, lease_id)?;
        }
        let DockPublishPlan {
            params,
            row,
            auto_clear_ms,
        } = self.plan_dock_publish(widget_type, &params, namespace, admitted)?;
        let existing_name = self
            .dock_instance_name(namespace, widget_type)
            .map(str::to_owned);
        let now = self.now_wall_us();
        let reg = &mut self.widget_registry;
        let definition = &reg.definitions[widget_type];
        let (instance_name, new_widget) = if let Some(name) = existing_name {
            (name, None)
        } else {
            let (id, name) = loop {
                let id = SceneId::new();
                let name = format!("dock:{id}");
                if !reg.instances.contains_key(&name) {
                    break (id, name);
                }
            };
            reg.instances.insert(
                name.clone(),
                WidgetInstance {
                    id,
                    widget_type_name: widget_type.into(),
                    tab_id: SceneId::null(),
                    geometry_override: None,
                    contention_override: Some(ContentionPolicy::LatestWins),
                    instance_name: name.clone(),
                    current_params: definition
                        .parameter_schema
                        .iter()
                        .map(|p| (p.name.clone(), p.default_value.clone()))
                        .collect(),
                    auto_clear_ms: None,
                },
            );
            let w = DockWidget {
                widget_type: widget_type.into(),
                instance_name: name.clone(),
                x: None,
            };
            (name, Some(w))
        };
        let instance = reg.instances.get_mut(&instance_name).expect("registered");
        // A lease handoff starts a new publication. Preserve widget identity
        // and local state but do not carry ordinary values from the old lease.
        if reg
            .active_publishes
            .get(&instance_name)
            .and_then(|records| records.first())
            .is_some_and(|record| record.lease_id != lease_id)
        {
            for declaration in &definition.parameter_schema {
                if declaration.audience == WidgetParamAudience::Model {
                    instance
                        .current_params
                        .insert(declaration.name.clone(), declaration.default_value.clone());
                }
            }
        }
        instance.auto_clear_ms = Some(auto_clear_ms);
        let id = instance.id;
        let record = WidgetPublishRecord {
            ttl_paused_us: 0,
            widget_name: instance_name,
            publisher_namespace: namespace.into(),
            params,
            published_at_wall_us: now,
            merge_key: None,
            expires_at_wall_us: (ttl_ms != 0)
                .then(|| now.saturating_add(ttl_ms.saturating_mul(1_000))),
            transition_ms,
            lease_id,
            publication_origin: None,
        };
        Self::commit_widget_record(instance, definition, &mut reg.active_publishes, record)?;
        self.prune_origin_orphans();
        self.version += 1;
        if let Some(widget) = new_widget {
            let compacted = self
                .dock
                .as_mut()
                .expect("configured dock")
                .append(row, namespace, widget);
            self.sync_dock_roster();
            if compacted {
                self.bump_geometry_epoch();
            }
        }
        Ok(id)
    }

    /// Retime only this scope's publication, within the cap captured on publish.
    pub fn hold_dock_widget(&mut self, namespace: &str, widget_type: &str, ttl_ms: u64) -> bool {
        let Some(name) = self
            .dock_instance_name(namespace, widget_type)
            .map(str::to_owned)
        else {
            return false;
        };
        let expiry = (ttl_ms != 0).then(|| {
            self.now_wall_us()
                .saturating_add(ttl_ms.saturating_mul(1_000))
        });
        self.hold_widget_publications_inner(&name, namespace, expiry)
    }

    /// Clear only this scope's instance. Releasing its last instance frees the row.
    pub fn clear_dock_widget(&mut self, namespace: &str, widget_type: &str) {
        if let Some(name) = self
            .dock_instance_name(namespace, widget_type)
            .map(str::to_owned)
        {
            self.clear_widget_for_publisher_inner(&name, namespace);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(display_scale: f32) -> DockMetrics {
        DockMetrics {
            row_height: 52.0 * display_scale,
            caption_width: 96.0 * display_scale,
            gap: 8.0 * display_scale,
        }
    }

    #[test]
    fn dock_layout_capacity_follows_usable_height_and_configured_limit() {
        for (width, height, scale, max_rows, rows) in [
            (3840.0, 2160.0, 1.5, 32, 17),
            (3840.0, 2160.0, 1.5, 16, 16),
            (1920.0, 1080.0, 1.0, 32, 13),
        ] {
            let layout = DockLayout::new(
                Rect::new(0.0, 0.0, width, height),
                max_rows,
                metrics(scale),
                [360.0 / 52.0, 160.0 / 52.0],
            );
            assert_eq!(layout.capacity, rows);
            let last = layout.caption(rows - 1);
            assert!(last.is_within(&layout.column));
            if rows < max_rows {
                assert!(!layout.caption(rows).is_within(&layout.column));
            }
        }
    }

    #[test]
    fn dock_layout_uses_monitor_origin_and_scales_wide_rows_uniformly() {
        let monitor = Rect::new(-960.0, 100.0, 960.0, 600.0);
        let layout = DockLayout::new(monitor, 32, metrics(1.0), [7.0, 4.0]);
        assert_eq!((layout.column.x, layout.column.y), (-912.0, 172.0));
        assert!((layout.column.width - 336.0).abs() < 0.01);
        assert!(layout.scale < 1.0);
        let progress = layout.widget(0, [], 7.0);
        let countdown = layout.widget(0, [7.0], 4.0);
        let next = layout.widget(1, [], 7.0);
        assert_eq!(progress.height, countdown.height);
        assert_eq!(progress.height, 52.0 * layout.scale);
        assert_eq!(progress.width / progress.height, 7.0);
        assert!(countdown.x > progress.x + progress.width);
        assert!(next.y > progress.y + progress.height);
        assert_eq!(next.x, progress.x);

        let extreme_aspect = f64::from(f32::MAX) / f64::from(f32::MIN_POSITIVE);
        let too_thin = DockLayout::new(monitor, 32, metrics(1.0), [extreme_aspect]);
        assert!(too_thin.column.width.is_finite());
        assert_eq!(too_thin.capacity, 0, "no representable row height");
    }
}
