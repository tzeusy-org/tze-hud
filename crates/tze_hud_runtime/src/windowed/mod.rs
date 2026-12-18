//! # windowed
//!
//! Windowed runtime — the production display path. Runs the full 8-stage frame
//! pipeline with a real `winit` window and `wgpu` swapchain.
//!
//! ## Architecture
//!
//! - **Main thread**: winit event loop, Stage 1 input drain, Stage 2 local
//!   feedback, surface.present() on `FrameReadySignal`.
//! - **Compositor thread**: Stages 3–7 (scene commit → GPU submit). Owns
//!   `wgpu::Device` and `wgpu::Queue` exclusively.
//! - **Network thread(s)**: Tokio runtime for gRPC and MCP.
//! - **Telemetry thread**: async structured emission.
//!
//! ## Window modes
//!
//! Two modes are supported, configured via `WindowedConfig::window.mode`:
//!
//! - **Fullscreen**: borderless fullscreen (`Fullscreen::Borderless`). The
//!   compositor owns the entire display with an opaque background. All input
//!   is captured (no passthrough).
//!
//! - **Overlay/HUD**: transparent, borderless, always-on-top window. Per-region
//!   input passthrough is implemented via `Window::set_cursor_hittest()`:
//!   - When the cursor is **inside** any active hit-region → `set_cursor_hittest(true)`
//!     (window captures the event).
//!   - When the cursor is **outside** all hit-regions → `set_cursor_hittest(false)`
//!     (event passes through to the desktop).
//!     This gives the same semantic as the XShape extension / wlr-layer-shell approach
//!     while using winit's cross-platform API.
//!
//! ## Multiple monitors
//!
//! Overlay mode opens one window per connected monitor, all showing the one
//! scene; see [`displays`]. Monitor hotplug and DPI changes create and tear
//! down secondary windows; the primary window stays.
//!
//! ## Main thread event loop
//!
//! The winit event loop runs on the main thread (OS requirement on macOS).
//! On each `WindowEvent::RedrawRequested`, the main thread:
//! 1. Handles pending pointer and keyboard input on this thread.
//! 2. Checks `FrameReadySignal` (tokio::sync::watch) for a compositor-ready signal.
//! 3. Calls `surface.get_current_texture()` then `surface_texture.present()` if
//!    a frame is ready.
//!
//! ## Input integration
//!
//! winit `WindowEvent` → `PointerEvent` or `KeyboardEvent`:
//! - `CursorMoved`  → `PointerEvent { kind: Move, x, y }`
//! - `MouseInput`   → `PointerEvent { kind: Down | Up, x, y }`
//! - `KeyboardInput`→ `KeyboardEvent { key_code, logical_key, modifiers, pressed }`
//!
//! ## FrameReadySignal and surface.present()
//!
//! The compositor thread sends `true` on `FrameReadyTx` after GPU submit.
//! The main thread loop detects the change (via `watch::Receiver::has_changed`)
//! and calls `present_pending_frame()`.
//!
//! "The main thread SHALL hold
//! the surface handle and be the only thread that calls surface.present()."
//!
//! ## Window resize
//!
//! On `WindowEvent::Resized`, the main thread calls `surface.reconfigure()`.
//! The compositor thread picks up the new size on the next `surface.size()` call.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use tokio::sync::Mutex;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId};
use winit::event::{ElementState, MouseButton, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Fullscreen, Window, WindowAttributes, WindowId};

use crate::scene_startup::run_scene_startup;
use tze_hud_compositor::{
    Compositor, CompositorSurface, DragHandleHoverHandle, FocusRingOwnerHandle,
    LocalComposerStateHandle, ResizeGripHoverHandle, TileCloseHoverHandle, WindowSurface,
};
use tze_hud_config::resolve_runtime_widget_asset_store;
use tze_hud_input::{
    CursorIconTracker, FocusManager, InputProcessor, PointerEventKind, PortalResizeState,
    RawCharacterEvent, RawKeyDownEvent, RawKeyUpEvent,
};
use tze_hud_protocol::session::SharedState;
use tze_hud_resource::{RuntimeWidgetStore, RuntimeWidgetStoreConfig};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::ZoneContent;
use tze_hud_telemetry::TelemetryCollector;

use crate::channels::{FrameReadyRx, FrameReadyTx, frame_ready_channel};
use crate::element_store::bootstrap_scene_element_store;
use crate::mcp::{McpServerConfig, ScopeCloseHandle, start_mcp_http_server_with_scope_closer};
use crate::pipeline::FramePipeline;
use crate::runtime_context::SharedRuntimeContext;
use crate::threads::{CompositorReady, NetworkRuntime, ShutdownToken, spawn_compositor_thread};
use crate::widget_hover::WidgetHoverTracker;
use crate::widget_runtime_registration::process_pending_widget_svgs;
use crate::window::{HitRegion, WindowMode};

/// RAII guard that raises the OS timer resolution to 1 ms for its lifetime.
///
/// On Windows the default scheduler timer granularity is ~15.6 ms, so the bare
/// `std::thread::sleep` used for compositor frame pacing overshoots its deadline
/// by up to a full timer tick. That quantization — not payload size — is the
/// dominant source of the live present-budget misses recorded
/// (present overhead p95 21 ms / max 56 ms against the 16.6 ms Windows lane
/// budget, with near-identical payloads ranging 0→56 ms). `timeBeginPeriod(1)`
/// cuts sleep granularity to ~1 ms, comfortably within budget.
///
/// A raised resolution keeps the system timer interrupt at ~1 kHz, so the
/// compositor holds the guard only while it paces frames (see
/// [`fine_timer_wanted`]) and drops it, calling `timeEndPeriod(1)`, before an
/// idle wait and on any loop-exit path.
///
/// No-op on non-Windows targets, whose sleep granularity is already sub-ms.
#[cfg(windows)]
struct FramePacingTimerGuard {
    active: bool,
}

#[cfg(not(windows))]
struct FramePacingTimerGuard;

/// Deadlines nearer than this are frame pacing (a transition tick, the next
/// frame at cadence) and get the 1 ms timer. A later deadline, such as a caret
/// toggle or a fade start, tolerates one coarse tick of lateness.
const FINE_TIMER_HORIZON: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether the compositor's next wait needs the 1 ms timer: only when it
/// sleeps toward a near deadline. An untimed (idle) wait never does.
fn fine_timer_wanted(next_deadline: Option<Instant>, now: Instant) -> bool {
    next_deadline.is_some_and(|at| at.saturating_duration_since(now) < FINE_TIMER_HORIZON)
}

impl FramePacingTimerGuard {
    /// Hold the guard in `slot` exactly while `wanted`.
    fn hold(slot: &mut Option<Self>, wanted: bool) {
        if wanted != slot.is_some() {
            *slot = wanted.then(Self::acquire);
        }
    }

    fn acquire() -> Self {
        #[cfg(windows)]
        {
            // SAFETY: `timeBeginPeriod` requests a process-global timer
            // resolution and is paired with `timeEndPeriod(1)` on drop. 1 ms is
            // the standard media/compositor resolution. Returns TIMERR_NOERROR
            // (0) on success.
            let ok = unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0;
            if !ok {
                tracing::warn!(
                    "timeBeginPeriod(1) failed; frame pacing keeps the default \
                     ~15.6ms Windows timer resolution"
                );
            }
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self
        }
    }
}

#[cfg(windows)]
impl Drop for FramePacingTimerGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: paired with the `timeBeginPeriod(1)` in `acquire()`.
            unsafe {
                let _ = windows::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

mod answer_focus;
mod config;
mod displays;
mod dock_param_hover;
mod dock_tooltip;
mod frame_work;
#[cfg(target_os = "windows")]
mod global_hotkey;
mod hittest;
#[cfg(any(target_os = "windows", test))]
mod hotkey_bindings;
mod input_dispatch;
mod keyboard;
mod lifecycle;
mod monitor_identity;
mod native;
mod network;
mod notification_copy;
mod notification_hold;
mod notification_reply;
mod notification_reveal;
mod panel_input;
mod portal;
mod press_guard;
#[cfg(any(target_os = "windows", test))]
pub(crate) mod shell_presence;
mod system_card_input;
mod wake;
mod widget_drag;
mod widgets;
mod window_go_to;
mod window_match;

#[cfg(test)]
mod test_support;

// Unit tests use the keyboard-drain surface; the networked mode is used only
// by `tests/integration` through the `test-harness` feature.
#[cfg(any(test, feature = "test-harness"))]
#[cfg_attr(not(feature = "test-harness"), allow(dead_code))]
mod event_loop_harness;

pub use self::config::{Relaunch, WindowedConfig, WindowedQuiescentEfficiencyConfig};
#[cfg(any(test, feature = "test-harness"))]
pub use self::event_loop_harness::HeadlessEventLoopHarness;
use self::hittest::{refresh_interaction_hit_regions_after_render, sync_scene_display_area};
use self::input_dispatch::{
    key_press_text, logical_key_to_str, nanoseconds_since_start, normalize_mouse_wheel_delta,
    physical_key_to_key_code_str, winit_mods_to_keyboard_modifiers,
};
use self::keyboard::PendingKeyboardEvent;
use self::lifecycle::{
    PendingInputLatencySamples, WindowedQuiescentEfficiencyRunState, drain_windowed_input_latency,
    update_surface_repaint_pending,
};
pub use self::network::render_attach_info;
use self::network::{
    build_runtime_context, render_startup_banner, start_network_services_with_render_wake,
};
use self::panel_input::PanelInputState;
use self::portal::PortalProjectionDrain;
use self::wake::{
    CursorEntryTurn, Deadline, RuntimeWakeEvent, WindowedWake, control_flow_for_deadlines,
    deadline_from_wall_us_at,
};
use crate::portal::PortalWakeDeadline;

/// A toast starting now (wall clock, as the compositor's expiry uses).
fn toast_now(title: String) -> crate::shell::system_card::SystemCard {
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;
    crate::shell::system_card::SystemCard::toast(title, now_us)
}

fn publish_degradation_transition(
    controller: &crate::degradation::DegradationController,
    event: tze_hud_telemetry::DegradationEvent,
    notices: Option<&tze_hud_protocol::session_server::DegradationNoticeSender>,
) {
    tracing::warn!(
        previous_level = event.previous_level,
        new_level = event.new_level,
        direction = ?event.direction,
        p95_us = event.frame_time_p95_us,
        sample_count = event.sample_count,
        window_duration_us = event.window_duration_us,
        effective_cadence_hz = event.effective_cadence_hz,
        entry_threshold_us = event.entry_threshold_us,
        recovery_threshold_us = event.recovery_threshold_us,
        recovery_source = ?event.recovery_source,
        "runtime degradation transition"
    );
    if let Some(notices) = notices {
        let wall_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_micros() as u64)
            .unwrap_or(0);
        notices.publish_blocking(controller.protocol_notice(wall_us));
    }
}

// ─── WindowedRuntime ─────────────────────────────────────────────────────────

/// Shared state passed from the windowed runtime builder to the winit app.
///
/// All fields are `Arc`-wrapped or `Send` so the app handler can be moved into
/// the winit event loop.
struct WindowedRuntimeState {
    config: WindowedConfig,
    wake: WindowedWake,
    scheduled_main_deadline: Option<Deadline>,
    cursor_entry: wake::CursorEntryState,
    /// Compositor thread handle (stored so it can be joined on shutdown).
    compositor_handle: Option<std::thread::JoinHandle<()>>,
    /// Network runtime for gRPC / MCP.
    ///
    /// Kept alive for the duration of the windowed runtime. Dropping this
    /// shuts down all network tasks (gRPC server, future MCP bridge).
    network_rt: Option<NetworkRuntime>,
    /// Network task join handles (gRPC server tasks spawned onto `network_rt`).
    ///
    /// Stored so they can be aborted on shutdown. Dropping the `JoinHandle`
    /// does not kill the task; call `.abort()` explicitly.
    network_handles: Vec<tokio::task::JoinHandle<()>>,
    /// Immutable runtime context (capability policy, profile budgets).
    runtime_context: SharedRuntimeContext,
    /// Keeps the durable runtime widget asset store alive for runtime lifetime.
    _runtime_widget_store: Option<RuntimeWidgetStore>,
    /// Shared scene + session state.
    shared_state: Arc<Mutex<SharedState>>,
    /// Lock-free mirror of `SharedState.safe_mode_active` for the winit event thread.
    ///
    /// Cloned from `SharedState.safe_mode_atomic` at construction.  The event-thread
    /// dispatch path (`dispatch_key_down_event`, `dispatch_key_up_event`,
    /// `dispatch_character_event`) reads this flag with `Ordering::Acquire` to check
    /// safe-mode capture without ever acquiring the async Tokio `SharedState` mutex.
    ///
    /// Writers (`shell::safe_mode::enter_safe_mode` / `exit_safe_mode`) store
    /// it under the `SharedState` mutex with `Ordering::Release`.
    safe_mode_atomic: Arc<std::sync::atomic::AtomicBool>,
    safe_mode_was_active: bool,
    /// Lock-free mirror of `scene.active_tab` for the winit event thread.
    ///
    /// Cloned from `SharedState.active_tab_mirror` at construction.  The
    /// keyboard-dispatch path reads this (via `active_tab_for_keyboard_dispatch`)
    /// instead of `try_lock`ing the scene Tokio mutex, so composer keystroke
    /// echo is never starved by gRPC scene-mutation batches.
    active_tab_mirror: Arc<std::sync::Mutex<Option<tze_hud_scene::SceneId>>>,
    /// Shared chrome state — its `safe_mode_active` flag drives the overlay.
    /// Written by the safe-mode functions the hotkey bridge calls, so safe mode
    /// can be entered/exited without going through the gRPC path.
    chrome_state: Arc<std::sync::RwLock<crate::shell::ChromeState>>,
    /// Runtime system card / toast slot. Runtime-owned and never in the scene
    /// graph, so agents cannot observe it; setting it wakes the render loop.
    system_card: crate::shell::system_card::SystemCardHandle,
    /// Pointer input on the pairing card: its press and the pairing it closes.
    system_card_input: system_card_input::CardInput,
    /// Frame rate cap and zone outlines, changed live by the control panel.
    live: Arc<crate::launch::LiveSettings>,
    /// The control panel (`None` without a network runtime).
    control_panel: Option<crate::shell::control_panel::ControlPanelHandle>,
    /// Main-thread bookkeeping for the open panel: focus handoff, the
    /// pressed and hovered targets.
    panel_input: PanelInputState,
    /// Pending Stage 1/2 input latency samples for the next compositor frame.
    pending_input_latency: PendingInputLatencySamples,
    /// Frame-ready signal: compositor → main thread.
    frame_ready_rx: FrameReadyRx,
    /// A consumed ready signal whose image is still encoding. Cleared only
    /// after present or explicit absence/invalidation, never by capture.
    deferred_present: bool,
    /// Frame-ready sender (compositor thread will own this; stored here until
    /// the compositor thread is spawned and takes it).
    frame_ready_tx: Option<FrameReadyTx>,
    /// Runtime-owned degradation-notice lane. Each compositor generation gets
    /// a clone so a runtime mode switch does not sever connected sessions from
    /// later degradation transitions.
    degradation_notices: Option<tze_hud_protocol::session_server::DegradationNoticeSender>,
    /// The window surface (main thread owns this for the lifetime of the window).
    window_surface: Option<Arc<WindowSurface>>,
    /// Input processor for local feedback.
    input_processor: InputProcessor,
    /// Focus manager — tracks which node / tile has keyboard focus per tab.
    ///
    /// Updated on every pointer-down via `InputProcessor::process_with_focus`.
    /// Consulted by the keyboard drain for local command and composer routing.
    focus_manager: FocusManager,
    /// Frame pipeline (ArcSwap hit-test snapshot, overflow counters).
    pipeline: FramePipeline,
    /// Shutdown token.
    shutdown: ShutdownToken,
    /// Set when quiescent artifact output or validation failed.
    quiescent_failed: Arc<std::sync::atomic::AtomicBool>,
    /// Set by the compositor thread when a queued surface recovery cannot
    /// resume. `WindowedRuntime::run` maps this to a non-zero process result
    /// after the existing orderly event-loop cleanup completes.
    terminal_surface_recovery_failed: Arc<std::sync::atomic::AtomicBool>,
    /// Optional event-driven quiescent-efficiency measurement, initialized only
    /// after a real compositor and window surface exist.
    quiescent_efficiency: Option<WindowedQuiescentEfficiencyRunState>,
    /// Current cursor position (updated by CursorMoved events).
    cursor_x: f32,
    cursor_y: f32,
    /// True while the primary pointer button is down.
    ///
    /// Overlay hit-testing must remain captured during a press/drag sequence so
    /// Windows delivers the matching button release even if the cursor leaves the
    /// original hit region.
    left_button_down: bool,
    /// Last OS cursor-icon applied for portal resize/move affordances.
    ///
    /// Gates redundant `Window::set_cursor` calls so a steady stream of
    /// `PointerMove` events re-applies the platform cursor only when the
    /// affordance under the pointer actually changes.
    cursor_tracker: CursorIconTracker,
    /// Winit window handle (Some after window is created).
    window: Option<Arc<Window>>,
    /// Effective window mode after platform fallback resolution.
    ///
    /// This may differ from `config.window.mode` if an overlay-to-fullscreen
    /// fallback occurred (e.g., GNOME Wayland with no layer-shell).
    effective_mode: WindowMode,
    /// Active hit-regions for overlay input passthrough.
    ///
    /// In overlay mode, the cursor hittest is toggled on/off per frame based
    /// on whether the cursor is inside any of these regions.  Empty means all
    /// events pass through.
    hit_regions: Vec<HitRegion>,
    /// Whether the overlay currently captures the pointer (last
    /// `set_cursor_hittest` value). While `false` the OS delivers no pointer
    /// events, so raw mouse input (winit `DeviceEvent::MouseMotion`, listened
    /// for only while armed) is how the cursor entering an interactive region
    /// is noticed.
    overlay_capturing: bool,
    /// External static hit-regions configured by callers.
    static_hit_regions: Vec<HitRegion>,
    /// Runtime-managed widget hover trackers keyed by widget instance_name.
    widget_hover_trackers: std::collections::HashMap<String, WidgetHoverTracker>,
    dock_tooltip: dock_tooltip::DockTooltipVisit,
    dock_param_hover: dock_param_hover::DockParamHover,
    /// Last passive dock pointer sample for row `×` hover reveal.
    dock_pointer_point: Option<(f32, f32)>,
    dock_hovered_row_dirty: bool,
    /// Ends one MCP session scope (and any linked sibling) when a dock row `×`
    /// is pressed, reusing `.4`'s `McpServer::release_session`.
    scope_closer: ScopeCloseHandle,
    /// Pending widget SVG assets to register with the compositor after
    /// `init_widget_renderer` is called. Consumed once during first `resumed()`.
    pending_widget_svgs: Vec<crate::widget_startup::WidgetSvgAsset>,
    startup_diagnostics: Option<crate::operator::diagnostics::StartupDiagnostics>,
    /// MCP admission's text measurement (`clipped`); the compositor keeps it
    /// in step with what it draws once attached.
    text_fit: Arc<tze_hud_compositor::TextFitMeasurer>,
    /// Tracked modifier key state for shortcut detection.
    modifiers: winit::keyboard::ModifiersState,
    /// The monitor the primary window covers (`None` before the window
    /// exists). Its top-left is the scene origin.
    primary_monitor: Option<displays::MonitorSpec>,
    /// One overlay window per other connected monitor (hud-1pt5h).
    secondaries: Vec<displays::SecondaryDisplay>,
    /// Secondary surfaces + layout for the compositor thread.
    display_targets: displays::SharedDisplayTargets,
    /// The overlaid displays, secondaries in window order: where new
    /// question cards may be placed, and which window shows a card.
    placement_layout: Arc<StdMutex<tze_hud_compositor::DisplayLayout>>,
    /// Set when the monitor layout may have changed; re-synced next turn.
    displays_dirty: displays::DisplaysDirty,
    /// Last synced Windows owner-away state (false off Windows).
    owner_away: bool,
    /// Creates secondary surfaces on the compositor's device.
    surface_factory: Option<tze_hud_compositor::SurfaceFactory>,
    /// `[displays."<key>"] zones` from the config: zone name -> configured key.
    zone_displays: std::collections::HashMap<String, String>,
    /// Every connected monitor's config key, primary first, from the last
    /// published topology sync.
    display_keys: Vec<displays::KeyedMonitor>,
    /// `zone_displays` resolved against `display_keys`: zone -> OS name.
    /// Zones whose key matched nothing are absent (they stay on the primary).
    zone_targets: std::collections::HashMap<String, String>,
    /// The window the cursor was last reported in; `CursorMoved` positions
    /// are relative to it.
    cursor_window: Option<WindowId>,
    /// The overlay window that last took keyboard focus (`Some` index into
    /// `secondaries`, `None` for the primary). Tab onto a card on another
    /// display moves keys to that display's window.
    keyboard_window: Option<usize>,
    /// Times each secondary's window was recreated after its surface was
    /// lost; capped so a persistently failing monitor is left alone.
    secondary_recreates: std::collections::HashMap<String, u32>,
    /// Recent re-fits of each overlay window to its monitor, by monitor
    /// name; bounds a fight with the OS over a window's size.
    overlay_refits: std::collections::HashMap<String, displays::RefitBudget>,
    /// Window that received the current left-button press; it keeps
    /// capturing until release.
    press_window: Option<WindowId>,
    /// Zone affordance (`ZoneHitRegion::interaction_id`) the current press
    /// began on. A release activates a dismiss/action button only when it
    /// lands on the same affordance the press started on.
    zone_press: Option<String>,
    /// Fresh-card press guard ([`press_guard::PressGuard`]).
    press_guard: press_guard::PressGuard,
    notification_link_opener: crate::shell::link::LinkOpener,
    /// The newest pressed link's local feedback.
    link_feedback: Option<crate::shell::link::LinkFeedback>,
    notification_clipboard: crate::clipboard::Clipboard,
    copy_feedback: Option<notification_copy::CopyFeedback>,
    notification_reveal: notification_reveal::RevealState,
    window_go_to: window_go_to::WindowGoTo,
    context_menu_press: Option<widgets::ContextMenuPress>,
    context_menu_open: bool,
    context_menu_dismiss_pending: bool,
    notification_keydowns: std::collections::HashSet<String>,
    /// Coalesced WM_HOTKEY intent; only the main thread resolves a live card.
    answer_keyboard: answer_focus::AnswerKeyboardState,
    notification_reply: notification_reply::NotificationReplyState,
    /// Original primary drag identity and, only on a missed Up, its terminal event.
    primary_drag_gesture: Option<portal::PrimaryDragGesture>,
    /// Global design token map from scene startup.
    ///
    /// Stashed here after `run_scene_startup` returns so it can be applied
    /// to the compositor via `set_token_map` when the compositor is created in
    /// `resumed()`. After that call the field is no longer needed but is kept
    /// for potential hot-reload use.
    global_tokens: std::collections::HashMap<String, String>,
    /// `portal.window.resize_affordance_px` resolved from `global_tokens`,
    /// so the per-turn cursor pass need not resolve every portal token.
    /// Cleared whenever `global_tokens` is replaced.
    resize_affordance_px: std::cell::Cell<Option<f32>>,
    /// The window last given a non-arrow cursor shape: the pointer's
    /// window, which may be a secondary display's overlay.
    cursor_shape_window: Option<WindowId>,
    /// Live design tokens: the control panel and config edits
    /// change them; `global_tokens`, the portal driver and the compositor
    /// follow on their next turn. `None` in tests that build no scene.
    appearance: Option<Arc<crate::appearance::Appearance>>,
    /// The `appearance` generation `global_tokens` reflects.
    tokens_seen: u64,
    /// Last capture-exclusion change applied to the overlay windows.
    capture_seen: u64,
    /// Watches the config for `[design_tokens]` edits while it lives.
    _config_watch: Option<crate::appearance::watch::ConfigWatch>,
    /// `(tile_id, anchor_byte)` for an in-progress composer pointer drag-select.
    ///
    /// Set on `PointerDown` when the hit lands on the focused composer node,
    /// to that node's owning tile plus the byte computed for the down
    /// position. `tile_id` is retained (rather than re-deriving it from each
    /// Move event's own hit-test, which may miss once the drag leaves the
    /// node's bounds) so `PointerMove` can keep converting pointer coordinates
    /// into the same tile-local space and extend the draft selection from
    /// `anchor_byte` to the byte under the current pointer position via
    /// `set_pointer_selection`. `PointerUp` clears it (the selection itself
    /// remains — only the drag gesture ends). Also cleared when composer
    /// focus is lost mid-drag so a stale anchor cannot leak into the next
    /// focused composer.
    composer_pointer_drag_anchor: Option<(tze_hud_scene::SceneId, usize)>,
    /// Cursor the last pointer event resolved over portal text, links, copy
    /// buttons or the composer; `None` leaves the affordance cursor (hud-ljhku.2).
    reading_cursor: Option<tze_hud_input::PortalCursor>,
    /// Last-frame bounds of the HUD controls a primary press would act on.
    pressable_regions: Vec<HitRegion>,
    /// Per-portal resize state machines keyed by tile `SceneId`.
    ///
    /// Holds `PortalResizeState` for every portal tile that has been focused
    /// at least once. Created lazily on the first hotkey resize for a given
    /// portal tile; retained across keystrokes to maintain the monotonic
    /// sequence counter (which the adapter uses to detect skipped snapshots).
    ///
    /// Entries are pruned from the map when their tile is no longer present in
    /// the scene (see `prune_portal_resize_states`). Any in-flight gesture is
    /// abandoned cleanly because the tile is gone; the monotonic counter is
    /// discarded with the entry.
    portal_resize_states: std::collections::HashMap<tze_hud_scene::SceneId, PortalResizeState>,
    /// Resize chord identities whose `KeyDown` was consumed by the focused-portal
    /// hotkey path and whose matching `KeyUp` must therefore be swallowed.
    ///
    /// Live Windows (SendInput) can deliver release-only resize key streams, so
    /// `dispatch_key_up_event_inner` resizes on key-up as a fallback.
    /// This set keeps a normal physical down/up pair to exactly one resize: the
    /// key-down inserts the chord here, the matching key-up removes it instead of
    /// resizing again.
    consumed_portal_resize_keydowns: std::collections::HashSet<String>,
    /// Shell-reserved chord identities whose `KeyDown` was handled locally.
    /// Their matching `KeyUp` is consumed before focused-agent routing so an
    /// agent never observes half of a chrome-owned key sequence.
    consumed_shell_shortcut_keydowns: std::collections::HashSet<String>,
    /// Focused nodes holding local pressed feedback from a keyboard ACTIVATE,
    /// keyed by physical key identity until the matching key release.
    keyboard_activation_nodes: std::collections::HashMap<String, tze_hud_scene::SceneId>,
    /// Non-navigation command bindings whose raw key-down was replaced by a
    /// `CommandInputEvent`; their matching raw key-up must be swallowed too.
    consumed_command_keydowns: std::collections::HashSet<String>,
    /// Shared local composer echo state for the compositor thread.
    ///
    /// Written by the input-event thread (this thread) on every keystroke that
    /// mutates the composer draft.  The compositor thread drains it once per
    /// frame at frame start via `drain_local_composer_state`.
    ///
    /// `Some(Some(state))` = new draft snapshot; `Some(None)` = deactivate.
    /// `None` = no update since last drain (compositor keeps prior state).
    local_composer_state: LocalComposerStateHandle,
    /// IME composition in progress for the focused composer (hud-ljhku.13),
    /// forwarded with each echo snapshot; never part of the draft.
    composer_preedit: Option<tze_hud_compositor::ComposerPreedit>,
    /// Last applied OS IME cursor anchor for the portal composer so unchanged
    /// frames (e.g. 500 ms caret blinks) emit zero redundant OS IME calls.
    composer_ime_anchor: Option<(
        winit::window::WindowId,
        tze_hud_scene::SceneId,
        widgets::ImeCaretAnchor,
    )>,
    /// Kept drafts of unfocused composers for the compositor to draw, and the
    /// set last sent there (sent again only when it changes).
    kept_composer_drafts_state: tze_hud_compositor::KeptComposerDraftsHandle,
    kept_drafts_drawn: Vec<(tze_hud_scene::SceneId, String)>,
    /// Shared handle carrying the current keyboard-focus owner to the compositor's
    /// chrome-layer ring pass. Written each frame in `about_to_wait`
    /// from the active tab's `FocusManager` owner; the compositor draws the ring
    /// for whatever owner it names (node or tile-level), above all content.
    focus_ring_owner_state: FocusRingOwnerHandle,
    /// Focus and draft length for the `/admin/status` portals block, written
    /// with the focus ring each settle.
    surface_ui: crate::operator::surface_status::UiHandle,
    /// Shared handle carrying the portal tile whose resize-grip corner the pointer
    /// is over to the compositor's grip pass. Written each frame in
    /// `about_to_wait`: the focused portal's `SceneId` when the pointer sits over
    /// its bottom-right resize corner, else `None`. The compositor swaps that
    /// tile's grip mark to `hover_color`. Cloned from
    /// `compositor.resize_grip_hover_state` at init.
    resize_grip_hover_state: ResizeGripHoverHandle,
    /// Shared handle carrying the tile the pointer is over, whose viewer close
    /// button the compositor shows. Written each `about_to_wait`
    /// from the polled cursor; cloned from `compositor.tile_close_hover_state`.
    tile_close_hover_state: TileCloseHoverHandle,
    drag_handle_hover_state: DragHandleHoverHandle,
    /// True after `CursorLeft` until the next `CursorMoved`: the pointer is
    /// outside the window, so no tile is hovered.
    cursor_left_window: bool,
    /// Reverse channel: the compositor publishes the active composer's
    /// wrapped-line layout here each frame; this (main) thread reads it before
    /// dispatching ArrowUp/ArrowDown so the caret can step between soft-wrapped
    /// visual rows. Cloned from `compositor.composer_visual_layout` at init.
    composer_visual_layout: tze_hud_compositor::ComposerVisualLayoutHandle,
    notification_reply_visual_layout: tze_hud_compositor::NotificationReplyVisualLayoutHandle,
    /// Portal driver: owns the `PortalHub` and renders its portals on each
    /// `about_to_wait` call.  Wires
    /// `InputProcessor::notify_tile_content_appended` so follow-tail advances
    /// and scrolled-back stability is preserved.
    portal_projection_driver: crate::portal::PortalDriver,
    /// `GET /admin/screenshot` requests for the compositor thread to serve.
    capture_inbox: crate::operator::screenshot::CaptureInbox,
    /// Keyboard events deferred because the shared-state or scene lock was busy
    /// at dispatch time.
    ///
    /// When `dispatch_key_down_event`, `dispatch_key_up_event`, or
    /// `dispatch_character_event` cannot acquire the async Tokio mutex via
    /// `try_lock`, the raw event is pushed here rather than blocking the
    /// event-loop thread.  `drain_pending_keyboard_events` retries from
    /// `about_to_wait` once per iteration, matching the sibling deferral
    /// pattern in `drain_portal_projection`.
    ///
    /// In normal operation the queue is empty; it only accumulates under the
    /// brief lock contention window caused by concurrent gRPC scene mutations.
    /// The queue is unbounded but bounded in practice by the number of
    /// keystrokes that arrive during a single lock-contention window.
    pending_keyboard_events: VecDeque<PendingKeyboardEvent>,
    /// Wheel input that found the scene lock busy. Applied in
    /// order on the next successful lock; consecutive notches at the same
    /// pointer position coalesce, so the queue stays tiny.
    pending_scroll: VecDeque<lifecycle::RetainedScroll>,
    /// A pointer Move found the scene lock busy. Hover and
    /// hit-testing follow the latest position, so one flag suffices: the
    /// retry replays a Move at the current cursor position.
    pending_pointer_move: bool,
    /// Pointer presses and releases that found the scene lock busy
    ///. Unlike a Move, each is a discrete action at its own
    /// position, so they replay in arrival order rather than coalescing.
    pending_pointer_buttons: VecDeque<lifecycle::RetainedButton>,
    /// Cumulative count of interactive-feedback scene updates dropped because the
    /// main-thread `spin_acquire` timed out on the scene / shared-state lock
    /// during a guaranteed-feedback gesture (drag-move / live resize) — the exact
    /// symptom the lock-scope fix targets (see [`INTERACTION_LOCK_BUDGET`]).
    ///
    /// This is the confirmation lever for the fix: with the compositor no longer
    /// holding the scene lock across the vsync-blocking present, this counter
    /// should stay at 0 during a live drag. It is surfaced through the existing
    /// best-effort `diag` log (throttled) and readable directly in tests.
    ///
    /// Incremented via interior mutability at the `spin_acquire` miss sites; the
    /// borrow of this field ends before any `&mut self` work in the same tick.
    interaction_feedback_lock_misses: std::sync::atomic::AtomicU64,
}

impl WindowedRuntimeState {
    /// Clone the runtime-owned notice lane for each compositor generation.
    fn compositor_runtime_senders(
        &self,
    ) -> Option<tze_hud_protocol::session_server::DegradationNoticeSender> {
        self.degradation_notices.clone()
    }
}

// ─── WinitApp ────────────────────────────────────────────────────────────────

/// `ApplicationHandler` implementation for winit 0.30 event loop.
///
/// The main thread creates the window in `resumed()`, initialises the
/// compositor + surface, spawns the compositor thread, then processes
/// window events on every `window_event()` call.
struct WinitApp {
    state: WindowedRuntimeState,
}

/// Block a dedicated availability waiter until both locks needed by main-loop
/// scene work have become obtainable, then return immediately. This function is
/// only called off the winit event thread by [`WindowedWake`]'s coalesced
/// completion waiter; the event loop itself always uses `try_lock`.
fn wait_for_shared_scene_availability(shared_state: Arc<Mutex<SharedState>>) {
    let shared = shared_state.blocking_lock();
    let scene = Arc::clone(&shared.scene);
    drop(shared);
    drop(scene.blocking_lock());
}

/// Translate a portal authority deadline into an event-loop wait.
///
/// A past deadline normally gets one immediate turn after a successful drain.
/// When that drain could not acquire the scene, however, retrying the same
/// past deadline would be correctness polling; the caller installs a
/// completion-driven availability wake instead.
fn portal_deadline_after_drain(
    portal_deadline: PortalWakeDeadline,
    now: Instant,
    now_wall_us: u64,
    portal_drain: PortalProjectionDrain,
) -> Option<Deadline> {
    let remaining_us = portal_deadline.wall_us.saturating_sub(now_wall_us);
    if remaining_us == 0 {
        (!portal_drain.is_deferred()).then_some(Deadline::new(now, portal_deadline.wakeup_source()))
    } else {
        // Keep the wall-clock observation paired with `now`. Calling
        // Keep using the supplied observation here; a second wall-clock
        // sample could turn a crossing deadline into an accidental immediate
        // retry while the portal drain is still deferred.
        Some(Deadline::new(
            now + std::time::Duration::from_micros(remaining_us),
            portal_deadline.wakeup_source(),
        ))
    }
}

/// Preserve the runtime's terminal GPU-loss shutdown path when a compositor
/// surface recovery cannot resume normal presentation.
///
/// The main event loop observes the shutdown token on its next proxy wake and
/// exits cleanly; `ShutdownReason::GpuDeviceLost` retains the existing non-zero
/// graceful-shutdown classification without changing any agent-facing API.
fn shutdown_after_terminal_surface_recovery(
    shutdown: &crate::threads::ShutdownToken,
    wake: &WindowedWake,
    terminal_surface_recovery_failed: &std::sync::atomic::AtomicBool,
) {
    tracing::error!("window surface recovery failed terminally; requesting GPU-loss shutdown");
    terminal_surface_recovery_failed.store(true, std::sync::atomic::Ordering::Release);
    shutdown.trigger(crate::threads::ShutdownReason::GpuDeviceLost);
    wake.notify_main(crate::idle_efficiency::RuntimeWakeupSource::Shutdown);
}

// Temporary bounded checkpoints for the retained Windows uninstall timeout.
// PID binding separates the tracked fullscreen instance from installer/boot logs.
fn trace_shutdown_phase(phase: &'static str) {
    tracing::info!(
        pid = std::process::id(),
        phase,
        "[DEBUG-hud-lks0i] lifecycle"
    );
}

/// The part of winit's [`ActiveEventLoop`] that leaving the loop uses.
trait LoopExit {
    fn set_control_flow(&self, control_flow: ControlFlow);
    fn exit(&self);
}

impl LoopExit for ActiveEventLoop {
    fn set_control_flow(&self, control_flow: ControlFlow) {
        ActiveEventLoop::set_control_flow(self, control_flow);
    }

    fn exit(&self) {
        ActiveEventLoop::exit(self);
    }
}

/// Leave the event loop without waiting for another message.
///
/// winit on Windows checks the exit flag only after the wait that follows
/// `about_to_wait` returns. Under `ControlFlow::Wait`, `exit()` alone keeps the
/// process alive until some unrelated message arrives: about 2 s on a busy
/// desktop, minutes on an idle HUD, while the old instance holds the
/// single-instance mutex that an update or installer is waiting for.
/// `Poll` makes that wait return at once.
fn leave_event_loop(event_loop: &impl LoopExit) {
    native::disable_all_chrome_observers();
    event_loop.set_control_flow(ControlFlow::Poll);
    event_loop.exit();
}

impl WinitApp {
    fn handle_close_request(&self, event_loop: &impl LoopExit, windows: bool) {
        if windows && self.state.effective_mode == WindowMode::Overlay {
            tracing::info!("close request ignored on an overlay; quit from the tray");
            return;
        }
        tracing::info!("main thread: window close requested");
        self.state
            .shutdown
            .trigger(crate::threads::ShutdownReason::Clean);
        leave_event_loop(event_loop);
    }

    /// Leave the event loop if shutdown was requested; true when it did.
    fn leave_if_shutdown(&self, event_loop: &impl LoopExit) -> bool {
        if !self.state.shutdown.is_triggered() {
            return false;
        }
        trace_shutdown_phase("main_shutdown_observed");
        tracing::info!("main thread: shutdown observed; leaving event loop");
        leave_event_loop(event_loop);
        true
    }

    /// Arrange one completion-driven retry for main-thread work that could not
    /// inspect or mutate the shared scene because either async mutex was held.
    ///
    /// This deliberately runs the blocking waits on the dedicated availability
    /// worker, never on winit's event thread.  Coalescing lives in
    /// [`WindowedWake`], so multiple busy observations while the same holder is
    /// active still create only one release-driven retry.
    fn schedule_shared_scene_availability_wake(&self) {
        let shared_state = Arc::clone(&self.state.shared_state);
        self.state.wake.schedule_main_after_availability(move || {
            wait_for_shared_scene_availability(shared_state);
        });
    }

    /// Claim a scheduled deadline that became due before or during this event
    /// loop turn. `WaitCancelled` may arrive just before the deadline and the
    /// settle work may cross it, so `ResumeTimeReached` cannot be the only claim
    /// point.
    fn claim_due_scheduled_main_deadline(
        &mut self,
        now: Instant,
    ) -> Option<wake::MainWorkCheckpoint> {
        let deadline = self
            .state
            .scheduled_main_deadline
            .filter(|deadline| deadline.at <= now)?;
        self.state.scheduled_main_deadline = None;
        // This deadline piggybacks on the already-counted proxy/OS event that
        // cancelled the wait. Only `ResumeTimeReached` records a timer-caused
        // main-loop wakeup.
        Some(self.state.wake.mark_main_work_pending(deadline.source))
    }
}

impl WinitApp {
    /// Service a timer wake: count it and, for a due main-owned deadline, owe a
    /// compositor notification (full turn).
    fn on_resume_time_reached(&mut self, now: Instant) {
        let Some(deadline) = self
            .state
            .scheduled_main_deadline
            .filter(|deadline| deadline.at <= now)
        else {
            if self
                .state
                .dock_tooltip
                .next_due()
                .is_some_and(|due| due <= now)
            {
                self.state.wake.counters().record_main_wakeup(
                    crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
                );
            }
            return;
        };
        self.state.scheduled_main_deadline = None;
        self.state
            .wake
            .counters()
            .record_main_wakeup(deadline.source);
        // Main-owned deadlines (portal liveness/cadence, hover, and chrome
        // expiry) mutate the scene later in `about_to_wait`. Mark a
        // post-mutation compositor notification as owed; a pre-mutation wake can
        // otherwise be consumed against the old scene and strand the
        // newly-created work.
        self.state.wake.mark_main_work_pending(deadline.source);
    }

    /// Take a live design-token change into the main thread's
    /// copy (portal geometry, hit testing) and the portal driver (portals
    /// attached from now on).
    fn sync_design_tokens(&mut self) {
        let Some(map) = self
            .state
            .appearance
            .as_ref()
            .and_then(|a| a.live.if_changed(&mut self.state.tokens_seen))
        else {
            return;
        };
        self.state.global_tokens = (*map).clone();
        self.state.resize_affordance_px.set(None);
        self.state
            .portal_projection_driver
            .apply_token_map(self.state.global_tokens.clone());
        tracing::debug!(
            token_count = self.state.global_tokens.len(),
            "windowed: live design tokens taken"
        );
    }
}

impl WinitApp {
    /// Whether this turn left scene work for a later one: a deferred drain,
    /// input retained because the scene lock was busy, or link feedback not
    /// yet drawn. Settling can
    /// complete while retained input still waits on a lock that another
    /// thread (such as an availability waiter) briefly holds.
    fn has_deferred_scene_work(&self, drain: &PortalProjectionDrain) -> bool {
        self.state.dock_param_hover.has_debt()
            || drain.is_deferred()
            || !self.state.pending_keyboard_events.is_empty()
            || !self.state.pending_scroll.is_empty()
            || self.state.pending_pointer_move
            || !self.state.pending_pointer_buttons.is_empty()
            || self.state.link_feedback.as_ref().is_some_and(|f| !f.drawn)
            || self.state.press_guard.observation_due
            || self
                .state
                .primary_drag_gesture
                .as_ref()
                .is_some_and(|gesture| gesture.terminal.is_some())
    }

    /// Settle the scene-side main-thread work for one event-loop turn: flush
    /// the composer draft, retry deferred keystrokes, dispatch MCP portal ops,
    /// and drain the portal projection into the scene. Needs no window or
    /// GPU, so the headless harness runs exactly this sequence too.
    fn settle_scene_work(&mut self) -> PortalProjectionDrain {
        self.drain_chrome_capture_cancellation();
        // Terminal pointer intent survives lock contention. Keep the ordinary
        // composer/portal turn running even if this cleanup cannot lock yet.
        let mut chrome_scene_changed = false;
        if self.state.input_processor.chrome_feedback_cancel_pending {
            if let Ok(shared) = self.state.shared_state.try_lock() {
                if let Ok(mut scene) = shared.scene.try_lock() {
                    chrome_scene_changed =
                        self.state.input_processor.clear_chrome_feedback(&mut scene);
                }
            }
        }
        // Opportunistically reconverge the lock-free active_tab mirror from the
        // authoritative scene. The mirror is also refreshed at the
        // point of every active_tab change (gRPC mutation apply, pointer-down
        // tab switch), but this best-effort per-frame sync is a safety net so a
        // mirror can never drift indefinitely from any tab-change path.  Uses
        // try_lock — never stalls the event loop; simply skips this frame if the
        // scene lock is momentarily busy.
        self.refresh_active_tab_mirror_opportunistic();
        // Publish the active tab's current focus owner to the compositor's
        // chrome-layer ring pass. Per-frame + latest-wins so the ring
        // tracks Tab/click/Escape focus changes without instrumenting every
        // transition site; the compositor recomputes bounds from the live scene,
        // so geometry changes (resize/drag) stay fresh without a focus event.
        self.clear_focus_on_removed_tile();
        self.push_focus_ring_owner();
        self.push_kept_composer_drafts();
        // Publish the resize-grip hover target: when the pointer sits
        // over the focused portal's bottom-right resize corner, the compositor
        // lights that tile's grip in hover_color. Same per-frame + latest-wins
        // cadence as the focus-ring push above.
        self.push_resize_grip_hover();
        // Publish the tile under the pointer so the compositor shows its viewer
        // close button. Same per-frame + latest-wins cadence;
        // an unchanged target costs the compositor nothing.
        self.push_tile_close_hover();
        self.push_drag_handle_hover();
        // Retry any keyboard events that were deferred because the scene lock
        // was busy during dispatch. Runs after composer flush so
        // deferred keystrokes re-enter the same path as fresh ones.
        self.drain_pending_keyboard_events();
        // Retry pointer input that found the scene lock busy.
        let retained_pointer_changed = self.drain_retained_pointer_input();
        let edge_scroll_changed = self.settle_output_edge_scroll(Instant::now());
        let link_feedback_changed = self.settle_link_feedback(Instant::now());
        let copy_feedback_changed = self.settle_copy_feedback(Instant::now());
        let reveal_changed = self.settle_notification_reveal(Instant::now());
        let go_to_changed = self.settle_go_to(Instant::now());
        let hold_changed = self.settle_notification_hold();
        let guard_changed = self.settle_press_guard();
        self.recover_chrome_capture();
        // Render the portals.
        // Must run AFTER composer flush so draft state is settled before portal
        // content is refreshed.  Uses try_lock on the scene to avoid blocking
        // the main thread (deferred to next about_to_wait if busy).
        let portal_drain = self.drain_portal_projection();
        if matches!(portal_drain, PortalProjectionDrain::Completed { .. }) {
            self.sync_portal_tile_owners();
        }
        // Prune stale portal_resize_states entries for tiles removed from the
        // scene. Retain the availability wake if its lock is busy.
        let pruned_drag = self.prune_portal_resize_states();
        let settled_drag = self.drain_pending_drag_terminal();
        let drag_scene_changed = pruned_drag.scene_changed()
            || settled_drag
            || chrome_scene_changed
            || retained_pointer_changed
            || edge_scroll_changed
            || link_feedback_changed
            || copy_feedback_changed
            || reveal_changed
            || go_to_changed
            || hold_changed
            || guard_changed;
        if self.state.input_processor.chrome_feedback_cancel_pending || pruned_drag.is_deferred() {
            // Chrome cleanup can consume its pending flag before the separate
            // drag-feedback borrow. Preserve either unfinished phase through the
            // existing coalesced scene-availability wake, including mutations
            // already made by the ordinary portal turn.
            if drag_scene_changed || portal_drain.scene_changed() {
                self.state
                    .wake
                    .notify_compositor(crate::idle_efficiency::RuntimeWakeupSource::SceneChange);
            }
            return PortalProjectionDrain::Deferred;
        }
        match portal_drain {
            PortalProjectionDrain::Completed { scene_changed } => {
                PortalProjectionDrain::Completed {
                    scene_changed: scene_changed || drag_scene_changed,
                }
            }
            PortalProjectionDrain::Deferred => {
                if drag_scene_changed {
                    // The scene became available between drains. Preserve the
                    // portal retry while publishing the drag mutation already made.
                    self.state.wake.notify_compositor(
                        crate::idle_efficiency::RuntimeWakeupSource::SceneChange,
                    );
                }
                PortalProjectionDrain::Deferred
            }
        }
    }
    fn sync_portal_tile_owners(&mut self) {
        let Ok(state) = self.state.shared_state.try_lock() else {
            return;
        };
        let Ok(mut scene) = state.scene.try_lock() else {
            return;
        };
        sync_portal_tile_owners(&self.state.portal_projection_driver, &mut scene);
    }

    pub(super) fn settle_dock_roster(&mut self) -> bool {
        let Ok(state) = self.state.shared_state.try_lock() else {
            return false;
        };
        let Ok(mut scene) = state.scene.try_lock() else {
            return false;
        };
        let mut changed = false;
        if self.state.dock_hovered_row_dirty || scene.overlay.dock_hovered_row.is_some() {
            self.state.dock_hovered_row_dirty = false;
            let hovered = self.state.dock_pointer_point.and_then(|(x, y)| {
                scene.dock_roster_view().and_then(|roster| {
                    roster
                        .rows
                        .into_iter()
                        .find(|row| {
                            row.drawn && row.row_rect.is_some_and(|r| r.contains_point(x, y))
                        })
                        .map(|row| row.namespace)
                })
            });
            changed |= scene.set_dock_hovered_row(hovered);
        }
        changed |= scene.expire_dock_roster_done();
        changed |= scene.reconcile_dock_roster_collapse(true);
        changed
    }
}

pub(crate) fn sync_portal_tile_owners(
    driver: &crate::portal::PortalDriver,
    scene: &mut SceneGraph,
) {
    let missing: Vec<(tze_hud_scene::SceneId, String)> = scene
        .overlay
        .portal_surfaces
        .keys()
        .copied()
        .filter(|tile_id| !scene.overlay.tile_portal_owners.contains_key(tile_id))
        .filter_map(|tile_id| driver.key_for_tile(tile_id).map(|key| (tile_id, key.agent)))
        .collect();
    for (tile_id, owner) in missing {
        scene.overlay.tile_portal_owners.insert(tile_id, owner);
    }
}

impl ApplicationHandler<RuntimeWakeEvent> for WinitApp {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        match cause {
            StartCause::ResumeTimeReached { .. } => {
                self.on_resume_time_reached(Instant::now());
            }
            StartCause::WaitCancelled { .. } => {
                // EventLoopProxy delivery also cancels a parked wait, but that
                // wake is runtime-requested and is counted by `user_event`.
                // Only an unattributed cancellation belongs in the separate
                // operating-system bucket.
                if !self.state.wake.has_pending_proxy_event() {
                    self.state
                        .wake
                        .counters()
                        .record_excluded_operating_system_wakeup();
                }
            }
            StartCause::Init | StartCause::Poll => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        self.on_device_event(&event);
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: RuntimeWakeEvent) {
        self.state.cursor_entry.tick = false;
        let source = self.state.wake.take_main_source();
        self.state.wake.counters().record_main_wakeup(source);
    }

    /// Called by winit when the event loop has processed all pending events for
    /// the current iteration. Re-syncs the per-monitor windows here when the
    /// monitor layout changed: no window events are in flight.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if std::mem::take(&mut self.state.cursor_entry.tick) {
            if let CursorEntryTurn::Quiet { next } = self.cursor_entry_turn() {
                self.state.scheduled_main_deadline = next;
                let wake_at = next
                    .into_iter()
                    .map(|deadline| deadline.at)
                    .chain(self.state.dock_tooltip.next_due())
                    .min();
                event_loop
                    .set_control_flow(wake_at.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
                return;
            }
        }
        // A proxy/OS event can cancel WaitUntil immediately before its instant,
        // then settle work can cross the deadline. Claim it before the work
        // checkpoint so its typed post-settle compositor wake cannot be lost.
        let _ = self.claim_due_scheduled_main_deadline(Instant::now());
        // Acknowledge only producer work that was visible before this drain.
        // Notifications racing after this checkpoint retain a later generation
        // for the next event-loop turn and cannot be erased at settle time.
        let main_work_checkpoint = self.state.wake.main_work_checkpoint();
        if self.leave_if_shutdown(event_loop) {
            return;
        }
        self.sync_panel_focus();
        self.sync_safe_mode_interaction();
        self.sync_notification_reply();
        self.sync_answer_focus();
        self.sync_design_tokens();
        self.sync_capture_exclusion();
        if displays::take_dirty(&self.state.displays_dirty) {
            self.invalidate_dock_cursor();
            self.sync_displays(event_loop);
        }
        self.sync_owner_away();
        self.sync_zone_assignments();
        let dock_contact_changed = self.refresh_cursor_position_from_os();
        self.synthesize_left_release_if_physically_up();
        self.refresh_widget_hover_tracking();
        self.update_overlay_cursor_hittest();
        // The cursor follows controls that appear or leave under a resting pointer.
        self.update_portal_cursor_icon();
        let portal_drain = self.settle_scene_work();
        let mut settled_scene_changed = portal_drain.scene_changed() || dock_contact_changed;

        // ── Per-frame ticks + present poll ────────────────────
        // Moved here from the `RedrawRequested` handler so the main loop no
        // longer self-perpetuates a `request_redraw` every frame purely to drive
        // these. `about_to_wait` fires after each explicit event or scheduled
        // deadline (and hosts portal/input draining above). `maybe_present_frame`
        // is a cheap watch-channel poll that presents only when the compositor
        // signalled a new frame — with the compositor render gate that now
        // happens only when the scene changed or an animation is in flight.
        self.tick_widget_hover_tracking();
        // Auto-dismiss the drag-handle context menu after 3 seconds.
        self.tick_context_menu_auto_dismiss();
        self.maybe_present_frame();

        let now = Instant::now();
        settled_scene_changed |= self.settle_dock_tooltip(now);
        settled_scene_changed |= self.settle_dock_param_hover(now);
        settled_scene_changed |= self.settle_dock_roster();
        let counters = Arc::clone(self.state.wake.counters());
        let quiescent_completion = self
            .state
            .quiescent_efficiency
            .as_mut()
            .and_then(|measurement| measurement.advance(now, counters.as_ref()));
        if let Some(completion) = quiescent_completion {
            let measurement = self
                .state
                .quiescent_efficiency
                .as_ref()
                .expect("measurement must remain available until its artifact is written");
            let artifact_path = measurement.emit_path().to_path_buf();
            let write_result = measurement.write(&completion);
            if let Err(error) = write_result {
                tracing::error!(
                    %error,
                    path = %artifact_path.display(),
                    "failed to write quiescent-efficiency runtime artifact"
                );
                self.state
                    .quiescent_failed
                    .store(true, std::sync::atomic::Ordering::Release);
            } else if completion.validation.passed {
                tracing::info!(
                    path = %artifact_path.display(),
                    wakeups = completion.artifact.wakeups.combined_runtime_driven,
                    "quiescent-efficiency runtime artifact written"
                );
            } else {
                tracing::error!(
                    path = %artifact_path.display(),
                    violations = ?completion.validation.violations,
                    "quiescent-efficiency runtime artifact failed validation"
                );
                self.state
                    .quiescent_failed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            self.state
                .shutdown
                .trigger(crate::threads::ShutdownReason::Clean);
            leave_event_loop(event_loop);
            return;
        }

        let deadline_crossed_during_settle = self.claim_due_scheduled_main_deadline(now);
        let mut deadlines = Vec::new();
        if let Some(at) = self.state.dock_param_hover.next_due() {
            deadlines.push(Deadline::new(
                at,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        if let Some(at) =
            crate::widget_hover::next_hover_deadline(&self.state.widget_hover_trackers)
        {
            deadlines.push(Deadline::new(
                at,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        // A shown link result ends once; an open handoff waits for its worker's wake.
        if let Some(at) = self.state.link_feedback.as_ref().and_then(|f| f.until) {
            deadlines.push(Deadline::new(
                at,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        if let Some(feedback) = self.state.copy_feedback {
            deadlines.push(Deadline::new(
                feedback.until,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        if let Some(at) = self.state.notification_reveal.next_deadline() {
            deadlines.push(Deadline::new(
                at,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        if let Some(at) = self.state.window_go_to.next_deadline() {
            deadlines.push(Deadline::new(
                at,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        if !self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
            && !self
                .state
                .control_panel
                .as_ref()
                .is_some_and(|panel| panel.is_open())
            && let Some(at) = self.state.input_processor.output_reading.next_edge_scroll()
        {
            deadlines.push(Deadline::new(
                at,
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            ));
        }
        let mut inspected_scene_deadlines = false;
        if let Ok(state) = self.state.shared_state.try_lock()
            && let Ok(scene) = state.scene.try_lock()
        {
            inspected_scene_deadlines = true;
            if let Some(portal_deadline) = self
                .state
                .portal_projection_driver
                .next_wake_deadline(&scene)
            {
                let now_wall_us = scene.now_wall_us();
                if let Some(deadline) =
                    portal_deadline_after_drain(portal_deadline, now, now_wall_us, portal_drain)
                {
                    deadlines.push(deadline);
                }
            }
            // A destructive hold fires on time even when no frame is drawn
            // (reduced motion, or a sweep already full).
            let (hold_ms, _) = notification_hold::hold_timing(&self.state.global_tokens);
            if let Some(due) = scene.notification_hold_due_mono_us(hold_ms) {
                let remaining_us = due.saturating_sub(scene.now_monotonic_us());
                deadlines.push(Deadline::new(
                    now + std::time::Duration::from_micros(remaining_us),
                    crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
                ));
            }
            // A press guard ending under a still pointer brings back hover
            // and the hand without pointer motion.
            if let Some(until) = self.state.press_guard.until_us()
                && until > scene.now_monotonic_us()
            {
                let remaining_us = until - scene.now_monotonic_us();
                deadlines.push(Deadline::new(
                    now + std::time::Duration::from_micros(remaining_us),
                    crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
                ));
            }
            if let Some(due_mono_us) = scene.next_dock_roster_collapse_due_us() {
                let remaining_us = due_mono_us.saturating_sub(scene.now_monotonic_us());
                deadlines.push(Deadline::new(
                    now + std::time::Duration::from_micros(remaining_us),
                    crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline,
                ));
            }
            if let Some(due_mono_us) = scene.next_dock_roster_done_due_us() {
                let remaining_us = due_mono_us.saturating_sub(scene.now_monotonic_us());
                deadlines.push(Deadline::new(
                    now + std::time::Duration::from_micros(remaining_us),
                    crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline,
                ));
            }
            if let Some(menu) = &scene.overlay.drag_handle_context_menu {
                const AUTO_DISMISS_NS: u64 = 3_000_000_000;
                let remaining_ns = menu
                    .shown_at_ns
                    .saturating_add(AUTO_DISMISS_NS)
                    .saturating_sub(nanoseconds_since_start());
                deadlines.push(Deadline::new(
                    now + std::time::Duration::from_nanos(remaining_ns),
                    crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline,
                ));
            }
        }
        if let Some(listen) = self.sync_cursor_entry_listening() {
            event_loop.listen_device_events(listen);
        }
        let has_deferred_scene_work = self.has_deferred_scene_work(&portal_drain);
        if !inspected_scene_deadlines || has_deferred_scene_work {
            // Lock contention is not a deadline. Install one coalesced waiter
            // that wakes the main loop only after the shared scene is actually
            // available, rather than correctness-polling every millisecond.
            self.schedule_shared_scene_availability_wake();
        }
        let next = deadlines.iter().copied().min_by_key(|deadline| deadline.at);
        self.state.scheduled_main_deadline = next;
        let quiescent_deadline = self
            .state
            .quiescent_efficiency
            .as_ref()
            .and_then(WindowedQuiescentEfficiencyRunState::next_deadline);
        // Dwell is main-owned. Only a tooltip that can actually show/hide
        // needs to take the normal post-settle compositor wake.
        let main_only = quiescent_deadline
            .into_iter()
            .chain(self.state.dock_tooltip.next_due())
            .min();
        let control_flow = match (control_flow_for_deadlines(now, deadlines), main_only) {
            (ControlFlow::Wait, Some(deadline)) => ControlFlow::WaitUntil(deadline),
            (ControlFlow::WaitUntil(main_deadline), Some(deadline)) => {
                ControlFlow::WaitUntil(main_deadline.min(deadline))
            }
            (ControlFlow::Poll, Some(_)) => ControlFlow::Poll,
            (control_flow, None) => control_flow,
        };
        event_loop.set_control_flow(control_flow);
        if let Some(deadline_checkpoint) = deadline_crossed_during_settle {
            self.state.wake.finish_main_work(main_work_checkpoint);
            self.state
                .wake
                .finish_main_work_after_settle(deadline_checkpoint, settled_scene_changed);
        } else {
            self.state
                .wake
                .finish_main_work_after_settle(main_work_checkpoint, settled_scene_changed);
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.window.is_some() {
            return; // Already initialised.
        }

        trace_shutdown_phase("resumed_enter");
        // ── Create winit window ────────────────────────────────────────────
        // Clone the title and snapshot configured dimensions before any mutation
        // to avoid borrow conflicts when we later update the config in-place for
        // overlay auto-sizing.
        let window_title = self.state.config.window.title.clone();
        let cfg_width = self.state.config.window.width;
        let cfg_height = self.state.config.window.height;

        // Build window attributes based on the effective window mode.
        //
        // Fullscreen: borderless fullscreen — compositor owns the entire display
        //   with an opaque background. All input captured.
        //
        // Overlay: transparent, borderless, always-on-top window with per-region
        //   input passthrough via set_cursor_hittest().
        let attrs = match self.state.effective_mode {
            WindowMode::Fullscreen => {
                tracing::info!(
                    "window mode: fullscreen (borderless) — compositor owns display, all input captured"
                );
                WindowAttributes::default()
                    .with_title(window_title)
                    // Borderless fullscreen on the current monitor.
                    .with_fullscreen(Some(Fullscreen::Borderless(None)))
                    .with_decorations(false)
            }
            WindowMode::Overlay => {
                // Overlay auto-size (the default): the primary window covers
                // the primary monitor at its native physical size, and
                // `sync_displays` adds one window per other monitor. Explicit
                // --width/--height (or no detectable monitor) gives a single
                // window of the configured size on the primary.
                let monitors = if self.state.config.overlay_auto_size {
                    displays::enumerate_monitors(event_loop)
                } else {
                    None
                };
                let primary = match monitors {
                    Some((primary, others)) => {
                        tracing::info!(
                            primary = %primary.name,
                            others = ?others.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
                            "overlay: monitors detected"
                        );
                        primary
                    }
                    None => {
                        if self.state.config.overlay_auto_size {
                            tracing::warn!(
                                cfg_width,
                                cfg_height,
                                "overlay: no monitors detected (headless?); using configured size"
                            );
                        }
                        displays::MonitorSpec {
                            name: "PRIMARY".into(),
                            x: 0,
                            y: 0,
                            width: cfg_width,
                            height: cfg_height,
                            scale: 1.0,
                            dock_bounds_observed: false,
                        }
                    }
                };
                // Downstream code (surface init, logging) sees the resolved
                // dimensions rather than the stale defaults.
                self.state.config.window.width = primary.width;
                self.state.config.window.height = primary.height;
                tracing::info!(
                    width = primary.width,
                    height = primary.height,
                    position_x = primary.x,
                    position_y = primary.y,
                    auto_size = self.state.config.overlay_auto_size,
                    "window mode: overlay/HUD — transparent borderless always-on-top"
                );
                let attrs = displays::overlay_window_attributes(window_title, &primary);
                self.state.primary_monitor = Some(primary);
                attrs
            }
        };

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                tracing::error!("failed to create window: {e}");
                leave_event_loop(event_loop);
                return;
            }
        };

        let chrome_observer = native::ChromeWindowObserver::install(
            &window,
            self.state.wake.main_work_notifier(),
            self.state.effective_mode == WindowMode::Overlay,
        );
        // Before the first present: a saved "Hide from screen capture".
        self.state
            .live
            .capture
            .apply_new(0, &window, displays::set_capture_affinity);

        // In overlay mode, initialise cursor hittest to false so all pointer
        // events pass through to the desktop until the cursor enters a
        // hit-region.  The hittest is toggled per-frame in enqueue_pointer_event()
        // per Overlay click-through.
        if self.state.effective_mode == WindowMode::Overlay {
            if let Err(e) = window.set_cursor_hittest(false) {
                tracing::warn!(
                    error = %e,
                    "overlay mode: set_cursor_hittest(false) failed — passthrough \
                     may not work on this platform/compositor"
                );
            }
            if !chrome_observer.activation_ready() {
                tracing::error!("overlay: native overlay styles unavailable");
                leave_event_loop(event_loop);
                return;
            }
            // Hidden/inactive creation lets the subclass/style take effect
            // before winit's first SW_SHOWNOACTIVATE.
            window.set_visible(true);
        }

        self.state.window = Some(window.clone());
        chrome_observer.publish();
        self.refresh_widget_hover_tracking();

        let cfg = self.state.config.clone();
        let monitor_refresh_millihz = window
            .current_monitor()
            .and_then(|monitor| monitor.refresh_rate_millihertz());
        let degradation_effective_fps =
            crate::degradation::effective_degradation_fps(cfg.target_fps, monitor_refresh_millihz);
        tracing::info!(
            target_fps = cfg.target_fps,
            ?monitor_refresh_millihz,
            degradation_effective_fps,
            "windowed: froze startup degradation cadence"
        );
        let window_clone = window.clone();

        // ── Resolve actual surface dimensions ─────────────────────────────
        // Query the actual physical size of the window AFTER creation.
        // On Windows the OS may constrain the window to the monitor bounds or
        // apply DPI scaling, so `window.inner_size()` may differ from the
        // requested cfg.window.width/height.  Using the configured values
        // directly causes wgpu to configure the swapchain at a size that
        // doesn't match the surface handle's drawable area, which triggers a
        // validation panic in `surface.configure()`.
        //
        // `window.inner_size()` returns `PhysicalSize<u32>` — physical pixels —
        // when per-monitor DPI awareness is active (guaranteed by the embedded
        // manifest in `tze_hud_app/tze_hud.manifest`). Do NOT multiply by
        // `scale_factor()`; that would over-count on DPI-scaled displays.
        //
        // Fall back to the configured values only when inner_size() returns (0,0)
        // (e.g., window not yet shown or minimized at construction time — rare
        // but possible on some Win32 driver/compositor combinations).
        let actual_size = window.inner_size();
        let scale = window.scale_factor(); // logged for diagnostics only
        let (surface_width, surface_height) = if actual_size.width > 0 && actual_size.height > 0 {
            (actual_size.width, actual_size.height)
        } else {
            tracing::warn!(
                requested_width = cfg.window.width,
                requested_height = cfg.window.height,
                "window.inner_size() returned (0,0) at creation; \
                 using configured dimensions as fallback"
            );
            (cfg.window.width, cfg.window.height)
        };
        tracing::info!(
            configured_width = cfg.window.width,
            configured_height = cfg.window.height,
            inner_width = actual_size.width,
            inner_height = actual_size.height,
            scale_factor = scale,
            surface_width,
            surface_height,
            "windowed: resolved surface dimensions from window.inner_size() (physical pixels)"
        );
        if surface_width > 0 && surface_height > 0 {
            self.state.config.window.width = surface_width;
            self.state.config.window.height = surface_height;
            if let Ok(state) = self.state.shared_state.try_lock() {
                if let Ok(mut scene) = state.scene.try_lock() {
                    sync_scene_display_area(&mut scene, surface_width, surface_height);
                }
            }
        }
        // ── Create compositor + surface (async in a blocking context) ──────
        crate::os_fonts::install();
        // We need an async context to call Compositor::new_windowed.
        // Use a temporary single-thread Tokio runtime here — this runs only
        // at startup and is dropped immediately after.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build startup tokio runtime");

        let is_overlay = self.state.effective_mode == WindowMode::Overlay;
        let constrained_measurement = cfg.quiescent_efficiency.is_some();
        trace_shutdown_phase("startup_compositor_begin");
        let (mut compositor, window_surface) = rt.block_on(async {
            let mut c = if constrained_measurement {
                Compositor::new_windowed_constrained(
                    window_clone,
                    surface_width,
                    surface_height,
                    is_overlay,
                )
                .await
            } else if is_overlay {
                Compositor::new_windowed_overlay(window_clone, surface_width, surface_height).await
            } else {
                Compositor::new_windowed(window_clone, surface_width, surface_height).await
            }
            .expect("Compositor::new_windowed failed");
            c.0.overlay_mode = is_overlay;
            c.0.debug_zone_tints = self.state.config.debug_zones;
            c
        });

        trace_shutdown_phase("startup_compositor_ready");
        // ── Initialize text renderer ──────────────────────────────────────
        // Must be called after surface configuration so we know the negotiated
        // swapchain format. glyphon text rendering is inert until this runs.
        let surface_format = window_surface
            .config
            .lock()
            .expect("WindowSurface config lock poisoned at text renderer init")
            .format;
        compositor.init_text_renderer(surface_format);
        // Lazily loaded system fallback fonts wake the render loop when they
        // land, so tofu text re-lays out on an otherwise idle HUD (hud-ljhku.13).
        compositor.set_font_fallback_wake(self.state.wake.render_notifier());
        compositor.init_widget_renderer(surface_format);
        compositor.set_resident_ledger(self.state.runtime_context.resident_ledger.clone());
        // Apply the resolved per-surface truncation-input bound so the
        // viewport-adjacent-window fallback engages at the operator-configured
        // threshold rather than the compositor's built-in default.
        compositor.set_max_truncation_input_bytes(
            self.state
                .runtime_context
                .profile
                .max_truncation_input_bytes as usize,
        );

        // Register pending widget SVG assets with the widget renderer.
        process_pending_widget_svgs(
            compositor.widget_renderer_mut(),
            self.state.pending_widget_svgs.drain(..),
        );
        trace_shutdown_phase("startup_renderers_ready");
        tracing::info!(format = ?surface_format, "windowed: text + widget renderers initialized");

        // Apply resolved design tokens to the compositor so severity colors are
        // looked up from the token map at render time rather than using hardcoded
        // constants. Later changes arrive through `appearance`.
        compositor.set_token_map(self.state.global_tokens.clone());
        if let (Some(startup), Some(warnings)) = (
            &self.state.startup_diagnostics,
            compositor.startup_font_warnings(),
        ) {
            startup.finish_fonts(warnings.clone());
        }
        compositor.attach_text_fit(Arc::clone(&self.state.text_fit));
        tracing::debug!(
            token_count = self.state.global_tokens.len(),
            "windowed: compositor token map applied"
        );

        // Propagate the startup design-token map to the in-process portal
        // projection driver. This satisfies the acceptance criterion
        // that token wiring reaches live adapters: any projection session that
        // attaches after startup inherits the resolved visual tokens from the
        // runtime config rather than the driver's empty default map.
        //
        // The driver stores the map in `PortalDriver::token_overrides`
        // and re-resolves `PortalVisualTokens` for every new adapter at attach
        // time; `sync_design_tokens` re-applies it after a live change.
        self.state
            .portal_projection_driver
            .apply_token_map(self.state.global_tokens.clone());
        tracing::debug!(
            token_count = self.state.global_tokens.len(),
            "windowed: portal projection driver token map applied"
        );

        let window_surface = Arc::new(window_surface);
        self.state.window_surface = Some(window_surface.clone());
        self.state.surface_factory = compositor.surface_factory();

        // ── Elevate main thread priority ──────────────────────────────────
        crate::threads::elevate_main_thread_priority();

        // ── Wire local composer echo channel to the compositor ──
        // Clone the Arc from the compositor so the input-event thread (this
        // thread) can push draft snapshots to the compositor thread without any
        // additional allocations or locks on the hot path.
        self.state.local_composer_state = Arc::clone(&compositor.local_composer_state);
        self.state.focus_ring_owner_state = Arc::clone(&compositor.focus_ring_owner_state);
        self.state.kept_composer_drafts_state = Arc::clone(&compositor.kept_composer_drafts_state);
        self.state.kept_drafts_drawn.clear();
        self.state.resize_grip_hover_state = Arc::clone(&compositor.resize_grip_hover_state);
        self.state.tile_close_hover_state = Arc::clone(&compositor.tile_close_hover_state);
        self.state.drag_handle_hover_state = Arc::clone(&compositor.drag_handle_hover_state);
        self.state.dock_tooltip.output = Arc::clone(&compositor.dock_tooltip);
        // Reverse channel: read the compositor's per-frame wrapped-line layout for
        // soft-wrap vertical caret movement.
        self.state.composer_visual_layout = Arc::clone(&compositor.composer_visual_layout);
        self.state.notification_reply_visual_layout =
            Arc::clone(&compositor.notification_reply_visual_layout);

        if let Some(config) = cfg.quiescent_efficiency.clone() {
            self.state.quiescent_efficiency = Some(WindowedQuiescentEfficiencyRunState::new(
                config,
                self.state.effective_mode,
                surface_width,
                surface_height,
                compositor.adapter_info().clone(),
                Instant::now(),
            ));
            tracing::info!(
                settling_ms = tze_hud_telemetry::QUIESCENT_SETTLING_MIN_MS,
                interval_ms = tze_hud_telemetry::QUIESCENT_INTERVAL_MIN_MS,
                "quiescent efficiency measurement armed; waiting for first actual present"
            );
        }

        // ── Wire compositor thread ─────────────────────────────────────────
        // Pre-clone the scene Arc so the compositor thread can lock the scene
        // directly without ever needing to acquire the SharedState lock.
        // This avoids nested-lock inversion: the compositor only ever holds the
        // scene lock; session handlers hold the SharedState lock then the scene lock.
        let compositor_scene = {
            let st = self.state.shared_state.try_lock().expect(
                "windowed runtime: shared_state lock contended at compositor setup — \
                 this should not happen during single-threaded initialisation",
            );
            Arc::clone(&st.scene)
        };
        // Share the ArcSwap handle (not the FramePipeline itself) with the compositor thread.
        let hit_test_snapshot = self.state.pipeline.hit_test_snapshot.clone();
        let pending_input_latency = Arc::clone(&self.state.pending_input_latency);
        let frame_ready_tx = self
            .state
            .frame_ready_tx
            .take()
            .expect("frame_ready_tx already taken");
        // These runtime-owned senders are cloned into each compositor generation.
        // A mode switch joins this thread and calls `resumed()` again against the
        // same connected gRPC session, so taking them would drop later delivery.
        let degradation_notices = self.state.compositor_runtime_senders();
        let shutdown = self.state.shutdown.clone();
        let terminal_surface_recovery_failed = self.state.terminal_surface_recovery_failed.clone();
        let compositor_wake = self.state.wake.clone();
        let safe_mode_for_compositor = Arc::clone(&self.state.safe_mode_atomic);
        let system_card_for_compositor = self.state.system_card.clone();
        let control_panel_for_compositor = self.state.control_panel.clone();
        let mut control_panel_seen = 0u64;
        let mut control_panel_visit = None;
        let live_for_compositor = Arc::clone(&self.state.live);
        let mut live_seen = 0u64;
        // The compositor was given the tokens in effect when it started
        // (`set_token_map` above); it picks up later changes.
        let tokens_for_compositor = self.state.appearance.as_ref().map(|a| Arc::clone(&a.live));
        let mut tokens_seen = self.state.tokens_seen;
        let mut closed_notice_seen = 0u64;
        let capture_inbox = self.state.capture_inbox.clone();
        let match_presented_windows = self.state.window_go_to.enabled();
        let display_targets = Arc::clone(&self.state.display_targets);
        let displays_dirty = Arc::clone(&self.state.displays_dirty);
        // A handed-over instance reports ready after its first submitted frame.
        let handoff_child = cfg.handoff.clone();
        let telemetry_collector = TelemetryCollector::new();
        let surface_for_compositor = window_surface.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        let compositor_handle = spawn_compositor_thread(
            shutdown.clone(),
            ready_tx,
            move |shutdown_tok, comp_ready| {
                // Signal ready immediately (compositor thread setup is synchronous).
                let _ = comp_ready.send(CompositorReady { ok: true });

                let mut compositor = compositor;
                let mut telemetry = telemetry_collector;
                let degradation_clock_start = Instant::now();
                let degradation_envelope =
                    crate::degradation::DegradationEnvelope::from_effective_fps(
                        degradation_effective_fps,
                    )
                    .expect("validated target cadence must produce a degradation envelope");
                let mut degradation_controller =
                    crate::degradation::DegradationController::with_envelope(
                        crate::degradation::DegradationConfig::default(),
                        degradation_envelope,
                    );

                // A 1 ms OS timer resolution while pacing frames, so the pacing
                // sleep below does not overshoot the present budget on the
                // default coarse Windows timer. Released before an
                // idle wait and when the guard drops on any loop-exit path.
                let mut frame_timer_guard: Option<FramePacingTimerGuard> = None;

                // The degradation envelope above keeps the startup cadence;
                // the panel's frame rate cap changes only the pacing.
                let mut frame_interval = crate::launch::frame_interval(cfg.target_fps);
                let mut shutdown_rx = shutdown_tok.subscribe();
                // Running total of compositor scene try_lock misses.
                // Incremented on each frame-loop Stage 4 try_lock failure and
                // snapshotted into FrameTelemetry::scene_lock_miss_count on every
                // successful (lock-acquired) frame so contention is observable in
                // telemetry.  Plain u64 — accessed only on this thread; no atomics
                // needed on the success path.
                let mut scene_lock_miss_count: u64 = 0;
                let mut frame_work = frame_work::WindowedFrameWork::new(
                    compositor_wake.clone(),
                    frame_ready_tx.clone(),
                );
                // A recovered swapchain needs a fresh submit even if the scene
                // lock is briefly unavailable in the recovery iteration. Keep
                // this debt until a frame actually submits.
                let mut surface_repaint_pending = false;
                // Secondary display windows (hud-1pt5h), re-read from the main
                // thread's `display_targets` whenever its generation moves.
                let mut secondaries: Vec<displays::SecondaryTarget> = Vec::new();
                let mut display_targets_generation = 0u64;
                // Surfaces already reported lost: a republished target list
                // that still carries one (the main thread had not processed
                // the loss yet) must not report it again.
                let mut reported_lost: Vec<Arc<tze_hud_compositor::WindowSurface>> = Vec::new();
                crate::diag::diag_write("compositor thread: frame loop STARTED");

                tracing::info!(
                    "compositor thread: starting frame loop at {}fps",
                    cfg.target_fps
                );

                loop {
                    // Checkpoint before inspecting any source of render work.
                    // A producer notification that races with this iteration
                    // advances the generation and prevents the final wait from
                    // parking on stale observations.
                    let wake_checkpoint = compositor_wake.compositor().checkpoint();
                    let mut continue_at_cadence = false;
                    let mut timed_deadline: Option<Deadline> = None;
                    // Check for shutdown.
                    match shutdown_rx.try_recv() {
                        Ok(_) => {
                            tracing::info!("compositor thread: shutdown received");
                            break;
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                            tracing::info!("compositor thread: shutdown channel closed");
                            break;
                        }
                        Err(_) => {} // Lagged or empty — continue.
                    }
                    if shutdown_tok.is_triggered() {
                        break;
                    }

                    let frame_start = Instant::now();
                    // Authoritative degradation workload boundary: all active
                    // compositor work, including resize handling, before Stage 3
                    // through successful Stage 7 completion.
                    let degradation_work_start = Instant::now();

                    // ── Resize check ───────────────────────────────────────
                    // The main thread requests a resize on
                    // WindowEvent::Resized; it is applied here because the
                    // compositor thread owns the wgpu::Device required by
                    // surface.reconfigure(). Taking the request is one swap,
                    // so a newer one made during the reconfigure is applied
                    // next iteration instead of being erased.
                    if let Some((pending_w, pending_h)) =
                        surface_for_compositor.take_pending_resize()
                    {
                        surface_for_compositor.reconfigure(
                            pending_w,
                            pending_h,
                            &compositor.device,
                        );
                        frame_work.invalidate_primary_ledger();
                        // Update compositor's cached dimensions.
                        compositor.width = pending_w;
                        compositor.height = pending_h;
                    }

                    // ── Display windows (hud-1pt5h) ───────────────────────
                    // A new layout (monitor added/removed, zone placement)
                    // replaces the secondary list; every new or reconfigured
                    // secondary presents on the next built frame.
                    let mut displays_need_frame = {
                        let targets = display_targets.lock().unwrap_or_else(|e| e.into_inner());
                        if targets.generation == display_targets_generation {
                            false
                        } else {
                            display_targets_generation = targets.generation;
                            compositor.set_display_layout(targets.layout.clone());
                            reported_lost.retain(|lost| {
                                targets
                                    .secondaries
                                    .iter()
                                    .any(|(_, surface, _)| Arc::ptr_eq(surface, lost))
                            });
                            secondaries = targets
                                .secondaries
                                .iter()
                                .filter(|(_, surface, _)| {
                                    !reported_lost.iter().any(|lost| Arc::ptr_eq(surface, lost))
                                })
                                .map(|(name, surface, origin)| displays::SecondaryTarget {
                                    name: name.clone(),
                                    surface: Arc::clone(surface),
                                    origin: *origin,
                                    ledger: Default::default(),
                                })
                                .collect();
                            true
                        }
                    };
                    secondaries.retain_mut(|target| {
                        if let Some((w, h)) = target.surface.take_pending_resize() {
                            target.surface.reconfigure(w, h, &compositor.device);
                            target.ledger.invalidate();
                            displays_need_frame = true;
                        }
                        let recovery =
                            compositor.attempt_pending_surface_recovery(target.surface.as_ref());
                        if recovery.reconfigured_surface() {
                            target.ledger.invalidate();
                            displays_need_frame = true;
                        }
                        if recovery.is_terminal() {
                            // A secondary is not worth the HUD: stop rendering
                            // it and have the main thread close and recreate
                            // its window (until then it is click-through and
                            // shows its last frame).
                            tracing::error!(
                                display = %target.name,
                                "secondary display surface lost; asking the main thread to recreate it"
                            );
                            display_targets
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .report_lost(&target.name);
                            reported_lost.push(Arc::clone(&target.surface));
                            displays_dirty.store(true, std::sync::atomic::Ordering::Release);
                            compositor_wake.notify_main(
                                crate::idle_efficiency::RuntimeWakeupSource::Resize,
                            );
                        }
                        !recovery.is_terminal()
                    });
                    // A secondary whose last present failed (acquire timeout,
                    // occluded, asleep) is retried on its own backoff deadline
                    // (`displays::frame_plan`), never at frame cadence.

                    // ── Surface recovery check ───────────────────────────
                    // `WindowSurface::acquire_frame` queues real Lost/Outdated
                    // failures. Consume that queue here, on the normal
                    // compositor thread that owns the wgpu Device, before the
                    // next scene build attempts another acquire.
                    let surface_recovery = compositor
                        .attempt_pending_surface_recovery(surface_for_compositor.as_ref());
                    if surface_recovery.is_terminal() {
                        shutdown_after_terminal_surface_recovery(
                            &shutdown_tok,
                            &compositor_wake,
                            terminal_surface_recovery_failed.as_ref(),
                        );
                        break;
                    }
                    // Safe mode changes no scene state, so a flip must itself
                    // force one repaint (the overlay appears / clears); the
                    // transition's render wake brought us here.
                    let safe_mode_flipped = compositor.set_safe_mode_overlay(
                        safe_mode_for_compositor.load(std::sync::atomic::Ordering::Acquire),
                    );
                    // The system card / toast is runtime chrome with the same
                    // property: set, clear and expiry change pixels without
                    // touching the scene. Expiry arrives as a timed deadline
                    // (below), so an idle card costs no frames.
                    let card_frame = system_card_for_compositor.frame_state(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_micros() as u64,
                    );
                    let card_changed = compositor.set_system_card(card_frame.model);
                    // The control panel too: its task republishes only on a real
                    // change, so an open idle panel draws nothing.
                    let panel_changed = control_panel_for_compositor
                        .as_ref()
                        .and_then(|panel| panel.model_if_changed(&mut control_panel_seen))
                        .is_some_and(|panel| {
                            let previous_visit = control_panel_visit;
                            control_panel_visit = panel.as_ref().map(|panel| panel.visit);
                            let pixels_changed = match panel {
                                Some(panel) => compositor
                                    .set_control_panel_on_display(Some(panel.model), panel.display),
                                None => compositor.set_control_panel(None),
                            };
                            // An identical model can reopen between turns. Build
                            // once to publish its geometry under the new visit.
                            pixels_changed || control_panel_visit != previous_visit
                        });
                    // Its closed-state notice (hidden content) likewise.
                    let notice_changed = control_panel_for_compositor
                        .as_ref()
                        .and_then(|panel| panel.closed_notice_if_changed(&mut closed_notice_seen))
                        .is_some_and(|notice| compositor.set_closed_notice(notice));
                    // Frame rate cap and zone outlines from the control panel.
                    let outlines_changed =
                        live_for_compositor.apply(&mut live_seen, &mut frame_interval, |on| {
                            compositor.set_debug_zone_tints(on)
                        });
                    // A theme, font or token change.
                    let tokens_changed = tokens_for_compositor
                        .as_ref()
                        .and_then(|live| live.if_changed(&mut tokens_seen))
                        .map(|map| compositor.set_token_map((*map).clone()))
                        .is_some();
                    if surface_recovery.reconfigured_surface()
                        || safe_mode_flipped
                        || card_changed
                        || panel_changed
                        || notice_changed
                        || outlines_changed
                        || tokens_changed
                    {
                        frame_work.invalidate_primary_ledger();
                    } else if displays_need_frame {
                        frame_work.invalidate_cache();
                    }
                    surface_repaint_pending = update_surface_repaint_pending(
                        surface_repaint_pending,
                        surface_recovery.reconfigured_surface()
                            || safe_mode_flipped
                            || card_changed
                            || panel_changed
                            || notice_changed
                            || outlines_changed
                            || tokens_changed
                            || displays_need_frame,
                        false,
                    );

                    // Stage 3 (mutation intake) has no step here: gRPC and MCP
                    // handlers apply their changes under the scene lock between
                    // frames, and Stage 4 commits whatever they left.

                    // ── Stage 4: Scene Commit + HitTest Snapshot ──────────
                    // Lock the scene directly (never lock SharedState here).
                    // Using try_lock avoids blocking the compositor thread for
                    // too long when a session handler or MCP handler holds the
                    // scene lock momentarily.
                    if let Ok(mut scene) = compositor_scene.try_lock() {
                        let applied_degradation_level = degradation_controller.level();
                        // The runtime turn owns sweep/prime/composer/gate order;
                        // this adapter retains windowed build and lock-free submit.
                        let (surf_w, surf_h) = surface_for_compositor.size();
                        let frame_work::PreparedFrameWork {
                            plan,
                            render,
                            replay_cached,
                            capture,
                            markdown_prime_us,
                            next_wall_us,
                            next_animation_at,
                        } = frame_work.prepare(
                            &mut compositor,
                            &mut scene,
                            (surf_w, surf_h),
                            &capture_inbox,
                            frame_work::RenderTriggers {
                                surface: surface_repaint_pending,
                                degradation: Some(degradation_controller.compositor_policy()),
                            },
                            |needs_render| {
                                displays::frame_plan(
                                    needs_render,
                                    secondaries.iter().map(|t| &t.ledger),
                                    Instant::now(),
                                )
                            },
                        );
                        continue_at_cadence |= plan.cadence;

                        if !plan.full {
                            // Idle: scene unchanged and nothing animating. Release
                            // the lock without building vertices, encoding, or
                            // signalling the main thread to present. A secondary
                            // whose retry came due gets a build, presented to it
                            // alone (nothing animates, so building steps nothing).
                            let scene_deadline = next_wall_us
                                .into_iter()
                                .chain(card_frame.wake_at_wall_us)
                                .min()
                                .map(|wall_us| {
                                    deadline_from_wall_us_at(
                                        wall_us,
                                        scene.now_wall_us(),
                                        std::time::Instant::now(),
                                        crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline,
                                    )
                                });
                            let retry_build = render.as_ref().or_else(|| {
                                replay_cached.then(|| frame_work.cached_build()).flatten()
                            });
                            if let Some(build) = retry_build {
                                // A secondary retry can be the first successful
                                // compact draw. Retain unrelated hit geometry.
                                let snapshot = hit_test_snapshot.load();
                                if snapshot.dock_hover.is_some() || build.dock_hover().is_some() {
                                    let mut next = (**snapshot).clone();
                                    next.dock_hover = build.dock_hover().cloned();
                                    next.dock_passive_column = scene.dock_passive_column().cloned();
                                    hit_test_snapshot.store(Arc::new(next));
                                }
                            }
                            let question_wakes = scene.take_notification_wait_notifiers();
                            drop(scene);
                            for wake in question_wakes {
                                wake.notify();
                            }
                            let retry_build = render.as_ref().or_else(|| {
                                replay_cached.then(|| frame_work.cached_build()).flatten()
                            });
                            if let Some(build) = retry_build
                                && displays::present_to_secondaries(
                                    &mut compositor,
                                    build,
                                    &mut secondaries,
                                    compositor_wake.counters(),
                                    &display_targets,
                                )
                            {
                                let _ = frame_ready_tx.send(true);
                                compositor_wake.notify_main(
                                    crate::idle_efficiency::RuntimeWakeupSource::FrameReady,
                                );
                            }
                            let now_us = degradation_clock_start.elapsed().as_micros() as u64;
                            if let Some(event) = degradation_controller.record_quiescent_at(now_us)
                            {
                                publish_degradation_transition(
                                    &degradation_controller,
                                    event,
                                    degradation_notices.as_ref(),
                                );
                            }
                            if let Some(recover_at_us) =
                                degradation_controller.next_quiescent_recovery_at_us()
                            {
                                timed_deadline = Some(Deadline::new(
                                    degradation_clock_start
                                        + std::time::Duration::from_micros(recover_at_us),
                                    crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
                                ));
                            }
                            if let Some(deadline) = scene_deadline {
                                timed_deadline = timed_deadline
                                    .into_iter()
                                    .chain(Some(deadline))
                                    .min_by_key(|candidate| candidate.at);
                            }
                            // A notification counting down to its fade and a
                            // focused composer's caret both change pixels at a
                            // known instant with no other event. Wake exactly
                            // then instead of rendering every frame in between.
                            if let Some(at) = next_animation_at {
                                timed_deadline = timed_deadline
                                    .into_iter()
                                    .chain(Some(Deadline::new(
                                        at,
                                        crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline,
                                    )))
                                    .min_by_key(|candidate| candidate.at);
                            }
                        } else {
                            // ── Stage 5: Build under the scene lock ─
                            // Do ALL scene reads (vertex/geometry build, encode
                            // inputs, chrome geometry, hit-region population) here
                            // while holding the lock, producing a self-contained
                            // `WindowedFrameBuild`. Crucially this phase does NOT
                            // touch the swapchain surface — so it never blocks on
                            // vsync while the lock is held.
                            let mut build = render.expect("full frame plan builds a frame");
                            // Hand the panel the geometry this frame draws, so a
                            // click hits what is on screen.
                            if let Some(panel) = &control_panel_for_compositor
                                && let Some(visit) = control_panel_visit
                                && let Some((generation, geometry)) =
                                    compositor.control_panel_geometry(surf_w as f32, surf_h as f32)
                            {
                                panel.set_geometry(visit, generation, || geometry.clone());
                            }
                            if let Some(generation) = card_frame.generation {
                                let drawn =
                                    compositor.system_card_geometry(surf_w as f32, surf_h as f32);
                                system_card_for_compositor.set_geometry(generation, drawn);
                            }
                            // Hit-region refresh + hit-test snapshot are still
                            // computed under the lock, from the geometry we are
                            // about to present (build already populated the
                            // drag-handle hit regions from that same geometry).
                            refresh_interaction_hit_regions_after_render(
                                &compositor,
                                &mut scene,
                                surface_for_compositor.as_ref(),
                            );
                            if match_presented_windows {
                                build.bind_notification_candidates(&scene);
                            }
                            let mut new_snap = crate::pipeline::HitTestSnapshot::from_scene(&scene);
                            new_snap.dock_hover = build.dock_hover().cloned();
                            hit_test_snapshot.store(Arc::new(new_snap));
                            let built_scene_version = scene.version;
                            let built_geometry_epoch = scene.geometry_epoch;
                            // ── Local input-response correlation ───────────
                            // SceneGraph::publish records internal publication IDs.
                            // Drain under the scene lock before GPU submission;
                            // a failed primary attempt can consume ids without a
                            // local latency sample. Correlate after local GPU
                            // work; main-thread presentation remains separate.
                            let presented_batch_ids = scene.drain_present_ack_batch_ids();
                            // ── DROP the scene lock BEFORE the vsync-blocking
                            // acquire/encode/submit/poll ────────────
                            // This is the fix: the lock hold now collapses to the
                            // cheap build phase above instead of spanning a full
                            // ~16.6ms refresh interval, so the main-thread
                            // interaction path's `spin_acquire` (12ms budget) no
                            // longer times out and drops drag-move samples.
                            let question_wakes = scene.take_notification_wait_notifiers();
                            drop(scene);
                            for wake in question_wakes {
                                wake.notify();
                            }

                            // ── Stage 6–7: Present lock-free ──────────────────
                            let primary_target =
                                tze_hud_compositor::FrameTarget::primary(surf_w, surf_h);
                            let primary_sig =
                                compositor.display_frame_signature(&build, &primary_target, None);
                            let primary_hover_current = displays::primary_hover_attachment_current(
                                &build,
                                &primary_target,
                                surface_for_compositor.as_ref(),
                            );
                            let present_primary = frame_work.primary_needs_present(
                                primary_sig,
                                surface_recovery.reconfigured_surface() || secondaries.is_empty(),
                                primary_hover_current,
                            );
                            let present_outcome = present_primary.then(|| {
                                compositor.present_windowed_frame_to(
                                    &build,
                                    &primary_target,
                                    surface_for_compositor.as_ref(),
                                )
                            });
                            // Secondary windows present the same build, each
                            // only when what it shows changed.
                            let secondary_submitted = displays::present_to_secondaries(
                                &mut compositor,
                                &build,
                                &mut secondaries,
                                compositor_wake.counters(),
                                &display_targets,
                            );
                            let (
                                frame_submitted,
                                latency_gpu_submitted,
                                primary_present_ok,
                                compositor_telemetry,
                            ) = match &present_outcome {
                                Some(outcome) => {
                                    let submitted = outcome.telemetry.stage7_gpu_submit_us > 0;
                                    (
                                        submitted,
                                        outcome.gpu_submitted,
                                        submitted,
                                        outcome.telemetry.clone(),
                                    )
                                }
                                None => (
                                    false,
                                    secondary_submitted,
                                    true,
                                    tze_hud_telemetry::FrameTelemetry::new(0),
                                ),
                            };
                            surface_repaint_pending = update_surface_repaint_pending(
                                surface_repaint_pending,
                                false,
                                primary_present_ok,
                            );
                            let degradation_work_time_us =
                                degradation_work_start.elapsed().as_micros() as u64;

                            // ── Signal main thread to present ─────────────────
                            // "compositor thread MUST signal the main thread via
                            // FrameReadySignal, and only the main thread SHALL call
                            // surface.present()."
                            if frame_submitted && let Some(handoff) = &handoff_child {
                                handoff.first_present();
                            }
                            if let Some(outcome) = &present_outcome {
                                frame_work.record_primary_present(
                                    primary_sig,
                                    outcome,
                                    (built_scene_version, built_geometry_epoch),
                                );
                            } else {
                                frame_work.record_primary_skipped((
                                    built_scene_version,
                                    built_geometry_epoch,
                                ));
                            }
                            frame_work.store_cached_build(
                                build,
                                (built_scene_version, built_geometry_epoch),
                                (surf_w, surf_h),
                            );
                            if !frame_submitted && secondary_submitted {
                                let _ = frame_ready_tx.send(true);
                                compositor_wake.notify_main(
                                    crate::idle_efficiency::RuntimeWakeupSource::FrameReady,
                                );
                            }

                            // Telemetry emit (Stage 8)
                            let mut telem = tze_hud_telemetry::FrameTelemetry::new(
                                compositor_telemetry.frame_number,
                            );
                            telem.frame_time_us = frame_start.elapsed().as_micros() as u64;
                            telem.degradation_work_time_us = degradation_work_time_us;
                            telem.degradation_level = applied_degradation_level.as_u8();
                            telem.stage6_render_encode_us =
                                compositor_telemetry.stage6_render_encode_us;
                            telem.stage7_gpu_submit_us = compositor_telemetry.stage7_gpu_submit_us;
                            telem.tile_count = compositor_telemetry.tile_count;
                            // Propagate commit-time markdown prime cost.
                            // Non-zero only on frames where scene.version changed;
                            // zero on steady-state frames (cache hit, no parse work).
                            telem.markdown_prime_us = markdown_prime_us;
                            // Snapshot the cumulative scene-lock miss count so this
                            // frame's telemetry record carries contention history
                            //. No extra cost on the success path: plain
                            // u64 read, no atomics, no cross-thread access.
                            telem.scene_lock_miss_count = scene_lock_miss_count;
                            if let Some((local_ack_us, scene_commit_us, next_present_us)) =
                                drain_windowed_input_latency(
                                    &pending_input_latency,
                                    &presented_batch_ids,
                                    latency_gpu_submitted,
                                )
                            {
                                telem.input_to_local_ack_us = local_ack_us;
                                telem.input_to_scene_commit_us = scene_commit_us;
                                telem.input_to_next_present_us = next_present_us;
                            }
                            telemetry.record(telem);

                            let completed_at_us =
                                degradation_clock_start.elapsed().as_micros() as u64;
                            if frame_submitted
                                && let Some(event) = degradation_controller
                                    .record_frame_at(degradation_work_time_us, completed_at_us)
                            {
                                publish_degradation_transition(
                                    &degradation_controller,
                                    event,
                                    degradation_notices.as_ref(),
                                );
                            }
                        }

                        // ── Admin screenshot (render half) ────────────────
                        // Lock released: render offscreen, copy once, reply.
                        if let Some(capture) = capture {
                            capture.finish_with(|build, display| {
                                let (w, h) = build.size();
                                let target = match display {
                                    None => {
                                        Some((tze_hud_compositor::FrameTarget::primary(w, h), None))
                                    }
                                    Some(name) => secondaries
                                        .iter()
                                        .find(|t| t.name == name)
                                        .map(|t| (t.frame_target(), Some(t.name.as_str()))),
                                };
                                match target {
                                    Some((target, name)) => compositor.capture_windowed_display(
                                        build,
                                        &target,
                                        name,
                                        surface_for_compositor.format(),
                                    ),
                                    None => Err(tze_hud_compositor::CaptureError::NoSuchDisplay(
                                        display.unwrap_or_default().to_owned(),
                                    )),
                                }
                            });
                        }
                    } else {
                        // Stage 4 try_lock missed: the scene lock was held by a
                        // concurrent gRPC/MCP handler.  Record the miss so it is
                        // visible in the next successful frame's telemetry
                        //. This branch has zero cost on the
                        // success path.
                        scene_lock_miss_count = scene_lock_miss_count.saturating_add(1);
                        // Do not turn a temporary lock miss into a fixed frame
                        // cadence. One coalesced waiter wakes the compositor
                        // exactly when the held scene becomes available again.
                        let availability_scene = Arc::clone(&compositor_scene);
                        compositor_wake.schedule_compositor_after_availability(move || {
                            drop(availability_scene.blocking_lock());
                        });
                    }

                    let cadence_deadline = continue_at_cadence.then(|| {
                        Deadline::new(
                            frame_start + frame_interval,
                            crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
                        )
                    });
                    let secondary_retry = displays::next_secondary_retry(
                        secondaries.iter().map(|t| &t.ledger),
                        Instant::now(),
                    )
                    .map(|at| {
                        Deadline::new(
                            at,
                            crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
                        )
                    });
                    let next_deadline = cadence_deadline
                        .into_iter()
                        .chain(timed_deadline)
                        .chain(secondary_retry)
                        .min_by_key(|candidate| candidate.at);
                    FramePacingTimerGuard::hold(
                        &mut frame_timer_guard,
                        fine_timer_wanted(next_deadline.as_ref().map(|d| d.at), Instant::now()),
                    );
                    let observed = compositor_wake
                        .compositor()
                        .wait(wake_checkpoint, next_deadline);
                    compositor_wake
                        .counters()
                        .record_compositor_wakeup(observed.source);
                }

                tracing::info!("compositor thread: frame loop exited");
                crate::diag::diag_write(
                    "compositor thread: frame loop EXITED — no more frames will present (HB-2)",
                );
            },
        );

        self.state.compositor_handle = Some(compositor_handle);

        // ── Per-monitor windows (hud-1pt5h) ───────────────────────────────
        // Publish the display layout and open the secondary windows now that
        // the compositor thread can render them; afterwards re-sync whenever
        // the monitor layout changes.
        self.sync_displays(event_loop);
        #[cfg(target_os = "windows")]
        {
            let wake = self.state.wake.clone();
            displays::spawn_display_change_watcher(
                Arc::clone(&self.state.displays_dirty),
                move || wake.notify_main(crate::idle_efficiency::RuntimeWakeupSource::Resize),
            );
        }

        // Wait for the compositor thread to signal ready (with timeout).
        let tmp_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("startup runtime 2");
        trace_shutdown_phase("compositor_ready_wait_begin");
        let compositor_ok = tmp_rt
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx).await
            })
            .ok()
            .and_then(|r| r.ok())
            .map(|r| r.ok)
            .unwrap_or(false);

        trace_shutdown_phase("compositor_ready_wait_end");
        if !compositor_ok {
            tracing::warn!("compositor thread did not signal ready in time");
        } else {
            trace_shutdown_phase("graphical_ready");
            tracing::info!("windowed runtime initialised successfully");
            tracing::info!(target: "tze_hud::resident_accounting", snapshot = %self.state.runtime_context.resident_accounting_snapshot(), "windowed runtime resident accounting initialised");
        }

        // Request first frame.
        window.request_redraw();
        trace_shutdown_phase("resumed_return");
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.state.cursor_entry.tick = false;
        let wake_source = main_work_source_for_window_event(&event);
        let secondary = displays::secondary_index(&self.state.secondaries, window_id);
        let own_window = secondary.is_some()
            || self
                .state
                .window
                .as_ref()
                .is_some_and(|w| w.id() == window_id);
        if own_window
            && matches!(
                &event,
                WindowEvent::Moved(_)
                    | WindowEvent::Resized(_)
                    | WindowEvent::ScaleFactorChanged { .. }
            )
        {
            self.invalidate_dock_cursor();
        }
        #[cfg(target_os = "windows")]
        if let WindowEvent::Resized(size) = &event
            && self.restore_minimized_overlay(window_id, secondary, *size)
        {
            return;
        }
        match event {
            // ── Close ──────────────────────────────────────────────────────
            WindowEvent::CloseRequested => {
                self.handle_close_request(event_loop, cfg!(target_os = "windows"));
            }

            // ── Monitor layout may have changed (hud-1pt5h) ───────────────
            // Windows moves an overlay whose monitor went away and resizes it
            // on a DPI change; re-enumerate on the next turn. A DPI change
            // also asks for this window's monitor-native size.
            WindowEvent::Moved(_) => {
                self.state
                    .displays_dirty
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            WindowEvent::ScaleFactorChanged {
                mut inner_size_writer,
                ..
            } => {
                self.state
                    .displays_dirty
                    .store(true, std::sync::atomic::Ordering::Release);
                let size = displays::scale_change_target(
                    window_id,
                    self.state
                        .window
                        .as_ref()
                        .zip(self.state.primary_monitor.as_ref())
                        .map(|(window, spec)| (window.id(), spec)),
                    self.state
                        .secondaries
                        .iter()
                        .map(|display| (display.window.id(), &display.spec)),
                );
                if let Some(size) = size
                    && self.state.effective_mode == WindowMode::Overlay
                    && self.state.config.overlay_auto_size
                {
                    let _ = inner_size_writer.request_inner_size(size);
                }
            }

            // ── Resize ─────────────────────────────────────────────────────
            WindowEvent::Resized(physical_size) if secondary.is_some() => {
                if let Some(source) = wake_source {
                    self.state.wake.mark_main_work_pending(source);
                }
                let display = &self.state.secondaries[secondary.unwrap_or_default()];
                if (physical_size.width, physical_size.height)
                    != (display.spec.width, display.spec.height)
                {
                    // The OS resized an overlay off its monitor (topology or
                    // DPI change); re-fit it on the next turn.
                    self.state
                        .displays_dirty
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                display
                    .surface
                    .request_resize(physical_size.width, physical_size.height);
                self.state
                    .wake
                    .notify_compositor(crate::idle_efficiency::RuntimeWakeupSource::Resize);
            }
            // A secondary still being created (not yet registered) resizes
            // too; its surface is sized when it is registered.
            WindowEvent::Resized(_)
                if self
                    .state
                    .window
                    .as_ref()
                    .is_some_and(|w| w.id() != window_id) => {}
            WindowEvent::Resized(physical_size) => {
                if let Some(source) = wake_source {
                    self.state.wake.mark_main_work_pending(source);
                }
                if self.state.effective_mode == WindowMode::Overlay
                    && self.state.config.overlay_auto_size
                    && self.state.primary_monitor.as_ref().is_some_and(|m| {
                        (physical_size.width, physical_size.height) != (m.width, m.height)
                    })
                {
                    // Same for the primary: it stays pinned to its monitor.
                    self.state
                        .displays_dirty
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                if physical_size.width > 0 && physical_size.height > 0 {
                    self.state.config.window.width = physical_size.width;
                    self.state.config.window.height = physical_size.height;
                    if let Ok(state) = self.state.shared_state.try_lock() {
                        if let Ok(mut scene) = state.scene.try_lock() {
                            sync_scene_display_area(
                                &mut scene,
                                physical_size.width,
                                physical_size.height,
                            );
                        }
                    }
                }
                if let Some(surface) = &self.state.window_surface {
                    tracing::info!(
                        width = physical_size.width,
                        height = physical_size.height,
                        "main thread: window resized — signalling compositor for reconfiguration"
                    );
                    // Signal the compositor thread to reconfigure the surface.
                    // The compositor thread owns the wgpu::Device and is the
                    // only thread that can safely call surface.configure().
                    //
                    // The compositor takes the request at the top of its next
                    // iteration; wake it, since an idle compositor would
                    // otherwise apply it only when something else woke it.
                    surface.request_resize(physical_size.width, physical_size.height);
                    self.state
                        .wake
                        .notify_compositor(crate::idle_efficiency::RuntimeWakeupSource::Resize);
                }
            }

            // ── Pointer: cursor moved ──────────────────────────────────────
            // Stage 2: Apply local feedback.
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(source) = wake_source {
                    self.state.wake.mark_main_work_pending(source);
                }
                // Positions are window-relative; scene coordinates are
                // relative to the primary window.
                let (x, y) = self.cursor_to_scene(secondary, (position.x, position.y));
                self.state.cursor_x = x;
                self.state.cursor_y = y;
                self.state.cursor_window = Some(window_id);
                self.state.cursor_left_window = false;
                let paused = self.is_safe_mode_active();
                if own_window && !paused {
                    self.observe_dock_cursor((x, y), window_id);
                }
                if self.system_card_pointer_moved(secondary)
                    || self.panel_pointer_moved(secondary)
                    || paused
                {
                    self.update_overlay_cursor_hittest();
                    self.update_portal_cursor_icon();
                    return;
                }

                if self.synthesize_left_release_if_physically_up() {
                    return;
                }
                self.enqueue_pointer_event(PointerEventKind::Move);
            }

            // Pointer left the window: hide any hover close button.
            WindowEvent::CursorLeft { .. } => {
                if let Some(source) = wake_source {
                    self.state.wake.mark_main_work_pending(source);
                }
                // Moving between overlays can deliver the old window's
                // CursorLeft after the new one's CursorMoved.
                if self.state.cursor_window.is_none_or(|id| id == window_id) {
                    self.state.cursor_left_window = true;
                    self.system_card_pointer_left();
                    if own_window {
                        self.dock_cursor_left(window_id);
                    }
                    self.cancel_chrome_feedback();
                }
            }

            WindowEvent::Focused(focused) => {
                self.update_text_input_ime_focus(window_id, focused);
                self.handle_window_focus(secondary, focused);
            }

            // ── Pointer: button press/release ──────────────────────────────
            WindowEvent::MouseInput { state, button, .. } => {
                tracing::debug!(
                    ?state,
                    ?button,
                    secondary = ?secondary,
                    x = self.state.cursor_x,
                    y = self.state.cursor_y,
                    "main thread: mouse input"
                );
                if let Some(source) = wake_source {
                    self.state.wake.mark_main_work_pending(source);
                }
                self.handle_mouse_button(
                    button,
                    state == ElementState::Pressed,
                    window_id,
                    secondary,
                );
            }

            // ── Pointer: wheel scroll ────────────────────────────────────────
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(source) = wake_source {
                    self.state.wake.mark_main_work_pending(source);
                }
                let (delta_x, delta_y, step) =
                    normalize_mouse_wheel_delta(&delta, crate::os_prefs::wheel_lines());
                // The panel has no text line or page height of its own: a
                // line is WHEEL_LINE_PX and a page the Windows default 3 lines.
                let panel_dy = match step {
                    tze_hud_input::WheelStep::Pages => {
                        step.to_px(delta_y, 0.0, 3.0 * tze_hud_input::WHEEL_LINE_PX)
                    }
                    _ => step.to_px(delta_y, tze_hud_input::WHEEL_LINE_PX, 0.0),
                };
                if self.panel_wheel(panel_dy, secondary) || self.is_safe_mode_active() {
                    return;
                }
                self.enqueue_scroll_event(delta_x, delta_y, step);
            }

            // ── Modifiers ─────────────────────────────────────────────────
            WindowEvent::ModifiersChanged(mods) => {
                self.state.modifiers = mods.state();
            }

            // ── Keyboard ──────────────────────────────────────────────────
            WindowEvent::KeyboardInput { event, .. } => {
                // ── IME: keys it handles are not ours (hud-ljhku.13) ────────
                // Windows reports them with logical key `Process`, press and
                // release; the composition reaches us as `Ime` events.
                if matches!(
                    event.logical_key,
                    winit::keyboard::Key::Named(winit::keyboard::NamedKey::Process)
                ) {
                    return;
                }
                // ── Control panel: owns the keyboard while open ─────────────
                // Chords (pause, panel, pairing) are global hotkeys and never
                // arrive here.
                if self.panel_key_event(secondary, &event) {
                    return;
                }

                let matching_shell_release_is_consumed = event.state == ElementState::Released
                    && self
                        .state
                        .consumed_shell_shortcut_keydowns
                        .contains(&physical_key_to_key_code_str(&event.physical_key));
                if !matching_shell_release_is_consumed {
                    if let Some(source) = wake_source {
                        self.state.wake.mark_main_work_pending(source);
                    }
                }

                // ── Native keyboard drain (Stage 2) ─────────────────────────
                // Translate physical/logical keys and modifiers once. The
                // local drain applies shell, composer and command precedence.
                let key_code_str = physical_key_to_key_code_str(&event.physical_key);
                let logical_key_str = logical_key_to_str(&event.logical_key);
                let mods = winit_mods_to_keyboard_modifiers(self.state.modifiers);
                let timestamp_mono_us = tze_hud_scene::MonoUs(nanoseconds_since_start() / 1_000);
                // Held Ctrl+V pastes again on each key repeat, like Windows fields.
                let paste_shortcut_pressed = event.state == ElementState::Pressed
                    && (mods.ctrl || mods.meta)
                    && !mods.alt
                    && logical_key_str.eq_ignore_ascii_case("v");

                if event.state == ElementState::Pressed || event.repeat {
                    let raw = RawKeyDownEvent {
                        key_code: key_code_str,
                        key: logical_key_str.clone(),
                        modifiers: mods,
                        repeat: event.repeat,
                        timestamp_mono_us,
                    };
                    if !self.dispatch_os_key_down(&raw) {
                        // An IME composition in the composer owns the key.
                        return;
                    }
                } else if event.state == ElementState::Released {
                    let raw = RawKeyUpEvent {
                        key_code: physical_key_to_key_code_str(&event.physical_key),
                        key: logical_key_str,
                        modifiers: mods,
                        timestamp_mono_us,
                    };
                    self.dispatch_key_up_event(&raw);
                }

                if paste_shortcut_pressed {
                    if let Some(text) = native::read_windows_clipboard_text() {
                        let raw_char = RawCharacterEvent {
                            character: text,
                            timestamp_mono_us,
                        };
                        self.dispatch_character_event(&raw_char);
                    }
                }

                // ── Character input from key presses (non-IME path) ──────────
                // A press that carries text produces a RawCharacterEvent: layout
                // characters, and text with no layout key (Windows VK_PACKET).
                // IME commit characters arrive via WindowEvent::Ime below.
                if event.state == ElementState::Pressed {
                    if let Some(character) = key_press_text(
                        &event.logical_key,
                        event.text.as_deref(),
                        self.state.modifiers,
                    ) {
                        let raw_char = RawCharacterEvent {
                            character,
                            timestamp_mono_us,
                        };
                        self.dispatch_character_event(&raw_char);
                    }
                }
            }

            // ── IME commit: post-composition character delivery ───────────────
            // `WindowEvent::Ime(Ime::Commit(text))` is the canonical path for
            // IME-composed characters (CJK, accented inputs, etc.). In v1 the
            // commit text is forwarded as a RawCharacterEvent so agents receive
            // CharacterEvent payloads regardless of input method.
            // ── IME preedit: composition drawn at the composer caret ─────────
            // hud-ljhku.13: forwarded to the composer echo (underlined at the
            // caret); only Ime::Commit text enters the draft.
            WindowEvent::Ime(event) => {
                if matches!(event, winit::event::Ime::Preedit(..))
                    && self.accepts_text_input_ime(window_id)
                    && let Some(source) = wake_source
                {
                    self.state.wake.mark_main_work_pending(source);
                }
                let timestamp_mono_us = tze_hud_scene::MonoUs(nanoseconds_since_start() / 1_000);
                self.dispatch_text_input_ime(window_id, secondary, event, timestamp_mono_us);
            }
            WindowEvent::Destroyed => {
                self.update_text_input_ime_focus(window_id, false);
                self.state
                    .notification_reply
                    .reset_window_ime_preedit(window_id);
            }

            // ── Redraw ────────────────────────────────────────────────────
            WindowEvent::RedrawRequested => {
                // OS-driven repaint (expose / resize / the initial redraw request
                // in `resumed`).  Per-frame bookkeeping and the present poll now
                // live in `about_to_wait`; here we only service the
                // present so an OS-requested repaint shows the latest compositor
                // frame.  The handler no longer self-perpetuates a redraw: the
                // compositor render gate decides when new frames exist and
                // `about_to_wait` polls for them every iteration, so an idle scene
                // no longer drives a continuous 60 Hz redraw/present cycle.
                self.maybe_present_frame();
            }

            _ => {}
        }
    }
}

/// Only OS events that can produce compositor-visible main-thread work own a
/// post-settle wake generation. Present polling, modifier bookkeeping, and
/// shutdown are not scene mutations and must not manufacture another frame.
fn main_work_source_for_window_event(
    event: &WindowEvent,
) -> Option<crate::idle_efficiency::RuntimeWakeupSource> {
    use crate::idle_efficiency::RuntimeWakeupSource;

    match event {
        WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
            Some(RuntimeWakeupSource::Resize)
        }
        WindowEvent::CursorMoved { .. }
        | WindowEvent::CursorLeft { .. }
        | WindowEvent::MouseInput {
            button: MouseButton::Left,
            ..
        }
        | WindowEvent::MouseInput {
            button: MouseButton::Right,
            state: ElementState::Released,
            ..
        }
        | WindowEvent::MouseWheel { .. }
        | WindowEvent::KeyboardInput { .. }
        | WindowEvent::Ime(winit::event::Ime::Commit(_))
        | WindowEvent::Ime(winit::event::Ime::Preedit(..)) => {
            Some(RuntimeWakeupSource::SceneChange)
        }
        _ => None,
    }
}

/// Entry point for the windowed runtime.
///
/// Owns all windowed runtime state. Call `run()` to hand control to the
/// winit event loop (this call blocks until the window is closed).
pub struct WindowedRuntime {
    config: WindowedConfig,
}

impl WindowedRuntime {
    /// Create a new `WindowedRuntime` with the given config.
    pub fn new(config: WindowedConfig) -> Self {
        Self { config }
    }

    /// Run the windowed runtime event loop.
    ///
    /// This is a **blocking call** that runs on the main thread until the window
    /// is closed or a shutdown signal is received. It creates the winit event
    /// loop, initialises the window + compositor + surface, spawns the compositor
    /// thread, and enters the winit event loop.
    ///
    /// "The main thread MUST
    /// run the winit event loop."
    ///
    /// After the runtime shuts down the compositor and network runtimes, it
    /// gives the process five seconds to finish teardown before terminating it.
    /// Callers should exit promptly after this method returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the winit event loop or window creation fails.
    pub fn run(self) -> Result<(), Box<dyn std::error::Error>> {
        let cfg = self.config;
        #[cfg(target_os = "windows")]
        if let Some(measurement) = cfg.quiescent_efficiency.as_ref() {
            native::admit_quiescent_cpu_affinity(&measurement.emit_path)?;
        }
        let runtime_context: SharedRuntimeContext = build_runtime_context(&cfg);

        let event_loop = EventLoop::<RuntimeWakeEvent>::with_user_event().build()?;
        event_loop.set_control_flow(ControlFlow::Wait);
        let wake = WindowedWake::new(event_loop.create_proxy());
        // Main-thread focus/draft mirror read by the `/admin/status` probe.
        let surface_ui = crate::operator::surface_status::UiHandle::default();
        let notification_link_opener = crate::shell::link::LinkOpener {
            wake: Some(wake.main_work_notifier()),
            ..Default::default()
        };
        let render_wake = wake.render_notifier();
        let portal_ingress_wake = wake.main_work_notifier();

        let effective_mode = cfg.window.mode;

        // Build shared state (scene + sessions).
        let width = cfg.window.width as f32;
        let height = cfg.window.height as f32;
        // Parse the raw config once here so we can use it for both widget
        // registry initialization and the RuntimeContext build. Failure is
        // non-fatal — widget startup will just leave the registry empty.
        let raw_config_for_startup: Option<tze_hud_config::raw::RawConfig> = cfg
            .config_toml
            .as_deref()
            .and_then(|toml| toml::from_str(toml).ok());
        let go_to_apps = raw_config_for_startup
            .as_ref()
            .and_then(|raw| raw.runtime.as_ref())
            .and_then(|runtime| runtime.go_to_apps.clone());
        let zone_displays = raw_config_for_startup
            .as_ref()
            .map(tze_hud_config::displays::zone_display_assignments)
            .unwrap_or_default();

        let clock: Arc<dyn tze_hud_scene::Clock> = Arc::new(tze_hud_scene::SystemClock::new());
        let mut pending_widget_svgs: Vec<crate::widget_startup::WidgetSvgAsset> = Vec::new();
        let mut startup_diagnostics = None;
        let (
            shared_scene,
            startup_compositor_tokens,
            dock_policy,
            runtime_widget_store,
            startup_element_store,
            startup_element_store_path,
        ) = {
            let mut scene = SceneGraph::new_with_clock(width, height, Arc::clone(&clock));

            // Resolve config file parent directory for path resolution.
            let config_parent_buf: Option<std::path::PathBuf> = cfg
                .config_file_path
                .as_deref()
                .and_then(|p| std::path::Path::new(p).parent().map(|d| d.to_path_buf()));

            let runtime_widget_store = if let Some(raw) = &raw_config_for_startup {
                let resolved =
                    resolve_runtime_widget_asset_store(raw, config_parent_buf.as_deref()).map_err(
                        |e| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("runtime widget asset store config invalid: {}", e.hint),
                            )
                        },
                    )?;
                Some(RuntimeWidgetStore::open(RuntimeWidgetStoreConfig {
                    store_path: resolved.store_path,
                    max_total_bytes: resolved.max_total_bytes,
                    max_agent_bytes: resolved.max_agent_bytes,
                })?)
            } else {
                None
            };

            // Scene startup: design tokens, config tabs, widget bundles, and
            // token-derived zone rendering policies.
            let (compositor_tokens, dock) = if let Some(raw) = &raw_config_for_startup {
                let startup_result = run_scene_startup(
                    raw,
                    config_parent_buf.as_deref(),
                    &mut scene,
                    crate::os_prefs::read(),
                )?;
                // Stash SVG assets for compositor registration after init_widget_renderer.
                pending_widget_svgs = startup_result.widget_svg_assets;
                startup_diagnostics = Some(crate::operator::diagnostics::StartupDiagnostics::new(
                    startup_result.startup_warnings,
                ));
                (startup_result.global_tokens, startup_result.dock)
            } else {
                // No config provided — bootstrap with canonical zone defaults (no token derivation).
                scene.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
                (std::collections::HashMap::new(), None)
            };

            if std::env::var("TZE_HUD_SIM_SUBTITLES").as_deref() == Ok("1") {
                let samples = [
                    "Subtitle demo: systems online.",
                    "Subtitle demo: compositor stable.",
                    "Subtitle demo: overlay path verified.",
                ];
                for line in samples {
                    if let Err(e) = scene.publish_to_zone(
                        "subtitle",
                        ZoneContent::StreamText(line.to_string()),
                        "hud-user-sim",
                        None,
                        None,
                        None,
                    ) {
                        tracing::warn!(error = %e, "failed to seed subtitle demo line");
                    }
                }
            }
            let element_store_bootstrap = bootstrap_scene_element_store(&mut scene);
            (
                Arc::new(Mutex::new(scene)),
                compositor_tokens,
                dock,
                runtime_widget_store,
                element_store_bootstrap.store,
                element_store_bootstrap.path,
            )
        };
        let sessions = tze_hud_protocol::session::SessionRegistry::new();
        let safe_mode_atomic = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Lock-free mirror of `scene.active_tab` for the winit event thread's
        // keyboard-dispatch path. Held both by `SharedState` (the
        // writer side) and cloned into the `WinitApp` (the lock-free reader
        // side) so composer echo never try_locks the scene mutex.
        let active_tab_mirror = Arc::new(std::sync::Mutex::new(None));
        let chrome_state = Arc::new(std::sync::RwLock::new(crate::shell::ChromeState::new()));
        let system_card = crate::shell::system_card::SystemCardHandle::new(render_wake.clone());
        // Hide from screen capture: the saved switch, applied by the main
        // thread to every overlay before its first present.
        let runtime_section = cfg
            .config_toml
            .as_deref()
            .and_then(tze_hud_config::runtime_section);
        let capture = Arc::new(crate::capture_exclusion::CaptureExclusion::for_platform(
            runtime_section
                .as_ref()
                .and_then(|r| r.exclude_from_capture)
                .unwrap_or(false),
            wake.main_work_notifier(),
        ));
        crate::capture_exclusion::install(Arc::clone(&capture));
        let live = Arc::new(
            crate::launch::LiveSettings::new(cfg.target_fps, cfg.debug_zones, render_wake.clone())
                .with_answer_window(cfg.answer_window_ms)
                .with_capture(capture),
        );
        live.remote_agents
            .set(runtime_section.and_then(|r| r.remote_agents) != Some(false));
        let placement_layout = Arc::new(StdMutex::new(Default::default()));
        let display_probe: Arc<dyn crate::question_placement::DisplayProbe> =
            Arc::new(crate::question_placement::Win32Probe);
        crate::question_placement::install(
            &mut shared_scene
                .try_lock()
                .expect("startup holds no scene lock"),
            cfg.config_toml.as_deref(),
            &live.publication_defaults,
            Arc::clone(&placement_layout),
            Arc::clone(&display_probe),
        );
        let appearance = Arc::new(
            crate::appearance::Appearance::for_startup(
                raw_config_for_startup.as_ref(),
                cfg.config_file_path.as_deref().map(std::path::Path::new),
                startup_compositor_tokens.clone(),
                Arc::clone(&shared_scene),
                render_wake.clone(),
                wake.main_work_notifier(),
                crate::os_prefs::read,
            )
            .with_dock_policy(dock_policy),
        );
        let cfg_agents_empty = cfg.agents.load().is_empty();
        let agent_store = Arc::new(
            crate::agent_store::AgentStore::open(
                tze_hud_config::agents_path_for(
                    cfg.config_file_path.as_deref().map(std::path::Path::new),
                ),
                Arc::clone(&cfg.agents),
            )
            .with_render_wake(render_wake.clone()),
        );
        let pairing = (cfg.mcp_port > 0).then(|| {
            Arc::new(crate::pairing::Pairing::system(
                Arc::clone(&agent_store),
                system_card.clone(),
                cfg.grpc_port,
                live.remote_agents.clone(),
            ))
        });
        let resident_limits = runtime_context.resident_store_limits();
        let shared_state = Arc::new(Mutex::new(SharedState {
            scene: Arc::clone(&shared_scene),
            sessions,
            resource_store: tze_hud_resource::ResourceStore::new_with_resident_ledger(
                tze_hud_resource::ResourceStoreConfig {
                    max_total_texture_bytes: resident_limits.resource_bytes,
                    ..tze_hud_resource::ResourceStoreConfig::default()
                },
                runtime_context.resident_ledger.clone(),
            ),
            runtime_widget_store: runtime_widget_store.clone(),
            element_store: startup_element_store,
            element_store_file: Some(tze_hud_protocol::session::ElementStoreFile {
                path: startup_element_store_path,
                write: crate::element_store::persist_element_store_to_path,
            }),
            safe_mode_atomic: Arc::clone(&safe_mode_atomic),
            active_tab_mirror: Arc::clone(&active_tab_mirror),
        }));

        let (frame_ready_tx, frame_ready_rx) = frame_ready_channel();
        let pending_input_latency = Arc::new(StdMutex::new(VecDeque::new()));
        let shutdown = ShutdownToken::new();
        // One way to stop this instance cleanly: the quit event
        // (`--uninstall`, an upgrading installer), a finished restart handoff,
        // or a failed takeover.
        let quit: crate::operator::handoff::Quit = {
            let shutdown = shutdown.clone();
            let wake = wake.clone();
            Arc::new(move || {
                tracing::info!("quit requested; waking main thread");
                shutdown.trigger(crate::threads::ShutdownReason::Clean);
                trace_shutdown_phase("quit_requested");
                wake.notify_main(crate::idle_efficiency::RuntimeWakeupSource::Shutdown);
            })
        };
        crate::operator::install::spawn_quit_listener({
            let quit = Arc::clone(&quit);
            move || quit()
        });
        let bind_gate = cfg.handoff.as_ref().map(|h| {
            h.gate().install_quit(Arc::clone(&quit));
            h.gate().clone()
        });
        // Restart and update both replace the running exe: one in-flight flag.
        let busy = crate::operator::handoff::Busy::default();
        let restart = cfg.relaunch.as_ref().map(|r| {
            crate::operator::handoff::RestartHandle::new(
                r.exe.clone(),
                r.args.clone(),
                Arc::clone(&quit),
                busy.clone(),
            )
        });

        // Self-update needs the installed layout; a copy run from elsewhere
        // answers NOT_INSTALLED.
        let label = crate::operator::status::build_label();
        let update = cfg.relaunch.as_ref().and_then(|r| {
            let paths = crate::operator::install::InstallPaths::from_env().ok()?;
            let card = system_card.clone();
            let handle = crate::operator::update::UpdateHandle::new(
                paths,
                r.exe.clone(),
                r.args.clone(),
                crate::operator::status::build_sha(),
                label.clone(),
                Arc::clone(&quit),
                Box::new(move |title| {
                    card.set(toast_now(title));
                }),
                busy,
            );
            // MCP cannot serve this initial outcome until the handoff gate opens.
            handle.record_launch(bind_gate.is_some(), cfg.updated_from.as_deref());
            Some(handle)
        });
        if cfg.updated_from.is_some() {
            system_card.set(toast_now(format!("Updated to {label}")));
        }

        // ── Network runtime + gRPC + MCP HTTP servers ──────────────────────────
        // Spawn the Tokio multi-thread runtime for all network tasks (gRPC, MCP).
        // The runtime is created before the winit event loop so that network
        // services are available immediately after the process starts.
        //
        // "Network thread(s) — Tokio multi-thread
        // runtime for gRPC server, MCP bridge, session management."
        //
        // gRPC server is disabled when grpc_port == 0 (per WindowedConfig docs).
        // gRPC and MCP listen on loopback plus local Tailscale addresses only.
        let (mut network_rt, mut network_handles, degradation_notices, grpc_bound_addrs) =
            start_network_services_with_render_wake(
                cfg.grpc_port,
                Arc::clone(&cfg.agents),
                shared_state.clone(),
                Arc::clone(&runtime_context),
                live.publication_defaults.clone(),
                render_wake.clone(),
                bind_gate.clone(),
                pairing
                    .as_ref()
                    .map(|pairing| pairing.grpc_binds())
                    .unwrap_or_default(),
                live.remote_agents.clone(),
            )?;

        // ── MCP HTTP server ────────────────────────────────────────────────────
        //
        // Scene coherence: the MCP server and gRPC session server share the
        // same `Arc<Mutex<SceneGraph>>` (`shared_scene`).  Mutations applied
        // over gRPC are immediately visible to MCP queries and vice versa.
        // MCP and the winit driver share one synchronous portal hub.
        // Bound MCP address for the startup banner. Set only when the
        // MCP listener actually binds, so the banner never advertises a dead port.
        let mut mcp_bound_addrs: Vec<std::net::SocketAddr> = Vec::new();
        // Admin screenshot: the MCP task asks, the compositor thread serves.
        // The wake runs on the network thread and only nudges the compositor
        // loop; the loop's idle gate is untouched.
        let (capture_endpoint, capture_inbox) = {
            let wake = wake.clone();
            crate::operator::screenshot::capture_channel(move || {
                wake.compositor()
                    .notify(crate::idle_efficiency::RuntimeWakeupSource::OperatorCapture);
            })
        };
        // Measures from startup; the compositor takes over once it exists.
        let text_fit = Arc::new(tze_hud_compositor::TextFitMeasurer::new());
        text_fit.set_tokens(startup_compositor_tokens.clone());
        for (widget_type, svg_file, svg) in &pending_widget_svgs {
            text_fit.register_widget_svg(widget_type, svg_file, svg);
        }
        let portal_projection_driver =
            crate::portal::PortalDriver::new(tze_hud_mcp::PortalHandle::new(
                tze_hud_portal::hub::PortalHub::default(),
                Arc::clone(&clock),
            ));
        let portals = portal_projection_driver.portal_handle();
        let scope_closer = ScopeCloseHandle::new();
        if cfg.mcp_port > 0 {
            // Ensure we have a network runtime to host the MCP task. If gRPC
            // was disabled (grpc_port == 0), network_rt is None and we need
            // to create a fresh one for MCP.
            if network_rt.is_none() {
                match NetworkRuntime::new() {
                    Ok(rt) => {
                        tracing::info!("MCP: created dedicated network runtime (gRPC disabled)");
                        network_rt = Some(rt);
                    }
                    Err(e) => {
                        tracing::error!(
                            error = %e,
                            "failed to create network runtime for MCP; MCP will not be available"
                        );
                    }
                }
            }

            if let Some(ref rt) = network_rt {
                // Same addresses as gRPC: loopback plus local Tailscale.
                let mcp_config = McpServerConfig {
                    startup: startup_diagnostics.clone(),
                    text_fit: Some(Arc::clone(&text_fit) as Arc<dyn tze_hud_scene::TextFit>),
                    appearance: Some(Arc::clone(&appearance)),
                    publication_defaults: live.publication_defaults.clone(),
                    widget_transition_ms: tze_hud_config::tokens::resolve_motion_duration_ms(
                        &startup_compositor_tokens,
                        "motion.state.ms",
                    ),
                    bind_addrs: crate::net_addrs::listen_addrs(
                        &crate::net_addrs::listen_ips(&live.remote_agents),
                        cfg.mcp_port,
                    ),
                    late_tailnet_port: Some(cfg.mcp_port),
                    agents: Arc::clone(&cfg.agents),
                    presents: Some(Arc::clone(wake.counters())),
                    surfaces: Some(crate::operator::surface_status::probe(
                        Arc::clone(&shared_scene),
                        Arc::clone(&surface_ui),
                        Arc::clone(&notification_link_opener.launches),
                    )),
                    capture: Some(capture_endpoint),
                    restart: restart.clone(),
                    update: update.clone(),
                    bind_gate: bind_gate.clone(),
                    pairing: pairing.clone(),
                };
                let mcp_shutdown = shutdown.clone();
                match rt.rt.block_on(start_mcp_http_server_with_scope_closer(
                    Arc::clone(&shared_scene),
                    mcp_config,
                    mcp_shutdown,
                    Some(portals.clone()),
                    render_wake.clone(),
                    portal_ingress_wake.clone(),
                    Arc::clone(&safe_mode_atomic),
                    Some(scope_closer.clone()),
                )) {
                    Ok((handle, local_addrs)) => {
                        network_handles.push(handle);
                        mcp_bound_addrs = local_addrs;
                        tracing::info!(
                            mcp_port = cfg.mcp_port,
                            "MCP HTTP server started on network runtime"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            mcp_port = cfg.mcp_port,
                            error = %e,
                            "failed to bind MCP HTTP server; runtime will continue without MCP"
                        );
                    }
                }
            }
        } else {
            tracing::info!("MCP HTTP server disabled (mcp_port = 0)");
        }

        // First run: no agent exists, so show a pairing code. `tze_hud --pair`
        // opens it again later.
        if let Some(pairing) = &pairing {
            if cfg_agents_empty {
                pairing.open();
            }
            let pairing = Arc::clone(pairing);
            crate::operator::install::spawn_pair_listener(move || pairing.open());
        }

        // ── Control panel and global chords ─────────────────────────────
        // The panel task owns pause/resume and the panel's open state on the
        // network runtime, so a chord never waits on the winit loop or an
        // agent. A dedicated Windows thread owns the RegisterHotKey
        // registrations and feeds it; the outcomes feed the banner and
        // `/admin/status`, so they start before the banner prints. The
        // unfocused click-through overlay never receives the chords itself.
        // Without a network runtime there is nothing to pause.
        // The hotkey thread starts after the panel; the panel's rebinds reach
        // it once it has.
        #[cfg(target_os = "windows")]
        let hotkey_thread: Arc<std::sync::OnceLock<global_hotkey::HotkeyThread>> = Arc::default();
        #[cfg(target_os = "windows")]
        let rebind: Option<crate::shell::control_panel::chords::Rebinder> = {
            let thread = Arc::clone(&hotkey_thread);
            Some(Arc::new(move |role, hotkey| {
                thread
                    .get()
                    .ok_or("Global chords are not registered")?
                    .rebind(role, hotkey)
            }))
        };
        #[cfg(not(target_os = "windows"))]
        let rebind = None;
        // `[design_tokens]` edits to the config restyle the running HUD.
        let config_watch = network_rt
            .as_ref()
            .zip(cfg.config_file_path.as_ref())
            .and_then(|(rt, path)| {
                crate::appearance::watch::spawn(
                    std::path::PathBuf::from(path),
                    Arc::clone(&appearance),
                    rt.rt.handle().clone(),
                )
            });
        #[cfg(target_os = "windows")]
        if network_rt.is_none() {
            // Native owner controls need their existing task even when both
            // agent listeners are disabled. This remains the network runtime,
            // not another shell/window thread.
            network_rt = Some(NetworkRuntime::new()?);
        }
        #[cfg(target_os = "windows")]
        let mut tray_deps = None;
        let control_panel = network_rt.as_ref().map(|rt| {
            let control = crate::shell::control_panel::RuntimeControl::system(
                &cfg,
                Arc::clone(&live),
                restart.clone(),
                update.clone(),
                pairing.as_ref().map(|p| p.firewall()),
            );
            #[cfg(windows)]
            if control.update.is_some()
                && control.channel == "dev"
                && let Some(app) = &cfg.relaunch
            {
                (app.monitor_dev)(rt.rt.handle(), bind_gate);
            }
            let deps = crate::shell::control_panel::ControlPanelDeps {
                clipboard: Default::default(),
                display_probe: Arc::clone(&display_probe),
                display_layout: Arc::clone(&placement_layout),
                scene: Arc::clone(&shared_scene),
                pause: crate::shell::control_panel::PauseControl::new(
                    Arc::clone(&shared_state),
                    Arc::clone(&chrome_state),
                    Arc::clone(&safe_mode_atomic),
                    render_wake.clone(),
                    Some(portals.clone()),
                    portal_ingress_wake.clone(),
                ),
                chords: crate::shell::control_panel::chords::ChordControl::new(
                    runtime_context.chords,
                    rebind,
                ),
                pairing: pairing.clone(),
                connect: pairing.clone().map(|pairing| {
                    crate::shell::control_panel::ConnectControl {
                        pairing,
                        store: Arc::clone(&agent_store),
                        clipboard: Arc::new(crate::clipboard::write_text),
                        machine: std::env::var("COMPUTERNAME").ok(),
                    }
                }),
                agents: Some(crate::shell::control_panel::AgentControl {
                    store: Arc::clone(&agent_store),
                    shared: Arc::clone(&shared_state),
                    scene: Arc::clone(&shared_scene),
                    portals: Some(portals.clone()),
                    pairing: pairing.clone(),
                    render_wake: render_wake.clone(),
                    main_wake: wake.main_work_notifier(),
                }),
                runtime: Some(control),
                appearance: Some(Arc::clone(&appearance)),
                render_wake: render_wake.clone(),
                main_wake: wake.main_work_notifier(),
            };
            #[cfg(target_os = "windows")]
            {
                tray_deps = Some(deps.clone());
            }
            let sections = crate::shell::control_panel::default_sections(&deps);
            crate::shell::control_panel::spawn_control_panel(
                rt.rt.handle(),
                deps,
                sections,
                shutdown.clone(),
            )
        });
        let answer_keyboard = answer_focus::AnswerKeyboardState::default();
        #[cfg(target_os = "windows")]
        {
            if let Some(panel) = &control_panel {
                panel.set_quit(Arc::clone(&quit));
                panel.set_answer(answer_keyboard.tray_hook(wake.main_work_notifier()));
            }
            let presence = shell_presence::native::Bridge::install(
                control_panel.clone(),
                shell_presence::GlyphColors::from_tokens(&appearance.live.resolved()),
                Arc::clone(&quit),
                wake.main_work_notifier(),
            );
            if let (Some(rt), Some(deps)) = (&network_rt, tray_deps) {
                presence.observe(rt.rt.handle(), deps, wake.shell_changes(), shutdown.clone());
            }
        }
        #[cfg(target_os = "windows")]
        if let Some(panel) = &control_panel {
            let panel = panel.clone();
            let answer_intent = Arc::clone(&answer_keyboard.requested);
            let answer_wake = wake.main_work_notifier();
            // Without pairing (MCP disabled) its chord would only take the
            // key from other apps.
            // A role the config left unbound registers nothing and says why.
            let roles = tze_hud_scene::config::ChordRole::ALL
                .into_iter()
                .filter(|role| {
                    pairing.is_some() || *role != tze_hud_scene::config::ChordRole::Pairing
                })
                .filter(|role| {
                    let unbound =
                        crate::operator::status::unbound_status(&runtime_context.chords, *role);
                    let bound = unbound.is_none();
                    if let Some(status) = unbound {
                        crate::operator::status::set_hotkey(*role, status);
                    }
                    bound
                })
                .collect();
            let (outcomes, thread) =
                global_hotkey::spawn_global_hotkeys(runtime_context.chords, roles, move |role| {
                    if role == tze_hud_scene::config::ChordRole::Answer {
                        answer_intent.store(true, std::sync::atomic::Ordering::Release);
                        answer_wake.notify();
                        true
                    } else {
                        panel.send(crate::shell::control_panel::PanelEvent::Chord(role))
                    }
                });
            for (role, status) in outcomes {
                crate::operator::status::set_hotkey(role, status);
            }
            // A first-run pairing card was shown before the chords bound:
            // redraw it so its hint names the chord now registered.
            system_card.repaint();
            if let Some(thread) = thread {
                let _ = hotkey_thread.set(thread);
            }
        }

        // ── Non-secret startup banner ──────────────────────────────
        // Print a minimal, self-describing banner to stdout *unconditionally*.
        // The runtime's tracing subscriber is gated on `TZE_HUD_LOG`, so with it
        // unset the process is otherwise silent and a fresh operator cannot tell
        // where it is listening or how to attach. `println!` (not `tracing`) is
        // deliberate for exactly that reason. The banner carries only bound
        // addresses and an attach hint — never the PSK or any credential (the
        // helper cannot access secrets; see `render_startup_banner`).
        //
        // Both `grpc_bound_addrs` and `mcp_bound_addrs` are genuine bound
        // `local_addr`s (empty when the service is disabled), so the banner
        // never advertises an endpoint that did not actually come up.
        println!(
            "{}",
            render_startup_banner(
                &grpc_bound_addrs,
                &mcp_bound_addrs,
                &tze_hud_scene::config::ChordRole::ALL
                    .map(|role| (role, crate::operator::status::hotkey(role)))
            )
        );

        let app_state = WindowedRuntimeState {
            control_panel,
            config: cfg,
            wake,
            scheduled_main_deadline: None,
            cursor_entry: wake::CursorEntryState::default(),
            compositor_handle: None,
            network_rt,
            network_handles,
            runtime_context,
            _runtime_widget_store: runtime_widget_store,
            shared_state,
            safe_mode_atomic,
            safe_mode_was_active: false,
            active_tab_mirror,
            chrome_state,
            system_card,
            system_card_input: system_card_input::CardInput {
                pairing: pairing.clone(),
                ..Default::default()
            },
            live,
            pending_input_latency,
            frame_ready_rx,
            deferred_present: false,
            frame_ready_tx: Some(frame_ready_tx),
            degradation_notices,
            window_surface: None,
            input_processor: input_processor_with_system_gestures(),
            focus_manager: FocusManager::new(),
            pipeline: FramePipeline::new(),
            shutdown,
            quiescent_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            terminal_surface_recovery_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            quiescent_efficiency: None,
            cursor_x: 0.0,
            cursor_y: 0.0,
            left_button_down: false,
            cursor_tracker: CursorIconTracker::new(),
            window: None,
            effective_mode,
            hit_regions: Vec::new(),
            overlay_capturing: false,
            static_hit_regions: Vec::new(),
            widget_hover_trackers: std::collections::HashMap::new(),
            dock_tooltip: dock_tooltip::DockTooltipVisit::default(),
            dock_param_hover: dock_param_hover::DockParamHover::default(),
            dock_pointer_point: None,
            dock_hovered_row_dirty: false,
            scope_closer,
            pending_widget_svgs,
            startup_diagnostics,
            text_fit,
            modifiers: winit::keyboard::ModifiersState::empty(),
            primary_monitor: None,
            secondaries: Vec::new(),
            display_targets: Default::default(),
            placement_layout,
            displays_dirty: Default::default(),
            owner_away: false,
            surface_factory: None,
            zone_displays,
            display_keys: Vec::new(),
            zone_targets: Default::default(),
            cursor_window: None,
            keyboard_window: None,
            secondary_recreates: Default::default(),
            overlay_refits: Default::default(),
            press_window: None,
            zone_press: None,
            press_guard: Default::default(),
            notification_link_opener,
            link_feedback: None,
            notification_clipboard: Default::default(),
            copy_feedback: None,
            notification_reveal: Default::default(),
            window_go_to: window_go_to::WindowGoTo::new(go_to_apps),
            context_menu_press: None,
            context_menu_open: false,
            context_menu_dismiss_pending: false,
            notification_keydowns: Default::default(),
            answer_keyboard,
            notification_reply: Default::default(),
            primary_drag_gesture: None,
            global_tokens: startup_compositor_tokens,
            resize_affordance_px: Default::default(),
            cursor_shape_window: None,
            appearance: Some(appearance),
            tokens_seen: 0,
            capture_seen: 0,
            _config_watch: config_watch,
            composer_pointer_drag_anchor: None,
            reading_cursor: None,
            pressable_regions: Vec::new(),
            portal_resize_states: std::collections::HashMap::new(),
            consumed_portal_resize_keydowns: std::collections::HashSet::new(),
            consumed_shell_shortcut_keydowns: std::collections::HashSet::new(),
            panel_input: PanelInputState::default(),
            keyboard_activation_nodes: std::collections::HashMap::new(),
            consumed_command_keydowns: std::collections::HashSet::new(),
            // Placeholder; replaced in resumed() with the Arc cloned from the
            // compositor.  Separate Arc so it works before compositor is created.
            local_composer_state: Arc::new(StdMutex::new(None)),
            composer_preedit: None,
            composer_ime_anchor: None,
            kept_composer_drafts_state: Arc::new(StdMutex::new(None)),
            kept_drafts_drawn: Vec::new(),
            focus_ring_owner_state: Arc::new(StdMutex::new(None)),
            surface_ui,
            // Placeholder; replaced in resumed() with the compositor's Arc.
            resize_grip_hover_state: Arc::new(StdMutex::new(None)),
            tile_close_hover_state: Arc::new(StdMutex::new(None)),
            drag_handle_hover_state: Arc::new(StdMutex::new(None)),
            cursor_left_window: false,
            // Placeholder; replaced in resumed() with the compositor's Arc.
            composer_visual_layout: Arc::new(StdMutex::new(None)),
            notification_reply_visual_layout: Arc::new(StdMutex::new(None)),
            portal_projection_driver,
            capture_inbox,
            pending_keyboard_events: VecDeque::new(),
            pending_scroll: VecDeque::new(),
            pending_pointer_move: false,
            pending_pointer_buttons: VecDeque::new(),
            interaction_feedback_lock_misses: std::sync::atomic::AtomicU64::new(0),
        };

        let mut app = WinitApp { state: app_state };

        // Create winit event loop and run.
        // winit event loop MUST run on main thread.
        let mut chrome_observers = native::ChromeObserverScope::new();
        trace_shutdown_phase("event_loop_enter");
        event_loop.run_app(&mut app)?;
        trace_shutdown_phase("event_loop_returned");
        tracing::info!("event loop returned");
        chrome_observers.detach();

        // ── Post-event-loop cleanup ───────────────────────────────────────────

        // Ensure shutdown is triggered before draining threads/tasks.
        // WindowEvent::CloseRequested already triggers it in the normal path,
        // but other exit paths (OS SIGTERM, explicit exit_loop) may not.
        if !app.state.shutdown.is_triggered() {
            app.state
                .shutdown
                .trigger(crate::threads::ShutdownReason::Clean);
        }
        app.state
            .wake
            .notify_compositor(crate::idle_efficiency::RuntimeWakeupSource::Shutdown);

        // Abort all spawned network task handles (gRPC, MCP) so they do not
        // linger past process exit.  The shutdown token already signals tasks
        // to exit gracefully; abort() is a fallback for tasks that ignore it.
        for handle in app.state.network_handles.drain(..) {
            handle.abort();
        }

        // Cleanly join the compositor thread after the event loop exits.
        //
        // Without this, the compositor thread is detached (JoinHandle drop ≠
        // join) and may still be running GPU work during process teardown,
        // leading to device-lost errors or use-after-free in wgpu internals.
        //
        // The shutdown token was already triggered via CloseRequested
        // (WindowEvent::CloseRequested calls shutdown.trigger()), so the
        // compositor frame loop should exit promptly.
        if let Some(handle) = app.state.compositor_handle.take() {
            trace_shutdown_phase("compositor_join_begin");
            tracing::info!("waiting for compositor thread to exit...");
            if let Err(e) = handle.join() {
                tracing::error!("compositor thread panicked: {e:?}");
            } else {
                tracing::info!("compositor thread exited cleanly");
            }
        }

        trace_shutdown_phase("compositor_join_end");
        // Shutdown the network runtime (drains gRPC + MCP tasks).
        //
        // `shutdown_timeout` gives tasks 500 ms to exit cleanly after the
        // shutdown token was triggered above.  The MCP task exits promptly
        // because it polls the `ShutdownToken`; gRPC tasks were already aborted.

        if let Some(network_rt) = app.state.network_rt.take() {
            tracing::info!("shutting down network runtime (gRPC, MCP tasks)...");
            network_rt
                .rt
                .shutdown_timeout(std::time::Duration::from_millis(500));
            tracing::info!("network runtime shutdown complete");
        }

        trace_shutdown_phase("network_shutdown_end");
        let terminal_surface_recovery_failed = app
            .state
            .terminal_surface_recovery_failed
            .load(std::sync::atomic::Ordering::Acquire);
        let quiescent_failed = app
            .state
            .quiescent_failed
            .load(std::sync::atomic::Ordering::Acquire);
        // Every runtime thread has stopped; bound what teardown remains.
        crate::threads::arm_exit_deadline(crate::threads::EXIT_DEADLINE);
        tracing::info!("releasing windows and GPU surfaces");
        trace_shutdown_phase("app_drop_begin");
        drop(app);
        trace_shutdown_phase("app_drop_end");
        tracing::info!("windows and GPU surfaces released");

        if terminal_surface_recovery_failed {
            return Err("windowed surface recovery failed terminally".into());
        }
        if quiescent_failed {
            return Err("windowed quiescent-efficiency artifact write or validation failed".into());
        }

        trace_shutdown_phase("runtime_return");
        Ok(())
    }
}

/// The input processor with the OS's own drag threshold and double-click
/// time for portal OUTPUT reading (hud-ljhku.2): `SM_CXDRAG`/`SM_CYDRAG` at
/// the system DPI and `GetDoubleClickTime` on Windows, the defaults elsewhere.
fn input_processor_with_system_gestures() -> InputProcessor {
    // Only the Windows block below adjusts it.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut processor = InputProcessor::new();
    #[cfg(windows)]
    {
        use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
        use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
        use windows::Win32::UI::WindowsAndMessaging::{SM_CXDRAG, SM_CYDRAG};
        // SAFETY: read-only system queries with no pointers.
        let (drag, double_click_ms) = unsafe {
            let dpi = GetDpiForSystem();
            (
                GetSystemMetricsForDpi(SM_CXDRAG, dpi).max(GetSystemMetricsForDpi(SM_CYDRAG, dpi)),
                GetDoubleClickTime(),
            )
        };
        if drag > 0 {
            processor.output_reading.drag_threshold_px = drag as f32;
        }
        if double_click_ms > 0 {
            processor.output_reading.multi_click =
                std::time::Duration::from_millis(double_click_ms.into());
        }
    }
    processor
}

#[cfg(test)]
mod wake_accounting_tests {
    use super::*;

    #[test]
    fn deferred_past_portal_deadline_waits_for_availability_not_immediate_retry() {
        let now = Instant::now();
        let past_deadline = PortalWakeDeadline {
            wall_us: 99,
            authority: None,
        };

        assert_eq!(
            portal_deadline_after_drain(past_deadline, now, 100, PortalProjectionDrain::Deferred,),
            None,
            "a busy portal drain must not rearm its past deadline as a retry timer"
        );
        assert_eq!(
            portal_deadline_after_drain(
                past_deadline,
                now,
                100,
                PortalProjectionDrain::Completed {
                    scene_changed: false,
                },
            ),
            Some(Deadline::new(
                now,
                crate::idle_efficiency::RuntimeWakeupSource::SceneChange,
            )),
            "a successfully inspected past deadline still gets its one owning turn"
        );

        assert_eq!(
            portal_deadline_after_drain(
                PortalWakeDeadline {
                    wall_us: 101,
                    authority: Some(crate::portal::PortalTimedAuthority::Hub(
                        tze_hud_portal::hub::DeadlineKind::Render
                    )),
                },
                now,
                100,
                PortalProjectionDrain::Deferred,
            ),
            Some(Deadline::new(
                now + std::time::Duration::from_micros(1),
                crate::idle_efficiency::RuntimeWakeupSource::AnimationDeadline,
            )),
            "a genuinely future portal deadline remains a one-shot timed wake"
        );
    }

    #[test]
    fn passive_window_events_do_not_create_main_work_debt() {
        assert_eq!(
            main_work_source_for_window_event(&WindowEvent::RedrawRequested),
            None,
            "present polling must not schedule another compositor frame"
        );
        assert_eq!(
            main_work_source_for_window_event(&WindowEvent::CloseRequested),
            None,
            "shutdown owns its lifecycle without a post-settle render wake"
        );
        assert_eq!(
            main_work_source_for_window_event(&WindowEvent::Resized(
                winit::dpi::PhysicalSize::new(0, 0)
            )),
            None,
            "a zero-sized suspended surface has no renderable resize work"
        );
    }

    #[test]
    fn terminal_surface_recovery_triggers_gpu_lost_shutdown() {
        let shutdown = crate::threads::ShutdownToken::new();
        let mut shutdown_rx = shutdown.subscribe();
        let wake = WindowedWake::disconnected();
        let terminal_surface_recovery_failed = std::sync::atomic::AtomicBool::new(false);

        shutdown_after_terminal_surface_recovery(
            &shutdown,
            &wake,
            &terminal_surface_recovery_failed,
        );

        assert!(shutdown.is_triggered());
        assert!(
            terminal_surface_recovery_failed.load(std::sync::atomic::Ordering::Acquire),
            "the windowed run result must report the terminal recovery as non-zero"
        );
        assert_eq!(
            shutdown_rx.try_recv(),
            Ok(crate::threads::ShutdownReason::GpuDeviceLost),
            "terminal surface recovery must preserve the runtime's non-zero GPU-loss shutdown reason"
        );
        assert_eq!(
            wake.take_main_source(),
            crate::idle_efficiency::RuntimeWakeupSource::Shutdown,
            "the main event loop must be woken so it can observe and exit on the terminal transition"
        );
    }
}

#[cfg(test)]
mod frame_pacing_timer_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn idle_waits_and_far_deadlines_release_the_fine_timer() {
        let now = Instant::now();
        assert!(!fine_timer_wanted(None, now), "an untimed idle wait");
        assert!(
            !fine_timer_wanted(Some(now + Duration::from_millis(530)), now),
            "a caret toggle"
        );
        assert!(fine_timer_wanted(
            Some(now + Duration::from_millis(16)),
            now
        ));
        assert!(fine_timer_wanted(Some(now), now), "an overdue deadline");
    }
}
