//! The compositor — renders the scene graph to a surface.
//!
//! For the vertical slice, this renders tiles as colored rectangles
//! with hit-region highlighting for local feedback.
//!
//! The frame pipeline is **surface-agnostic**: it renders through the
//! `CompositorSurface` trait, which is implemented by both `HeadlessSurface`
//! (offscreen) and `WindowSurface` (display-connected).  No conditional
//! compilation exists in the render path — only the surface implementation
//! differs between modes.
//!
//! "No conditional compilation for the render path."

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use crate::markdown::MarkdownScope;
use crate::pipeline::{
    ROUNDED_RECT_OVERLAY_SHADER, ROUNDED_RECT_SHADER, RectVertex, RoundedRectDrawCmd,
    RoundedRectVertex, create_texture_rect_bind_group_layout, create_texture_rect_pipeline,
    rect_vertices,
};
use crate::surface::{CompositorSurface, HeadlessSurface, SurfaceRecoveryOutcome, WindowSurface};
use crate::text::{TextItem, TextRasterizer};
use crate::widget::WidgetRenderer;
use tze_hud_scene::DegradationLevel;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::*;
use tze_hud_telemetry::FrameTelemetry;

/// Runtime-selected render policy for one frame.
///
/// The compositor never derives or advances degradation state independently.
#[derive(Clone, Debug, PartialEq)]
pub struct CompositorDegradationPolicy {
    pub level: DegradationLevel,
    pub texture_quality_threshold_px: u32,
    pub texture_scale_factor: f32,
}

impl Default for CompositorDegradationPolicy {
    fn default() -> Self {
        Self {
            level: DegradationLevel::Nominal,
            texture_quality_threshold_px: 512,
            texture_scale_factor: 0.5,
        }
    }
}

pub(crate) mod animation;
pub(crate) mod capture;
mod control_panel;
pub(crate) mod draw_cmds;
pub(crate) mod easing;
pub(crate) mod encode_pass;
pub(crate) mod focus_ring;
pub mod frame;
pub mod hit_regions;
pub(crate) mod icon;
pub(crate) mod image_cache;
mod notification_layout;
mod notification_reply;
mod notification_reveal;
mod notification_style;
mod notification_text;
pub(crate) mod portal_reading;
mod safe_mode_overlay;
mod status_bar;
mod subtitle;
mod system_card;
pub(crate) mod text;
mod text_fit;
pub(crate) mod tile_render;
pub(crate) mod token_colors;
pub(crate) mod widget_geometry;
pub(crate) mod widgets;
pub use widgets::{
    DockCaptionHover, DockHoverCard, DockHoverFrame, DockRuntimeHoverTarget, DockTooltipHandle,
    DockTooltipRequest, DockTooltipTarget, PresentedDockHover,
};
#[cfg(any(test, feature = "dev-mode"))]
mod work_observation;
pub(crate) mod zone_render;

// Re-export submodule items into this module's namespace so all existing code
// in mod.rs can reference them without path changes (move-only, zero refactor).
use draw_cmds::*;
use icon::*;
// Re-export the externally consumed shared state; renderer-only helpers stay
// in private imports.
pub use control_panel::{
    ControlPanelGeometry, ControlPanelModel, PanelBadge, PanelBody, PanelCaret, PanelChip,
    PanelConnect, PanelControl, PanelFocus, PanelHit, PanelHitTarget, PanelItem, PanelNotice,
    PanelPart, PanelRect, PanelSection, PanelSpan, PanelTone, estimate_control_panel_geometry,
};
pub use focus_ring::{FocusRingOwner, FocusRingOwnerHandle};
pub use notification_reply::{
    NotificationReplyLayoutSnapshot, NotificationReplyVisualLayoutHandle,
};
pub use system_card::{
    SystemCardControl, SystemCardControlState, SystemCardGeometry, SystemCardKind, SystemCardModel,
    estimate_system_card_geometry,
};
pub use text_fit::TextFitMeasurer;

/// Shared single-slot handle carrying the tile whose resize-grip affordance the
/// pointer is currently over. The runtime's windowed hit-test writes
/// the focused portal's `SceneId` when the pointer is over its bottom-right
/// resize corner (or `None` otherwise); the compositor drains it and swaps that
/// tile's grip to `portal.window.resize_grip.hover_color`. Latest-wins — a plain
/// overwrite-and-read, mirroring [`FocusRingOwnerHandle`].
pub type ResizeGripHoverHandle = Arc<StdMutex<Option<SceneId>>>;

/// Shared single-slot handle carrying the tile the pointer is over, whose viewer
/// close button the compositor should show. Same latest-wins
/// overwrite-and-read contract as [`ResizeGripHoverHandle`].
pub type TileCloseHoverHandle = Arc<StdMutex<Option<SceneId>>>;

/// Local pointer target for the hover-only move pill, including passthrough zones.
pub type DragHandleHoverHandle = Arc<StdMutex<Option<SceneId>>>;
use image_cache::ImageTextureEntry;
use image_cache::apply_composer_slot;
pub use image_cache::{
    ComposerPreedit, ComposerVisualLayoutHandle, KeptComposerDraftsHandle, LocalComposerState,
    LocalComposerStateHandle,
};
use text::*;
use token_colors::*;

/// Stable, dependency-free identity for the adapter selected by wgpu.
///
/// Benchmark and validation crates use this instead of depending directly on
/// wgpu merely to prove which renderer executed a constrained lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompositorAdapterInfo {
    /// Adapter name reported by wgpu (for example, `llvmpipe`).
    pub name: String,
    /// Debug-stable wgpu backend name (for example, `Vulkan`).
    pub backend: String,
    /// Debug-stable wgpu device type (for example, `Cpu`).
    pub device_type: String,
    /// Adapter driver name reported by wgpu.
    pub driver: String,
    /// Adapter driver version/details reported by wgpu.
    pub driver_info: String,
    /// PCI vendor identifier reported by the adapter when available.
    pub vendor: u32,
    /// PCI device identifier reported by the adapter when available.
    pub device: u32,
}

impl From<wgpu::AdapterInfo> for CompositorAdapterInfo {
    fn from(info: wgpu::AdapterInfo) -> Self {
        Self {
            name: info.name,
            backend: format!("{:?}", info.backend),
            device_type: format!("{:?}", info.device_type),
            driver: info.driver,
            driver_info: info.driver_info,
            vendor: info.vendor,
            device: info.device,
        }
    }
}

/// Coarse runtime control result for one queued window-surface recovery.
///
/// Detailed trigger evidence remains compositor-private in
/// [`SurfaceRecoveryOutcome`]. The windowed runtime uses this narrow result to
/// decide whether to repaint after a successful recovery or initiate its
/// existing terminal GPU-loss shutdown path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowSurfaceRecoveryStatus {
    /// No acquire failure had queued a recovery transition.
    #[default]
    NoPending,
    /// The surface was configured and needs one repaint.
    Reconfigured,
    /// The surface cannot resume normal presentation.
    Terminal,
}

impl WindowSurfaceRecoveryStatus {
    /// Whether a real reconfigure completed and requires one repaint.
    pub const fn reconfigured_surface(self) -> bool {
        matches!(self, Self::Reconfigured)
    }

    /// Whether the surface failure is terminal for this compositor generation.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal)
    }
}

pub struct Compositor {
    pub(crate) resident_ledger: Option<tze_hud_resource::ResidentLedger>,
    pub device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    adapter_info: CompositorAdapterInfo,
    pipeline: wgpu::RenderPipeline,
    /// Pipeline with no blending — writes RGBA directly. Used to clear
    /// the framebuffer to transparent in overlay mode (LoadOp::Clear
    /// doesn't write alpha correctly on some GPUs).
    clear_pipeline: wgpu::RenderPipeline,
    /// Render pipeline for textured rectangles (static image rendering).
    texture_rect_pipeline: wgpu::RenderPipeline,
    /// Bind group layout for the texture rect pipeline (shared by all images).
    texture_rect_bind_group_layout: wgpu::BindGroupLayout,
    /// Shared linear-filtering sampler for all image textures (created once).
    image_sampler: wgpu::Sampler,
    /// SDF rounded-rectangle pipeline (fullscreen / straight-alpha mode).
    ///
    /// Used to render zone backdrops whose `RenderingPolicy` has
    /// `backdrop_radius` set.  Encoded in a separate pass after the main
    /// rect pass so rounded corners composite cleanly over the background.
    ///
    /// Uses `BlendState::ALPHA_BLENDING`; vertex colors are non-premultiplied.
    /// In overlay mode `rounded_rect_overlay_pipeline` is selected instead.
    rounded_rect_pipeline: wgpu::RenderPipeline,
    /// SDF rounded-rectangle pipeline for overlay / premultiplied-alpha mode.
    ///
    /// Identical geometry to `rounded_rect_pipeline` but uses
    /// `BlendState::PREMULTIPLIED_ALPHA_BLENDING` and
    /// `ROUNDED_RECT_OVERLAY_SHADER` (which scales all four channels by
    /// coverage).  Selected by `encode_rounded_rect_pass` when
    /// `self.overlay_mode` is true.
    rounded_rect_overlay_pipeline: wgpu::RenderPipeline,
    pub width: u32,
    pub height: u32,
    frame_number: u64,
    /// Clock used for the last frame's animation opacity and admin phase.
    last_animation_frame_at: Option<std::time::Instant>,
    /// Opt-in work counts for the most recent completed headless frame.
    #[cfg(any(test, feature = "dev-mode"))]
    work_observation: work_observation::WorkObservation,
    /// When true, the clear color uses alpha=0 for transparent overlay mode.
    pub overlay_mode: bool,
    /// When true, the chrome pass draws the safe-mode overlay (see
    /// [`Compositor::set_safe_mode_overlay`]).
    safe_mode_overlay: bool,
    /// Runtime system card / toast (see [`Compositor::set_system_card`]).
    system_card: Option<SystemCardModel>,
    system_card_layout: Option<((u32, u32), system_card::SystemCardLayout)>,
    /// Runtime control panel (see [`Compositor::set_control_panel`]).
    control_panel: Option<ControlPanelModel>,
    control_panel_display: Option<String>,
    /// Last panel layout, keyed by surface size; cleared on model or token
    /// change.
    control_panel_layout: Option<((u32, u32, u32), control_panel::ControlPanelLayout)>,
    /// Bumped on every panel re-layout so the runtime can skip unchanged
    /// geometry.
    control_panel_layout_generation: u64,
    /// The panel's notice while it is closed (see
    /// [`Compositor::set_closed_notice`]).
    closed_notice: Option<PanelNotice>,
    /// The owner's hidden classes as of the last built frame. Animations on
    /// hidden content keep their state but schedule no frames
    /// ([`Compositor::next_animation_deadline`]).
    drawn_owner_hidden: tze_hud_scene::graph::SurfaceClasses,
    /// When true, render all zone boundaries with colored tints even when
    /// zones have no active content. Set from `--debug-zones`,
    /// `TZE_HUD_DEBUG_ZONES=1` or `[runtime] debug_zones`, and live from the
    /// control panel.
    pub debug_zone_tints: bool,
    /// Current degradation level, set by the runtime before each frame.
    ///
    /// At [`DegradationLevel::Simplified`] or higher, widget transition
    /// interpolation is skipped and final parameter values are applied
    /// immediately to reduce re-rasterization under load.
    pub degradation_level: DegradationLevel,
    degradation_policy: CompositorDegradationPolicy,
    /// Optional text rasterizer (glyphon). Absent until `init_text_renderer`
    /// is called. When `None`, TextMarkdownNode and zone StreamText content
    /// renders as solid-color rectangles only (no glyph output).
    pub(crate) text_rasterizer: Option<TextRasterizer>,
    /// Optional widget renderer. Absent until `init_widget_renderer` is called.
    /// When `None`, widget instances in the scene graph are not composited.
    pub(crate) widget_renderer: Option<WidgetRenderer>,
    /// MCP admission's view of the tokens, displays and widget SVGs drawn
    /// with (`attach_text_fit`).
    text_fit: Option<Arc<TextFitMeasurer>>,
    /// Per-zone fade-in / fade-out animation state.
    ///
    /// Keyed by zone name. An entry is inserted on the first publish to a zone
    /// that has `transition_in_ms > 0`, and on every zone clear when
    /// `transition_out_ms > 0`. Completed transitions are pruned each frame.
    pub(crate) zone_animation_states: HashMap<String, ZoneAnimationState>,
    /// Track which zones had active publishes in the previous frame so we can
    /// detect publish → clear transitions and start fade-out animations.
    prev_active_zones: HashMap<String, bool>,
    /// Per-portal-tile fade-in / fade-out animation state.
    ///
    /// Keyed by tile `SceneId`. An entry is inserted when a scrollable tile
    /// (i.e. a portal tile, identified by a registered `TileScrollConfig`)
    /// gains its first root node (`transition_in_ms` fade-in) and when it
    /// loses its root node (`transition_out_ms` fade-out).
    ///
    /// Durations are sourced from the `portal.transition.in_ms` and
    /// `portal.transition.out_ms` design tokens so no literal durations are
    /// present in the compositor.  Completed transitions are pruned each frame.
    pub(crate) portal_tile_anim_states: HashMap<SceneId, ZoneAnimationState>,
    /// Track which scrollable tiles had a root node in the previous frame so
    /// we can detect appear/disappear transitions.
    prev_portal_tile_has_content: HashMap<SceneId, bool>,
    /// Per-publication TTL fade-out animation state.
    ///
    /// Outer key: zone name.  Inner key: the runtime publication identity (`PubKey`).
    ///
    /// Created when the compositor first encounters a publication in a Stack zone.
    /// Entries for publications no longer in `active_publishes` are pruned by
    /// [`Compositor::prune_faded_publications`].
    pub(crate) pub_animation_states: HashMap<String, HashMap<PubKey, PublicationAnimationState>>,
    /// Per-zone streaming word-by-word reveal state.
    ///
    /// Keyed by zone name.  Present only when the latest publication in that zone
    /// has non-empty breakpoints.  Absent (or None) means reveal all at once.
    ///
    /// when a new publication
    /// replaces the old one (latest-wins), the old reveal state is discarded and
    /// a new one starts from the beginning of the new breakpoints.
    pub(crate) stream_reveal_states: HashMap<String, StreamRevealState>,
    /// Per-portal-tile streaming-reveal state.
    ///
    /// Keyed by `(tile SceneId, markdown-node SceneId)` — one entry **per
    /// eligible markdown node** under a scrollable (portal) tile, NOT one per
    /// tile. Per-node keying makes the tracker robust to the *first
    /// eligible node* changing between frames: a portal input tile carries both
    /// a settled history markdown node and a composer draft node whose
    /// pixel-bearing color runs toggle its eligibility, so a tile-keyed tracker
    /// would flip between the two nodes' plain-texts and spuriously word-reveal
    /// the entire history on every composer submit. With per-node keying each
    /// node diffs only against its own prior snapshot, so a genuine append to
    /// one node fades only that node's changed suffix and a node appearing /
    /// disappearing never mimics growth of a different node.
    ///
    /// Fades **newly-appended** content segment-by-segment via [`StreamFadeRamp`]
    /// instead of snapping. An entry is held for every eligible markdown node —
    /// settled (non-animating) once its current content is fully revealed — so
    /// the next frame can diff against the prior plain-text snapshot and start a
    /// fresh reveal when that node's content grows. Pruned when the node (or its
    /// tile) disappears.
    ///
    /// [`StreamFadeRamp`]: crate::renderer::easing::StreamFadeRamp
    pub(crate) portal_tile_reveal_states: HashMap<(SceneId, SceneId), PortalTileStreamReveal>,
    /// Per-portal-tile smoothed scroll offset (smooth scroll / animated
    /// follow-tail).
    ///
    /// Keyed by tile `SceneId`. The adapter/input layer owns the authoritative
    /// scroll *target* (`SceneGraph::tile_scroll_offset_local`); this eases the
    /// *displayed* offset toward it each frame. Advanced once per frame by
    /// [`Compositor::update_scroll_smoothing`]; read via
    /// [`Compositor::display_tile_scroll_offset`].
    pub(crate) scroll_smoothers: HashMap<SceneId, easing::ScrollSmoother>,
    /// Whether scroll smoothing animates (windowed/live) or snaps (headless).
    ///
    /// Headless render paths back the deterministic golden tests that assert
    /// exact scrolled glyph positions, so smoothing is disabled there: the
    /// displayed offset always equals the scene target.
    pub(crate) scroll_smoothing_enabled: bool,
    /// Wall-clock instant of the last [`Compositor::update_scroll_smoothing`]
    /// call, used to derive the per-frame `dt` for frame-rate-independent
    /// smoothing. `None` until the first frame.
    last_scroll_smooth_at: Option<std::time::Instant>,
    /// Resolved design token map, set at startup via `set_token_map`.
    ///
    /// Notifications and alert banners resolve their semantic colour and metric
    /// roles from this map, falling back to canonical token defaults when absent.
    ///
    /// Populated by calling `set_token_map` with the global token map from
    /// scene startup.
    pub token_map: HashMap<String, String>,
    /// `token_map` as seen by each zone on a secondary monitor at another
    /// scale ([`tze_hud_config::tokens::secondary_zone_tokens`]); rebuilt by
    /// `set_token_map`. Read through [`Compositor::zone_tokens`].
    secondary_zone_tokens: HashMap<String, HashMap<String, String>>,
    /// While a stack placed on another display is walked: its zone and the
    /// token key that zone resolves by ([`Compositor::tokens_for_stack`]).
    placed_stack: std::cell::RefCell<Option<(String, String)>>,
    /// Startup-resolved zone curves and fallback exit span, never parsed per frame.
    zone_motion: easing::ZoneMotion,
    /// Decoded RGBA image bytes indexed by `ResourceId`.
    ///
    /// Populated by calling [`Compositor::register_image_bytes`] after an image
    /// resource is uploaded. The compositor decodes/uploads to GPU texture on
    /// first reference via [`Compositor::ensure_image_texture`].
    ///
    /// The raw bytes are kept until the ResourceId is no longer referenced by
    /// any scene node or zone publication (evicted by `evict_unused_image_textures`).
    image_bytes: HashMap<ResourceId, Arc<[u8]>>,
    /// Explicit pixel dimensions for registered image resources, keyed by `ResourceId`.
    ///
    /// Populated alongside `image_bytes` by [`Compositor::register_image_bytes`].
    /// Stores `(width, height)` so that `ensure_scene_image_textures` can pass
    /// exact dimensions to [`Compositor::ensure_image_texture`] without resorting
    /// to the square-root heuristic that fails for non-square images.
    image_dims: HashMap<ResourceId, (u32, u32)>,
    /// GPU texture cache for static images, keyed by `ResourceId`.
    ///
    /// Entries are created on-demand by `ensure_image_texture` and evicted
    /// when the resource is no longer referenced in the scene.
    ///
    /// Also stores status-bar icon textures via `ensure_icon_texture`, which
    /// uses `ResourceId::of(svg_path.as_bytes())` as the key.  Icon entries
    /// are kept alive by including their ResourceIds in the eviction-guard set
    /// (see `ensure_scene_icon_textures`).
    image_texture_cache: HashMap<ResourceId, ImageTextureEntry>,
    /// GPU-only resident cache; CPU pixels/charge remain in ResourceStore.
    resident_image_texture_cache: HashMap<ResourceId, ImageTextureEntry>,
    /// Negative cache for SVG paths that failed to load/parse.
    ///
    /// Paths are inserted on the first failed `ensure_icon_texture` call.
    /// Subsequent calls skip the filesystem read entirely, avoiding per-frame
    /// I/O and log spam for invalid icon paths. Entries persist for the
    /// lifetime of the compositor (SVG paths are static config; runtime reload
    /// of icon paths is not currently supported).
    failed_icon_paths: HashSet<ResourceId>,
    /// Markdown parse cache, fronted by the async primer.
    ///
    /// Maps BLAKE3(content) → [`ParsedMarkdown`].  Populated at content-commit
    /// time by [`Compositor::prime_markdown_cache`]; consumed at render time by
    /// [`Compositor::collect_text_items_from_node`] with zero parse cost on
    /// cache hits.  The cache is evicted in sync with node removal.
    ///
    /// the primer owns an `Arc<ArcSwap<MarkdownCache>>`. Large
    /// payloads are parsed on a background thread and swapped in atomically; the
    /// render path `load()`s the current snapshot lock-free.  Read it via
    /// [`Compositor::markdown_cache`].
    ///
    /// [`ParsedMarkdown`]: crate::markdown::ParsedMarkdown
    pub(crate) markdown_primer: crate::markdown::MarkdownPrimer,
    /// Per-node content-key cache.
    ///
    /// Maps `SceneId` → precomputed BLAKE3 content key, populated at prime time
    /// alongside `markdown_cache`.  Eliminates the per-frame BLAKE3 re-hash in
    /// `collect_text_items_from_node` — the frame path does a 32-byte HashMap
    /// lookup rather than hashing the full content string every frame.
    ///
    /// Invalidated and rebuilt on every `prime_markdown_cache` call when the
    /// scene version changes.  Evicted in sync with `markdown_cache.evict_except`.
    pub(crate) node_key_cache: HashMap<SceneId, [u8; 32]>,
    /// Cumulative count of `collect_text_items_from_node` markdown-cache misses
    /// on the render path.
    ///
    /// A miss here means the primer's published snapshot did not contain the
    /// entry for a node's content key, so the render path fell back to
    /// [`Self::markdown_fallback_cache`] (or a fresh inline parse on that
    /// cache's own miss). In steady state (commit-time-primed, background
    /// parse landed) this must stay at 0 after the first prime; a nonzero,
    /// growing count means the primer's background result never landed and
    /// the render path is silently paying re-parse cost every frame. Kept as
    /// defense-in-depth observability (surfaced by
    /// [`Self::markdown_cache_miss_count`]), not just a test hook.
    ///
    /// `Cell`, not a plain `u64`: incremented from `collect_text_items_from_node`,
    /// which takes `&self` (the collect phase is read-only by design), so a
    /// shared-reference-compatible counter is needed. Single-threaded (render
    /// path only) — no atomic required.
    pub(crate) markdown_cache_miss_count: std::cell::Cell<u64>,
    /// Self-healing fallback cache for markdown-cache misses on the render
    /// path (defense-in-depth).
    ///
    /// A miss in [`Self::markdown_primer`]'s authoritative snapshot is
    /// expected only transiently (first frame before any commit-time prime,
    /// or a node added mid-frame after `prime_markdown_cache` already ran).
    /// Whatever the cause, `collect_text_items_from_node` inserts the
    /// inline-parsed result here so the SAME miss is never paid twice: the
    /// next frame's lookup checks this cache before falling back to a fresh
    /// `parse_markdown_subset` call. This bounds the cost of ANY cache-miss
    /// condition — including ones not yet understood — to one parse per
    /// distinct missing key, rather than one parse per frame forever.
    ///
    /// Deliberately a small side cache (O(1) insert), not a clone-and-replace
    /// of the primer's authoritative `MarkdownCache`: the miss path must never
    /// pay an O(cache size) cost just to self-heal one entry. Cleared at the
    /// start of every successful `prime_markdown_cache` call — a fresh
    /// commit-time prime supersedes any entries parked here, so nothing here
    /// can shadow updated content or grow unbounded across scene mutations.
    ///
    /// `RefCell`, not `Cell`, because the value type (`ParsedMarkdown`) is not
    /// `Copy`; `collect_text_items_from_node` still only needs `&self`.
    pub(crate) markdown_fallback_cache:
        std::cell::RefCell<HashMap<[u8; 32], crate::markdown::ParsedMarkdown>>,
    /// Design-token–resolved markdown styling for the **portal** transcript
    /// surface — prefers `portal.*`-namespaced keys.
    ///
    /// Rebuilt from `token_map` whenever `set_token_map` is called.
    /// Consumed by `prime_markdown_cache` and the render path for markdown nodes
    /// that belong to a governed portal surface (a tile with a scroll config).
    pub(crate) markdown_tokens: crate::markdown::MarkdownTokens,
    /// Design-token–resolved markdown styling for any **non-portal** markdown
    /// surface — resolves only the generic keys, ignoring every
    /// `portal.*`-namespaced token so a portal preference cannot leak onto it.
    ///
    /// Rebuilt alongside [`Self::markdown_tokens`] in `set_token_map`.  In v1
    /// there is no non-portal markdown surface, so this is never selected; it
    /// exists so per-tile scoping is correct the moment one is introduced.
    pub(crate) markdown_tokens_generic: crate::markdown::MarkdownTokens,
    /// The `SceneGraph::version` value at the last `prime_markdown_cache` call.
    ///
    /// `prime_markdown_cache` is gated on this value so it only runs when the
    /// scene has actually changed.  Initialized to `u64::MAX` so the first
    /// frame always primes.
    ///
    /// `version` alone cannot distinguish "the same scene,
    /// unchanged" from "a DIFFERENT `SceneGraph` instance that happens to have
    /// reached the same version number" — two independently-constructed
    /// `SceneGraph`s commonly do (e.g. two benchmark scenarios sharing one
    /// `Compositor`). See [`Self::markdown_cache_scene_instance`], checked
    /// alongside this field, for the guard against that case.
    markdown_cache_scene_version: u64,
    /// The process-unique `SceneGraph::instance_id` last seen by
    /// `prime_markdown_cache`, checked alongside
    /// [`Self::markdown_cache_scene_version`]. `None` means "never
    /// primed". A mismatch here forces a re-prime even when `scene.version`
    /// happens to equal the stored sentinel, so a `Compositor` reused across a
    /// freshly-constructed `SceneGraph` can never have its priming silently
    /// skipped by version-number coincidence.
    markdown_cache_scene_instance: Option<u64>,
    /// The `SceneGraph::version` value at the last `prime_truncation_cache` call.
    ///
    /// `prime_truncation_cache` is gated on this value so it only runs when the
    /// scene has actually changed.  Initialized to `u64::MAX` so the first
    /// frame always primes.
    ///
    /// see [`Self::markdown_cache_scene_version`]'s doc for why
    /// [`Self::truncation_cache_scene_instance`] is checked alongside it.
    truncation_cache_scene_version: u64,
    /// The process-unique `SceneGraph::instance_id` last seen by
    /// `prime_truncation_cache`. Same rationale as
    /// [`Self::markdown_cache_scene_instance`].
    truncation_cache_scene_instance: Option<u64>,
    /// Operator-configured per-surface bound (bytes) for the truncation cache's
    /// viewport-adjacent-window fallback, sourced from the resolved
    /// `DisplayProfile` via [`Compositor::set_max_truncation_input_bytes`].
    ///
    /// `None` until the runtime applies config, in which case the
    /// [`crate::text::TruncationCache`] keeps its own default
    /// (`overflow::DEFAULT_MAX_TRUNCATION_INPUT_BYTES`, 4096). Retained on the
    /// compositor so it is re-applied if [`Compositor::init_text_renderer`] is
    /// called again (surface resize / format change replaces the rasterizer,
    /// resetting its cache to the default bound).
    configured_max_truncation_input_bytes: Option<usize>,
    /// Render wake for lazily loaded system fallback fonts (hud-ljhku.13,
    /// [`Compositor::set_font_fallback_wake`]); unwired by default.
    font_fallback_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    /// Font roles the text rasterizer is built for (normalized); applied via
    /// [`Compositor::set_font_config`] and re-applied by
    /// [`Compositor::init_text_renderer`].
    configured_fonts: crate::fonts::FontConfig,
    notification_layouts: std::cell::RefCell<notification_layout::NotificationLayoutCache>,
    notification_reveal_frame: notification_reveal::RevealFrame,
    notification_reveal_measure: Option<notification_reveal::RevealMeasure>,
    subtitle_layouts: std::cell::RefCell<subtitle::SubtitleLayoutCache>,
    status_bar_layouts: std::cell::RefCell<status_bar::StatusBarLayoutCache>,
    /// Saved editor state remains resident while explicit notification focus
    /// suppresses its caret and focus ring.
    notification_keyboard_active: bool,
    /// Surface format the text rasterizer was last initialized for, so a font
    /// config change can rebuild it.
    text_format: Option<wgpu::TextureFormat>,
    /// Instant of the last completed `prime_truncation_cache` run.
    ///
    /// Used by the adaptive mid-drag re-truncation cadence gate:
    /// when the scene version changes rapidly (e.g. per-frame
    /// bounds updates during a resize drag), we cap the re-prime rate to at
    /// most once per the adaptive interval so we never re-prime every frame.
    ///
    /// `None` means no prime has run yet (the first frame always primes).
    /// When `Some`, a new prime is only allowed when at least the adaptive
    /// interval (derived from [`resize_reprime_content_bytes`]) has elapsed.
    resize_reprime_last_at: Option<std::time::Instant>,
    /// Total byte count of Ellipsis text content across all visible tiles at
    /// the time of the last successful `prime_truncation_cache` run.
    ///
    /// Used as the input to [`adaptive_reprime_interval_ms`] on the *next*
    /// cadence-gate check.  Using the last-prime byte count (rather than
    /// recomputing from the scene on every deferred frame) keeps the gate
    /// decision O(1) with no scene traversal on deferred frames.
    ///
    /// Initialized to 0 so the first prime always uses the short interval
    /// (which is effectively bypassed because `resize_reprime_last_at` is
    /// `None` and the gate never defers on the first call).
    resize_reprime_content_bytes: usize,
    /// Shared handle for receiving local composer echo state from the
    /// input-event thread (main thread) without blocking on the scene lock.
    ///
    /// Drained at the start of each frame loop iteration in the compositor
    /// thread.  `None` when no composer is active or no draft has arrived
    /// for the current frame.
    pub local_composer_state: LocalComposerStateHandle,
    pub dock_tooltip: DockTooltipHandle,
    dock_tooltip_current: Option<Arc<DockTooltipRequest>>,
    /// Reverse channel: the active composer's wrapped-line layout, published each
    /// frame for the input thread's soft-wrap vertical caret movement.
    ///
    /// Written at the tail of [`Compositor::prime_composer_scroll_offset`] (this
    /// thread) with the multi-line profile's freshly measured layout, or `None`
    /// otherwise. The runtime clones this `Arc` at init and reads it on the main
    /// thread before dispatching ArrowUp/ArrowDown.
    pub composer_visual_layout: image_cache::ComposerVisualLayoutHandle,
    /// Reverse channel: the active notification card reply field's wrapped layout.
    pub notification_reply_visual_layout: notification_reply::NotificationReplyVisualLayoutHandle,
    /// Per-frame resolved vertical-flow y-offsets: for each direct
    /// child of a `NodeLayout::VerticalFlow` node, its runtime-stacked tile-local
    /// `y` keyed by the child's own `SceneId`. Populated once per frame by
    /// [`Self::prime_vertical_flow_layout`] and read at the `&self` geometry sites
    /// (`render_node` and the text-collect walks), which substitute the resolved
    /// `y` for the child's own `bounds.y`.
    ///
    /// EMPTY for any scene with no `VerticalFlow` node (the overwhelmingly common
    /// case) — every geometry site then falls back to `bounds.y` and rendering is
    /// byte-identical to before this capability existed.
    pub(crate) tile_flow_offsets: HashMap<SceneId, f32>,
    /// Shared handle carrying the current keyboard-focus owner from the runtime
    /// `FocusManager`. Drained at frame start into `focus_ring_owner`;
    /// the chrome-layer ring pass draws the ring for whatever owner it names.
    pub focus_ring_owner_state: focus_ring::FocusRingOwnerHandle,
    /// Most-recently drained focus-ring owner for this frame. `None` when focus is
    /// cleared / chrome / on another tab.
    pub(crate) focus_ring_owner: Option<focus_ring::FocusRingOwner>,
    /// Shared handle carrying the portal tile whose resize-grip corner the pointer
    /// is over. Drained at frame start into `resize_grip_hover`; the
    /// grip pass paints that tile's mark in `hover_color`.
    pub resize_grip_hover_state: ResizeGripHoverHandle,
    /// Most-recently drained resize-grip hover target for this frame. `Some(tile)`
    /// when the pointer is over that portal's bottom-right resize corner; `None`
    /// otherwise (every grip renders resting).
    pub(crate) resize_grip_hover: Option<SceneId>,
    /// Shared handle carrying the tile whose viewer close button is showing
    /// (pointer over the tile). Drained at frame start into `tile_close_hover`.
    pub tile_close_hover_state: TileCloseHoverHandle,
    /// Most-recently drained close-button hover target for this frame. `Some(tile)`
    /// draws that tile's close button and registers its hit region.
    pub(crate) tile_close_hover: Option<SceneId>,
    /// Latest-wins draggable element under the runtime cursor; independent of capture.
    pub drag_handle_hover_state: DragHandleHoverHandle,
    pub(crate) drag_handle_hover: Option<SceneId>,
    /// Most-recently drained local composer state for this frame.
    ///
    /// Populated by draining `local_composer_state` at frame start.
    /// Consumed by `collect_text_items` (text pass) and the geometry pass
    /// (background rect + caret rect).  Cleared when the handle delivers
    /// `None` (composer deactivated).
    pub(crate) local_composer: Option<LocalComposerState>,
    /// Caret blink half-period from the token map (`runtime.caret_blink_ms`,
    /// the Windows caret blink time): `None` when Windows caret blinking is
    /// off, so the caret is steady and schedules no wake.
    pub(crate) composer_caret_blink: Option<std::time::Duration>,
    /// Kept drafts of unfocused composers, delivered through
    /// `kept_composer_drafts_state`.
    pub kept_composer_drafts_state: KeptComposerDraftsHandle,
    /// The drained kept drafts, drawn without caret or selection.
    pub(crate) kept_composers: Vec<LocalComposerState>,
    /// Reference instant for the composer caret blink phase.
    ///
    /// The caret toggles solid/hidden every `composer_caret_blink`
    /// measured from this instant.  Reset to "now" whenever a new draft state is
    /// applied (keystroke / caret move) so the caret is solid immediately after
    /// typing.  Computed per-frame in `collect_composer_text_item`; the model is
    /// never in this loop.
    pub(crate) composer_caret_blink_start: std::time::Instant,
    /// Caret phase the idle gate last reported (`None` = no composer active).
    pub(crate) composer_caret_rendered_phase: Option<bool>,
    /// Per-frame composer layout state (single-line caret-follow +
    /// multi-line wrap / upward growth / vertical scroll).
    ///
    /// Recomputed once per frame by [`Compositor::prime_composer_scroll_offset`]
    /// (which measures the draft against the composer font — a mutable rasterizer
    /// borrow the immutable collect path lacks) BEFORE `collect_text_items`, and
    /// consumed by `render_composer_overlay` + `collect_composer_text_item`.
    /// Resets to [`ComposerLayout::default`] when no composer is active.  This is
    /// local presentation state — no adapter round trip — subject to the same
    /// redaction / safe-mode / focus rules as the rest of the draft (it is only
    /// ever applied while the composer overlay itself renders).
    pub(crate) composer_layout: image_cache::ComposerLayout,
    /// Connected displays and the zone → display assignment. Zones assigned to
    /// a connected non-primary display resolve against that display's rect
    /// (scene coordinates); everything else resolves against the canvas.
    pub(crate) display_layout: crate::display::DisplayLayout,
    /// Creates surfaces for additional display windows (windowed only).
    surface_factory: Option<crate::surface::SurfaceFactory>,
}

/// Partitioned rounded-rectangle draw commands organized by layer.
pub(crate) struct LayerPartitionedRoundedRectCmds {
    pub(crate) background: Vec<RoundedRectDrawCmd>,
    pub(crate) content: Vec<RoundedRectDrawCmd>,
    pub(crate) chrome: Vec<RoundedRectDrawCmd>,
}

/// Owned, scene-free inputs for the GPU encode stage.
///
/// Produced by [`Compositor::collect_encode_inputs`] — which performs ALL of the
/// scene reads the encode stage previously did inline (rounded-rect command
/// collection, composer/echo layout priming, text-item collection + glyphon
/// prepare) — and consumed by [`Compositor::encode_from_inputs`], which touches
/// only the GPU surface view and these precomputed values.
///
/// Splitting the scene-read half out of the encode half is what lets the
/// windowed frame loop DROP the scene lock before the vsync-blocking
/// `acquire_frame()` + submit + `device.poll(Wait)`: the whole encode tail now
/// runs lock-free against this owned struct rather than borrowing `&SceneGraph`.
/// Per-tile flat-rect vertex sub-ranges inside the shared frame vertex buffer.
#[derive(Clone, Debug)]
pub(crate) struct TileVertexRange {
    /// Tile background and flat SolidColor nodes (drawn before tile rounded rects).
    pub(crate) base_flat: std::ops::Range<usize>,
    /// Tile overlays (lifecycle accent, scroll indicator, composer box, grip,
    /// disconnect badge, close button — drawn above tile rounded rects, below tile text).
    pub(crate) overlay_flat: std::ops::Range<usize>,
}

/// Scene text items partitioned by painter z-order.
#[derive(Default)]
pub(crate) struct LayeredTextItems {
    pub(crate) background: Vec<TextItem>,
    pub(crate) tiles: Vec<Vec<TextItem>>,
    pub(crate) content: Vec<TextItem>,
    pub(crate) chrome: Vec<TextItem>,
}

/// One prepared glyphon text pass (its renderer slot plus pre-converted inline
/// code-span backdrop vertices).
pub(crate) struct PreparedTextPass {
    pub(crate) group_idx: usize,
    pub(crate) inline_verts: Vec<RectVertex>,
}

pub(crate) struct EncodeInputs {
    /// Background-layer SDF rounded-rect commands (drawn between the Clear pass
    /// and the tile/content/chrome flat-rect pass).
    rr_background: Vec<RoundedRectDrawCmd>,
    /// Background-layer text pass (occluded by tiles/content/chrome).
    text_background: Option<PreparedTextPass>,
    /// Per-tile SDF rounded-rect commands in drag-boosted z-order.
    tile_rr: Vec<Vec<RoundedRectDrawCmd>>,
    /// Per-tile prepared text passes in drag-boosted z-order.
    tile_text: Vec<Option<PreparedTextPass>>,
    /// Content-layer SDF commands, drawn before Chrome flat geometry.
    rr_content: Vec<RoundedRectDrawCmd>,
    /// Content-layer text pass (above tiles, below Chrome).
    text_content: Option<PreparedTextPass>,
    /// Chrome SDF tail, drawn after Chrome flat geometry.
    rr_post: Vec<RoundedRectDrawCmd>,
    /// Chrome-layer text pass (above tiles and Content zones).
    text_chrome: Option<PreparedTextPass>,
    /// Whether the system card's text was prepared on the overlay text layer and
    /// must be replayed by [`Compositor::encode_system_card_pass`].
    render_card_text: bool,
    affordance_rects: Vec<RoundedRectDrawCmd>,
    render_affordance_text: bool,
}

/// Scene-read inputs for the encode stage, before any glyphon prepare, in
/// canvas pixels. A windowed frame keeps these so each display window can
/// map and prepare its own view after the scene lock is released.
pub(crate) struct EncodeSources {
    pub(crate) rr_background: Vec<RoundedRectDrawCmd>,
    pub(crate) text_background: Vec<TextItem>,
    pub(crate) tile_rr: Vec<Vec<RoundedRectDrawCmd>>,
    pub(crate) tile_text: Vec<Vec<TextItem>>,
    pub(crate) rr_content: Vec<RoundedRectDrawCmd>,
    pub(crate) text_content: Vec<TextItem>,
    pub(crate) rr_post: Vec<RoundedRectDrawCmd>,
    pub(crate) text_chrome: Vec<TextItem>,
    pub(crate) affordance_items: Vec<TextItem>,
    pub(crate) affordance_rects: Vec<RoundedRectDrawCmd>,
    /// System card text (primary display only), led by the closed panel
    /// notice's text.
    pub(crate) card_items: Vec<TextItem>,
    /// How many leading `card_items` are the closed panel notice's.
    pub(crate) notice_items: usize,
}

/// The borrowed geometry plan consumed by the layer-order regression tests.
#[cfg(test)]
enum GeometryPass<'a> {
    Flat {
        vertices: std::ops::Range<usize>,
        clear: bool,
    },
    RoundedRects {
        cmds: &'a [RoundedRectDrawCmd],
        #[allow(dead_code)]
        layer: LayerAttachment,
    },
}

#[cfg(test)]
fn geometry_pass_plan(
    inputs: &EncodeInputs,
    vertex_count: usize,
    bg_vertex_count: usize,
    chrome_vertex_start: usize,
) -> [GeometryPass<'_>; 6] {
    let bg_end = bg_vertex_count.min(vertex_count);
    let chrome_start = chrome_vertex_start.clamp(bg_end, vertex_count);
    [
        GeometryPass::Flat {
            vertices: 0..bg_end,
            clear: true,
        },
        GeometryPass::RoundedRects {
            cmds: &inputs.rr_background,
            layer: LayerAttachment::Background,
        },
        GeometryPass::Flat {
            vertices: bg_end..chrome_start,
            clear: false,
        },
        GeometryPass::RoundedRects {
            cmds: &inputs.rr_content,
            layer: LayerAttachment::Content,
        },
        GeometryPass::Flat {
            vertices: chrome_start..vertex_count,
            clear: false,
        },
        GeometryPass::RoundedRects {
            cmds: &inputs.rr_post,
            layer: LayerAttachment::Chrome,
        },
    ]
}

/// Per-zone Stack slot layout, computed once per zone per frame by
/// [`Compositor::zone_slot_layout`] and consumed by all zone-rendering call
/// sites that need slot geometry: `collect_text_items`, `render_zone_content`,
/// and `collect_all_rounded_rect_cmds`.
///
/// Centralising this computation eliminates the hand-mirrored duplication that
/// was previously guarded by a "must-mirror" comment.
#[derive(Debug)]
pub(crate) struct ZoneSlotLayout {
    /// Publication indices sorted by the zone's ordering rule (alert-banner:
    /// severity-descending, then recency; others: unanswered questions first,
    /// newest-first within the question and non-question groups).
    pub(crate) ordered_indices: Vec<usize>,
    /// Per-slot heights in the same order as `ordered_indices`.
    /// Two-line notifications produce a taller slot; all others use
    /// `stack_slot_height`.
    pub(crate) slot_heights: Vec<f32>,
    /// Cumulative y-offsets from the zone origin, one per slot.
    /// `slot_offsets[i]` is the y-start of slot `i` relative to `zy`;
    /// notification cards are separated by the card style's `space.s` stack
    /// gap, alert banners start and are separated by `space.alert.margin`.
    pub(crate) slot_offsets: Vec<f32>,
    /// Inset of every slot from the zone's left and right edges (alert
    /// banners' `space.alert.margin`; 0 for cards).
    pub(crate) inset: f32,
    /// Effective zone height in pixels.
    /// For alert-banner zones this is the bottom of the last banner (dynamic
    /// growth). For all other Stack zones this equals the configured zone
    /// height `zh`.
    pub(crate) effective_h: f32,
    pub(crate) reply_field: Option<(SceneId, usize, f32)>,
}

impl ZoneSlotLayout {
    pub(crate) fn reply_height(&self, publication_id: SceneId) -> Option<f32> {
        self.reply_field
            .filter(|(id, _, _)| *id == publication_id)
            .map(|(_, _, h)| h)
    }
    /// Iterate `(pub_idx, slot rect)` for the slots that fit inside `zone`,
    /// in stack order. The rect is the card itself: the single geometry its
    /// backdrop, text, controls and hit regions use. The iterator stops at
    /// the first slot whose bottom edge would pass `zone.y + effective_h`: a
    /// card is shown whole or not at all, so its buttons and dismiss control
    /// are never cut off (its publication stays active and appears once space
    /// frees up). Only the first slot may be clamped, when it alone is taller
    /// than the zone, so the first prioritized publication is never hidden.
    pub(crate) fn iter_visible(&self, zone: Rect) -> impl Iterator<Item = (usize, Rect)> + '_ {
        /// Float slack so a slot ending exactly at the zone bottom still fits.
        const FIT_EPSILON_PX: f32 = 0.01;
        let zy = zone.y;
        let zone_bottom = zy + self.effective_h;
        let x = zone.x + self.inset;
        let w = (zone.width - 2.0 * self.inset).max(1.0);
        self.ordered_indices
            .iter()
            .copied()
            .zip(
                self.slot_offsets
                    .iter()
                    .copied()
                    .zip(self.slot_heights.iter().copied()),
            )
            .enumerate()
            .take_while(move |(i, (_, (offset, slot_h)))| {
                let slot_y = zy + offset;
                slot_y < zone_bottom && (*i == 0 || slot_y + slot_h <= zone_bottom + FIT_EPSILON_PX)
            })
            .map(|(_, slot)| slot)
            .map(move |(pub_idx, (offset, slot_h))| {
                let slot_y = zy + offset;
                let effective_slot_h = slot_h.min(zone_bottom - slot_y);
                (pub_idx, Rect::new(x, slot_y, w, effective_slot_h))
            })
    }
}

/// [`Compositor::zone_geometry`] for callers without a compositor (the
/// GPU-free notification hit-region path).
pub(crate) fn zone_geometry_in(
    layout: &crate::display::DisplayLayout,
    zone_name: &str,
    policy: &GeometryPolicy,
    sw: f32,
    sh: f32,
) -> (f32, f32, f32, f32) {
    match layout.zone_display_rect(zone_name) {
        Some(display) => {
            let (x, y, w, h) =
                Compositor::resolve_zone_geometry(policy, display.width, display.height);
            (x + display.x, y + display.y, w, h)
        }
        None => Compositor::resolve_zone_geometry(policy, sw, sh),
    }
}

/// One display's share of a shown zone's publications. A notification-area
/// question placed on another display draws in its own stack there, laid out
/// on that display's rect; everything else keeps one stack per zone.
pub(crate) struct ZoneStack<'a> {
    pub(crate) name: &'a String,
    pub(crate) publishes: std::borrow::Cow<'a, [ZonePublishRecord]>,
    /// The display (bounds, name) this stack resolves on, when it is not
    /// the zone's own.
    pub(crate) display: Option<(Rect, String)>,
}

impl ZoneStack<'_> {
    fn zone_display(layout: &crate::display::DisplayLayout, zone: &str) -> Option<Rect> {
        layout
            .zone_display_rect(zone)
            .or_else(|| layout.displays().iter().find(|d| d.primary).map(|d| d.rect))
    }

    fn placed_display(
        layout: &crate::display::DisplayLayout,
        own: Option<Rect>,
        preference: Option<&str>,
    ) -> Option<(Rect, String)> {
        let display = preference?;
        let rect = layout
            .display_rect(display)
            .filter(|rect| Some(*rect) != own)?;
        Some((rect, crate::display::normalize_display_name(display)))
    }

    /// The key this stack's tokens resolve by: the zone, or the zone placed
    /// on another display (that monitor's scale).
    pub(crate) fn token_key(&self) -> std::borrow::Cow<'_, str> {
        match &self.display {
            Some((_, display)) => crate::display::placed_zone_key(self.name, display).into(),
            None => self.name.as_str().into(),
        }
    }
}

/// Shown zones in paint order, the notification area split per display.
pub(crate) fn zone_stacks_in<'a>(
    layout: &crate::display::DisplayLayout,
    scene: &'a SceneGraph,
) -> Vec<ZoneStack<'a>> {
    scene
        .shown_zone_publishes()
        .flat_map(|(name, publishes)| zone_stacks_for(layout, name, publishes))
        .collect()
}

/// [`zone_stacks_in`] for one zone. Records keep their stack order inside
/// each display; a display that is the zone's own, or is not connected,
/// draws with the zone's stack (S7: a disconnected display's cards fall back).
pub(crate) fn zone_stacks_for<'a>(
    layout: &crate::display::DisplayLayout,
    name: &'a String,
    publishes: &'a Vec<ZonePublishRecord>,
) -> Vec<ZoneStack<'a>> {
    let eligible = |record: &&ZonePublishRecord| {
        record
            .resident_raster
            .as_ref()
            .is_none_or(|source| source.is_authorized())
    };
    if publishes.iter().any(|record| !eligible(&record)) {
        let retained: Vec<_> = publishes.iter().filter(eligible).cloned().collect();
        if retained.is_empty() {
            return Vec::new();
        }
        // Reuse the same placement/sort path and promote its temporary borrows.
        return zone_stacks_for(layout, name, &retained)
            .into_iter()
            .map(|stack| ZoneStack {
                name,
                publishes: std::borrow::Cow::Owned(stack.publishes.into_owned()),
                display: stack.display,
            })
            .collect();
    }
    let own = ZoneStack::zone_display(layout, name);
    let elsewhere = |record: &ZonePublishRecord| {
        ZoneStack::placed_display(layout, own, record.display.as_deref())
    };
    if !publishes.iter().any(|record| elsewhere(record).is_some()) {
        return vec![ZoneStack {
            name,
            publishes: std::borrow::Cow::Borrowed(publishes),
            display: None,
        }];
    }
    type Placed = Option<(Rect, String)>;
    let mut stacks: Vec<(Placed, Vec<ZonePublishRecord>)> = vec![(None, Vec::new())];
    for record in publishes {
        let display = elsewhere(record);
        match stacks.iter_mut().find(|(d, _)| *d == display) {
            Some((_, records)) => records.push(record.clone()),
            None => stacks.push((display, vec![record.clone()])),
        }
    }
    stacks
        .into_iter()
        .filter(|(_, records)| !records.is_empty())
        .map(|(display, records)| ZoneStack {
            name,
            publishes: std::borrow::Cow::Owned(records),
            display,
        })
        .collect()
}

/// A stack's zone bounds in canvas pixels: on its display when it has one.
pub(crate) fn stack_geometry_in(
    layout: &crate::display::DisplayLayout,
    stack: &ZoneStack<'_>,
    policy: &GeometryPolicy,
    sw: f32,
    sh: f32,
) -> (f32, f32, f32, f32) {
    match &stack.display {
        Some((display, _)) => {
            let (x, y, w, h) =
                Compositor::resolve_zone_geometry(policy, display.width, display.height);
            (x + display.x, y + display.y, w, h)
        }
        None => zone_geometry_in(layout, stack.name, policy, sw, sh),
    }
}

pub(crate) fn stack_display_bottom_in(
    layout: &crate::display::DisplayLayout,
    stack: &ZoneStack<'_>,
    sh: f32,
) -> f32 {
    match &stack.display {
        Some((display, _)) => display.y + display.height,
        None => layout
            .zone_display_rect(stack.name)
            .map_or(sh, |display| display.y + display.height),
    }
}

/// Clears [`Compositor::tokens_for_stack`]'s override when dropped.
pub(super) struct StackTokens<'a>(&'a std::cell::RefCell<Option<(String, String)>>);

impl Drop for StackTokens<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().take();
    }
}

/// Backends the windowed compositor requests: Vulkan on Linux, D3D12 and
/// Vulkan on Windows, Metal on macOS. Headless hardware selection uses all
/// backends; forced software selection defers GL until primary backends have
/// no suitable software adapter.
fn platform_backends() -> wgpu::Backends {
    if cfg!(target_os = "linux") {
        wgpu::Backends::VULKAN
    } else if cfg!(target_os = "windows") {
        wgpu::Backends::DX12 | wgpu::Backends::VULKAN
    } else if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::all()
    }
}

impl Compositor {
    /// Create a new headless compositor.
    ///
    /// Checks the `HEADLESS_FORCE_SOFTWARE` environment variable.  When set to
    /// `1`, wgpu adapter selection uses `force_fallback_adapter = true`, which
    /// selects llvmpipe on Linux or WARP on Windows. Primary backends are tried
    /// first; GL is initialized only if none provides a software adapter.
    ///
    /// "When set, the wgpu adapter selection MUST request a software fallback
    /// (force_fallback_adapter = true)."
    pub async fn new_headless(width: u32, height: u32) -> Result<Self, CompositorError> {
        // Check HEADLESS_FORCE_SOFTWARE env var ("conventionally
        // named HEADLESS_FORCE_SOFTWARE").
        let force_software = std::env::var("HEADLESS_FORCE_SOFTWARE")
            .map(|v| v.trim() == "1")
            .unwrap_or(false);

        // All software adapters have the same device-type preference, so wgpu
        // selects a primary backend before GL. Defer GL initialization until it
        // is needed: EGL may contact a window server even for headless work.
        // Keep GL-only software hosts supported and leave hardware selection
        // across all backends unchanged.
        let backend_sets: &[wgpu::Backends] = if force_software {
            &[wgpu::Backends::PRIMARY, wgpu::Backends::SECONDARY]
        } else {
            &[wgpu::Backends::all()]
        };
        let mut selected_adapter = None;
        for &backends in backend_sets {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                backends,
                ..Default::default()
            });
            if let Some(adapter) = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: force_software,
                })
                .await
            {
                selected_adapter = Some((instance, adapter));
                break;
            }
        }
        let (_instance, adapter) = selected_adapter.ok_or(CompositorError::NoAdapter)?;
        let adapter_info = CompositorAdapterInfo::from(adapter.get_info());

        // Keep downlevel compatibility, but allow offscreen frames at the
        // adapter's native texture size, as the windowed device does.
        let mut required_limits = wgpu::Limits::downlevel_defaults();
        required_limits.max_texture_dimension_2d = adapter.limits().max_texture_dimension_2d;
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("tze_hud_compositor"),
                    required_features: wgpu::Features::empty(),
                    required_limits,
                    memory_hints: wgpu::MemoryHints::default(),
                },
                None,
            )
            .await
            .map_err(|e| CompositorError::DeviceCreation(e.to_string()))?;

        let max_dimension = device.limits().max_texture_dimension_2d;
        if width > max_dimension || height > max_dimension {
            return Err(CompositorError::DeviceCreation(format!(
                "headless dimensions {width}x{height} exceed this device's {max_dimension}px per-axis texture limit; reduce width and height to <= {max_dimension}"
            )));
        }

        let pipeline = Self::create_pipeline(&device);
        let clear_pipeline =
            Self::create_clear_pipeline(&device, wgpu::TextureFormat::Rgba8UnormSrgb);
        let rounded_rect_pipeline =
            Self::create_rounded_rect_pipeline(&device, wgpu::TextureFormat::Rgba8UnormSrgb);
        let rounded_rect_overlay_pipeline = Self::create_rounded_rect_overlay_pipeline(
            &device,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );

        let texture_rect_bind_group_layout = create_texture_rect_bind_group_layout(&device);
        let texture_rect_pipeline = create_texture_rect_pipeline(
            &device,
            &texture_rect_bind_group_layout,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );
        let image_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("image_linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Ok(Self {
            device,
            queue,
            adapter_info,
            pipeline,
            clear_pipeline,
            texture_rect_pipeline,
            texture_rect_bind_group_layout,
            image_sampler,
            rounded_rect_pipeline,
            rounded_rect_overlay_pipeline,
            width,
            height,
            frame_number: 0,
            last_animation_frame_at: None,
            #[cfg(any(test, feature = "dev-mode"))]
            work_observation: work_observation::WorkObservation::default(),
            overlay_mode: false,
            safe_mode_overlay: false,
            system_card: None,
            system_card_layout: None,
            control_panel: None,
            control_panel_display: None,
            control_panel_layout: None,
            control_panel_layout_generation: 0,
            closed_notice: None,
            drawn_owner_hidden: Default::default(),
            debug_zone_tints: false,
            degradation_level: DegradationLevel::Nominal,
            degradation_policy: CompositorDegradationPolicy::default(),
            text_rasterizer: None,
            widget_renderer: None,
            text_fit: None,
            resident_ledger: None,
            zone_animation_states: HashMap::new(),
            prev_active_zones: HashMap::new(),
            portal_tile_anim_states: HashMap::new(),
            prev_portal_tile_has_content: HashMap::new(),
            pub_animation_states: HashMap::new(),
            stream_reveal_states: HashMap::new(),
            portal_tile_reveal_states: HashMap::new(),
            // Headless paths snap scroll (deterministic golden tests).
            scroll_smoothers: HashMap::new(),
            scroll_smoothing_enabled: false,
            last_scroll_smooth_at: None,
            token_map: HashMap::new(),
            secondary_zone_tokens: HashMap::new(),
            placed_stack: Default::default(),
            zone_motion: easing::ZoneMotion::from_token_map(&HashMap::new()),
            markdown_primer: crate::markdown::MarkdownPrimer::new(),
            node_key_cache: HashMap::new(),
            markdown_cache_miss_count: std::cell::Cell::new(0),
            markdown_fallback_cache: std::cell::RefCell::new(HashMap::new()),
            markdown_tokens: crate::markdown::MarkdownTokens::default(),
            markdown_tokens_generic: crate::markdown::MarkdownTokens::default(),
            markdown_cache_scene_version: u64::MAX,
            markdown_cache_scene_instance: None,
            truncation_cache_scene_version: u64::MAX,
            truncation_cache_scene_instance: None,
            configured_max_truncation_input_bytes: None,
            font_fallback_wake: Default::default(),
            notification_layouts: Default::default(),
            notification_reveal_frame: Default::default(),
            notification_reveal_measure: None,
            subtitle_layouts: Default::default(),
            status_bar_layouts: Default::default(),
            notification_keyboard_active: false,
            configured_fonts: crate::fonts::FontConfig::default(),
            text_format: None,
            resize_reprime_last_at: None,
            resize_reprime_content_bytes: 0,
            image_bytes: HashMap::new(),
            image_dims: HashMap::new(),
            image_texture_cache: HashMap::new(),
            resident_image_texture_cache: HashMap::new(),
            failed_icon_paths: HashSet::new(),
            local_composer_state: Arc::new(StdMutex::new(None)),
            dock_tooltip: Arc::default(),
            dock_tooltip_current: None,
            composer_visual_layout: Arc::new(StdMutex::new(None)),
            notification_reply_visual_layout: Arc::new(StdMutex::new(None)),
            tile_flow_offsets: HashMap::new(),
            focus_ring_owner_state: Arc::new(StdMutex::new(None)),
            focus_ring_owner: None,
            resize_grip_hover_state: Arc::new(StdMutex::new(None)),
            resize_grip_hover: None,
            tile_close_hover_state: Arc::new(StdMutex::new(None)),
            tile_close_hover: None,
            drag_handle_hover_state: Arc::new(StdMutex::new(None)),
            drag_handle_hover: None,
            local_composer: None,
            composer_caret_blink: Some(image_cache::CARET_BLINK_HALF_PERIOD),
            kept_composer_drafts_state: Arc::new(StdMutex::new(None)),
            kept_composers: Vec::new(),
            composer_caret_blink_start: std::time::Instant::now(),
            composer_caret_rendered_phase: None,
            composer_layout: image_cache::ComposerLayout::default(),
            display_layout: crate::display::DisplayLayout::default(),
            surface_factory: None,
        })
    }

    /// Create a windowed compositor backed by a real `winit::window::Window`.
    ///
    /// This is the factory method for production windowed rendering. It:
    /// 1. Requests an adapter with the platform backends (Vulkan on Linux, D3D12/Vulkan on Windows, Metal on macOS).
    /// 2. Creates a `wgpu::Surface` from the window via `instance.create_surface`.
    /// 3. Negotiates the surface format (sRGB preferred).
    /// 4. Configures the surface with the window's physical dimensions.
    /// 5. Creates the `wgpu::Device` and `wgpu::Queue`.
    ///
    /// Returns the `(Compositor, WindowSurface)` pair. The `WindowSurface` must
    /// be kept alive for the duration of the runtime.
    ///
    /// the returned `Compositor`
    /// (and thus `Device` + `Queue`) MUST be transferred to the compositor thread
    /// immediately after creation. The `WindowSurface` is owned by the main thread.
    ///
    /// this path uses the platform-
    /// mandated backends. Headless hardware selection uses all backends, while
    /// headless software selection initializes GL only as a fallback.
    pub async fn new_windowed(
        window: std::sync::Arc<winit::window::Window>,
        width: u32,
        height: u32,
    ) -> Result<(Self, crate::surface::WindowSurface), CompositorError> {
        Self::new_windowed_inner(window, width, height, false, false).await
    }

    /// Create a windowed compositor, optionally forcing Vulkan for overlay
    /// transparency (DX12 only supports Opaque swapchain alpha mode).
    pub async fn new_windowed_overlay(
        window: std::sync::Arc<winit::window::Window>,
        width: u32,
        height: u32,
    ) -> Result<(Self, crate::surface::WindowSurface), CompositorError> {
        Self::new_windowed_inner(window, width, height, true, false).await
    }

    /// Create a windowed compositor for the bounded quiescent-efficiency lane.
    ///
    /// This is deliberately separate from normal windowed startup: CI needs a
    /// real WARP/llvmpipe surface, while an operator's overlay must retain the
    /// platform-preferred hardware adapter and transparent-swapchain policy.
    pub async fn new_windowed_constrained(
        window: std::sync::Arc<winit::window::Window>,
        width: u32,
        height: u32,
        overlay: bool,
    ) -> Result<(Self, crate::surface::WindowSurface), CompositorError> {
        Self::new_windowed_inner(window, width, height, overlay, true).await
    }

    async fn new_windowed_inner(
        window: std::sync::Arc<winit::window::Window>,
        width: u32,
        height: u32,
        overlay: bool,
        force_fallback_adapter: bool,
    ) -> Result<(Self, crate::surface::WindowSurface), CompositorError> {
        use crate::surface::WindowSurface;

        // ── Step 1: Create instance with platform-mandated backends ──────────
        // We need the surface before adapter selection so we can pass it as
        // `compatible_surface`. Create a temporary instance first, create the
        // surface, then select the adapter with that surface constraint.
        // On Windows in overlay mode, force Vulkan — DX12 only supports Opaque
        // swapchain alpha mode, which prevents per-pixel transparency.
        let backends = if force_fallback_adapter {
            // The quiescent CI lane proves the software renderer actually used
            // by WARP/llvmpipe, so it must not inherit the production overlay's
            // Vulkan-only transparency workaround.
            wgpu::Backends::all()
        } else if overlay && cfg!(target_os = "windows") {
            tracing::info!("overlay mode: forcing Vulkan backend for transparent swapchain");
            wgpu::Backends::VULKAN
        } else {
            platform_backends()
        };
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });

        // ── Step 2: Create wgpu::Surface from the winit window ───────────────
        // SAFETY: `window` is wrapped in Arc — it outlives the surface because
        // we pass 'static lifetime via Arc<Window>.
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| CompositorError::DeviceCreation(format!("create_surface: {e}")))?;

        // ── Step 3: Select adapter compatible with the surface ────────────────
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: if force_fallback_adapter {
                    wgpu::PowerPreference::LowPower
                } else {
                    wgpu::PowerPreference::HighPerformance
                },
                compatible_surface: Some(&surface),
                force_fallback_adapter,
            })
            .await
            .ok_or(CompositorError::NoAdapter)?;

        let adapter_info = adapter.get_info();
        tracing::info!(
            backend = ?adapter_info.backend,
            device_name = %adapter_info.name,
            vendor = adapter_info.vendor,
            "windowed: GPU adapter selected"
        );

        // ── Step 4: Request device ────────────────────────────────────────────
        // Use downlevel_defaults() for broad compatibility but override
        // max_texture_dimension_2d with the adapter's actual capability.
        // downlevel_defaults() caps this at 2048 which is smaller than
        // common display resolutions (e.g. 2560x1440).  The adapter knows
        // the GPU's true limit; requesting it ensures the surface can be
        // configured at the monitor's native resolution.
        let mut required_limits = wgpu::Limits::downlevel_defaults();
        required_limits.max_texture_dimension_2d = adapter.limits().max_texture_dimension_2d;

        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("tze_hud_compositor_windowed"),
                    required_features: wgpu::Features::empty(),
                    required_limits,
                    memory_hints: wgpu::MemoryHints::default(),
                },
                None,
            )
            .await
            .map_err(|e| CompositorError::DeviceCreation(e.to_string()))?;

        // ── Step 5: Configure the surface ────────────────────────────────────
        let surface_caps = surface.get_capabilities(&adapter);

        // Guard: wgpu surface capabilities must be non-empty on a valid
        // adapter/surface combination. Return a structured error instead of
        // panicking via index [0] so the caller can diagnose driver issues.
        if surface_caps.formats.is_empty() {
            return Err(CompositorError::DeviceCreation(
                "surface reports no supported texture formats — driver or backend issue"
                    .to_string(),
            ));
        }
        if surface_caps.present_modes.is_empty() {
            return Err(CompositorError::DeviceCreation(
                "surface reports no supported present modes — driver or backend issue".to_string(),
            ));
        }
        if surface_caps.alpha_modes.is_empty() {
            return Err(CompositorError::DeviceCreation(
                "surface reports no supported alpha modes — driver or backend issue".to_string(),
            ));
        }

        // Prefer sRGB surface format; fall back to the first available format.
        let surface_format = surface_caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(surface_caps.formats[0]);

        let present_mode = if surface_caps
            .present_modes
            .contains(&wgpu::PresentMode::Fifo)
        {
            wgpu::PresentMode::Fifo // vsync — latency-stable
        } else {
            surface_caps.present_modes[0]
        };

        // Clamp dimensions to the device's maximum supported texture size.
        // Use device.limits() (not adapter.limits()) because the device is
        // created with required_limits=downlevel_defaults(); the actual device
        // limits reflect what the adapter provides subject to those requirements.
        // Some GPUs (e.g. certain Intel/Mesa drivers) report a max of 2048,
        // which is smaller than common display resolutions like 2560x1440.
        //
        // Also guard against zero-size dimensions: wgpu panics if width or
        // height is 0 in surface.configure().  This can happen if inner_size()
        // returned (0,0) on a minimized or not-yet-shown window.
        let max_dim = device.limits().max_texture_dimension_2d;
        let clamped_width = width.min(max_dim).max(1);
        let clamped_height = height.min(max_dim).max(1);
        if clamped_width != width || clamped_height != height {
            tracing::warn!(
                requested_width = width,
                requested_height = height,
                clamped_width,
                clamped_height,
                max_texture_dimension_2d = max_dim,
                "windowed: surface dimensions clamped to device limit"
            );
        }

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: clamped_width,
            height: clamped_height,
            present_mode,
            alpha_mode: surface_caps
                .alpha_modes
                .iter()
                .find(|m| **m == wgpu::CompositeAlphaMode::PreMultiplied)
                .or_else(|| {
                    surface_caps
                        .alpha_modes
                        .iter()
                        .find(|m| **m == wgpu::CompositeAlphaMode::PostMultiplied)
                })
                .copied()
                .unwrap_or(surface_caps.alpha_modes[0]),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        tracing::info!(
            available_alpha_modes = ?surface_caps.alpha_modes,
            selected_alpha_mode = ?config.alpha_mode,
            "windowed: alpha mode selection"
        );
        surface.configure(&device, &config);
        tracing::info!(
            format = ?surface_format,
            present_mode = ?present_mode,
            alpha_mode = ?config.alpha_mode,
            width = clamped_width,
            height = clamped_height,
            "windowed: surface configured"
        );

        // ── Step 6: Create render pipelines (format-aware) ────────────────────
        let pipeline = Self::create_pipeline_with_format(&device, surface_format);
        let clear_pipeline = Self::create_clear_pipeline(&device, surface_format);
        let rounded_rect_pipeline = Self::create_rounded_rect_pipeline(&device, surface_format);
        let rounded_rect_overlay_pipeline =
            Self::create_rounded_rect_overlay_pipeline(&device, surface_format);

        let texture_rect_bind_group_layout = create_texture_rect_bind_group_layout(&device);
        let texture_rect_pipeline =
            create_texture_rect_pipeline(&device, &texture_rect_bind_group_layout, surface_format);
        let image_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("image_linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let surface_factory = crate::surface::SurfaceFactory {
            instance: instance.clone(),
            adapter: adapter.clone(),
            device: device.clone(),
            template: config.clone(),
        };
        let compositor = Self {
            device,
            queue,
            adapter_info: CompositorAdapterInfo::from(adapter_info),
            pipeline,
            clear_pipeline,
            texture_rect_pipeline,
            texture_rect_bind_group_layout,
            image_sampler,
            rounded_rect_pipeline,
            rounded_rect_overlay_pipeline,
            width: clamped_width,
            height: clamped_height,
            frame_number: 0,
            last_animation_frame_at: None,
            #[cfg(any(test, feature = "dev-mode"))]
            work_observation: work_observation::WorkObservation::default(),
            overlay_mode: false,
            safe_mode_overlay: false,
            system_card: None,
            system_card_layout: None,
            control_panel: None,
            control_panel_display: None,
            control_panel_layout: None,
            control_panel_layout_generation: 0,
            closed_notice: None,
            drawn_owner_hidden: Default::default(),
            debug_zone_tints: false,
            degradation_level: DegradationLevel::Nominal,
            degradation_policy: CompositorDegradationPolicy::default(),
            text_rasterizer: None,
            widget_renderer: None,
            text_fit: None,
            resident_ledger: None,
            zone_animation_states: HashMap::new(),
            prev_active_zones: HashMap::new(),
            portal_tile_anim_states: HashMap::new(),
            prev_portal_tile_has_content: HashMap::new(),
            pub_animation_states: HashMap::new(),
            stream_reveal_states: HashMap::new(),
            portal_tile_reveal_states: HashMap::new(),
            // Windowed/live path animates scroll catch-up.
            scroll_smoothers: HashMap::new(),
            scroll_smoothing_enabled: true,
            last_scroll_smooth_at: None,
            token_map: HashMap::new(),
            secondary_zone_tokens: HashMap::new(),
            placed_stack: Default::default(),
            zone_motion: easing::ZoneMotion::from_token_map(&HashMap::new()),
            markdown_primer: crate::markdown::MarkdownPrimer::new(),
            node_key_cache: HashMap::new(),
            markdown_cache_miss_count: std::cell::Cell::new(0),
            markdown_fallback_cache: std::cell::RefCell::new(HashMap::new()),
            markdown_tokens: crate::markdown::MarkdownTokens::default(),
            markdown_tokens_generic: crate::markdown::MarkdownTokens::default(),
            markdown_cache_scene_version: u64::MAX,
            markdown_cache_scene_instance: None,
            truncation_cache_scene_version: u64::MAX,
            truncation_cache_scene_instance: None,
            configured_max_truncation_input_bytes: None,
            font_fallback_wake: Default::default(),
            notification_layouts: Default::default(),
            notification_reveal_frame: Default::default(),
            notification_reveal_measure: None,
            subtitle_layouts: Default::default(),
            status_bar_layouts: Default::default(),
            notification_keyboard_active: false,
            configured_fonts: crate::fonts::FontConfig::default(),
            text_format: None,
            resize_reprime_last_at: None,
            resize_reprime_content_bytes: 0,
            image_bytes: HashMap::new(),
            image_dims: HashMap::new(),
            image_texture_cache: HashMap::new(),
            resident_image_texture_cache: HashMap::new(),
            failed_icon_paths: HashSet::new(),
            local_composer_state: Arc::new(StdMutex::new(None)),
            dock_tooltip: Arc::default(),
            dock_tooltip_current: None,
            composer_visual_layout: Arc::new(StdMutex::new(None)),
            notification_reply_visual_layout: Arc::new(StdMutex::new(None)),
            tile_flow_offsets: HashMap::new(),
            focus_ring_owner_state: Arc::new(StdMutex::new(None)),
            focus_ring_owner: None,
            resize_grip_hover_state: Arc::new(StdMutex::new(None)),
            resize_grip_hover: None,
            tile_close_hover_state: Arc::new(StdMutex::new(None)),
            tile_close_hover: None,
            drag_handle_hover_state: Arc::new(StdMutex::new(None)),
            drag_handle_hover: None,
            local_composer: None,
            composer_caret_blink: Some(image_cache::CARET_BLINK_HALF_PERIOD),
            kept_composer_drafts_state: Arc::new(StdMutex::new(None)),
            kept_composers: Vec::new(),
            composer_caret_blink_start: std::time::Instant::now(),
            composer_caret_rendered_phase: None,
            composer_layout: image_cache::ComposerLayout::default(),
            display_layout: crate::display::DisplayLayout::default(),
            surface_factory: Some(surface_factory),
        };

        let window_surface = WindowSurface::new(surface, config);
        Ok((compositor, window_surface))
    }

    /// Identity of the adapter selected when this compositor was created.
    pub fn adapter_info(&self) -> &CompositorAdapterInfo {
        &self.adapter_info
    }

    /// Factory for the surfaces of additional display windows; `None` for a
    /// headless compositor.
    pub fn surface_factory(&self) -> Option<crate::surface::SurfaceFactory> {
        self.surface_factory.clone()
    }

    /// Install the display layout zones resolve against (see
    /// [`crate::display::DisplayLayout`]).
    pub fn set_display_layout(&mut self, layout: crate::display::DisplayLayout) {
        if let Some(fit) = &self.text_fit {
            fit.set_display_layout(layout.clone());
        }
        self.display_layout = layout;
    }

    /// Keep `fit` measuring with what this compositor draws with: its token
    /// map, display layout and widget SVGs, now and after every change.
    pub fn attach_text_fit(&mut self, fit: Arc<TextFitMeasurer>) {
        fit.set_display_layout(self.display_layout.clone());
        fit.set_tokens(self.token_map.clone());
        if let Some(bytes) = self.configured_max_truncation_input_bytes {
            fit.set_max_truncation_input_bytes(bytes);
        }
        if let Some(renderer) = &mut self.widget_renderer {
            renderer.set_text_fit(Arc::clone(&fit));
        }
        self.text_fit = Some(fit);
    }

    /// Resolve a zone's geometry in canvas (scene) pixels: against its
    /// assigned display when that display is connected, else against the
    /// canvas `sw`×`sh`.
    pub(super) fn zone_geometry(
        &self,
        zone_name: &str,
        policy: &GeometryPolicy,
        sw: f32,
        sh: f32,
    ) -> (f32, f32, f32, f32) {
        zone_geometry_in(&self.display_layout, zone_name, policy, sw, sh)
    }

    /// Resolve `stack`'s tokens through [`Self::zone_tokens`] until the
    /// returned guard drops, so a card placed on another display draws, lays
    /// out and fits at that monitor's scale.
    pub(super) fn tokens_for_stack(&self, stack: &ZoneStack<'_>) -> StackTokens<'_> {
        *self.placed_stack.borrow_mut() = stack
            .display
            .as_ref()
            .map(|_| (stack.name.clone(), stack.token_key().into_owned()));
        StackTokens(&self.placed_stack)
    }

    /// Shown zone stacks in paint order; see [`zone_stacks_in`].
    pub(super) fn zone_stacks<'a>(&self, scene: &'a SceneGraph) -> Vec<ZoneStack<'a>> {
        zone_stacks_in(&self.display_layout, scene)
    }

    /// A stack's bounds; see [`stack_geometry_in`].
    pub(super) fn stack_geometry(
        &self,
        stack: &ZoneStack<'_>,
        policy: &GeometryPolicy,
        sw: f32,
        sh: f32,
    ) -> (f32, f32, f32, f32) {
        stack_geometry_in(&self.display_layout, stack, policy, sw, sh)
    }

    /// Attempt a recovery transition queued by a real window-surface acquire
    /// failure.
    ///
    /// The compositor owns the `wgpu::Device`, so this is the only production
    /// seam that may turn a `Lost`/`Outdated` acquire result into a configured
    /// surface. The detailed outcome remains private to this crate; callers
    /// receive only the control result needed to repaint or terminate safely.
    pub fn attempt_pending_surface_recovery(
        &mut self,
        surface: &WindowSurface,
    ) -> WindowSurfaceRecoveryStatus {
        let Some(outcome) = surface.attempt_pending_recovery(&self.device) else {
            return WindowSurfaceRecoveryStatus::default();
        };

        match outcome {
            SurfaceRecoveryOutcome::Reconfigured { trigger } => {
                let (width, height) = surface.size();
                self.width = width;
                self.height = height;
                tracing::info!(
                    ?trigger,
                    width,
                    height,
                    "window surface recovery reconfigured successfully"
                );
                WindowSurfaceRecoveryStatus::Reconfigured
            }
            SurfaceRecoveryOutcome::Terminal { trigger } => {
                tracing::error!(
                    ?trigger,
                    "window surface recovery reached a terminal failure"
                );
                WindowSurfaceRecoveryStatus::Terminal
            }
        }
    }

    /// Create a render pipeline targeting a specific texture format.
    ///
    /// This is the canonical pipeline constructor. Both `create_pipeline`
    /// (headless, fixed format) and `create_pipeline_with_format` (windowed,
    /// dynamic swapchain format) delegate here to avoid duplicating the
    /// pipeline descriptor.
    ///
    /// `label_prefix` is prepended to debug labels so GPU profilers can
    /// distinguish headless vs windowed pipelines.
    fn create_pipeline_inner(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        label_prefix: &str,
    ) -> wgpu::RenderPipeline {
        use crate::pipeline::{RECT_SHADER, RectVertex};

        let shader_label = format!("{label_prefix}rect_shader");
        let layout_label = format!("{label_prefix}rect_pipeline_layout");
        let pipeline_label = format!("{label_prefix}rect_pipeline");

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(&shader_label),
            source: wgpu::ShaderSource::Wgsl(RECT_SHADER.into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(&layout_label),
            bind_group_layouts: &[],
            push_constant_ranges: &[],
        });

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&pipeline_label),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[RectVertex::desc()],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }

    /// Create a render pipeline targeting a dynamic swapchain format.
    ///
    /// Called by `new_windowed` so the pipeline matches the negotiated
    /// surface format (which varies by platform/driver).
    fn create_pipeline_with_format(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        Self::create_pipeline_inner(device, format, "windowed_")
    }

    /// Create a pipeline with no blending — writes RGBA directly.
    /// Used to clear the framebuffer to transparent in overlay mode.
    fn create_clear_pipeline(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        use crate::pipeline::{RECT_SHADER, RectVertex};
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("clear_shader"),
            source: wgpu::ShaderSource::Wgsl(RECT_SHADER.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("clear_pipeline_layout"),
            bind_group_layouts: &[],
            push_constant_ranges: &[],
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("clear_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[RectVertex::desc()],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None, // No blending — direct RGBA write
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }

    /// Create a render pipeline for headless mode (`Rgba8UnormSrgb`).
    fn create_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
        Self::create_pipeline_inner(device, wgpu::TextureFormat::Rgba8UnormSrgb, "")
    }

    /// Create the SDF rounded-rectangle pipeline for the given output format.
    ///
    /// Uses `ROUNDED_RECT_SHADER` and `RoundedRectVertex::desc()`.
    /// Alpha blending is enabled (standard source-over) so rounded corners
    /// composite correctly over any background.
    ///
    /// This pipeline is used in `encode_rounded_rect_pass` for zones whose
    /// `RenderingPolicy` has `backdrop_radius` set.
    fn create_rounded_rect_pipeline(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rounded_rect_shader"),
            source: wgpu::ShaderSource::Wgsl(ROUNDED_RECT_SHADER.into()),
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rounded_rect_pipeline_layout"),
            bind_group_layouts: &[],
            push_constant_ranges: &[],
        });

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rounded_rect_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[RoundedRectVertex::desc()],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }

    /// Create the SDF rounded-rectangle pipeline for overlay / premultiplied-alpha mode.
    ///
    /// Uses `ROUNDED_RECT_OVERLAY_SHADER` (which scales all four RGBA channels by
    /// SDF coverage) and `BlendState::PREMULTIPLIED_ALPHA_BLENDING`.  Selected by
    /// `encode_rounded_rect_pass` when `self.overlay_mode` is true.
    ///
    /// In overlay mode vertex colors are premultiplied by `gpu_color`; the shader
    /// must therefore output `(rgb * cov, a * cov)` so the premultiplied blend
    /// equation applies coverage exactly once without double-multiplying alpha.
    fn create_rounded_rect_overlay_pipeline(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rounded_rect_overlay_shader"),
            source: wgpu::ShaderSource::Wgsl(ROUNDED_RECT_OVERLAY_SHADER.into()),
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rounded_rect_overlay_pipeline_layout"),
            bind_group_layouts: &[],
            push_constant_ranges: &[],
        });

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rounded_rect_overlay_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[RoundedRectVertex::desc()],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }

    /// The tokens `zone` draws with: its monitor's px per dp when it is
    /// placed on a secondary at another scale, else `token_map`.
    pub(crate) fn zone_tokens(&self, zone: &str) -> &HashMap<String, String> {
        if let Some((placed_zone, key)) = self.placed_stack.borrow().as_ref()
            && placed_zone == zone
        {
            return self
                .secondary_zone_tokens
                .get(key)
                .unwrap_or(&self.token_map);
        }
        self.secondary_zone_tokens
            .get(zone)
            .unwrap_or(&self.token_map)
    }

    /// Replace the resolved startup/theme token map and invalidate retained
    /// style, layout and font state that depends on it. Missing notification
    /// and alert roles use their canonical token defaults.
    pub fn set_token_map(&mut self, map: HashMap<String, String>) {
        self.zone_motion = easing::ZoneMotion::from_token_map(&map);
        // A focused composer keeps its focus and draft; only the blink
        // changes (a steady caret from the next frame when blinking is off).
        self.composer_caret_blink = image_cache::caret_blink_from_tokens(&map);
        // `font.sans` / `font.mono` / `font.serif` (and the runtime-set fonts
        // dir, `fonts::RUNTIME_FONTS_DIR_KEY`) select the
        // font roles; a no-op unless they changed (see `set_font_config`).
        self.set_font_config(crate::fonts::FontConfig::from_token_map(&map));
        // Rebuild markdown tokens from the new map so heading weights, link
        // colors, and code family are in sync with the current theme.
        // Clear the markdown cache so existing entries are re-parsed with the
        // new token values on the next prime() call.
        self.markdown_tokens =
            crate::markdown::MarkdownTokens::from_token_map_scoped(&map, MarkdownScope::Portal);
        // Resolve the non-portal (generic) scope too so per-tile token selection
        // is correct the moment a non-portal markdown surface is introduced
        //. In v1 this set is never selected (the portal transcript
        // is the sole governed markdown surface).
        self.markdown_tokens_generic =
            crate::markdown::MarkdownTokens::from_token_map_scoped(&map, MarkdownScope::Generic);
        self.markdown_primer.reset();
        // Clear the per-node key cache: it will be repopulated by the next
        // prime_markdown_cache call once the version sentinel fires.
        self.node_key_cache.clear();
        // Reset the version sentinel so the next prime_markdown_cache call
        // re-parses all nodes with the updated tokens, even if scene.version
        // has not changed since the last prime.
        self.markdown_cache_scene_version = u64::MAX;
        self.markdown_cache_scene_instance = None;

        // Clear the truncation cache: a token-map change can alter font metrics
        // (monospace vs. sans-serif substitution, heading-scale changes) which
        // affects the shaped width and thus the truncation point.  Re-prime
        // unconditionally on the next frame.
        if let Some(rasterizer) = &mut self.text_rasterizer {
            rasterizer.truncation_cache.clear();
        }
        self.truncation_cache_scene_version = u64::MAX;
        self.truncation_cache_scene_instance = None;

        self.secondary_zone_tokens = tze_hud_config::tokens::secondary_zone_tokens(&map);
        if let Some(fit) = &self.text_fit {
            fit.set_tokens(map.clone());
        }
        self.token_map = map;
        // The panel is token-styled: re-lay it out on the next frame.
        self.control_panel_layout = None;
        self.system_card_layout = None;
        // Token-substitution failures in ensure_icon_texture are tied to the
        // token map state, not to the SVG file on disk.  Clearing the negative
        // cache here lets icons that previously failed due to a missing token
        // be retried with the updated map (e.g. on hot-reload or late init).
        self.failed_icon_paths.clear();
    }

    /// Drain any pending [`LocalComposerState`] update from the shared handle.
    ///
    /// Called once per frame at the top of the compositor render loop.
    ///
    /// - `Some(Some(state))` in the slot → update `self.local_composer`.
    /// - `Some(None)` in the slot → clear `self.local_composer` (composer
    ///   deactivated by blur / submit / cancel).
    /// - `None` in the slot → no update; keep the current frame state so the
    ///   overlay persists between keystrokes.
    ///
    /// Taking the value (`.take()`) resets the slot to `None` so the
    /// same update is not applied twice.
    ///
    /// Returns `true` when a new draft (keystroke / caret move) was applied.
    pub(crate) fn drain_local_composer_state(&mut self) -> bool {
        self.drain_kept_composer_drafts();
        let new_draft = apply_composer_slot(&self.local_composer_state, &mut self.local_composer);
        if new_draft {
            // Reset the blink phase so the caret is solid right after typing or
            // moving the caret (standard editor behavior).
            self.composer_caret_blink_start = std::time::Instant::now();
        }
        // Latest-wins read of the focus-ring owner: a plain overwrite,
        // so a momentary lock contention simply keeps the prior owner this frame.
        if let Ok(slot) = self.focus_ring_owner_state.lock() {
            self.focus_ring_owner = *slot;
        }
        // Latest-wins read of the resize-grip hover target: the same
        // plain overwrite as the focus-ring owner, so momentary lock contention
        // simply keeps the prior hover state for this frame.
        if let Ok(slot) = self.resize_grip_hover_state.lock() {
            self.resize_grip_hover = *slot;
        }
        if let Ok(slot) = self.tile_close_hover_state.lock() {
            self.tile_close_hover = *slot;
        }
        if let Ok(slot) = self.drag_handle_hover_state.lock() {
            self.drag_handle_hover = *slot;
        }
        new_draft
    }

    /// Apply a pending kept-draft set; returns whether one was delivered.
    pub(crate) fn drain_kept_composer_drafts(&mut self) -> bool {
        let Some(kept) = self
            .kept_composer_drafts_state
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        else {
            return false;
        };
        self.kept_composers = kept
            .into_iter()
            .map(|(node_id, text)| LocalComposerState {
                text,
                cursor_byte: 0,
                selection_anchor: 0,
                at_capacity: false,
                node_id,
                placeholder: None,
                preedit: None,
                preedit_range: None,
            })
            .collect();
        true
    }

    /// The composers drawn this frame with their layouts: the focused echo,
    /// then each kept draft as one unscrolled line.
    pub(crate) fn drawn_composers(
        &self,
    ) -> impl Iterator<Item = (&LocalComposerState, image_cache::ComposerLayout)> {
        let focused = self.local_composer.as_ref();
        let kept = self
            .kept_composers
            .iter()
            .filter(move |kept| focused.is_none_or(|cs| cs.node_id != kept.node_id))
            .map(|kept| (kept, image_cache::ComposerLayout::default()));
        focused
            .map(|cs| (cs, self.composer_layout))
            .into_iter()
            .chain(kept)
    }

    /// Drain the local composer echo slot and report whether the idle render
    /// gate must render this frame on the composer's behalf.
    ///
    /// The windowed frame loop calls this **before** the gate decides whether to
    /// skip the build/encode/present pass. Two composer effects are driven purely
    /// off out-of-band state that never bumps `scene.version`, so the gate would
    /// otherwise freeze them, violating local feedback:
    ///
    /// 1. **Local draft echo.** A keystroke writes the `local_composer_state`
    ///    slot; the draft is only applied by draining it (the `local_composer`
    ///    field is populated *here*, not by the scene diff). Draining before the
    ///    gate is what makes a pending echo observable to the gate — otherwise it
    ///    would only ever be drained inside `render_frame`, which the gate may
    ///    skip (chicken-and-egg).
    /// 2. **Caret blink.** While a composer is focused the caret toggles off the
    ///    wall clock ([`caret_visible_at`]). The gate is dirty only when the
    ///    phase differs from the last one it reported, so an idle focused
    ///    composer renders once per toggle (see
    ///    [`Compositor::next_animation_deadline`], which schedules the wake), not
    ///    every frame.
    ///
    /// Returns `true` for a pending echo, a caret-phase toggle, a composer
    /// activating, and the single frame on which it deactivates (so the overlay
    /// is cleared from the screen); `false` otherwise, including an idle focused
    /// composer between toggles.
    ///
    /// [`caret_visible_at`]: image_cache::caret_visible_at
    pub fn drain_local_composer_and_needs_render(&mut self) -> bool {
        let kept_changed = self.drain_kept_composer_drafts();
        let was_active = self.local_composer.is_some() && !self.notification_keyboard_active;
        let previous_focus_ring_owner = self.focus_ring_owner;
        let previous_resize_grip_hover = self.resize_grip_hover;
        let previous_tile_close_hover = self.tile_close_hover;
        let previous_drag_handle_hover = self.drag_handle_hover;
        let draft_applied = self.drain_local_composer_state();
        let is_active = self.local_composer.is_some() && !self.notification_keyboard_active;
        // The caret only changes pixels when its phase flips; between toggles an
        // idle focused composer costs nothing (`next_animation_deadline` wakes us
        // at the next toggle).
        let caret_visible = is_active.then(|| {
            image_cache::caret_visible_at(
                self.composer_caret_blink_start.elapsed(),
                self.composer_caret_blink,
            )
        });
        let caret_toggled = caret_visible != self.composer_caret_rendered_phase;
        self.composer_caret_rendered_phase = caret_visible;
        // `draft_applied` → pending echo / caret move.
        // `was_active != is_active` → activation, and the deactivation frame that
        //                clears the overlay drawn last frame.
        draft_applied
            || kept_changed
            || was_active != is_active
            || caret_toggled
            || previous_tile_close_hover != self.tile_close_hover
            || previous_drag_handle_hover != self.drag_handle_hover
            || focus_or_grip_changed(
                previous_focus_ring_owner,
                self.focus_ring_owner,
                previous_resize_grip_hover,
                self.resize_grip_hover,
            )
    }

    /// Prime the markdown parse cache for all [`TextMarkdownNode`] nodes in the scene.
    ///
    /// **Call site**: this must be called by the **runtime at Stage 4 (scene
    /// commit time)**, before `render_frame` or `render_frame_headless` is
    /// invoked.  Callers are responsible for measuring the cost and recording it
    /// as `FrameTelemetry::markdown_prime_us`.
    ///
    /// The method is gated internally on `scene.version` so repeated calls on
    /// unchanged scenes are no-ops (constant-time, no allocation).
    ///
    /// After this call returns, the frame pipeline can consume cached results via
    /// [`MarkdownCache::get_by_key`] with zero parse cost — satisfying the
    /// "parse-on-commit, zero per-frame parse cost" contract.
    ///
    /// The method also evicts cache entries for content no longer referenced by
    /// any scene node, keeping the cache bounded to the live node set.
    ///
    /// [`TextMarkdownNode`]: tze_hud_scene::types::TextMarkdownNode
    /// Cumulative per-frame text `shape_until_scroll` count.
    ///
    /// Zero when no text renderer is initialised. Tests use it to prove that
    /// a pure scroll or an unchanged frame performs no re-shapes.
    #[cfg(any(test, feature = "dev-mode"))]
    pub(crate) fn text_shape_call_count(&self) -> u64 {
        self.text_rasterizer
            .as_ref()
            .map(|r| r.shape_call_count())
            .unwrap_or(0)
    }

    /// Cumulative markdown-cache-miss count on the render path. See
    /// [`Self::markdown_cache_miss_count`]'s field doc for what a nonzero,
    /// growing count means. Read by tests; the field itself keeps counting
    /// for the `tracing::warn!` at its increment in `text.rs`.
    #[cfg(test)]
    pub(crate) fn markdown_cache_miss_count(&self) -> u64 {
        self.markdown_cache_miss_count.get()
    }

    pub fn prime_markdown_cache(&mut self, scene: &SceneGraph) {
        use tze_hud_scene::types::NodeData;

        // Skip if the scene has not changed since we last primed. Checks the
        // scene INSTANCE identity alongside the version number:
        // `version` restarts at 0 for every newly constructed `SceneGraph`, so
        // comparing it alone cannot tell "the same scene, unchanged" apart from
        // "a different scene instance that happens to have reached the same
        // version number" (a `Compositor` reused across independently
        // constructed `SceneGraph`s — e.g. scenario-style benchmarks/tests —
        // hits this). A mismatched instance always forces a re-prime.
        if self.markdown_cache_scene_instance == Some(scene.instance_id)
            && scene.version == self.markdown_cache_scene_version
        {
            return;
        }
        self.markdown_cache_scene_version = scene.version;
        self.markdown_cache_scene_instance = Some(scene.instance_id);
        // A fresh commit-time prime is about to rebuild the authoritative
        // snapshot for every live node — any entries parked in the fallback
        // self-heal cache are superseded now, so drop them rather
        // than let them shadow stale content or grow unbounded.
        self.markdown_fallback_cache.borrow_mut().clear();

        // Snapshot the current cache once so we can decide, per node, whether
        // its content still needs parsing.  Already-cached entries are carried
        // forward by the primer without re-cloning their source string
        //; only cache misses ship their `Arc<str>` content.
        let current = self.markdown_primer.load();

        // Build the complete live job set and repopulate the per-node key cache
        // in the same pass — eliminating per-frame re-hashes in
        // collect_text_items_from_node.
        let mut jobs: Vec<crate::markdown::PrimeJob> = Vec::new();

        // Rebuild the node key cache for this scene version.
        self.node_key_cache.clear();

        // Classify markdown nodes by scope: a node under a governed
        // portal surface (a tile with a scroll config) resolves the portal token
        // set; every other markdown node resolves the generic set.  The chosen
        // token identity is folded into the cache key, so the two scopes never
        // collide on identical content.  In v1 every markdown node lives under a
        // portal tile, so `generic` is unused and behavior is identical to before
        // per-tile scoping.
        let portal_node_ids = portal_markdown_node_ids(scene);
        // One `Arc` per scope, cloned by refcount bump onto each job.
        let portal_tokens = std::sync::Arc::new(self.markdown_tokens.clone());
        let generic_tokens = std::sync::Arc::new(self.markdown_tokens_generic.clone());

        for (node_id, node) in scene.nodes.iter() {
            if let NodeData::TextMarkdown(tm) = &node.data {
                let tokens = if portal_node_ids.contains(node_id) {
                    &portal_tokens
                } else {
                    &generic_tokens
                };
                let key = crate::markdown::MarkdownCache::compute_key(&tm.content, tokens);
                // Store the precomputed key so the frame path can look it up
                // in O(1) without re-hashing content.
                self.node_key_cache.insert(*node_id, key);
                // Attach content only for cache misses; hits carry forward by
                // key with no source clone.
                let content = if current.get_by_key(&key).is_none() {
                    Some(std::sync::Arc::<str>::from(tm.content.as_str()))
                } else {
                    None
                };
                jobs.push(crate::markdown::PrimeJob {
                    key,
                    content,
                    tokens: std::sync::Arc::clone(tokens),
                });
            }
        }

        // Hand the complete live set to the primer.  It parses any missing
        // content (inline for small payloads, on the background thread for large
        // ones) with each job's own scoped tokens, atomically swaps in the new
        // snapshot, and evicts dead entries implicitly (the new snapshot is
        // exactly the live set).  Ordering against a late background result is
        // handled by the primer's own internal epoch — it no longer
        // takes `scene.version`, which is only monotonic within one `SceneGraph`
        // instance's lifetime and previously caused legitimate results to be
        // silently dropped when a `Compositor` was reused across scenes.
        self.markdown_primer.prime(jobs);
    }

    /// Load the current markdown parse-cache snapshot lock-free.
    ///
    /// Render-path callers use this to read [`ParsedMarkdown`] via
    /// [`MarkdownCache::get_by_key`].  The returned [`Arc`] pins the snapshot for
    /// the duration of the borrow, so a concurrent background swap cannot free it
    /// mid-read.  Hold it across a traversal (it is a cheap atomic load) rather
    /// than re-loading per node.
    ///
    /// [`MarkdownCache::get_by_key`]: crate::markdown::MarkdownCache::get_by_key
    /// [`ParsedMarkdown`]: crate::markdown::ParsedMarkdown
    #[inline]
    pub(crate) fn markdown_cache(&self) -> std::sync::Arc<crate::markdown::MarkdownCache> {
        self.markdown_primer.load()
    }

    /// Bytes in current full portal documents whose exact paint buffers have
    /// actually been shaped. Read-only: never shapes or primes to satisfy a test.
    #[cfg(any(test, feature = "dev-mode"))]
    pub fn prepared_portal_content_bytes(&self, scene: &SceneGraph) -> Option<usize> {
        if self.markdown_cache_scene_instance != Some(scene.instance_id)
            || self.markdown_cache_scene_version != scene.version
        {
            return None;
        }
        let rasterizer = self.text_rasterizer.as_ref()?;
        let items =
            self.collect_text_items(scene, scene.display_area.width, scene.display_area.height);
        let documents: Vec<_> = items
            .iter()
            .filter(|item| item.bounds_height == f32::MAX)
            .collect();
        if documents.is_empty()
            || documents
                .iter()
                .any(|item| !rasterizer.has_shaped_document(item))
        {
            return None;
        }
        Some(documents.iter().map(|item| item.text.len()).sum())
    }

    /// Prime the ellipsis-truncation cache for all `TextOverflow::Ellipsis` items
    /// currently in the scene.
    ///
    /// Must be called **at content-commit time** (when `scene.version` changes),
    /// never on the per-frame render path.  The method is gated internally on
    /// `scene.version` so repeated calls on unchanged scenes are no-ops.
    ///
    /// After this call, `prepare_text_items` resolves each Ellipsis item in O(1)
    /// via `TruncationCache::get_by_key` — satisfying the "stable-shape-caching"
    /// contract.
    ///
    /// # Mid-drag cadence
    ///
    /// When a portal tile is resized (hotkey or pointer drag), `scene.version`
    /// increments on every geometry change.  Because `truncate_line_to_ellipsis`
    /// is O(n) in content length, re-priming every frame during a fast drag
    /// would blow the Stage 5 / Stage 6 frame budget on large content.
    ///
    /// The adaptive cadence gate caps re-primes to at most once per the
    /// content-length-derived interval (see [`adaptive_reprime_interval_ms`])
    /// while guaranteeing that every distinct intermediate geometry is
    /// *eventually* reflected — not only at drag-end.  When the geometry
    /// settles (scene.version stops changing), the last geometry is primed on
    /// the next frame after the interval elapses.
    pub fn prime_truncation_cache(&mut self, scene: &SceneGraph) {
        // Skip if the scene has not changed since we last primed. Checks the
        // scene INSTANCE identity alongside the version number —
        // see `Compositor::markdown_cache_scene_instance`'s doc for why
        // `scene.version` alone is not a reliable "unchanged" signal across
        // independently-constructed `SceneGraph`s sharing one `Compositor`.
        let same_instance = self.truncation_cache_scene_instance == Some(scene.instance_id);
        if same_instance && scene.version == self.truncation_cache_scene_version {
            return;
        }

        // ── Adaptive mid-drag cadence gate ─────────────────────────────
        // When geometry changes rapidly (bounds updates from resize), cap the
        // re-prime rate to an adaptive interval derived from the total byte
        // count of Ellipsis text content visible in the scene.  This avoids
        // per-frame O(n) shaping cost on large content while keeping truncation
        // visually responsive for short/cheap content.
        //
        // Strategy: if a prime ran within the adaptive interval, defer — leave
        // the sentinel unchanged so the next frame will retry.  When the
        // interval has elapsed (or this is the very first prime), proceed.
        //
        // The adaptive interval is derived from `resize_reprime_content_bytes`,
        // which holds the total content bytes from the *last* successful prime.
        // Using the cached value keeps this check O(1) with no scene traversal
        // on deferred frames (frame-loop contract: the adaptive decision itself
        // must be cheap).
        //
        // This guarantees:
        //  a) The first geometry change in each interval triggers an immediate
        //     re-prime (the TruncationKey includes bounds, so the new geometry
        //     will be primed on first visit).
        //  b) Intermediate geometries *between* interval ticks are not orphaned:
        //     the sentinel is not updated on a defer, so the most-recent
        //     scene.version is always picked up on the next allowed tick.
        //  c) At drag-end (geometry settles), the final geometry is primed on the
        //     next tick after the interval elapses — completing the re-resolution
        //
        // The cadence gate is bypassed when the sentinel is `u64::MAX` (a forced
        // re-prime requested by `set_token_map` or initialisation) so that token/
        // font-metric changes are always reflected immediately regardless of resize
        // cadence. Also bypassed on a scene-instance mismatch: a
        // brand-new `SceneGraph` handed to a reused `Compositor` must never be
        // treated as "mid-drag on the same scene" just because its version
        // number happens to fall inside the debounce window.
        let dock_captions = self
            .dock_draw_display(
                scene,
                &crate::display::FrameTarget::primary(self.width, self.height),
            )
            .map_or_else(Vec::new, |display| {
                self.dock_caption_items_for_cache(scene, display)
            });
        let forced_prime = self.truncation_cache_scene_version == u64::MAX || !same_instance;
        let interval_ms = adaptive_reprime_interval_ms(self.resize_reprime_content_bytes);
        if !forced_prime
            && self
                .resize_reprime_last_at
                .is_some_and(|last| last.elapsed() < std::time::Duration::from_millis(interval_ms))
        {
            // Within the debounce window: defer, do not update the sentinel.
            tracing::trace!(
                scene_version = scene.version,
                interval_ms,
                content_bytes = self.resize_reprime_content_bytes,
                "prime_truncation_cache: mid-drag cadence defer (within adaptive interval)"
            );
            // A short session rename can have only one render wake. Prime its
            // caption with the current bounds even while portal resize work waits.
            if !dock_captions.is_empty()
                && let Some(rasterizer) = self.text_rasterizer.as_mut()
            {
                rasterizer.prime_truncation_cache(&dock_captions);
            }
            return;
        }

        // Build the set of TextItems with Ellipsis overflow that are currently
        // reachable in the scene.  We need TextItem geometry, which is the same
        // geometry produced by `collect_text_items_from_node`.  Rather than
        // duplicating that traversal here, we ask each tile's node tree for its
        // Ellipsis TextMarkdownNodes and reconstruct the same geometry that
        // `collect_text_items_from_node` would compute.
        //
        // NOTE: the scene-version sentinel is updated only after confirming the
        // rasterizer is available.  If we returned early here (rasterizer = None)
        // while recording the version, subsequent frames would skip priming even
        // once the rasterizer is initialized — until the scene changes again.
        if self.text_rasterizer.is_none() {
            return; // text renderer not yet initialized; retry next version change
        }

        // Commit-time truncation precedes frame geometry. Resolve action rows
        // with the live rasterizer fonts first, so visible slots and text keys
        // already match the draw pass (including uploaded-font fallback).
        self.prime_notification_layouts(scene, scene.display_area.width, scene.display_area.height);
        self.prime_subtitle_layout(scene, scene.display_area.width, scene.display_area.height);
        self.prime_status_bar_layouts(scene, scene.display_area.width, scene.display_area.height);

        // Zone StreamText items are not produced by the tile-node walk below, so
        // prime them separately.  Without this, an overflowing streaming zone
        // would hit the render path with no cache entry and fall back to raw
        // clipping (head-anchored), never showing the tail. Zone
        // geometry resolves against the scene's display area — kept in sync with
        // the surface size (windowed.rs::sync_scene_display_area), so the primed
        // geometry matches what `collect_text_items` produces on the frame path.
        //
        // Computed here (before the &mut self.text_rasterizer borrow below) so
        // the &self collector does not conflict with that borrow.
        let mut zone_ellipsis_items = self.collect_zone_stream_text_ellipsis_items(
            scene,
            scene.display_area.width,
            scene.display_area.height,
        );

        // Notification bands and action labels share draw geometry and the
        // bounded ellipsis machinery.
        zone_ellipsis_items.extend(self.collect_notification_ellipsis_items(
            scene,
            scene.display_area.width,
            scene.display_area.height,
        ));

        // Record the version and timestamp now that priming will proceed.
        self.truncation_cache_scene_version = scene.version;
        self.truncation_cache_scene_instance = Some(scene.instance_id);
        self.resize_reprime_last_at = Some(std::time::Instant::now());

        // Resolve the resize font clamp range BEFORE the &mut text_rasterizer
        // borrow below — the ellipsis collector applies the same
        // viewer-local font scaling as the render path so truncation keys match.
        let font_clamp = self.portal_font_clamp_range();

        // Transcript optimal-measure cap: resolve once and apply the
        // SAME clamp the render path (`collect_text_items_from_node`) applies, so
        // the primed truncation key (which includes `bounds_width`) matches what
        // gets shaped. Gated per-tile to portal surfaces below.
        let transcript_max_measure_px = resolve_transcript_max_measure_px(&self.token_map);

        let policy_visible_tiles = self.policy_visible_tiles(scene);

        // Safe: checked is_none() above and returned; rasterizer stays Some
        // (this method holds &mut self exclusively).
        let rasterizer = self
            .text_rasterizer
            .as_mut()
            .expect("text rasterizer presence checked above");

        // Load the markdown snapshot once (lock-free atomic load) and pin it for
        // the whole traversal — a concurrent background swap cannot free it
        // mid-read.
        let markdown_cache = self.markdown_primer.load();
        let mut live_items: Vec<crate::text::TextItem> = Vec::new();
        for tile in policy_visible_tiles {
            let tile_x = tile.bounds.x;
            let tile_y = tile.bounds.y;
            // Determine whether this tile is currently following its tail.
            // Use the shared helper so this computation is identical to
            // collect_text_items_from_node.
            let at_tail = tile_at_tail_for_ellipsis(tile.id, scene);
            // Per-tile token scope: a portal surface (scrollable
            // tile) resolves the portal token set; any other markdown surface
            // resolves the generic set.  The whole subtree shares the tile's
            // scope, so select once and thread it down the recursion.
            let is_portal_surface = scene.tile_scroll_config(tile.id).is_some();
            let md_tokens = if is_portal_surface {
                &self.markdown_tokens
            } else {
                &self.markdown_tokens_generic
            };
            // Only portal surfaces are transcripts; pass 0.0 (no clamp) for
            // other markdown tiles so the collector is a no-op there. Mirrors
            // the render-path gate in `collect_text_items`.
            let transcript_measure_px = if is_portal_surface {
                transcript_max_measure_px
            } else {
                0.0
            };
            if let Some(root_id) = tile.root_node {
                // Per-part portal-surface consumption: mirror the
                // render path so the primed truncation keys (measure + viewport)
                // match. `None` → legacy tile-level behavior.
                let part_index = portal_part_index(scene, tile.id);
                collect_ellipsis_text_items_from_node(
                    root_id,
                    scene,
                    tile.id,
                    tile_x,
                    tile_y,
                    at_tail,
                    &markdown_cache,
                    &self.node_key_cache,
                    md_tokens,
                    font_clamp,
                    transcript_measure_px,
                    part_index,
                    None,
                    &mut live_items,
                );
            }
        }

        // Append the zone StreamText/notification Ellipsis items computed before the
        // rasterizer borrow (see comment above) so they are primed alongside the
        // tile-node items.
        live_items.extend(zone_ellipsis_items);

        // Update the cached content byte count for the adaptive cadence gate on
        // the *next* call.  Summing item lengths is O(n) in item count here, but
        // this only runs when a prime is allowed (not on every deferred frame),
        // so it stays within the prime-time O(n) budget.
        self.resize_reprime_content_bytes = live_items.iter().map(|item| item.text.len()).sum();
        live_items.extend(dock_captions);

        let mut live_keys = rasterizer.prime_truncation_cache(&live_items);

        // Evict stale truncation entries for nodes/geometry no longer in the scene.
        //
        // Deduplicate live_keys before the length comparison: duplicate scene
        // items (same content + geometry) produce the same TruncationKey.
        // Without dedup, `live_keys.len()` may exceed the number of distinct
        // cache entries, causing the `len > live_keys.len()` condition to be
        // false even when stale entries exist — a memory leak.
        live_keys.sort_unstable();
        live_keys.dedup();
        if rasterizer.truncation_cache.len() > live_keys.len() {
            rasterizer.truncation_cache.evict_except(&live_keys);
        }
    }

    /// Scan the scene graph for all StaticImage resources, ensure their GPU
    /// textures are uploaded, and return the set of referenced `ResourceId`s.
    ///
    /// This method uploads textures for tile-backed static images directly,
    /// and for zone-publication images when dimensions can be inferred from
    /// registered RGBA bytes.
    ///
    /// The returned `HashSet<ResourceId>` should be passed to
    /// [`Compositor::evict_unused_image_textures`] once per frame so that
    /// stale cache entries are reclaimed and the cache does not grow without
    /// bound across frames.
    ///
    /// Content the owner hid still counts: its bytes must survive until it is
    /// shown again.
    fn scene_image_resource_ids(scene: &SceneGraph) -> HashSet<ResourceId> {
        let mut referenced = HashSet::new();
        for node in scene.nodes.values() {
            if let NodeData::StaticImage(img) = &node.data {
                referenced.insert(img.resource_id);
            }
        }
        for publishes in scene.zone_registry.active_publishes.values() {
            for record in publishes {
                match &record.content {
                    ZoneContent::StaticImage(resource_id) if record.resident_raster.is_none() => {
                        referenced.insert(*resource_id);
                    }
                    ZoneContent::Notification(payload) if !payload.icon.is_empty() => {
                        if let Some(resource_id) = parse_notification_icon(&payload.icon) {
                            referenced.insert(resource_id);
                        }
                    }
                    _ => {}
                }
            }
        }
        referenced
    }

    fn scene_resident_image_resource_ids(scene: &SceneGraph) -> HashSet<ResourceId> {
        scene
            .zone_registry
            .active_publishes
            .values()
            .flatten()
            .filter_map(|record| record.resident_raster.as_ref())
            .filter(|source| source.is_authorized())
            .map(|source| source.resource_id())
            .collect()
    }

    /// Every node under a tile the owner has not hidden.
    fn shown_tile_node_ids(scene: &SceneGraph) -> HashSet<SceneId> {
        let mut shown = HashSet::new();
        let mut stack: Vec<SceneId> = scene
            .tiles
            .values()
            .filter(|t| scene.tile_shown(t))
            .filter_map(|t| t.root_node)
            .collect();
        while let Some(id) = stack.pop() {
            if shown.insert(id)
                && let Some(node) = scene.nodes.get(&id)
            {
                stack.extend(&node.children);
            }
        }
        shown
    }

    fn ensure_scene_image_textures(&mut self, scene: &SceneGraph) -> HashSet<ResourceId> {
        let mut referenced: HashSet<ResourceId> = HashSet::new();

        // Collect all referenced StaticImage resource IDs from tiles. Tiles
        // the owner hid upload nothing until they are shown again.
        let shown_nodes = scene
            .owner_hidden()
            .any()
            .then(|| Self::shown_tile_node_ids(scene));
        for (id, node) in &scene.nodes {
            if shown_nodes
                .as_ref()
                .is_some_and(|shown| !shown.contains(id))
            {
                continue;
            }
            if let NodeData::StaticImage(img) = &node.data {
                self.ensure_image_texture(img.resource_id, img.width, img.height);
                referenced.insert(img.resource_id);
            }
        }

        // Collect from zone publications.
        for (_, publishes) in scene.shown_zone_publishes() {
            for record in publishes {
                match &record.content {
                    ZoneContent::StaticImage(resource_id) => {
                        if let Some(source) = &record.resident_raster {
                            if let Some((pixels, width, height)) = source.pixels_if_authorized() {
                                self.ensure_resident_image_texture(
                                    *resource_id,
                                    pixels,
                                    width,
                                    height,
                                );
                            }
                            continue;
                        }
                        referenced.insert(*resource_id);
                        // Use the explicit dimensions stored by `register_image_bytes`.
                        // This correctly handles non-square images (e.g. 640×360) that
                        // the old square-root heuristic would mis-detect.
                        if !self.image_texture_cache.contains_key(resource_id) {
                            if let Some(&(w, h)) = self.image_dims.get(resource_id) {
                                if w > 0 && h > 0 {
                                    self.ensure_image_texture(*resource_id, w, h);
                                }
                            }
                        }
                    }
                    ZoneContent::Notification(payload) if !payload.icon.is_empty() => {
                        // Parse the icon field via the shared helper (handles empty string
                        // and invalid hex with graceful None). Non-parseable icons are
                        // silently skipped (render notification text-only).
                        if let Some(resource_id) = parse_notification_icon(&payload.icon) {
                            referenced.insert(resource_id);
                            // Use the explicit dimensions stored by `register_image_bytes`.
                            if !self.image_texture_cache.contains_key(&resource_id) {
                                if let Some(&(w, h)) = self.image_dims.get(&resource_id) {
                                    if w > 0 && h > 0 {
                                        self.ensure_image_texture(resource_id, w, h);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        referenced
    }

    /// Scan the scene's zone registry for all `key_icon_map` SVG paths,
    /// ensure their GPU textures are cached, and return the set of their
    /// path-derived `ResourceId`s.
    ///
    /// The returned set must be merged into the `referenced_ids` passed to
    /// `evict_unused_image_textures` so that icon textures are not evicted
    /// on frames where no matching StaticImage publication is active.
    ///
    /// Called once per frame before `render_zone_content` so that the
    /// immutable render path can look up `image_texture_cache` by ResourceId.
    ///
    /// SVG rasterization only occurs on cache miss (init-time / first-seen
    /// path).  Subsequent calls are O(1) per path due to the cache hit-check
    /// guard in `ensure_icon_texture`.
    fn scene_icon_resource_ids(scene: &SceneGraph) -> HashSet<ResourceId> {
        scene
            .zone_registry
            .zones
            .values()
            .flat_map(|zone| zone.rendering_policy.key_icon_map.values())
            .map(|svg_path| ResourceId::of(svg_path.as_bytes()))
            .collect()
    }

    fn ensure_scene_icon_textures(&mut self, scene: &SceneGraph) -> HashSet<ResourceId> {
        let mut icon_ids: HashSet<ResourceId> = HashSet::new();
        for zone_def in scene.zone_registry.zones.values() {
            let icon_map = &zone_def.rendering_policy.key_icon_map;
            if icon_map.is_empty() {
                continue;
            }
            for svg_path in icon_map.values() {
                let id = ResourceId::of(svg_path.as_bytes());
                icon_ids.insert(id);
                // ensure_icon_texture is a no-op on cache hit.
                self.ensure_icon_texture(svg_path);
            }
        }
        icon_ids
    }

    /// Shared encode pipeline used by `render_frame` and `render_frame_headless`.
    ///
    /// Encodes the geometry pass (clear + vertex draw) and the text pass into a
    /// single `CommandEncoder`.  The encoder is returned to the caller **before**
    /// `queue.submit` so that headless callers can append a `copy_to_buffer`
    /// command (which must precede submit).
    ///
    /// # Parameters
    ///
    /// - `vertices` — pre-built vertex list (caller is responsible for overlay
    ///   quads, zone content, etc.)
    /// - `frame_view` — render target view for this frame
    /// - `scene` — used only for the text pass (`collect_text_items`)
    /// - `surf_w` / `surf_h` — surface dimensions used for the text viewport
    /// - `use_overlay_pipeline` — when `true`, selects `clear_pipeline` (no
    ///   blending) instead of the standard `pipeline`
    ///
    /// # Returns
    ///
    /// `(encoder, encode_us, signature_current)` — the ready-to-submit encoder,
    /// whether raster authority still matches prediction, and encoding wall-clock
    /// microseconds (for `FrameTelemetry::stage6_render_encode_us`).
    /// `bg_vertex_count`: number of vertices at the start of `vertices` that
    /// make up the initial Background slice.  This includes any overlay-mode
    /// clear quad prepended before Background zone vertices, so in overlay
    /// mode callers must include those 6 clear-quad vertices in the count
    /// even when Background zones emit no flat-rect vertices.  The
    /// Background SDF rounded-rect pass is inserted between this initial
    /// slice and the remaining tile/content/chrome vertices so that
    /// Background backdrops are correctly drawn BELOW agent tiles.  Pass `0`
    /// only when the initial Background slice is empty (i.e. no Background
    /// flat-rect vertices and no overlay-mode clear quad); the Background
    /// SDF pass still runs before the tile/content/chrome pass.
    // All arguments serve distinct roles in the GPU encode pass: vertex data,
    // frame target, scene snapshot, surface dimensions, pipeline selector, and
    // the Background vertex split index.  No natural grouping exists that would
    // reduce the count without creating an ad-hoc context struct.
    #[allow(clippy::too_many_arguments)]
    /// Perform every scene read the GPU encode stage needs, returning an owned
    /// [`EncodeInputs`].
    ///
    /// This is the scene-read half of the former monolithic `encode_frame`:
    /// rounded-rect command collection, composer/viewer-echo layout priming,
    /// text-item collection, and the glyphon prepare (Phase A/B). It borrows
    /// `&SceneGraph` and mutates `self` (rasterizer / caches) but never touches
    /// the swapchain surface, so it can run entirely under the scene lock and
    /// BEFORE the vsync-blocking `acquire_frame()`.
    ///
    /// The matching encode half is [`Compositor::encode_from_inputs`], which is
    /// scene-free and runs after the lock is dropped.
    fn collect_encode_inputs(
        &mut self,
        scene: &SceneGraph,
        surf_w: u32,
        surf_h: u32,
    ) -> EncodeInputs {
        let sources = self.collect_encode_sources(scene, surf_w, surf_h, true);
        self.prepare_encode_inputs(sources, (surf_w, surf_h))
    }

    /// The scene-read half of [`Self::collect_encode_inputs`]: rounded-rect
    /// commands and text items, in canvas pixels, without glyphon prepare.
    /// The windowed build keeps these so each display window prepares its own
    /// view after the scene lock is dropped.
    fn collect_encode_sources(
        &mut self,
        scene: &SceneGraph,
        surf_w: u32,
        surf_h: u32,
        panel_on_primary: bool,
    ) -> EncodeSources {
        let sw = surf_w as f32;
        let sh = surf_h as f32;

        // ── Single-pass partition of all rounded-rect commands ────────────────
        let rr_all = self.collect_all_rounded_rect_cmds(scene, sw, sh);
        let rr_background = rr_all.background;
        let rr_content = rr_all.content;
        let rr_post = rr_all.chrome;
        let tile_rr = self.collect_per_tile_rounded_rect_cmds(scene);

        // ── Text pass inputs (Stage 6) ────────────────────────────────────────
        // The shared frame builder primes composer / viewer-echo layout before
        // emitting any flat geometry, so text consumes the same resolved layout
        // rather than reflowing after the composer chrome has been staged.
        let has_text_rasterizer = self.text_rasterizer.is_some();
        let mut reveals = Vec::new();
        let layered_text = if has_text_rasterizer {
            self.collect_layered_text_items_with_reveal(scene, sw, sh, Some(&mut reveals))
        } else {
            LayeredTextItems {
                tiles: vec![Vec::new(); tile_rr.len()],
                ..Default::default()
            }
        };
        let (card_items, notice_items) = if has_text_rasterizer {
            self.final_chrome_text_items(sw, sh, panel_on_primary)
        } else {
            (vec![], 0)
        };
        let (mut affordance_rects, mut affordance_items) = self.collect_scroll_affordances(scene);
        let panel = self.paint_notification_reveal(
            scene,
            &reveals,
            &mut affordance_rects,
            &mut affordance_items,
        );
        self.notification_reveal_frame = notification_reveal::RevealFrame {
            scene: Some((scene.instance_id, scene.version)),
            regions: reveals
                .into_iter()
                .map(|candidate| candidate.region)
                .collect(),
            panel,
        };
        EncodeSources {
            affordance_rects,
            affordance_items,
            rr_background,
            text_background: layered_text.background,
            tile_rr,
            tile_text: layered_text.tiles,
            rr_content,
            text_content: layered_text.content,
            rr_post,
            text_chrome: layered_text.chrome,
            card_items,
            notice_items,
        }
    }

    /// The glyphon-prepare half of [`Self::collect_encode_inputs`], for one
    /// `surf_w`×`surf_h` target whose items are already in its pixel space.
    fn prepare_encode_inputs(
        &mut self,
        sources: EncodeSources,
        (surf_w, surf_h): (u32, u32),
    ) -> EncodeInputs {
        let EncodeSources {
            rr_background,
            text_background,
            tile_rr,
            tile_text,
            rr_content,
            text_content,
            rr_post,
            text_chrome,
            card_items,
            affordance_rects,
            affordance_items,
            ..
        } = sources;
        let sw = surf_w as f32;
        let sh = surf_h as f32;
        // Phase A: prepare glyphon buffers (requires mutable tr borrow). Drop the
        // borrow immediately after so Phase B can call self.gpu_color_raw.
        //
        // When a text group is empty we return None — not Some(Ok([])) — so the
        // encode stage skips its text pass entirely. Replaying glyphon's
        // previously-prepared TextAreas from the last non-empty frame would leave
        // stale text on screen.
        // Groups are prepared in painter z-order sharing one shape_cache
        // (group 0 = background, 1..=N = tiles, N+1 = content, N+2 = chrome).
        let tile_count = tile_text.len();
        let group_results: Vec<Option<Result<Vec<crate::text::InlineBackdropQuad>, String>>> =
            if let Some(ref mut tr) = self.text_rasterizer {
                tr.update_viewport(&self.queue, surf_w, surf_h);
                let mut groups: Vec<&[TextItem]> = Vec::with_capacity(tile_count + 3);
                groups.push(&text_background);
                for items in &tile_text {
                    groups.push(items);
                }
                groups.push(&text_content);
                groups.push(&text_chrome);
                tr.prepare_text_groups(&self.device, &self.queue, &groups)
            } else {
                vec![None; tile_count + 3]
            };

        // Phase B: convert inline backdrop quads per group to GPU vertices.
        let to_pass = |group_idx: usize,
                       res: Option<Result<Vec<crate::text::InlineBackdropQuad>, String>>|
         -> Option<PreparedTextPass> {
            match res {
                Some(Ok(inline_quads)) => {
                    let inline_verts = inline_quads
                        .iter()
                        .flat_map(|q| {
                            let color = self.gpu_color_raw([
                                q.color[0] as f32 / 255.0,
                                q.color[1] as f32 / 255.0,
                                q.color[2] as f32 / 255.0,
                                q.color[3] as f32 / 255.0,
                            ]);
                            rect_vertices(q.x, q.y, q.w, q.h, sw, sh, color)
                        })
                        .collect();
                    Some(PreparedTextPass {
                        group_idx,
                        inline_verts,
                    })
                }
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "text prepare failed — frame continues without text");
                    None
                }
                None => None,
            }
        };
        let mut res_iter = group_results.into_iter().enumerate();
        let text_background = res_iter.next().and_then(|(idx, r)| to_pass(idx, r));
        let mut prepared_tile_text = Vec::with_capacity(tile_count);
        for _ in 0..tile_count {
            prepared_tile_text.push(res_iter.next().and_then(|(idx, r)| to_pass(idx, r)));
        }
        let text_content = res_iter.next().and_then(|(idx, r)| to_pass(idx, r));
        let text_chrome = res_iter.next().and_then(|(idx, r)| to_pass(idx, r));

        // System card text: prepared on its own glyphon layer so the final
        // `encode_system_card_pass` can draw it above every other pass. Empty
        // (no card) means no prepare and no extra pass.
        let render_card_text = match self.text_rasterizer {
            Some(ref mut tr) if !card_items.is_empty() => {
                match tr.prepare_overlay_text_items(&self.device, &self.queue, &card_items) {
                    Ok(_) => true,
                    Err(e) => {
                        tracing::warn!(error = %e, "system card text prepare failed");
                        false
                    }
                }
            }
            _ => false,
        };

        let render_affordance_text = self.text_rasterizer.as_mut().is_some_and(|tr| {
            !affordance_items.is_empty()
                && tr
                    .prepare_affordance_text_items(&self.device, &self.queue, &affordance_items)
                    .map_err(|e| tracing::warn!(error = %e, "affordance text prepare failed"))
                    .is_ok()
        });
        EncodeInputs {
            affordance_rects,
            render_affordance_text,
            rr_background,
            text_background,
            tile_rr,
            tile_text: prepared_tile_text,
            rr_content,
            text_content,
            rr_post,
            text_chrome,
            render_card_text,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_flat_range(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        vertex_buffer: Option<&wgpu::Buffer>,
        vertices: std::ops::Range<usize>,
        clear: bool,
        use_overlay_pipeline: bool,
        label: &str,
    ) {
        // The initial Clear pass always runs, including an empty frame.
        // Empty later ranges need no pass or draw work.
        if !clear && vertices.is_empty() {
            return;
        }
        // All flat-rect geometry sub-passes use the same pipeline selector:
        // in overlay mode, the clear_pipeline (no blending) is used for ALL
        // flat-rect rendering. The first 6 vertices are a full-screen
        // transparent quad that zeros out every pixel's alpha. Subsequent
        // content overwrites specific regions with their own alpha.
        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: if clear {
                        wgpu::LoadOp::Clear(self.clear_color())
                    } else {
                        wgpu::LoadOp::Load
                    },
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        if use_overlay_pipeline || self.use_opaque_rect_pipeline() {
            render_pass.set_pipeline(&self.clear_pipeline);
        } else {
            render_pass.set_pipeline(&self.pipeline);
        }
        if let Some(buffer) = vertex_buffer
            && !vertices.is_empty()
        {
            render_pass.set_vertex_buffer(0, buffer.slice(..));
            render_pass.draw(vertices.start as u32..vertices.end as u32, 0..1);
        }
    }

    fn encode_prepared_text_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        prepared: Option<&PreparedTextPass>,
        use_overlay_pipeline: bool,
    ) {
        let Some(prepared) = prepared else {
            return;
        };
        let Some(ref tr) = self.text_rasterizer else {
            return;
        };
        // ── Inline backdrop pass (Phase 2) ────────────────
        // Render pixel-exact backdrop quads for inline code spans BEFORE
        // the glyphon glyph pass so backdrops appear behind the glyphs.
        // Uses LoadOp::Load to preserve geometry pixels.
        if !prepared.inline_verts.is_empty() {
            let inline_buf = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("inline_backdrop_verts"),
                    contents: bytemuck::cast_slice(&prepared.inline_verts),
                    usage: wgpu::BufferUsages::VERTEX,
                });
            let mut inline_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("inline_backdrop_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if use_overlay_pipeline || self.use_opaque_rect_pipeline() {
                inline_pass.set_pipeline(&self.clear_pipeline);
            } else {
                inline_pass.set_pipeline(&self.pipeline);
            }
            inline_pass.set_vertex_buffer(0, inline_buf.slice(..));
            inline_pass.draw(0..prepared.inline_verts.len() as u32, 0..1);
        }

        let mut text_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("text_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        if let Err(e) = tr.render_text_group_pass(prepared.group_idx, &mut text_pass) {
            tracing::warn!(error = %e, "text render failed — frame continues without text");
        }
    }

    /// Encode the GPU command buffer from precomputed, scene-free
    /// [`EncodeInputs`].
    ///
    /// This is the surface-touching half of the former monolithic `encode_frame`.
    /// It reads only the acquired surface `frame_view` and the owned `inputs`
    /// (plus GPU-owned state like the text-rasterizer atlas) — never `&SceneGraph`
    /// — so the windowed frame loop runs it AFTER dropping the scene lock.
    ///
    /// Passes interleave geometry and text in strict painter order:
    /// Background → per-tile (back-to-front z-order) → Content zones → Chrome zones.
    #[allow(clippy::too_many_arguments)]
    fn encode_from_inputs(
        &mut self,
        vertices: &[RectVertex],
        frame_view: &wgpu::TextureView,
        inputs: &EncodeInputs,
        textured_cmds: &[TexturedDrawCmd],
        surf_w: u32,
        surf_h: u32,
        use_overlay_pipeline: bool,
        bg_vertex_count: usize,
        tile_spans: &[TileVertexRange],
        tiles_vertex_end: usize,
        chrome_vertex_start: usize,
    ) -> (wgpu::CommandEncoder, u64, bool) {
        let encode_start = std::time::Instant::now();
        let mut signature_current = true;

        // Upload the full vertex buffer once — individual passes render
        // different vertex sub-ranges from it using draw ranges.
        let vertex_buffer = if vertices.is_empty() {
            None
        } else {
            let buffer = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("vertex_buffer"),
                    contents: bytemuck::cast_slice(vertices),
                    usage: wgpu::BufferUsages::VERTEX,
                });
            Some(buffer)
        };

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame_encoder"),
            });

        let sw = surf_w as f32;
        let sh = surf_h as f32;
        let bg_end = bg_vertex_count.min(vertices.len());
        let tiles_end = tiles_vertex_end.clamp(bg_end, vertices.len());
        let chrome_start = chrome_vertex_start.clamp(tiles_end, vertices.len());

        // 1. Background layer (flat → SDF → resident images → text).
        self.encode_flat_range(
            &mut encoder,
            frame_view,
            vertex_buffer.as_ref(),
            0..bg_end,
            true,
            use_overlay_pipeline,
            "frame_pass_bg",
        );
        self.encode_rounded_rect_pass(&mut encoder, frame_view, &inputs.rr_background, sw, sh);
        signature_current &= self.encode_image_pass(
            &mut encoder,
            frame_view,
            textured_cmds,
            sw,
            sh,
            Some(LayerAttachment::Background),
        );
        self.encode_prepared_text_pass(
            &mut encoder,
            frame_view,
            inputs.text_background.as_ref(),
            use_overlay_pipeline,
        );

        // 2. Tiles in drag-boosted z-order (per tile: base flat → SDF → overlay flat → text),
        // so every upper tile's opaque/near-opaque body occludes lower tiles' text.
        for (idx, span) in tile_spans.iter().enumerate() {
            let base =
                span.base_flat.start.min(vertices.len())..span.base_flat.end.min(vertices.len());
            let overlay = span.overlay_flat.start.min(vertices.len())
                ..span.overlay_flat.end.min(vertices.len());
            self.encode_flat_range(
                &mut encoder,
                frame_view,
                vertex_buffer.as_ref(),
                base,
                false,
                use_overlay_pipeline,
                "frame_pass_tile_base",
            );
            if let Some(cmds) = inputs.tile_rr.get(idx) {
                self.encode_rounded_rect_pass(&mut encoder, frame_view, cmds, sw, sh);
            }
            self.encode_flat_range(
                &mut encoder,
                frame_view,
                vertex_buffer.as_ref(),
                overlay,
                false,
                use_overlay_pipeline,
                "frame_pass_tile_overlay",
            );
            let tile_text = inputs.tile_text.get(idx).and_then(|t| t.as_ref());
            self.encode_prepared_text_pass(
                &mut encoder,
                frame_view,
                tile_text,
                use_overlay_pipeline,
            );
        }

        // 3. Content zones (flat → SDF → resident images → text).
        self.encode_flat_range(
            &mut encoder,
            frame_view,
            vertex_buffer.as_ref(),
            tiles_end..chrome_start,
            false,
            use_overlay_pipeline,
            "frame_pass_content",
        );
        self.encode_rounded_rect_pass(&mut encoder, frame_view, &inputs.rr_content, sw, sh);
        signature_current &= self.encode_image_pass(
            &mut encoder,
            frame_view,
            textured_cmds,
            sw,
            sh,
            Some(LayerAttachment::Content),
        );
        self.encode_prepared_text_pass(
            &mut encoder,
            frame_view,
            inputs.text_content.as_ref(),
            use_overlay_pipeline,
        );

        // 4. Chrome zones (flat → SDF → resident images → text).
        self.encode_flat_range(
            &mut encoder,
            frame_view,
            vertex_buffer.as_ref(),
            chrome_start..vertices.len(),
            false,
            use_overlay_pipeline,
            "frame_pass_chrome",
        );
        self.encode_rounded_rect_pass(&mut encoder, frame_view, &inputs.rr_post, sw, sh);
        signature_current &= self.encode_image_pass(
            &mut encoder,
            frame_view,
            textured_cmds,
            sw,
            sh,
            Some(LayerAttachment::Chrome),
        );
        self.encode_prepared_text_pass(
            &mut encoder,
            frame_view,
            inputs.text_chrome.as_ref(),
            use_overlay_pipeline,
        );

        // Trim every frame regardless of item count — glyphs from prior frames
        // must be evicted even when the current frame has no text.
        if let Some(ref mut tr) = self.text_rasterizer {
            tr.trim_atlas();
        }

        self.encode_rounded_rect_pass(&mut encoder, frame_view, &inputs.affordance_rects, sw, sh);
        if inputs.render_affordance_text
            && let Some(ref tr) = self.text_rasterizer
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("scroll_affordance_text"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if let Err(e) = tr.render_affordance_text_pass(&mut pass) {
                tracing::warn!(error = %e, "affordance text render failed");
            }
        }
        let encode_us = encode_start.elapsed().as_micros() as u64;
        (encoder, encode_us, signature_current)
    }

    /// Final pass of every frame: the system card (or, while open, the control
    /// panel) backdrop and shapes, then its text, above all other content
    /// including the safe-mode overlay, so the pairing code stays
    /// readable. Draws nothing, and costs nothing, when neither is showing
    /// (`card_vertices` and `card_rounded_rects` are empty and
    /// `render_card_text` is false).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn encode_system_card_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_view: &wgpu::TextureView,
        card_vertices: &[RectVertex],
        card_rounded_rects: &[crate::pipeline::RoundedRectDrawCmd],
        inputs: &EncodeInputs,
        (sw, sh): (f32, f32),
    ) {
        self.encode_drag_handle_pass(encoder, frame_view, card_vertices);
        self.encode_rounded_rect_pass(encoder, frame_view, card_rounded_rects, sw, sh);
        if !inputs.render_card_text {
            return;
        }
        let Some(ref tr) = self.text_rasterizer else {
            return;
        };
        let mut text_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("system_card_text_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        if let Err(e) = tr.render_overlay_text_pass(&mut text_pass) {
            tracing::warn!(error = %e, "system card text render failed");
        }
    }

    /// Encode one frame's GPU command buffer directly from the scene (the
    /// headless / chrome-render convenience wrapper).
    ///
    /// Behaviourally identical to the pre-split monolith: it simply threads the
    /// scene through [`Compositor::collect_encode_inputs`] (scene reads) and then
    /// [`Compositor::encode_from_inputs`] (GPU encode). The windowed present path
    /// does NOT use this wrapper — it calls the two halves separately so it can
    /// drop the scene lock between them.
    #[allow(clippy::too_many_arguments)]
    fn encode_frame(
        &mut self,
        vertices: &[RectVertex],
        frame_view: &wgpu::TextureView,
        scene: &SceneGraph,
        textured_cmds: &[TexturedDrawCmd],
        surf_w: u32,
        surf_h: u32,
        use_overlay_pipeline: bool,
        bg_vertex_count: usize,
        tile_spans: &[TileVertexRange],
        tiles_vertex_end: usize,
        chrome_vertex_start: usize,
        dock_captions: &[TextItem],
    ) -> (wgpu::CommandEncoder, u64, EncodeInputs, bool) {
        let inputs = if dock_captions.is_empty() {
            self.collect_encode_inputs(scene, surf_w, surf_h)
        } else {
            let mut sources = self.collect_encode_sources(scene, surf_w, surf_h, true);
            sources.text_chrome.extend_from_slice(dock_captions);
            self.prepare_encode_inputs(sources, (surf_w, surf_h))
        };
        let (encoder, encode_us, signature_current) = self.encode_from_inputs(
            vertices,
            frame_view,
            &inputs,
            textured_cmds,
            surf_w,
            surf_h,
            use_overlay_pipeline,
            bg_vertex_count,
            tile_spans,
            tiles_vertex_end,
            chrome_vertex_start,
        );
        (encoder, encode_us, inputs, signature_current)
    }
}

pub(crate) fn focus_or_grip_changed(
    previous_focus: Option<focus_ring::FocusRingOwner>,
    current_focus: Option<focus_ring::FocusRingOwner>,
    previous_grip: Option<tze_hud_scene::SceneId>,
    current_grip: Option<tze_hud_scene::SceneId>,
) -> bool {
    previous_focus != current_focus || previous_grip != current_grip
}

/// Return whether a tile is currently in follow-tail/at-tail mode for the
/// purpose of ellipsis truncation geometry.
///
/// This is the single authoritative computation shared by
/// [`Compositor::prime_truncation_cache`] (via [`collect_ellipsis_text_items_from_node`])
/// and [`Compositor::collect_text_items`] (via [`Compositor::collect_text_items_from_node`]).
/// Both callers must resolve `at_tail` identically so the per-frame
/// [`crate::text::TruncationKey`] matches the primed cache entry.
///
/// Returns `true` when the
/// tile has been registered at-tail by the follow-tail driver.  Returns `false`
/// when the tile has been
/// scrolled back or has never been registered (e.g., non-scrollable tiles).
///
/// Extracting this as a named helper eliminates the hand-mirrored
/// `must-mirror` comment that previously guarded the two call sites.
pub(crate) fn tile_at_tail_for_ellipsis(tile_id: SceneId, scene: &SceneGraph) -> bool {
    scene.tile_follow_tail_at_tail(tile_id)
}

/// Collect the ids of every node that belongs to a **governed portal surface**
/// — a tile whose scroll config is set.
///
/// A node is portal-scoped iff it lies in the subtree of a scrollable tile.
/// This mirrors the "portal = tile has `TileScrollConfig`" gate used elsewhere
/// (e.g. `SceneGraph::portal_header_band_anchors`).  The returned set is
/// consulted by `prime_markdown_cache` (and must agree with the render path's
/// per-tile token selection) to decide whether a markdown node resolves the
/// portal or the generic token set.
///
/// In v1 every markdown node is under a portal tile, so this returns all of
/// them and per-tile scoping is a no-op (identical to previous behavior).
fn portal_markdown_node_ids(scene: &SceneGraph) -> HashSet<SceneId> {
    let mut ids = HashSet::new();
    for tile in scene.tiles.values() {
        if scene.tile_scroll_config(tile.id).is_none() {
            continue;
        }
        if let Some(root) = tile.root_node {
            collect_subtree_node_ids(scene, root, &mut ids);
        }
    }
    ids
}

/// Depth-first collect `node_id` and all its descendants into `out`.
///
/// The `insert` return value doubles as a visited-guard, so a malformed graph
/// with a shared or cyclic child reference terminates instead of recursing
/// forever.
fn collect_subtree_node_ids(scene: &SceneGraph, node_id: SceneId, out: &mut HashSet<SceneId>) {
    if !out.insert(node_id) {
        return;
    }
    if let Some(node) = scene.nodes.get(&node_id) {
        for child in &node.children {
            collect_subtree_node_ids(scene, *child, out);
        }
    }
}

/// Resolve the pixel dimensions for a widget instance.
///
/// Returns (width, height) in pixels. Returns (0, 0) if the geometry cannot be
/// resolved (e.g., zero-sized surface or unrecognized policy).
pub(super) fn resolve_widget_pixel_size(
    geo: &GeometryPolicy,
    surf_w: u32,
    surf_h: u32,
) -> (u32, u32) {
    let sw = surf_w as f32;
    let sh = surf_h as f32;
    let (w, h) = match geo {
        GeometryPolicy::Relative {
            width_pct,
            height_pct,
            ..
        } => (sw * width_pct, sh * height_pct),
        GeometryPolicy::EdgeAnchored {
            width_pct,
            height_pct,
            ..
        } => (sw * width_pct, sh * height_pct),
    };
    let w = (w.max(1.0) as u32).min(surf_w.max(1));
    let h = (h.max(1.0) as u32).min(surf_h.max(1));
    (w, h)
}

#[derive(Debug, thiserror::Error)]
pub enum CompositorError {
    #[error("no suitable GPU adapter found")]
    NoAdapter,
    #[error("failed to create device: {0}")]
    DeviceCreation(String),
}

// Make buffer init descriptor available
use wgpu::util::DeviceExt;

#[cfg(test)]
mod tests;
