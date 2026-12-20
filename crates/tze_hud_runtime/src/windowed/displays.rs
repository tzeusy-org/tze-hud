//! One overlay window per monitor (hud-1pt5h).
//!
//! The primary window covers the primary monitor and is the scene's
//! `display_area`. Every other connected monitor gets a secondary overlay
//! window showing the same scene through its own [`FrameTarget`]: scene
//! coordinates are physical desktop pixels relative to the primary monitor's
//! top-left, so a secondary at desktop `(x, y)` sees the scene from
//! `(x - primary.x, y - primary.y)`. Zones move to a secondary only when
//! `[displays."<key>"]` assigns them there; keys come from each monitor's EDID
//! identity ([`super::monitor_identity::display_keys`]) and are resolved to OS
//! names once per topology sync.
//!
//! Monitor changes arrive as `WM_DISPLAYCHANGE` (a hidden-window watcher on
//! Windows) or as move/resize/DPI events on one of our windows; both mark the
//! layout dirty and the next main-loop turn re-enumerates and diffs it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use super::monitor_identity::{DisplayKey, MonitorIdentity, display_keys};
use crate::operator::status::{UnplacedReason, UnplacedZone};

use tze_hud_compositor::{DisplayLayout, DisplayRect, FrameTarget, WindowSurface};
use tze_hud_config::displays::{is_legacy_display_key, normalize_display_key};
use tze_hud_scene::Rect;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::monitor::MonitorHandle;
use winit::window::{Window, WindowAttributes, WindowId, WindowLevel};

/// A connected monitor in physical desktop pixels.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MonitorSpec {
    /// Normalized OS name (`DISPLAY6`); see [`tze_hud_compositor::normalize_display_name`].
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Windows scale factor (1.5 at 150%): physical px per logical dp
    /// before `ui.scale`.
    pub scale: f64,
    /// Observed monitor bounds, or a realized primary-only drawable.
    pub dock_bounds_observed: bool,
}

impl MonitorSpec {
    /// Same monitor at the same place and size, whatever its scale.
    pub(super) fn same_place(&self, other: &Self) -> bool {
        (&self.name, self.x, self.y, self.width, self.height)
            == (&other.name, other.x, other.y, other.width, other.height)
    }

    fn from_handle(index: usize, monitor: &MonitorHandle) -> Option<Self> {
        let size = monitor.size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        let position = monitor.position();
        let name = monitor
            .name()
            .map(|n| tze_hud_compositor::normalize_display_name(&n))
            .unwrap_or_else(|| format!("MONITOR{index}"));
        Some(Self {
            name,
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
            scale: monitor.scale_factor(),
            dock_bounds_observed: true,
        })
    }

    /// This monitor's bounds in scene pixels, given the primary's origin.
    pub(super) fn scene_origin(&self, primary: &MonitorSpec) -> (i32, i32) {
        (self.x - primary.x, self.y - primary.y)
    }

    pub(super) fn scene_rect(&self, primary: &MonitorSpec) -> Rect {
        let (x, y) = self.scene_origin(primary);
        Rect::new(x as f32, y as f32, self.width as f32, self.height as f32)
    }
}

/// The connected monitors: the primary (OS primary, else the first) and the
/// rest in enumeration order. `None` when no monitor is reported (headless).
pub(super) fn enumerate_monitors(
    event_loop: &ActiveEventLoop,
) -> Option<(MonitorSpec, Vec<MonitorSpec>)> {
    let handles: Vec<MonitorHandle> = event_loop.available_monitors().collect();
    let all: Vec<MonitorSpec> = handles
        .iter()
        .enumerate()
        .filter_map(|(i, m)| MonitorSpec::from_handle(i, m))
        .collect();
    let primary = event_loop
        .primary_monitor()
        .and_then(|p| {
            let index = handles.iter().position(|h| *h == p).unwrap_or(0);
            MonitorSpec::from_handle(index, &p)
        })
        .or_else(|| all.first().cloned())?;
    Some(split_primary(primary, all))
}

/// Separate `primary` from the full monitor list (it is enumerated too).
pub(super) fn split_primary(
    primary: MonitorSpec,
    all: Vec<MonitorSpec>,
) -> (MonitorSpec, Vec<MonitorSpec>) {
    let secondaries = all.into_iter().filter(|m| *m != primary).collect();
    (primary, secondaries)
}

/// Hardware identity uses the complete inventory in every window mode. The
/// selected windows can instead be a single fullscreen or explicitly sized
/// window, whose dimensions must remain those of that window.
struct MonitorPlan {
    primary: MonitorSpec,
    desired: Vec<MonitorSpec>,
    connected: Vec<MonitorSpec>,
}

fn plan_monitor_windows(
    connected: Option<(MonitorSpec, Vec<MonitorSpec>)>,
    fallback: MonitorSpec,
    multi: bool,
) -> MonitorPlan {
    let all = connected.as_ref().map_or_else(
        || vec![fallback.clone()],
        |(primary, secondaries)| {
            std::iter::once(primary.clone())
                .chain(secondaries.iter().cloned())
                .collect()
        },
    );
    let (primary, desired) = if multi {
        connected.unwrap_or((fallback, Vec::new()))
    } else {
        (fallback, Vec::new())
    };
    MonitorPlan {
        primary,
        desired,
        connected: all,
    }
}

/// Which current secondaries to tear down (indices, descending) and which
/// desired monitors need a new window. A monitor whose name or geometry
/// changed is torn down and recreated: simpler than moving a live surface
/// across DPI domains, and changes are rare.
pub(super) fn plan_secondary_changes(
    current: &[MonitorSpec],
    desired: &[MonitorSpec],
) -> (Vec<usize>, Vec<MonitorSpec>) {
    let mut remove: Vec<usize> = current
        .iter()
        .enumerate()
        .filter(|(_, m)| !desired.contains(m))
        .map(|(i, _)| i)
        .collect();
    remove.reverse();
    let add = desired
        .iter()
        .filter(|m| !current.contains(m))
        .cloned()
        .collect();
    (remove, add)
}

/// A connected monitor's normalized OS name and config key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeyedMonitor {
    pub name: String,
    pub key: DisplayKey,
}

/// Key every connected monitor (`names`: normalized OS names, all of them,
/// before any overlay filtering). Identities join by normalized GDI name; a
/// name matching zero or several identities has none.
pub(super) fn key_monitors(names: &[&str], identities: &[MonitorIdentity]) -> Vec<KeyedMonitor> {
    let joined: Vec<(&str, Option<&MonitorIdentity>)> = names
        .iter()
        .map(|name| {
            let mut found = identities
                .iter()
                .filter(|id| tze_hud_compositor::normalize_display_name(&id.gdi_name) == *name);
            match (found.next(), found.next()) {
                (Some(id), None) => (*name, Some(id)),
                _ => (*name, None),
            }
        })
        .collect();
    names
        .iter()
        .zip(display_keys(&joined))
        .map(|(name, key)| KeyedMonitor {
            name: (*name).to_string(),
            key,
        })
        .collect()
}

/// Resolve configured `[displays]` keys (zone -> key) to connected OS names
/// (zone -> name). A zone whose key matches no monitor is absent: it stays on
/// the primary and is reported unplaced.
pub(super) fn resolve_zone_displays(
    zone_displays: &HashMap<String, String>,
    keyed: &[KeyedMonitor],
) -> HashMap<String, String> {
    let connected: Vec<(&str, Option<&str>)> = keyed
        .iter()
        .map(|m| (m.key.key.as_str(), m.key.base.as_deref()))
        .collect();
    zone_displays
        .iter()
        .filter_map(|(zone, configured)| {
            let i = tze_hud_config::displays::match_display_key(configured, &connected)?;
            Some((zone.clone(), keyed[i].name.clone()))
        })
        .collect()
}

/// Configured keys that match no connected monitor, each with its zones,
/// sorted: one warning per key.
pub(super) fn unmatched_display_keys(
    zone_displays: &HashMap<String, String>,
    resolved: &HashMap<String, String>,
) -> Vec<(String, Vec<String>)> {
    let mut by_key: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
    for (zone, configured) in zone_displays {
        if !resolved.contains_key(zone) {
            by_key.entry(configured).or_default().push(zone.clone());
        }
    }
    by_key
        .into_iter()
        .map(|(key, mut zones)| {
            zones.sort();
            (key.to_string(), zones)
        })
        .collect()
}

/// A migration hint comes only from the current all-connected GDI join, never
/// from overlay availability or an OS-name fallback masquerading as an EDID key.
#[derive(Debug, PartialEq, Eq)]
enum LegacyIdentity {
    Replacement(String),
    NotConnected,
    Unavailable,
}

// Headroom over the bounded Windows EDID/device-instance inputs. Never offer
// a truncated key that the owner could mistake for an exact replacement.
const MAX_MIGRATION_KEY_BYTES: usize = 4096;

fn legacy_identity(configured: &str, keyed: &[KeyedMonitor]) -> LegacyIdentity {
    let wanted = normalize_display_key(configured);
    let mut joined = keyed
        .iter()
        .filter(|m| normalize_display_key(&m.name) == wanted);
    match (joined.next(), joined.next()) {
        (None, _) => LegacyIdentity::NotConnected,
        (Some(m), None)
            if m.key.stable
                && !is_legacy_display_key(&m.key.key)
                && m.key.key.len() <= MAX_MIGRATION_KEY_BYTES =>
        {
            LegacyIdentity::Replacement(m.key.key.clone())
        }
        _ => LegacyIdentity::Unavailable,
    }
}

/// The per-sync log line naming one display's key, so it can be copied into
/// `[displays."<key>"]`.
pub(super) fn display_log_line(key: &str, spec: &MonitorSpec, primary: bool) -> String {
    format!(
        "display {key} = {} {}x{} @ ({},{}){}",
        spec.name,
        spec.width,
        spec.height,
        spec.x,
        spec.y,
        if primary { " primary" } else { "" }
    )
}

/// The zone whose question cards are placed per display.
const QUESTION_ZONE: &str = "notification-area";

/// Each monitor's scale factor for appearance: the primary's, and that of
/// every zone placed on a connected secondary.
pub(super) fn display_scales(
    primary: &MonitorSpec,
    secondaries: &[MonitorSpec],
    zone_displays: &HashMap<String, String>,
) -> crate::appearance::DisplayScales {
    let zones = zone_displays
        .iter()
        .filter(|(zone, _)| zone.as_str() != tze_hud_scene::types::ZoneRegistry::DOCK_PLACEMENT)
        .filter_map(|(zone, display)| {
            let display = tze_hud_compositor::normalize_display_name(display);
            secondaries
                .iter()
                .find(|m| m.name == display)
                .map(|m| (zone.clone(), m.scale))
        })
        // Both movable surfaces draw at the selected monitor's scale.
        .chain(secondaries.iter().flat_map(|m| {
            [QUESTION_ZONE, "control-panel"].map(|surface| {
                (
                    tze_hud_compositor::placed_zone_key(surface, &m.name),
                    m.scale,
                )
            })
        }))
        .collect();
    crate::appearance::DisplayScales {
        primary: primary.scale,
        zones,
    }
}

/// The compositor-facing layout: every display in scene pixels plus the
/// configured zone placement.
pub(super) fn display_layout(
    primary: &MonitorSpec,
    secondaries: &[MonitorSpec],
    zone_displays: &HashMap<String, String>,
) -> DisplayLayout {
    let mut displays = vec![DisplayRect {
        name: primary.name.clone(),
        rect: primary.scene_rect(primary),
        primary: true,
    }];
    displays.extend(secondaries.iter().map(|m| DisplayRect {
        name: m.name.clone(),
        rect: m.scene_rect(primary),
        primary: false,
    }));
    DisplayLayout::new(displays, zone_displays)
}

/// One secondary overlay window.
pub(super) struct SecondaryDisplay {
    pub spec: MonitorSpec,
    pub window: Arc<Window>,
    pub surface: Arc<WindowSurface>,
    /// Last `set_cursor_hittest` value applied to this window.
    pub capturing: bool,
}

/// What the compositor thread renders besides the primary: shared with it
/// under a mutex and re-read when `generation` changes.
#[derive(Default)]
pub(super) struct DisplayTargets {
    pub generation: u64,
    pub layout: DisplayLayout,
    /// Secondary display names, surfaces and scene origins.
    pub secondaries: Vec<(String, Arc<WindowSurface>, (i32, i32))>,
    /// Secondaries whose surface the compositor gave up on (terminal loss);
    /// the main thread closes and recreates their windows. Each name is
    /// listed at most once.
    pub lost: Vec<String>,
    /// Secondaries that presented successfully since they were published;
    /// the main thread forgets their recreate count.
    pub healthy: Vec<String>,
}

impl DisplayTargets {
    /// Report `name`'s surface as lost (once, however often it is seen).
    pub(super) fn report_lost(&mut self, name: &str) {
        if !self.lost.iter().any(|n| n == name) {
            self.lost.push(name.to_owned());
        }
    }

    /// Report that `name` presented a frame.
    pub(super) fn report_healthy(&mut self, name: &str) {
        if !self.healthy.iter().any(|n| n == name) {
            self.healthy.push(name.to_owned());
        }
    }
}

pub(super) type SharedDisplayTargets = Arc<StdMutex<DisplayTargets>>;

/// First retry after a failed secondary present; doubles per failure.
const PRESENT_RETRY_MIN: Duration = Duration::from_millis(100);
/// Ceiling for the secondary present retry backoff.
const PRESENT_RETRY_MAX: Duration = Duration::from_secs(2);

/// Whether one secondary window shows the latest frame built for it.
///
/// A failed present (acquire timeout, occluded or asleep monitor) leaves the
/// window owed a frame, retried on a backoff deadline rather than at frame
/// cadence, so a window that keeps failing costs a few attempts a second at
/// most and never keeps the HUD rendering.
#[derive(Debug, Default)]
pub(super) struct PresentLedger {
    /// Signature of the last frame presented; `None` forces a present.
    presented: Option<u64>,
    /// Set while owed: when to retry and the backoff that produced it.
    retry: Option<(Instant, Duration)>,
    /// A present has submitted since this ledger was created.
    ever_presented: bool,
}

impl PresentLedger {
    /// A frame with `signature` differs from what is on screen.
    pub(super) fn needs_present(&self, signature: u64) -> bool {
        self.presented != Some(signature)
    }

    /// A present may be attempted at `now` (not backing off).
    pub(super) fn ready(&self, now: Instant) -> bool {
        self.retry.is_none_or(|(at, _)| now >= at)
    }

    /// Owed a frame and the retry time has come.
    pub(super) fn retry_due(&self, now: Instant) -> bool {
        self.retry.is_some_and(|(at, _)| now >= at)
    }

    /// When the owed frame should be retried.
    pub(super) fn retry_at(&self) -> Option<Instant> {
        self.retry.map(|(at, _)| at)
    }

    /// Record a present attempt of `signature` made at `now`. Returns true
    /// the first time a present submits.
    pub(super) fn record(&mut self, signature: u64, submitted: bool, now: Instant) -> bool {
        if submitted {
            self.presented = Some(signature);
            self.retry = None;
            return !std::mem::replace(&mut self.ever_presented, true);
        }
        let backoff = self
            .retry
            .map_or(PRESENT_RETRY_MIN, |(_, b)| (b * 2).min(PRESENT_RETRY_MAX));
        self.retry = Some((now + backoff, backoff));
        false
    }

    /// A stale denied raster draw submitted different pixels from prediction.
    /// Forget that signature and owe one bounded retry, without reporting a
    /// surface failure or allowing a same-pixel replacement to settle it.
    pub(super) fn record_current(
        &mut self,
        signature: u64,
        submitted: bool,
        current: bool,
        now: Instant,
    ) -> bool {
        let first = self.record(signature, submitted, now);
        if submitted && !current {
            self.invalidate();
            self.retry = Some((now + PRESENT_RETRY_MIN, PRESENT_RETRY_MIN));
        }
        first
    }

    /// The window already shows the current frame: nothing is owed.
    pub(super) fn settle(&mut self) {
        self.retry = None;
    }

    /// Forget what is on screen (reconfigured or new surface).
    pub(super) fn invalidate(&mut self) {
        self.presented = None;
    }

    #[cfg(test)]
    pub(super) fn owed(&self) -> bool {
        self.retry.is_some()
    }
}

/// Compositor-thread view of one secondary.
pub(super) struct SecondaryTarget {
    pub name: String,
    pub surface: Arc<WindowSurface>,
    pub origin: (i32, i32),
    pub ledger: PresentLedger,
}

impl SecondaryTarget {
    pub(super) fn frame_target(&self) -> FrameTarget {
        let (width, height) = tze_hud_compositor::CompositorSurface::size(self.surface.as_ref());
        FrameTarget {
            x: self.origin.0 as f32,
            y: self.origin.1 as f32,
            width,
            height,
            primary: false,
        }
    }
}

/// What one compositor iteration renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FramePlan {
    /// Build and present the primary (and every secondary that changed).
    pub full: bool,
    /// Build only to retry secondaries whose backoff ran out; the primary is
    /// neither rebuilt for hit-testing nor presented.
    pub retry_only: bool,
    /// Keep waking at frame cadence.
    pub cadence: bool,
}

/// Decide the iteration's work: `scene_needs_render` is the primary's idle
/// gate. Owed secondaries never set `cadence`; they wake on their own retry
/// deadline ([`next_secondary_retry`]).
pub(super) fn frame_plan<'a>(
    scene_needs_render: bool,
    ledgers: impl IntoIterator<Item = &'a PresentLedger>,
    now: Instant,
) -> FramePlan {
    let retry_due = !scene_needs_render && ledgers.into_iter().any(|l| l.retry_due(now));
    FramePlan {
        full: scene_needs_render,
        retry_only: retry_due,
        cadence: scene_needs_render,
    }
}

/// Floor for a retry wake that is already due but was not handled this
/// iteration (scene lock missed, or it came due mid-iteration): soon, but
/// never a spin.
const PRESENT_RETRY_FLOOR: Duration = Duration::from_millis(10);

/// When to wake for the earliest owed secondary retry.
pub(super) fn next_secondary_retry<'a>(
    ledgers: impl IntoIterator<Item = &'a PresentLedger>,
    now: Instant,
) -> Option<Instant> {
    ledgers
        .into_iter()
        .filter_map(PresentLedger::retry_at)
        .min()
        .map(|at| at.max(now + PRESENT_RETRY_FLOOR))
}

/// Present `build` to each secondary that shows something else and is not
/// backing off. Return one successful sample for the full turn.
pub(super) fn present_to_secondaries(
    compositor: &mut tze_hud_compositor::Compositor,
    build: &tze_hud_compositor::renderer::frame::WindowedFrameBuild,
    secondaries: &mut [SecondaryTarget],
    counters: &crate::idle_efficiency::IdleEfficiencyCounters,
    display_targets: &SharedDisplayTargets,
) -> Option<tze_hud_telemetry::FrameTelemetry> {
    let mut sample = None;
    for target in secondaries {
        let frame_target = target.frame_target();
        let signature =
            compositor.display_frame_signature(build, &frame_target, Some(&target.name));
        let build_hover = build.dock_hover().filter(|hover| {
            (!hover.runtime_targets.is_empty() || !hover.captions.is_empty())
                && hover.column.target == target.name
                && hover.column.display
                    == Rect::new(
                        frame_target.x,
                        frame_target.y,
                        frame_target.width as f32,
                        frame_target.height as f32,
                    )
        });
        let presented_hover = build_hover.and_then(|_| target.surface.presented_dock_hover());
        if !target.ledger.needs_present(signature)
            && runtime_hover_attachment_current(
                build_hover.map(Arc::as_ref),
                presented_hover.as_deref(),
            )
        {
            // Already on screen (content returned to what was presented).
            target.ledger.settle();
            continue;
        }
        if !target.ledger.ready(Instant::now()) {
            continue;
        }
        let outcome = compositor.present_windowed_display(
            build,
            &frame_target,
            Some(&target.name),
            target.surface.as_ref(),
        );
        if outcome.surface_acquired {
            counters.record_surface_acquisition();
        }
        if outcome.gpu_submitted {
            counters.record_gpu_submission();
        }
        let submitted = outcome.telemetry.stage7_gpu_submit_us > 0;
        if target.ledger.record_current(
            signature,
            submitted,
            outcome.signature_current,
            Instant::now(),
        ) {
            display_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .report_healthy(&target.name);
        }
        if submitted {
            sample = Some(outcome.telemetry);
        }
    }
    sample
}

/// A recertified column can have identical pixels and metadata. Only the
/// selected surface's actual receipt closes its attachment, never a pointer hash.
fn runtime_hover_attachment_current(
    current: Option<&tze_hud_compositor::renderer::DockHoverFrame>,
    presented: Option<&tze_hud_compositor::renderer::PresentedDockHover>,
) -> bool {
    current.is_none_or(|current| {
        presented.is_some_and(|presented| {
            presented
                .surface_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                && current.column.shares_attachment(&presented.frame.column)
        })
    })
}

/// Whether the primary surface's last presented dock hover receipt still covers
/// `build`'s dock hover on `frame_target`.
pub(super) fn primary_hover_attachment_current(
    build: &tze_hud_compositor::renderer::frame::WindowedFrameBuild,
    frame_target: &FrameTarget,
    surface: &WindowSurface,
) -> bool {
    let build_hover = build.dock_hover().filter(|hover| {
        (!hover.runtime_targets.is_empty() || !hover.captions.is_empty())
            && hover.column.display
                == Rect::new(
                    frame_target.x,
                    frame_target.y,
                    frame_target.width as f32,
                    frame_target.height as f32,
                )
    });
    let presented_hover = build_hover.and_then(|_| surface.presented_dock_hover());
    runtime_hover_attachment_current(build_hover.map(Arc::as_ref), presented_hover.as_deref())
}

/// Attributes for an overlay window covering `spec` (shared by the primary
/// and every secondary).
pub(super) fn overlay_window_attributes(title: String, spec: &MonitorSpec) -> WindowAttributes {
    let attrs = WindowAttributes::default()
        .with_title(title)
        .with_inner_size(winit::dpi::PhysicalSize::new(spec.width, spec.height))
        .with_position(winit::dpi::PhysicalPosition::new(spec.x, spec.y))
        .with_transparent(true)
        .with_decorations(false)
        .with_window_level(WindowLevel::AlwaysOnTop)
        // Not resizable or maximizable: without WS_THICKFRAME/WS_MAXIMIZEBOX
        // Windows cannot (re-)maximize an overlay after a topology change,
        // which it did, leaving it at the monitor rect plus 11 px invisible
        // borders (-11,-11 3862x2182) and undoing every re-fit.
        .with_resizable(false)
        .with_enabled_buttons(winit::window::WindowButtons::empty())
        .with_maximized(false);
    #[cfg(target_os = "windows")]
    {
        use winit::platform::windows::WindowAttributesExtWindows;
        // The native observer applies the tool-window styles before first show.
        // WS_EX_NOREDIRECTIONBITMAP lets DWM present with per-pixel alpha.
        attrs
            .with_skip_taskbar(true)
            .with_no_redirection_bitmap(true)
            .with_active(false)
            .with_visible(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        attrs
    }
}

/// Set one overlay window's display affinity and read it back.
#[cfg(target_os = "windows")]
pub(super) fn set_capture_affinity(
    window: &Arc<Window>,
    affinity: crate::capture_exclusion::Affinity,
) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };
    let hwnd = overlay_hwnd(window).ok_or("no native window handle")?;
    let wanted = match affinity {
        crate::capture_exclusion::Affinity::None => WDA_NONE,
        crate::capture_exclusion::Affinity::ExcludeFromCapture => WDA_EXCLUDEFROMCAPTURE,
    };
    // SAFETY: called on the window thread while `window` keeps the HWND alive.
    unsafe { SetWindowDisplayAffinity(hwnd, wanted) }.map_err(|e| e.to_string())?;
    let mut current = 0u32;
    // SAFETY: as above; `current` is a writable DWORD.
    unsafe { GetWindowDisplayAffinity(hwnd, &mut current) }.map_err(|e| e.to_string())?;
    if current == wanted.0 {
        Ok(())
    } else {
        Err(format!("affinity reads back {current:#x}"))
    }
}

/// No overlay affinity off Windows (exclusion is never available there).
#[cfg(not(target_os = "windows"))]
pub(super) fn set_capture_affinity(
    _window: &Arc<Window>,
    _affinity: crate::capture_exclusion::Affinity,
) -> Result<(), String> {
    Ok(())
}

/// Find a secondary by window id.
pub(super) fn secondary_index(secondaries: &[SecondaryDisplay], id: WindowId) -> Option<usize> {
    secondaries.iter().position(|s| s.window.id() == id)
}

/// Resolve a DPI event only against registered windows, using native physical
/// dimensions without applying the scale factor again. A creation-time event
/// may arrive before registration; leave its writer default alone, then let
/// display sync fit that window once it is registered.
pub(super) fn scale_change_target<'a>(
    window_id: WindowId,
    primary: Option<(WindowId, &'a MonitorSpec)>,
    secondaries: impl IntoIterator<Item = (WindowId, &'a MonitorSpec)>,
) -> Option<PhysicalSize<u32>> {
    primary
        .into_iter()
        .chain(secondaries)
        .find_map(|(id, spec)| {
            (id == window_id).then_some(PhysicalSize::new(spec.width, spec.height))
        })
}

/// Final swapchain outcomes: stable display keys that presented and deferred encodes.
pub(super) type SecondaryPresentation = (
    Vec<String>,
    Vec<tze_hud_compositor::surface::PresentAvailability>,
    Vec<tze_hud_scene::SceneId>,
);

/// One of the overlay windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverlayWindow {
    Primary,
    Secondary(usize),
}

/// Which overlay window (if any) captures the pointer. Only one window ever
/// captures; every other overlay stays click-through.
///
/// - `capture == false`: none.
/// - A held press keeps capturing on the window it started in, wherever the
///   cursor is, so the release arrives there.
/// - Otherwise the window whose monitor contains the cursor. A cursor over a
///   monitor with no overlay window captures nowhere.
pub(super) fn capture_window(
    capture: bool,
    pressed: Option<OverlayWindow>,
    cursor: (f32, f32),
    primary: &MonitorSpec,
    secondaries: &[MonitorSpec],
) -> Option<OverlayWindow> {
    if !capture {
        return None;
    }
    if pressed.is_some() {
        return pressed;
    }
    let (x, y) = cursor;
    if primary.scene_rect(primary).contains_point(x, y) {
        return Some(OverlayWindow::Primary);
    }
    secondaries
        .iter()
        .position(|m| m.scene_rect(primary).contains_point(x, y))
        .map(OverlayWindow::Secondary)
}

/// Scene coordinates of a window-relative cursor position.
pub(super) fn window_to_scene(
    position: (f64, f64),
    window: Option<&MonitorSpec>,
    primary: Option<&MonitorSpec>,
) -> (f32, f32) {
    let (ox, oy) = match (window, primary) {
        (Some(window), Some(primary)) => window.scene_origin(primary),
        _ => (0, 0),
    };
    (position.0 as f32 + ox as f32, position.1 as f32 + oy as f32)
}

/// Configured zone placements without an overlay window, by configured key,
/// sorted. `resolved` maps zones to the OS name their key matched.
pub(super) fn unplaced_zones(
    zone_displays: &HashMap<String, String>,
    resolved: &HashMap<String, String>,
    connected: &[&str],
    failed: &[&str],
) -> Vec<UnplacedZone> {
    let mut out: Vec<UnplacedZone> = zone_displays
        .iter()
        .filter_map(|(zone, display)| {
            let name = resolved.get(zone).map(String::as_str);
            let reason = if is_legacy_display_key(display) {
                UnplacedReason::LegacyKey
            } else {
                match name {
                    Some(name) if failed.contains(&name) => UnplacedReason::OverlayFailed,
                    Some(name) if connected.contains(&name) => return None,
                    _ => UnplacedReason::NotConnected,
                }
            };
            Some(UnplacedZone {
                zone: zone.clone(),
                display: display.clone(),
                reason,
            })
        })
        .collect();
    out.sort();
    out
}

/// Where an overlay window must be moved/resized to cover `spec` again, if it
/// drifted (`None` when it already covers it). `outer_position` is `None`
/// when the platform cannot report it; only the size is checked then.
pub(super) fn overlay_refit(
    outer_position: Option<(i32, i32)>,
    inner_size: (u32, u32),
    spec: &MonitorSpec,
) -> Option<((i32, i32), (u32, u32))> {
    let position = (spec.x, spec.y);
    let size = (spec.width, spec.height);
    let fitted = outer_position.is_none_or(|p| p == position) && inner_size == size;
    (!fitted).then_some((position, size))
}

/// A minimized overlay needs a no-activate restore, not another budgeted
/// resize. A matching window needs no work at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayRecovery {
    Matched,
    Restore,
    Refit((i32, i32), (u32, u32)),
}

fn overlay_recovery(
    minimized: bool,
    outer_position: Option<(i32, i32)>,
    inner_size: (u32, u32),
    spec: &MonitorSpec,
) -> OverlayRecovery {
    if minimized {
        OverlayRecovery::Restore
    } else if let Some((position, size)) = overlay_refit(outer_position, inner_size, spec) {
        OverlayRecovery::Refit(position, size)
    } else {
        OverlayRecovery::Matched
    }
}

/// Windows parks minimized windows at this sentinel. Do not mistake a real
/// monitor at that origin for a minimized window when IsIconic is false.
#[cfg(any(target_os = "windows", test))]
fn windows_overlay_minimized(
    iconic: bool,
    outer_position: Option<(i32, i32)>,
    spec: &MonitorSpec,
) -> bool {
    iconic || (outer_position == Some((-32000, -32000)) && (spec.x, spec.y) != (-32000, -32000))
}

/// Obtain the native handle on the window thread: winit intentionally refuses
/// its safe raw-handle API on the HTTP thread.
#[cfg(target_os = "windows")]
fn overlay_hwnd(window: &Window) -> Option<windows::Win32::Foundation::HWND> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return None;
    };
    Some(windows::Win32::Foundation::HWND(
        handle.hwnd.get() as *mut std::ffi::c_void
    ))
}

/// Read-only native queries may run on any thread while a strong window
/// reference keeps this HWND alive. DWM failure remains unknown.
#[cfg(target_os = "windows")]
fn native_overlay_window_state(
    hwnd: windows::Win32::Foundation::HWND,
) -> crate::operator::status::OverlayWindowState {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{
        GW_HWNDPREV, GWL_EXSTYLE, GetWindow, GetWindowLongW, IsIconic, IsWindowVisible,
        WS_EX_TOPMOST,
    };
    // SAFETY: the caller holds the window alive; other HWNDs are only read,
    // and a window destroyed mid-walk reads as invisible or ends the walk.
    let topmost = |hwnd| unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0 != 0;
    let cloaked = |hwnd| {
        let mut cloaked = 0u32;
        unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        }
        .ok()
        .map(|()| cloaked != 0)
    };
    // The style bit alone can stay set after the window left the topmost band.
    let above = std::iter::successors(Some(hwnd), |&w| unsafe { GetWindow(w, GW_HWNDPREV) }.ok());
    let below_normal = above.skip(1).take(4096).any(|w: HWND| {
        unsafe { IsWindowVisible(w) }.as_bool() && !topmost(w) && cloaked(w) != Some(true)
    });
    crate::operator::status::OverlayWindowState {
        visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
        iconic: unsafe { IsIconic(hwnd) }.as_bool(),
        topmost: topmost(hwnd),
        below_normal,
        cloaked: cloaked(hwnd),
    }
}

/// The caller owns this winit window and runs on its event-loop thread.
#[cfg(target_os = "windows")]
fn reassert_overlay_window(window: &Window, spec: Option<&MonitorSpec>) {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        ShowWindow,
    };
    let Some(hwnd) = overlay_hwnd(window) else {
        tracing::warn!(window = ?window.id(), "overlay window handle unavailable");
        return;
    };
    let (x, y, width, height, flags) = if let Some(spec) = spec {
        let (Ok(width), Ok(height)) = (i32::try_from(spec.width), i32::try_from(spec.height))
        else {
            tracing::warn!(overlay = %spec.name, "overlay monitor size is not representable");
            return;
        };
        (spec.x, spec.y, width, height, SWP_NOACTIVATE)
    } else {
        (0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE)
    };
    // SAFETY: a live HWND owned by this event-loop thread. ShowWindow's BOOL
    // reports prior visibility, not success. SW_RESTORE (including winit's
    // set_minimized(false)) activates the window, so it must not be used here.
    // These undecorated, non-resizable overlays have no frame to add to the
    // monitor-native rectangle. Reassert topmost without changing focus. A
    // shell-cloaked window may remain cloaked; status keeps that fact visible.
    let result = unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, width, height, flags)
    };
    match result {
        Ok(()) => {
            tracing::info!(window = ?window.id(), "requested overlay visibility and topmost reassertion without activation")
        }
        Err(error) => {
            tracing::warn!(window = ?window.id(), %error, "overlay visibility reassertion failed")
        }
    }
}

/// Re-fits allowed per window per [`REFIT_WINDOW`].
const MAX_REFITS: u32 = 5;
const REFIT_WINDOW: Duration = Duration::from_secs(10);

/// Bounds re-fitting one window: if the OS keeps resizing it, give up for a
/// while instead of trading resize events with it forever.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct RefitBudget {
    window_start: Option<Instant>,
    used: u32,
}

impl RefitBudget {
    /// Only genuine geometry drift spends the refit budget. Restoring a
    /// minimized window remains possible even after the budget is exhausted.
    fn plan(&mut self, recovery: OverlayRecovery, now: Instant) -> Option<OverlayRecovery> {
        match recovery {
            OverlayRecovery::Matched => None,
            OverlayRecovery::Restore => Some(recovery),
            OverlayRecovery::Refit(..) => self.take(now).then_some(recovery),
        }
    }

    /// Spend one re-fit at `now` if the budget allows it.
    pub(super) fn take(&mut self, now: Instant) -> bool {
        if self
            .window_start
            .is_none_or(|start| now.duration_since(start) >= REFIT_WINDOW)
        {
            self.window_start = Some(now);
            self.used = 0;
        }
        if self.used >= MAX_REFITS {
            return false;
        }
        self.used += 1;
        true
    }
}

/// Recreating a lost secondary is retried this many times per display.
const MAX_SECONDARY_RECREATES: u32 = 3;

/// Checked desktop client geometry for passive cursor classification.
pub(super) struct DockCursorClient {
    pub(super) origin: Option<PhysicalPosition<i32>>,
    size: PhysicalSize<u32>,
}

#[cfg(target_os = "windows")]
pub(super) fn dock_cursor_client(window: &Window) -> Option<DockCursorClient> {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsIconic};

    let hwnd = overlay_hwnd(window)?;
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: `window` keeps our HWND alive; both output buffers are valid.
    unsafe {
        if IsIconic(hwnd).as_bool() || !ClientToScreen(hwnd, &mut origin).as_bool() {
            return None;
        }
        GetClientRect(hwnd, &mut client).ok()?;
    }
    Some(DockCursorClient {
        origin: Some(PhysicalPosition::new(origin.x, origin.y)),
        size: PhysicalSize::new(
            client.right.try_into().ok()?,
            client.bottom.try_into().ok()?,
        ),
    })
}

#[cfg(not(target_os = "windows"))]
fn dock_cursor_client(window: &Window) -> Option<DockCursorClient> {
    if window.is_minimized().unwrap_or(false) {
        return None;
    }
    Some(DockCursorClient {
        origin: window.inner_position().ok(),
        size: window.inner_size(),
    })
}

#[cfg(target_os = "windows")]
pub(super) fn cursor_outer_origin(window: &Window) -> Option<PhysicalPosition<i32>> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let mut rect = RECT::default();
    // SAFETY: `window` keeps our HWND alive and the output buffer is valid.
    unsafe { GetWindowRect(overlay_hwnd(window)?, &mut rect) }.ok()?;
    Some(PhysicalPosition::new(rect.left, rect.top))
}

pub(super) fn dock_cursor_matches_projection(
    column: &tze_hud_scene::dock::DockPassiveColumn,
    primary: &MonitorSpec,
    target: &MonitorSpec,
) -> bool {
    target.dock_bounds_observed
        && target.name == column.target
        && target.scene_rect(primary) == column.display
}

impl super::WinitApp {
    /// Scene coordinates of a cursor position reported by a window
    /// (`secondary` = `None` for the primary).
    pub(super) fn cursor_to_scene(
        &self,
        secondary: Option<usize>,
        position: (f64, f64),
    ) -> (f32, f32) {
        window_to_scene(
            position,
            secondary.map(|i| &self.state.secondaries[i].spec),
            self.state.primary_monitor.as_ref(),
        )
    }

    /// Verify the dock's accepted Scene mapping against our live drawable
    /// windows. A planned monitor move may precede the actual window refit.
    pub(super) fn dock_cursor_mapping_current(
        &self,
        column: &tze_hud_scene::dock::DockPassiveColumn,
        source: Option<WindowId>,
        observed_origin: Option<PhysicalPosition<i32>>,
    ) -> bool {
        if self.state.displays_dirty.load(Ordering::Acquire) {
            return false;
        }
        let Some((primary_window, primary)) = self
            .state
            .window
            .as_ref()
            .zip(self.state.primary_monitor.as_ref())
        else {
            return false;
        };
        let fitted = self.state.effective_mode == crate::window::WindowMode::Overlay
            && self.state.config.overlay_auto_size;
        let client_matches = |client: &DockCursorClient, spec: &MonitorSpec| {
            (client.size.width, client.size.height) == (spec.width, spec.height)
                && (!fitted || client.origin == Some(PhysicalPosition::new(spec.x, spec.y)))
        };
        if !dock_cursor_client(primary_window).is_some_and(|client| {
            client_matches(&client, primary)
                && observed_origin.is_none_or(|origin| client.origin == Some(origin))
        }) {
            return false;
        }
        let matches_column =
            |spec: &MonitorSpec| dock_cursor_matches_projection(column, primary, spec);
        let usable = |display: &SecondaryDisplay| {
            dock_cursor_client(&display.window)
                .is_some_and(|client| client_matches(&client, &display.spec))
        };
        let target_live = matches_column(primary)
            || self
                .state
                .secondaries
                .iter()
                .any(|display| matches_column(&display.spec) && usable(display));
        let source_live = source.is_none_or(|id| {
            primary_window.id() == id
                || self
                    .state
                    .secondaries
                    .iter()
                    .any(|display| display.window.id() == id && usable(display))
        });
        target_live && source_live
    }

    fn dock_drawable(
        &self,
        column: &tze_hud_scene::dock::DockPassiveColumn,
    ) -> Option<(&MonitorSpec, &Window, &WindowSurface)> {
        let primary = self.state.primary_monitor.as_ref()?;
        if dock_cursor_matches_projection(column, primary, primary) {
            return Some((
                primary,
                self.state.window.as_deref()?,
                self.state.window_surface.as_deref()?,
            ));
        }
        self.state.secondaries.iter().find_map(|display| {
            dock_cursor_matches_projection(column, primary, &display.spec).then_some((
                &display.spec,
                display.window.as_ref(),
                display.surface.as_ref(),
            ))
        })
    }

    pub(super) fn dock_cursor_source_matches(
        &self,
        column: &tze_hud_scene::dock::DockPassiveColumn,
        source: WindowId,
    ) -> bool {
        self.dock_drawable(column)
            .is_some_and(|(_, window, _)| window.id() == source)
    }

    pub(super) fn presented_dock_hover(
        &self,
        column: &tze_hud_scene::dock::DockPassiveColumn,
    ) -> Option<Arc<tze_hud_compositor::renderer::PresentedDockHover>> {
        self.dock_drawable(column)?.2.presented_dock_hover()
    }

    /// The primary overlay's taskbar-excluding work area, relative to its
    /// client origin, for fitting fresh portals. Only Windows reports one.
    pub(super) fn primary_client_work_area(&self) -> Option<Rect> {
        #[cfg(target_os = "windows")]
        {
            let window = self.state.window.as_deref()?;
            let (_, monitor, work) =
                crate::question_placement::Win32Probe::drawable_work_area(overlay_hwnd(window)?)?;
            let client = dock_cursor_client(window)?;
            let origin = client.origin?;
            let bounds = Rect::new(
                origin.x as f32,
                origin.y as f32,
                client.size.width as f32,
                client.size.height as f32,
            );
            if !work.is_within(&monitor) {
                return None;
            }
            let x = work.x.max(bounds.x);
            let y = work.y.max(bounds.y);
            let w = (work.x + work.width).min(bounds.x + bounds.width) - x;
            let h = (work.y + work.height).min(bounds.y + bounds.height) - y;
            (w > 0.0 && h > 0.0).then(|| Rect::new(x - bounds.x, y - bounds.y, w, h))
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }

    pub(super) fn dock_tooltip_work_area(
        &self,
        column: &tze_hud_scene::dock::DockPassiveColumn,
    ) -> Option<Rect> {
        if !self.dock_cursor_mapping_current(column, None, None) {
            return None;
        }
        #[cfg(target_os = "windows")]
        {
            let (spec, window, _) = self.dock_drawable(column)?;
            let (name, monitor, work) =
                crate::question_placement::Win32Probe::drawable_work_area(overlay_hwnd(window)?)?;
            let client = dock_cursor_client(window)?;
            let origin = client.origin?;
            let bounds = Rect::new(
                origin.x as f32,
                origin.y as f32,
                client.size.width as f32,
                client.size.height as f32,
            );
            let fitted = self.state.effective_mode == crate::window::WindowMode::Overlay
                && self.state.config.overlay_auto_size;
            if tze_hud_compositor::normalize_display_name(&name) != spec.name
                || !work.is_within(&monitor)
                || !bounds.is_within(&monitor)
                || (fitted && bounds != monitor)
            {
                return None;
            }
            let x = work.x.max(bounds.x);
            let y = work.y.max(bounds.y);
            let w = (work.x + work.width).min(bounds.x + bounds.width) - x;
            let h = (work.y + work.height).min(bounds.y + bounds.height) - y;
            (w > 0.0 && h > 0.0).then(|| {
                Rect::new(
                    column.display.x + (x - bounds.x),
                    column.display.y + (y - bounds.y),
                    w,
                    h,
                )
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            // Within the verified client viewport. There is no platform work
            // area probe on this path and no desktop/taskbar guarantee.
            self.dock_drawable(column).map(|_| column.display)
        }
    }

    /// Reconcile the overlay windows with the connected monitors: move the
    /// primary window if the primary monitor changed, open a window for each
    /// new monitor, close the ones whose monitor is gone, then publish the
    /// layout to the compositor thread and `/admin/status`.
    ///
    /// Only overlay auto-size runs one window per monitor; fullscreen and an
    /// explicit `--width/--height` keep the single primary window.
    /// Apply a changed "Hide from screen capture" switch or remote-session
    /// state to every overlay window (display 0 is the primary).
    pub(super) fn sync_capture_exclusion(&mut self) {
        let capture = Arc::clone(&self.state.live.capture);
        if !capture.take_change(&mut self.state.capture_seen) {
            return;
        }
        let windows = self
            .state
            .window
            .iter()
            .cloned()
            .chain(self.state.secondaries.iter().map(|s| Arc::clone(&s.window)))
            .enumerate();
        capture.apply_all(windows, set_capture_affinity);
    }

    pub(super) fn sync_displays(&mut self, event_loop: &ActiveEventLoop) {
        let Some(primary_window) = self.state.window.clone() else {
            return;
        };
        let multi = self.state.effective_mode == crate::window::WindowMode::Overlay
            && self.state.config.overlay_auto_size;
        let size = primary_window.inner_size();
        let current_monitor = primary_window.current_monitor();
        let name = current_monitor
            .as_ref()
            .and_then(|m| m.name())
            .map(|n| tze_hud_compositor::normalize_display_name(&n))
            .unwrap_or_else(|| "PRIMARY".into());
        let fallback = MonitorSpec {
            name,
            x: 0,
            y: 0,
            width: size.width.max(1),
            height: size.height.max(1),
            scale: primary_window.scale_factor(),
            dock_bounds_observed: !multi
                && size.width > 0
                && size.height > 0
                && current_monitor.is_some_and(|monitor| {
                    let full = monitor.size();
                    full.width > 0 && full.height > 0
                }),
        };
        let MonitorPlan {
            primary,
            desired,
            connected: all_specs,
        } = plan_monitor_windows(enumerate_monitors(event_loop), fallback, multi);

        #[cfg(target_os = "windows")]
        if self.state.effective_mode == crate::window::WindowMode::Overlay {
            for window in std::iter::once(&primary_window)
                .chain(self.state.secondaries.iter().map(|s| &s.window))
            {
                if let Some(state) = overlay_hwnd(window)
                    .map(native_overlay_window_state)
                    .filter(|s| s.needs_reassert())
                {
                    tracing::warn!(window = ?window.id(), ?state, "overlay native visibility drift");
                    reassert_overlay_window(window, None);
                }
            }
        }

        // Key every connected monitor before overlay filtering, so ambiguity
        // and matching see all the hardware. One identity query per sync.
        let identities = super::monitor_identity::monitor_identities();
        let names: Vec<&str> = all_specs.iter().map(|m| m.name.as_str()).collect();
        let keyed = key_monitors(&names, &identities);
        let keys_changed = self.adopt_display_keys(keyed, &identities);

        let first_sync = self
            .state
            .display_targets
            .lock()
            .map_or(true, |t| t.generation == 0);
        let previous = self.state.primary_monitor.replace(primary.clone());
        let primary_moved = multi && previous.as_ref().is_some_and(|p| !p.same_place(&primary));
        // A DPI change is a change in any mode: sizes follow the scale.
        let primary_rescaled = previous.as_ref().map(|p| p.scale) != Some(primary.scale);
        let dock_bounds_changed = self.state.appearance.as_ref().is_some_and(|a| a.has_dock())
            && previous.as_ref().is_none_or(|p| {
                p.dock_bounds_observed != primary.dock_bounds_observed
                    || (primary.dock_bounds_observed && !p.same_place(&primary))
            });
        let primary_changed = primary_moved
            || (multi && previous.is_none())
            || primary_rescaled
            || dock_bounds_changed;
        if !first_sync {
            if primary_moved {
                tracing::info!(primary = %primary.name, "primary monitor changed; moving the primary overlay");
            } else if primary_rescaled {
                tracing::info!(primary = %primary.name, scale = primary.scale, "primary monitor scale changed");
            }
        }
        // Windows whose surface the compositor lost for good: close them and
        // let the diff below recreate them, a bounded number of times. A
        // window that presented since forgets its count first, so only
        // consecutive failures disable a monitor.
        let (lost, healthy) = {
            let mut targets = self
                .state
                .display_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut targets.lost),
                std::mem::take(&mut targets.healthy),
            )
        };
        for name in &healthy {
            self.state.secondary_recreates.remove(name);
        }
        // A monitor that is gone starts over if it comes back.
        self.state
            .secondary_recreates
            .retain(|name, _| desired.iter().any(|m| &m.name == name));
        let mut lost_any = false;
        for name in lost {
            let Some(i) = self
                .state
                .secondaries
                .iter()
                .position(|s| s.spec.name == name)
            else {
                // Already closed (unplugged, or reported twice).
                continue;
            };
            super::native::remove_chrome_observer(&self.state.secondaries[i].window);
            self.state.secondaries.remove(i);
            self.state.live.capture.windows_removed();
            lost_any = true;
            let attempts = self
                .state
                .secondary_recreates
                .entry(name.clone())
                .or_default();
            *attempts += 1;
            if *attempts > MAX_SECONDARY_RECREATES {
                tracing::error!(overlay = %name, attempts = *attempts - 1, "secondary overlay surface keeps failing; leaving that monitor without an overlay");
            } else {
                tracing::warn!(overlay = %name, attempt = *attempts, "secondary overlay surface lost; recreating its window");
            }
        }
        let desired: Vec<MonitorSpec> = desired
            .into_iter()
            .filter(|m| !self.overlay_disabled(&m.name))
            .collect();
        // A secondary whose scale alone changed keeps its window (winit
        // follows the DPI); only its sizes are re-derived.
        let mut rescaled = false;
        for shown in &mut self.state.secondaries {
            if let Some(now) = desired
                .iter()
                .find(|d| d.same_place(&shown.spec) && d.scale != shown.spec.scale)
            {
                tracing::info!(display = %now.name, scale = now.scale, "secondary monitor scale changed");
                shown.spec.scale = now.scale;
                rescaled = true;
            }
        }
        // A moved primary origin shifts every secondary's scene origin.
        let origin_moved = previous.is_some_and(|p| (p.x, p.y) != (primary.x, primary.y));
        let current: Vec<MonitorSpec> = self
            .state
            .secondaries
            .iter()
            .map(|s| s.spec.clone())
            .collect();
        let (remove, add) = if origin_moved {
            ((0..current.len()).rev().collect(), desired.clone())
        } else {
            plan_secondary_changes(&current, &desired)
        };
        if remove.is_empty()
            && add.is_empty()
            && !primary_changed
            && !first_sync
            && !lost_any
            && !rescaled
            && !keys_changed
        {
            if multi {
                self.refit_overlay_windows(&primary_window, &primary);
            }
            return;
        }
        if primary_changed || lost_any || rescaled || !remove.is_empty() || !add.is_empty() {
            self.invalidate_dock_cursor();
        }
        for i in remove {
            super::native::remove_chrome_observer(&self.state.secondaries[i].window);
            let gone = self.state.secondaries.remove(i);
            tracing::info!(display = %gone.spec.name, "closing secondary overlay");
            self.state.live.capture.windows_removed();
        }
        for spec in add {
            match self.create_secondary(event_loop, spec.clone()) {
                Ok(display) => {
                    tracing::info!(
                        display = %spec.name,
                        x = spec.x,
                        y = spec.y,
                        width = spec.width,
                        height = spec.height,
                        "opened secondary overlay"
                    );
                    self.state.secondaries.push(display);
                }
                Err(error) => {
                    tracing::warn!(display = %spec.name, %error, "could not open a secondary overlay");
                }
            }
        }
        // Resizes delivered while a window was being created were not routed
        // to its surface; catch the surface up to the window.
        for display in &self.state.secondaries {
            let size = display.window.inner_size();
            let current = tze_hud_compositor::CompositorSurface::size(display.surface.as_ref());
            if (size.width, size.height) != current {
                display.surface.request_resize(size.width, size.height);
            }
        }
        for (i, (spec, m)) in all_specs.iter().zip(&self.state.display_keys).enumerate() {
            tracing::info!("{}", display_log_line(&m.key.key, spec, i == 0));
        }
        self.publish_displays(&primary);
        if multi {
            self.refit_overlay_windows(&primary_window, &primary);
        }
    }

    /// Record a new key snapshot and resolve `[displays]` against it. Warns,
    /// once per change, about monitors keyed by OS name and configured keys
    /// that match no connected monitor (their zones stay on the primary).
    pub(super) fn adopt_display_keys(
        &mut self,
        keyed: Vec<KeyedMonitor>,
        identities: &[MonitorIdentity],
    ) -> bool {
        if keyed == self.state.display_keys {
            return false;
        }
        for id in identities {
            tracing::debug!(
                gdi = %id.gdi_name,
                manufacturer = %id.manufacturer,
                product = format_args!("{:#06x}", id.product),
                serial = %id.serial,
                friendly = %id.friendly_name,
                target_id = id.connector.target_id,
                output_technology = id.connector.output_technology,
                path_instance = %id.connector.path_instance,
                device_instance_id = ?id.connector.device_instance_id,
                "monitor EDID identity"
            );
        }
        for m in keyed.iter().filter(|m| !m.key.stable) {
            tracing::warn!(
                display = %m.name,
                key = %m.key.key,
                "no stable EDID identity for this display; its key is the OS name, which can change on replug"
            );
        }
        let resolved = resolve_zone_displays(&self.state.zone_displays, &keyed);
        let connected: Vec<&str> = keyed.iter().map(|m| m.key.key.as_str()).collect();
        for (configured, zones) in unmatched_display_keys(&self.state.zone_displays, &resolved) {
            if is_legacy_display_key(&configured) {
                let identity = legacy_identity(&configured, &keyed);
                // Debug formatting escapes control characters; bound every
                // user/driver-controlled field emitted by the migration hint.
                let configured = configured.chars().take(128).collect::<String>();
                let zones: Vec<_> = zones
                    .iter()
                    .take(8)
                    .map(|zone| zone.chars().take(64).collect::<String>())
                    .collect();
                match identity {
                    LegacyIdentity::Replacement(key) => tracing::warn!(
                        configured = ?configured,
                        ?zones,
                        replacement = ?key,
                        "legacy display key: currently connected; rename the section to the replacement key; its zones render on the primary"
                    ),
                    LegacyIdentity::NotConnected => tracing::warn!(
                        configured = ?configured,
                        ?zones,
                        "legacy display key: not connected; its zones render on the primary"
                    ),
                    LegacyIdentity::Unavailable => tracing::warn!(
                        configured = ?configured,
                        ?zones,
                        "legacy display key: identity unavailable; its zones render on the primary"
                    ),
                }
                continue;
            }
            tracing::warn!(
                configured = %configured,
                ?zones,
                ?connected,
                "[displays] key matches no connected display; its zones render on the primary"
            );
        }
        self.state.zone_targets = resolved;
        self.state.display_keys = keyed;
        true
    }

    /// Consume a minimized resize before it can shrink the scene or surface.
    /// Ordinary restored resize events still use the existing resize handler.
    #[cfg(target_os = "windows")]
    pub(super) fn restore_minimized_overlay(
        &self,
        window_id: WindowId,
        secondary: Option<usize>,
        reported_size: winit::dpi::PhysicalSize<u32>,
    ) -> bool {
        if self.state.effective_mode != crate::window::WindowMode::Overlay
            || !self.state.config.overlay_auto_size
        {
            return false;
        }
        let (window, spec) = match secondary {
            Some(i) => {
                let display = &self.state.secondaries[i];
                (&display.window, &display.spec)
            }
            None => {
                let (Some(window), Some(spec)) = (&self.state.window, &self.state.primary_monitor)
                else {
                    return false;
                };
                if window.id() != window_id {
                    return false;
                }
                (window, spec)
            }
        };
        let size = window.inner_size();
        let position = window.outer_position().ok().map(|p| (p.x, p.y));
        let minimized =
            windows_overlay_minimized(window.is_minimized().unwrap_or(false), position, spec);
        match overlay_recovery(minimized, position, (size.width, size.height), spec) {
            OverlayRecovery::Restore => {
                reassert_overlay_window(window, Some(spec));
                self.state.displays_dirty.store(true, Ordering::Release);
                true
            }
            // Restoring can leave older WM_SIZE events queued. The actual
            // native rect already matches; do not apply a stale minimized
            // size to SceneGraph/config or request a surface resize for it.
            OverlayRecovery::Matched => reported_size != size,
            OverlayRecovery::Refit(..) => false,
        }
    }

    /// Pin every overlay window to its monitor's bounds. A topology or DPI
    /// change lets Windows move and resize them (seen: 237x39, and 3862x2182
    /// on a 3840x2160 monitor); nothing else would put them back.
    fn refit_overlay_windows(&mut self, primary_window: &Arc<Window>, primary: &MonitorSpec) {
        let now = Instant::now();
        let windows = std::iter::once((primary_window, primary))
            .chain(self.state.secondaries.iter().map(|s| (&s.window, &s.spec)));
        for (window, spec) in windows {
            let size = window.inner_size();
            let position = window.outer_position().ok().map(|p| (p.x, p.y));
            #[cfg(target_os = "windows")]
            let minimized =
                windows_overlay_minimized(window.is_minimized().unwrap_or(false), position, spec);
            #[cfg(not(target_os = "windows"))]
            let minimized = false;
            let recovery = overlay_recovery(minimized, position, (size.width, size.height), spec);
            if recovery == OverlayRecovery::Matched {
                continue;
            }
            let budget = self
                .state
                .overlay_refits
                .entry(spec.name.clone())
                .or_default();
            let Some(recovery) = budget.plan(recovery, now) else {
                tracing::warn!(
                    overlay = %spec.name,
                    width = size.width,
                    height = size.height,
                    "overlay window keeps being resized off its monitor; not re-fitting for now"
                );
                continue;
            };
            let OverlayRecovery::Refit((x, y), (width, height)) = recovery else {
                #[cfg(target_os = "windows")]
                reassert_overlay_window(window, Some(spec));
                continue;
            };
            tracing::info!(
                overlay = %spec.name,
                from_x = position.map(|p| p.0),
                from_y = position.map(|p| p.1),
                from_width = size.width,
                from_height = size.height,
                x,
                y,
                width,
                height,
                "re-fitting overlay window to its monitor"
            );
            // A maximized window ignores position and size requests.
            if window.is_maximized() {
                window.set_maximized(false);
            }
            window.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
            let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(width, height));
        }
    }

    /// The overlay on `name` was recreated too often and is no longer tried.
    fn overlay_disabled(&self, name: &str) -> bool {
        self.state
            .secondary_recreates
            .get(name)
            .is_some_and(|n| *n > MAX_SECONDARY_RECREATES)
    }

    fn create_secondary(
        &self,
        event_loop: &ActiveEventLoop,
        spec: MonitorSpec,
    ) -> Result<SecondaryDisplay, String> {
        let factory = self
            .state
            .surface_factory
            .as_ref()
            .ok_or("no surface factory (compositor not windowed)")?;
        let attrs = overlay_window_attributes(self.state.config.window.title.clone(), &spec);
        let window = Arc::new(event_loop.create_window(attrs).map_err(|e| e.to_string())?);
        // Hot-plug or recreate while "Hide from screen capture" is on: the
        // new window is excluded before its first present.
        self.state.live.capture.apply_new(
            self.state.secondaries.len() + 1,
            &window,
            set_capture_affinity,
        );
        let chrome_observer = super::native::ChromeWindowObserver::install(
            &window,
            self.state.wake.main_work_notifier(),
            true,
        );
        if let Err(error) = window.set_cursor_hittest(false) {
            tracing::warn!(%error, "secondary overlay: set_cursor_hittest(false) failed");
        }
        let size = window.inner_size();
        let (width, height) = if size.width > 0 && size.height > 0 {
            (size.width, size.height)
        } else {
            (spec.width, spec.height)
        };
        let surface = factory.create(Arc::clone(&window), width, height)?;
        if !chrome_observer.activation_ready() {
            return Err("secondary overlay: native overlay styles unavailable".into());
        }
        window.set_visible(true);
        chrome_observer.publish();
        Ok(SecondaryDisplay {
            spec,
            window,
            surface: Arc::new(surface),
            capturing: false,
        })
    }

    fn publish_display_report(&self, primary: &MonitorSpec, secondaries: &[MonitorSpec]) {
        let Some(appearance) = &self.state.appearance else {
            return;
        };
        let scales = display_scales(primary, secondaries, &self.state.zone_targets);
        let dock = if appearance.has_dock() {
            let target = self
                .state
                .zone_targets
                .get(tze_hud_scene::types::ZoneRegistry::DOCK_PLACEMENT);
            let selected = secondaries
                .iter()
                .find(|m| m.dock_bounds_observed && target == Some(&m.name))
                .unwrap_or(primary);
            selected
                .dock_bounds_observed
                .then(|| crate::scene_startup::DockDisplay {
                    target: selected.name.clone(),
                    rect: selected.scene_rect(primary),
                    scale: selected.scale,
                })
        } else {
            None
        };
        appearance.queue_display_report(crate::appearance::DisplayReport { scales, dock });
        if let Some(rt) = &self.state.network_rt {
            let appearance = Arc::clone(appearance);
            rt.rt.spawn(async move {
                appearance.apply_display_report().await;
            });
        }
    }

    /// Apply the panel's latest assignment edit on the main thread. The
    /// existing geometry/key snapshot is enough; no hardware query is needed.
    pub(super) fn sync_zone_assignments(&mut self) {
        let Some(primary) = self.state.primary_monitor.clone() else {
            return;
        };
        let specs: Vec<_> = self
            .state
            .secondaries
            .iter()
            .map(|s| s.spec.clone())
            .collect();
        self.sync_zone_assignments_for(&primary, &specs);
    }

    pub(super) fn sync_zone_assignments_for(
        &mut self,
        primary: &MonitorSpec,
        specs: &[MonitorSpec],
    ) {
        let Some(configured) = self
            .state
            .control_panel
            .as_ref()
            .and_then(|panel| panel.displays.as_ref())
            .and_then(|displays| displays.take_pending())
        else {
            return;
        };
        self.state.zone_displays = configured;
        self.state.zone_targets =
            resolve_zone_displays(&self.state.zone_displays, &self.state.display_keys);
        self.publish_displays_for(primary, specs);
    }

    pub(super) fn publish_displays(&mut self, primary: &MonitorSpec) {
        let specs: Vec<MonitorSpec> = self
            .state
            .secondaries
            .iter()
            .map(|s| s.spec.clone())
            .collect();
        self.publish_displays_for(primary, &specs);
    }

    /// Shared by real window publication and the GPU-free event-loop harness;
    /// `specs` is the already accepted overlay plan, never fresh OS discovery.
    pub(super) fn publish_displays_for(&mut self, primary: &MonitorSpec, specs: &[MonitorSpec]) {
        let keys: HashMap<String, String> = self
            .state
            .display_keys
            .iter()
            .map(|m| (m.key.key.clone(), m.name.clone()))
            .collect();
        let layout =
            display_layout(primary, specs, &self.state.zone_targets).with_display_keys(keys);
        *self
            .state
            .placement_layout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = layout.clone();
        let zones_on = |name: &str| -> Vec<String> {
            let mut zones: Vec<String> = self
                .state
                .zone_targets
                .iter()
                .filter(|(_, d)| d.as_str() == name)
                .map(|(z, _)| z.clone())
                .collect();
            zones.sort();
            zones
        };
        let key_of = |name: &str| self.display_key_for_name(name);
        let mut status = vec![crate::operator::status::DisplayStatus {
            key: key_of(&primary.name),
            name: primary.name.clone(),
            x: 0,
            y: 0,
            width: primary.width,
            height: primary.height,
            primary: true,
            zones: zones_on(&primary.name),
            window_state: None,
        }];
        status.extend(specs.iter().map(|m| {
            let (x, y) = m.scene_origin(primary);
            crate::operator::status::DisplayStatus {
                key: key_of(&m.name),
                name: m.name.clone(),
                x,
                y,
                width: m.width,
                height: m.height,
                primary: false,
                zones: zones_on(&m.name),
                window_state: None,
            }
        }));
        let mut connected: Vec<&str> = vec![primary.name.as_str()];
        connected.extend(specs.iter().map(|m| m.name.as_str()));
        let failed: Vec<&str> = self
            .state
            .secondary_recreates
            .keys()
            .map(String::as_str)
            .filter(|name| self.overlay_disabled(name))
            .collect();
        let unplaced = unplaced_zones(
            &self.state.zone_displays,
            &self.state.zone_targets,
            &connected,
            &failed,
        );
        // Unmatched keys were warned about when the key snapshot changed.
        for u in unplaced
            .iter()
            .filter(|u| u.reason == UnplacedReason::OverlayFailed)
        {
            tracing::warn!(
                zone = %u.zone,
                configured = %u.display,
                "zone placed on a display whose overlay kept failing; it renders on the primary"
            );
        }
        #[cfg(target_os = "windows")]
        {
            // Weak references do not keep removed windows alive. Each request
            // reports the observed state before scheduling a main-thread repair.
            let windows: Vec<_> = self
                .state
                .window
                .iter()
                .map(|window| (primary.name.clone(), window))
                .chain(
                    self.state
                        .secondaries
                        .iter()
                        .map(|display| (display.spec.name.clone(), &display.window)),
                )
                .filter_map(|(name, window)| {
                    Some((
                        name,
                        Arc::downgrade(window),
                        overlay_hwnd(window)?.0 as usize,
                    ))
                })
                .collect();
            let dirty = Arc::clone(&self.state.displays_dirty);
            let wake = self.state.wake.clone();
            let overlay = self.state.effective_mode == crate::window::WindowMode::Overlay;
            crate::operator::status::set_window_state_probe(Arc::new(move || {
                let states: std::collections::HashMap<_, _> = windows
                    .iter()
                    .filter_map(|(name, window, handle)| {
                        let _window = window.upgrade()?;
                        let hwnd =
                            windows::Win32::Foundation::HWND(*handle as *mut std::ffi::c_void);
                        Some((name.clone(), native_overlay_window_state(hwnd)))
                    })
                    .collect();
                if overlay && states.values().any(|state| state.needs_reassert()) {
                    dirty.store(true, Ordering::Release);
                    wake.notify_main(crate::idle_efficiency::RuntimeWakeupSource::Resize);
                }
                states
            }));
        }
        if let Some(displays) = self
            .state
            .control_panel
            .as_ref()
            .and_then(|panel| panel.displays.as_ref())
        {
            // Validate aliases against all connected hardware before limiting
            // choices to usable overlays. A missing sibling overlay must not
            // make an ambiguous model+serial alias look unique in the panel.
            let connected: Vec<_> = self
                .state
                .display_keys
                .iter()
                .map(|monitor| (monitor.key.key.as_str(), monitor.key.base.as_deref()))
                .collect();
            displays.publish_monitors(
                status
                    .iter()
                    .filter_map(|display| {
                        if tze_hud_config::displays::is_legacy_display_key(&display.key)
                            || display.key.trim().is_empty()
                        {
                            return None;
                        }
                        Some(crate::shell::control_panel::MonitorChoice {
                            key: display.key.clone(),
                            base: self
                                .state
                                .display_keys
                                .iter()
                                .find(|monitor| monitor.name == display.name)
                                .and_then(|monitor| monitor.key.base.as_deref())
                                .filter(|base| {
                                    tze_hud_config::displays::match_display_key(base, &connected)
                                        .is_some_and(|index| {
                                            self.state.display_keys[index].name == display.name
                                        })
                                })
                                .map(str::to_owned),
                            primary: display.primary,
                        })
                    })
                    .collect(),
            );
        }
        crate::operator::status::set_displays(status, unplaced);
        {
            let mut targets = self
                .state
                .display_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            targets.generation += 1;
            targets.layout = layout;
            targets.secondaries = self
                .state
                .secondaries
                .iter()
                .map(|s| {
                    (
                        s.spec.name.clone(),
                        Arc::clone(&s.surface),
                        s.spec.scene_origin(primary),
                    )
                })
                .collect();
        }
        self.publish_display_report(primary, specs);
        self.sync_panel_focus();
        self.state
            .wake
            .notify_compositor(crate::idle_efficiency::RuntimeWakeupSource::Resize);
    }

    /// Stable `displays[].key` for an OS display name (falls back to `name`).
    pub(super) fn display_key_for_name(&self, name: &str) -> String {
        self.state
            .display_keys
            .iter()
            .find(|m| m.name == name)
            .map_or_else(|| name.to_string(), |m| m.key.key.clone())
    }

    /// Stable `displays[].key` of the primary monitor, if known.
    pub(super) fn primary_display_key(&self) -> Option<String> {
        self.state
            .primary_monitor
            .as_ref()
            .map(|p| self.display_key_for_name(&p.name))
    }

    /// Present every secondary's pending frame (main thread).
    pub(super) fn present_secondaries(&self) -> SecondaryPresentation {
        use tze_hud_compositor::surface::PendingPresent;
        let mut presented = Vec::new();
        let mut deferred = Vec::new();
        let mut cards = Vec::new();
        for display in &self.state.secondaries {
            let (status, ids) = display.surface.present_pending_texture_with_cards();
            match status {
                PendingPresent::Presented => {
                    presented.push(self.display_key_for_name(&display.spec.name));
                    cards.extend(ids);
                }
                PendingPresent::Empty => {}
                PendingPresent::DeferredEncoding => {
                    deferred.push(display.surface.present_availability())
                }
            }
        }
        (presented, deferred, cards)
    }

    /// Apply the overlay capture decision per window (see [`capture_window`]).
    pub(super) fn apply_overlay_hittest(&mut self, capture: bool) {
        let window_of = |id: WindowId| {
            if self.state.window.as_ref().is_some_and(|w| w.id() == id) {
                Some(OverlayWindow::Primary)
            } else {
                secondary_index(&self.state.secondaries, id).map(OverlayWindow::Secondary)
            }
        };
        let pressed = if self.is_safe_mode_active() {
            if self.state.system_card_input.press.is_some() {
                Some(OverlayWindow::Primary)
            } else if self.state.panel_input.pressed.is_some() {
                self.panel_target().map(|(_, secondary, _)| {
                    secondary.map_or(OverlayWindow::Primary, OverlayWindow::Secondary)
                })
            } else {
                None
            }
        } else {
            self.state
                .left_button_down
                .then_some(self.state.press_window)
                .flatten()
                .and_then(window_of)
        };
        let target = match self.state.primary_monitor.as_ref() {
            Some(primary) => {
                let specs: Vec<MonitorSpec> = self
                    .state
                    .secondaries
                    .iter()
                    .map(|s| s.spec.clone())
                    .collect();
                capture_window(
                    capture,
                    pressed,
                    (self.state.cursor_x, self.state.cursor_y),
                    primary,
                    &specs,
                )
            }
            // No monitor model (window not created yet): primary only.
            None => capture.then_some(OverlayWindow::Primary),
        };
        if let Some(window) = &self.state.window {
            let primary_capture = target == Some(OverlayWindow::Primary);
            if let Err(e) = window.set_cursor_hittest(primary_capture) {
                tracing::trace!(error = %e, capture = primary_capture, "overlay: set_cursor_hittest failed");
            }
        }
        for (i, overlay) in self.state.secondaries.iter_mut().enumerate() {
            let want = target == Some(OverlayWindow::Secondary(i));
            if want != overlay.capturing {
                overlay.capturing = want;
                tracing::debug!(
                    name = overlay.spec.name.as_str(),
                    capture = want,
                    "overlay: secondary capture changed"
                );
                if let Err(e) = overlay.window.set_cursor_hittest(want) {
                    tracing::trace!(error = %e, capture = want, "overlay: set_cursor_hittest failed");
                }
            }
        }
    }
}

/// Flag set when the monitor layout may have changed.
pub(super) type DisplaysDirty = Arc<AtomicBool>;

pub(super) fn take_dirty(flag: &DisplaysDirty) -> bool {
    flag.swap(false, Ordering::AcqRel)
}

#[cfg(any(target_os = "windows", test))]
use super::shell_presence::DisplayState;

#[cfg(any(target_os = "windows", test))]
const WM_POWERBROADCAST_MSG: u32 = 0x0218;
#[cfg(any(target_os = "windows", test))]
const PBT_APMSUSPEND_CODE: u32 = 0x0004;
#[cfg(any(target_os = "windows", test))]
const PBT_APMRESUMECRITICAL_CODE: u32 = 0x0006;
#[cfg(any(target_os = "windows", test))]
const PBT_APMRESUMESUSPEND_CODE: u32 = 0x0007;
#[cfg(any(target_os = "windows", test))]
const PBT_APMRESUMEAUTOMATIC_CODE: u32 = 0x0012;
#[cfg(any(target_os = "windows", test))]
const PBT_POWERSETTINGCHANGE_CODE: u32 = 0x8013;
#[cfg(any(target_os = "windows", test))]
const CONSOLE_DISPLAY_STATE_GUID: (u32, u16, u16, [u8; 8]) = (
    0x6FE6_9556,
    0x704A,
    0x47A0,
    [0x8F, 0x24, 0xC2, 0x8D, 0x93, 0x6F, 0xDA, 0x47],
);

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PowerEvent {
    Suspend,
    Resume,
    ConsoleDisplay(DisplayState),
}

/// Pure parse of a `WM_POWERBROADCAST` arm over `(msg, wparam, setting_guid, payload)`.
#[cfg(any(target_os = "windows", test))]
pub(super) fn parse_power_broadcast(
    msg: u32,
    wparam: u32,
    setting_guid: Option<(u32, u16, u16, [u8; 8])>,
    payload: &[u8],
) -> Option<PowerEvent> {
    if msg != WM_POWERBROADCAST_MSG {
        return None;
    }
    match wparam {
        PBT_APMSUSPEND_CODE => Some(PowerEvent::Suspend),
        PBT_APMRESUMEAUTOMATIC_CODE | PBT_APMRESUMESUSPEND_CODE | PBT_APMRESUMECRITICAL_CODE => {
            Some(PowerEvent::Resume)
        }
        PBT_POWERSETTINGCHANGE_CODE
            if setting_guid == Some(CONSOLE_DISPLAY_STATE_GUID) && payload.len() == 4 =>
        {
            match u32::from_le_bytes(payload.try_into().ok()?) {
                0 => Some(PowerEvent::ConsoleDisplay(DisplayState::Off)),
                1 => Some(PowerEvent::ConsoleDisplay(DisplayState::On)),
                2 => Some(PowerEvent::ConsoleDisplay(DisplayState::Dimmed)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Only resume and display-on trigger the display-reconciliation dirty/wake path.
#[cfg(any(target_os = "windows", test))]
fn power_event_wakes_displays(event: PowerEvent) -> bool {
    matches!(
        event,
        PowerEvent::Resume | PowerEvent::ConsoleDisplay(DisplayState::On)
    )
}

/// Watch for display changes, system resume and console display power-on on a
/// hidden top-level window owned by a dedicated thread, blocked in
/// `GetMessageW` (zero idle cost). Each change sets `dirty` and calls `wake`.
///
/// Starts once per process, even across window-mode changes. Clean shutdown
/// destroys the shared shell window and releases every native registration.
#[cfg(target_os = "windows")]
pub(super) fn spawn_display_change_watcher(
    dirty: DisplaysDirty,
    wake: impl Fn() + Send + 'static,
    wake_compositor: impl Fn() + Send + 'static,
) {
    use super::shell_presence::native::{self, Host};
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    use windows::Win32::System::Power::{
        POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
        UnregisterPowerSettingNotification,
    };
    use windows::Win32::System::RemoteDesktop::{
        NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
    };
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DispatchMessageW,
        GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, MSG, PBT_APMRESUMEAUTOMATIC,
        PBT_APMRESUMECRITICAL, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE,
        PostQuitMessage, RegisterClassW, SetWindowLongPtrW, WINDOW_EX_STYLE, WM_DESTROY,
        WM_DISPLAYCHANGE, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_OVERLAPPED,
        WTS_SESSION_UNLOCK,
    };
    use windows::core::w;

    const _: () = {
        assert!(WM_POWERBROADCAST == WM_POWERBROADCAST_MSG);
        assert!(PBT_APMSUSPEND == PBT_APMSUSPEND_CODE);
        assert!(PBT_APMRESUMECRITICAL == PBT_APMRESUMECRITICAL_CODE);
        assert!(PBT_APMRESUMESUSPEND == PBT_APMRESUMESUSPEND_CODE);
        assert!(PBT_APMRESUMEAUTOMATIC == PBT_APMRESUMEAUTOMATIC_CODE);
        assert!(PBT_POWERSETTINGCHANGE == PBT_POWERSETTINGCHANGE_CODE);
        assert!(GUID_CONSOLE_DISPLAY_STATE.data1 == CONSOLE_DISPLAY_STATE_GUID.0);
        assert!(GUID_CONSOLE_DISPLAY_STATE.data2 == CONSOLE_DISPLAY_STATE_GUID.1);
        assert!(GUID_CONSOLE_DISPLAY_STATE.data3 == CONSOLE_DISPLAY_STATE_GUID.2);
        let mut i = 0;
        while i < 8 {
            assert!(GUID_CONSOLE_DISPLAY_STATE.data4[i] == CONSOLE_DISPLAY_STATE_GUID.3[i]);
            i += 1;
        }
    };

    struct Watch {
        dirty: DisplaysDirty,
        wake: std::rc::Rc<dyn Fn()>,
        presence: Option<Host>,
        session: bool,
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: owned Box<Watch> lives through the message loop; early
        // CreateWindow messages see zero. Shared access permits menu reentry.
        let watch = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Watch;
        let watch = unsafe { watch.as_ref() };
        if let Some(result) = watch
            .and_then(|w| w.presence.as_ref())
            .and_then(|host| host.message(msg, wparam, lparam))
        {
            return result;
        }
        if super::callout_anchor::win::handle_watcher_message(msg, wparam) {
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            super::callout_anchor::win::unregister_watcher();
            if watch.is_some_and(|w| w.session) {
                // SAFETY: hwnd is still live during WM_DESTROY.
                let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
            }
            // SAFETY: quit only this existing watcher thread's message loop.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        let power_event = if msg == WM_POWERBROADCAST {
            let (guid, payload) = if wparam.0 as u32 == PBT_POWERSETTINGCHANGE && lparam.0 != 0 {
                let ptr = lparam.0 as *const POWERBROADCAST_SETTING;
                // SAFETY: Windows passes a valid `POWERBROADCAST_SETTING` header
                // followed inline by `DataLength` payload bytes (`Data: [u8; 1]`
                // is a flexible array member, so stay in raw pointers to avoid
                // narrowing provenance to 1 byte or reading past a 0-byte payload).
                let (setting_guid, len, data_ptr) = unsafe {
                    let setting_guid = std::ptr::addr_of!((*ptr).PowerSetting).read_unaligned();
                    let data_len = std::ptr::addr_of!((*ptr).DataLength).read_unaligned();
                    let data_ptr = std::ptr::addr_of!((*ptr).Data).cast::<u8>();
                    (setting_guid, (data_len as usize).min(8), data_ptr)
                };
                // SAFETY: `data_ptr` derives from the full `lparam` allocation
                // and `len <= data_len`; Windows keeps it initialized for wndproc.
                let bytes = if len == 0 {
                    &[][..]
                } else {
                    unsafe { std::slice::from_raw_parts(data_ptr, len) }
                };
                (
                    Some((
                        setting_guid.data1,
                        setting_guid.data2,
                        setting_guid.data3,
                        setting_guid.data4,
                    )),
                    bytes,
                )
            } else {
                (None, &[][..])
            };
            parse_power_broadcast(msg, wparam.0 as u32, guid, payload)
        } else {
            None
        };
        if let Some(event) = power_event
            && let Some(host) = watch.and_then(|w| w.presence.as_ref())
        {
            host.on_power_event(event);
        }
        let power_wake = power_event.is_some_and(power_event_wakes_displays);
        let unlocked = msg == WM_WTSSESSION_CHANGE && wparam.0 as u32 == WTS_SESSION_UNLOCK;
        if msg == WM_DISPLAYCHANGE || power_wake || unlocked {
            if let Some(watch) = watch {
                watch.dirty.store(true, Ordering::Release);
                (watch.wake)();
            }
        }
        if power_event.is_some() {
            return LRESULT(1);
        }
        // SAFETY: default handling for everything else.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let spawned = std::thread::Builder::new()
        .name("display-change-watch".into())
        .spawn(move || {
            let class = w!("tze_hud_display_watch");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                lpszClassName: class,
                ..Default::default()
            };
            // SAFETY: `wc` is fully initialised; a top-level (not message-only)
            // window is required because WM_DISPLAYCHANGE is broadcast to
            // top-level windows only. It is never shown.
            let hwnd = unsafe {
                RegisterClassW(&wc);
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class,
                    w!(""),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    None,
                    None,
                )
            };
            let hwnd = match hwnd {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    tracing::warn!(%error, "display-change watcher unavailable; monitor hotplug is noticed only via window events");
                    return;
                }
            };
            let presence = native::bridge().map(|bridge| Host::new(hwnd, bridge));
            // SAFETY: the recipient is this thread's live hidden top-level window;
            // unregistered in WM_DESTROY before the window is destroyed.
            let session = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }
                .inspect_err(|e| tracing::warn!(%e, "session unlock notifications unavailable"))
                .is_ok();
            super::callout_anchor::win::register_watcher(hwnd, Box::new(wake_compositor));
            let watch = Box::new(Watch {
                dirty,
                wake: std::rc::Rc::new(wake),
                presence,
                session,
            });
            // SAFETY: the owned box outlives every DispatchMessage, including
            // native menu reentry. It is dropped after message-loop teardown.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*watch as *const Watch) as isize) };
            // SAFETY: the recipient is this thread's live hidden top-level window.
            let power_notification = unsafe {
                RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_CONSOLE_DISPLAY_STATE,
                    DEVICE_NOTIFY_WINDOW_HANDLE)
            };
            if let Err(error) = &power_notification {
                tracing::warn!(%error, "console display power notifications unavailable");
            }
            let mut msg = MSG::default();
            // SAFETY: valid out-pointer; 0 (WM_QUIT) or -1 (error) ends the loop.
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                unsafe { DispatchMessageW(&msg) };
            }
            super::callout_anchor::win::unregister_watcher();
            if let Some(presence) = &watch.presence {
                presence.stop();
            }
            // SAFETY: no message dispatch after this point can read Watch.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            if let Ok(notification) = power_notification {
                // SAFETY: registration belongs to this thread and is no longer used.
                let _ = unsafe { UnregisterPowerSettingNotification(notification) };
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start the display-change watcher");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_hover_same_signature_requires_live_selected_attachment() {
        use super::super::dock_param_hover::tests::{fixture, proof};
        let (_, _, frame) = fixture();
        let (_, _, recertified) = fixture();
        let presented = proof(&frame);
        assert!(runtime_hover_attachment_current(
            Some(&frame),
            Some(&presented)
        ));
        assert!(!runtime_hover_attachment_current(
            Some(&recertified),
            Some(&presented)
        ));
        assert!(!runtime_hover_attachment_current(Some(&frame), None));
        assert!(
            runtime_hover_attachment_current(None, Some(&presented)),
            "an unrelated mirror needs no dock receipt"
        );
        presented
            .surface_epoch
            .store(false, std::sync::atomic::Ordering::Release);
        assert!(!runtime_hover_attachment_current(
            Some(&frame),
            Some(&presented)
        ));
        let now = Instant::now();
        let mut ledger = PresentLedger::default();
        ledger.record(7, true, now);
        assert!(!ledger.needs_present(7));
        assert!(ledger.ready(now));
        ledger.record(7, false, now);
        assert!(
            !ledger.ready(now),
            "attachment retry retains ordinary failure backoff"
        );
    }

    fn spec(name: &str, x: i32, y: i32) -> MonitorSpec {
        MonitorSpec {
            name: name.into(),
            x,
            y,
            width: 3840,
            height: 2160,
            scale: 1.5,
            dock_bounds_observed: true,
        }
    }

    /// The owner's rig: primary DISPLAY7 at 0,0; DISPLAY6 up-right; DISPLAY8
    /// directly above (physical = 1.5x the logical layout).
    fn rig() -> (MonitorSpec, Vec<MonitorSpec>) {
        split_primary(
            spec("DISPLAY7", 0, 0),
            vec![
                spec("DISPLAY6", 3857, -1079),
                spec("DISPLAY7", 0, 0),
                spec("DISPLAY8", 17, -2160),
            ],
        )
    }

    #[test]
    fn primary_is_split_out_of_the_enumeration() {
        let (primary, secondaries) = rig();
        assert_eq!(primary.name, "DISPLAY7");
        let names: Vec<_> = secondaries.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["DISPLAY6", "DISPLAY8"]);
    }

    #[test]
    fn scene_rects_are_relative_to_the_primary_origin_and_may_be_negative() {
        let (_, secondaries) = rig();
        let primary = spec("DISPLAY7", -100, 50);
        assert_eq!(
            secondaries[1].scene_rect(&primary),
            Rect::new(117.0, -2210.0, 3840.0, 2160.0)
        );
    }

    #[test]
    fn plan_keeps_unchanged_and_recreates_moved_monitors() {
        let current = vec![spec("DISPLAY6", 3857, -1079), spec("DISPLAY8", 17, -2160)];
        // DISPLAY8 unplugged, DISPLAY6 moved, DISPLAY9 plugged in.
        let desired = vec![spec("DISPLAY6", 3840, 0), spec("DISPLAY9", -3840, 0)];
        let (remove, add) = plan_secondary_changes(&current, &desired);
        assert_eq!(
            remove,
            vec![1, 0],
            "descending so removal keeps indices valid"
        );
        assert_eq!(add, desired);
        let (remove, add) = plan_secondary_changes(&current, &current);
        assert!(remove.is_empty() && add.is_empty(), "no change, no work");

        // Identity-only availability changes must pass the real adoption gate
        // even when the window plan and geometry have not changed at all.
        let mut app = super::super::WinitApp {
            state: super::super::WindowedRuntimeState::new_headless(),
        };
        app.state.zone_displays = HashMap::from([
            ("subtitle".into(), "DEL41A2-S6".into()),
            ("alert-banner".into(), r" \\.\display6 ".into()),
            ("pip".into(), "MONITOR1".into()),
            ("status-bar".into(), r" \\.\display6 ".into()),
            (
                "ambient-background".into(),
                format!("DISPLAY{}", "9".repeat(4096)),
            ),
        ]);
        let names = ["DISPLAY7", "DISPLAY6", "MONITOR1"];
        let id = super::super::monitor_identity::test_identity;
        let available = [id(r"\\.\DISPLAY6", "DEL", 0x41A2, "S6", None)];
        let mut log = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .without_time()
            .with_max_level(tracing::Level::WARN)
            .with_writer(log.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for identities in [&[][..], &available[..], &available[..], &[][..]] {
                let keyed = key_monitors(&names, identities);
                let expected_change = keyed != app.state.display_keys;
                assert_eq!(
                    app.adopt_display_keys(keyed.clone(), identities),
                    expected_change
                );
                assert_eq!(app.state.display_keys, keyed);
                assert_eq!(
                    app.state.zone_targets.contains_key("subtitle"),
                    !identities.is_empty()
                );
                assert!(!app.state.zone_targets.contains_key("alert-banner"));
                assert_eq!(app.state.zone_targets["pip"], "MONITOR1");
                assert!(
                    !app.adopt_display_keys(keyed, identities),
                    "unchanged snapshot emits no warning/work"
                );
                assert!(plan_secondary_changes(&current, &current).0.is_empty());
            }
        });
        use std::io::{Read, Seek};
        log.rewind().unwrap();
        let mut logged = String::new();
        log.read_to_string(&mut logged).unwrap();
        let warnings: Vec<serde_json::Value> = logged
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| {
                event["fields"]["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("legacy display key"))
            })
            .collect();
        assert_eq!(
            warnings.len(),
            6,
            "two sections, three changed snapshots; no duplicate per zone or unchanged sync"
        );
        assert_eq!(
            warnings
                .iter()
                .filter(|event| event["fields"].get("replacement").is_some())
                .count(),
            1
        );
        for warning in warnings {
            assert!(
                warning["fields"]["configured"].as_str().unwrap().len() <= 160,
                "diagnostic key is bounded and control-escaped"
            );
        }
    }

    /// Zones on a connected secondary get its scale; zones on the primary,
    /// or on a monitor that is not connected, share the primary's.
    #[test]
    fn display_scales_follow_each_zones_monitor() {
        let (mut primary, mut secondaries) = rig();
        primary.scale = 1.25;
        secondaries[1].scale = 2.0;
        let zones = HashMap::from([
            ("subtitle".to_string(), r"\\.\display8".to_string()),
            ("status-bar".to_string(), "DISPLAY9".to_string()),
        ]);
        let scales = display_scales(&primary, &secondaries, &zones);
        assert_eq!(scales.primary, 1.25);
        assert_eq!(
            scales.zones,
            HashMap::from([
                ("subtitle".to_string(), 2.0),
                // Each secondary also scales questions and the panel.
                (
                    "notification-area@DISPLAY6".to_string(),
                    secondaries[0].scale
                ),
                ("notification-area@DISPLAY8".to_string(), 2.0),
                ("control-panel@DISPLAY6".to_string(), secondaries[0].scale),
                ("control-panel@DISPLAY8".to_string(), 2.0),
            ])
        );
    }

    /// A DPI change alone is the same place: the window is kept.
    #[test]
    fn a_scale_change_is_not_a_move() {
        let before = spec("DISPLAY6", 3857, -1079);
        let after = MonitorSpec {
            scale: 2.0,
            ..before.clone()
        };
        assert!(before.same_place(&after));
        assert!(!before.same_place(&spec("DISPLAY6", 3840, 0)));
    }

    #[test]
    fn a_question_placed_on_a_secondary_takes_its_scale() {
        let (primary, mut secondaries) = rig();
        secondaries[1].scale = 1.5;
        let scales = display_scales(&primary, &secondaries, &HashMap::new());
        assert_eq!(
            scales.zones,
            HashMap::from([
                (
                    "notification-area@DISPLAY6".to_string(),
                    secondaries[0].scale
                ),
                ("notification-area@DISPLAY8".to_string(), 1.5),
                ("control-panel@DISPLAY6".to_string(), secondaries[0].scale),
                ("control-panel@DISPLAY8".to_string(), 1.5),
            ])
        );
    }

    #[test]
    fn layout_places_assigned_zones_on_their_display() {
        let (primary, secondaries) = rig();
        // Zones are configured by EDID key: an unsuffixed model+serial matches
        // the one monitor that has it, whatever its DISPLAYn name today.
        let id = super::super::monitor_identity::test_identity;
        let identities = [
            id(r"\\.\DISPLAY7", "DEL", 0x41A2, "P1", None),
            id(r"\\.\DISPLAY6", "DEL", 0x41A2, "S6", None),
            id(r"\\.\DISPLAY8", "ACI", 0x27A1, "S8", None),
        ];
        let keyed = key_monitors(&["DISPLAY7", "DISPLAY6", "DISPLAY8"], &identities);
        let configured = HashMap::from([
            ("subtitle".to_string(), "aci27a1-s8".to_string()),
            ("pip".to_string(), "DEL41A2-GONE".to_string()),
            ("alert-banner".to_string(), r" \\.\display8 ".to_string()),
        ]);
        let zones = resolve_zone_displays(&configured, &keyed);
        assert_eq!(
            zones,
            HashMap::from([("subtitle".to_string(), "DISPLAY8".to_string())])
        );
        let layout = display_layout(&primary, &secondaries, &zones);
        assert_eq!(layout.displays().len(), 3);
        assert_eq!(
            layout.zone_display_rect("subtitle"),
            Some(Rect::new(17.0, -2160.0, 3840.0, 2160.0))
        );
        // The unmatched key stays on the primary (no other secondary).
        assert_eq!(layout.zone_display_rect("pip"), None);
        assert_eq!(layout.zone_display_rect("alert-banner"), None);
        // No compatibility alias appears when EDID disappears, either.
        assert!(
            !resolve_zone_displays(
                &configured,
                &key_monitors(&["DISPLAY7", "DISPLAY6", "DISPLAY8"], &[])
            )
            .contains_key("alert-banner")
        );
        assert_eq!(
            display_log_line(&keyed[2].key.key, &secondaries[1], false),
            "display ACI27A1-S8 = DISPLAY8 3840x2160 @ (17,-2160)"
        );
        assert_eq!(
            display_log_line(&keyed[0].key.key, &primary, true),
            "display DEL41A2-P1 = DISPLAY7 3840x2160 @ (0,0) primary"
        );

        // Identity ambiguity is a property of connected hardware, even when
        // fullscreen/explicit-size mode selects only the primary window.
        let ambiguous = [
            id(
                r"\\.\DISPLAY7",
                "DEL",
                0x41A2,
                "SAME",
                Some(r"DISPLAY\DEL41A2\A"),
            ),
            id(
                r"\\.\DISPLAY6",
                "DEL",
                0x41A2,
                "SAME",
                Some(r"DISPLAY\DEL41A2\B"),
            ),
            identities[2].clone(),
        ];
        let single_window = MonitorSpec {
            width: 800,
            height: 600,
            ..primary.clone()
        };
        for multi in [true, false] {
            let plan = plan_monitor_windows(
                Some((primary.clone(), secondaries.clone())),
                single_window.clone(),
                multi,
            );
            let names: Vec<&str> = plan.connected.iter().map(|m| m.name.as_str()).collect();
            let keyed = key_monitors(&names, &ambiguous);
            assert_eq!(keyed.len(), 3);
            assert_eq!(keyed[0].key.key, "DEL41A2-SAME@DISPLAY/DEL41A2/A");
            let configured = HashMap::from([("subtitle".into(), "DEL41A2-SAME".into())]);
            assert!(resolve_zone_displays(&configured, &keyed).is_empty());
            assert_eq!(plan.desired.len(), if multi { 2 } else { 0 });
            assert_eq!(
                plan.primary,
                if multi {
                    primary.clone()
                } else {
                    single_window.clone()
                }
            );
        }
        let headless = plan_monitor_windows(None, single_window.clone(), true);
        assert_eq!(headless.connected, vec![single_window.clone()]);
        assert_eq!(headless.primary, single_window);
        assert!(headless.desired.is_empty());
    }

    #[test]
    fn capture_false_leaves_every_window_click_through() {
        let (primary, secondaries) = rig();
        for pressed in [None, Some(OverlayWindow::Secondary(0))] {
            assert_eq!(
                capture_window(false, pressed, (100.0, 100.0), &primary, &secondaries),
                None
            );
        }
    }

    #[test]
    fn capture_goes_to_the_window_under_the_cursor() {
        let (primary, secondaries) = rig();
        let at = |x, y| capture_window(true, None, (x, y), &primary, &secondaries);
        assert_eq!(at(100.0, 100.0), Some(OverlayWindow::Primary));
        assert_eq!(at(4000.0, -1000.0), Some(OverlayWindow::Secondary(0)));
        assert_eq!(at(100.0, -100.0), Some(OverlayWindow::Secondary(1)));
    }

    #[test]
    fn held_press_keeps_capture_on_its_window_while_cursor_is_elsewhere() {
        let (primary, secondaries) = rig();
        let pressed = Some(OverlayWindow::Secondary(0));
        assert_eq!(
            capture_window(true, pressed, (100.0, 100.0), &primary, &secondaries),
            pressed,
            "cursor over the primary, press started on DISPLAY6"
        );
    }

    #[test]
    fn cursor_over_a_monitor_without_an_overlay_captures_nowhere() {
        let (primary, secondaries) = rig();
        assert_eq!(
            capture_window(true, None, (-500.0, 500.0), &primary, &secondaries),
            None,
            "the primary must not capture input meant for another monitor"
        );
    }

    #[test]
    fn secondary_cursor_positions_map_to_scene_coordinates() {
        let (primary, secondaries) = rig();
        assert_eq!(
            window_to_scene((10.0, 20.0), Some(&secondaries[0]), Some(&primary)),
            (3867.0, -1059.0)
        );
        assert_eq!(
            window_to_scene((10.0, 20.0), None, Some(&primary)),
            (10.0, 20.0),
            "primary positions are already scene coordinates"
        );
        let offset_primary = spec("DISPLAY7", -100, 50);
        assert_eq!(
            window_to_scene((0.0, 0.0), Some(&secondaries[1]), Some(&offset_primary)),
            (117.0, -2210.0)
        );
    }

    #[test]
    fn stale_raster_prediction_cannot_settle_same_hash_replacement() {
        let now = Instant::now();
        let mut ledger = PresentLedger::default();
        assert!(ledger.record_current(7, true, false, now));
        assert!(
            ledger.needs_present(7),
            "an authorized same-hash replacement still needs rendering"
        );
        assert!(ledger.owed());
        assert!(!ledger.ready(now));
        assert!(ledger.ready(now + PRESENT_RETRY_MIN));
        assert!(!ledger.record_current(7, true, true, now + PRESENT_RETRY_MIN));
        assert!(!ledger.needs_present(7));
        assert!(!ledger.owed());
    }

    #[test]
    fn failed_present_stays_owed_until_one_submits() {
        let t0 = Instant::now();
        let mut ledger = PresentLedger::default();
        assert!(ledger.needs_present(7), "a new window always presents");
        assert!(!ledger.record(7, false, t0));
        assert!(ledger.owed(), "an occluded/timed-out acquire owes a frame");
        assert!(ledger.needs_present(7), "the same frame is retried");
        assert!(!ledger.ready(t0), "but not before the backoff");
        assert!(ledger.ready(t0 + PRESENT_RETRY_MIN));
        assert!(
            ledger.record(7, true, t0 + PRESENT_RETRY_MIN),
            "the first successful present is reported"
        );
        assert!(!ledger.owed());
        assert!(
            !ledger.needs_present(7),
            "unchanged content does not re-present"
        );
        assert!(ledger.needs_present(8));
        assert!(
            !ledger.record(8, true, t0),
            "only the first success is reported"
        );
        ledger.invalidate();
        assert!(
            ledger.needs_present(8),
            "a reconfigured surface presents again"
        );
    }

    #[test]
    fn present_retry_backs_off_to_a_ceiling_and_resets_on_success() {
        let t0 = Instant::now();
        let mut ledger = PresentLedger::default();
        let mut now = t0;
        let mut gaps = Vec::new();
        for _ in 0..8 {
            ledger.record(1, false, now);
            let at = ledger.retry_at().expect("owed after a failure");
            gaps.push(at - now);
            now = at;
        }
        let ms: Vec<u128> = gaps.iter().map(Duration::as_millis).collect();
        assert_eq!(ms, [100, 200, 400, 800, 1600, 2000, 2000, 2000]);
        ledger.record(1, true, now);
        assert_eq!(ledger.retry_at(), None);
        ledger.record(2, false, now);
        assert_eq!(
            ledger.retry_at(),
            Some(now + PRESENT_RETRY_MIN),
            "success resets the backoff"
        );
    }

    /// N1: a secondary whose present always fails must not drive the HUD at
    /// frame cadence. Simulate the compositor loop for 10 s of an idle scene:
    /// it wakes only on the retry deadline, never at cadence, and the
    /// primary is never rebuilt.
    #[test]
    fn permanently_failing_secondary_does_not_schedule_cadence_frames() {
        let t0 = Instant::now();
        let mut ledger = PresentLedger::default();
        // The layout change that opened the window presented once and failed.
        ledger.record(1, false, t0);
        let mut now = t0;
        let mut attempts = 0;
        while now < t0 + Duration::from_secs(10) {
            let plan = frame_plan(false, [&ledger], now);
            assert!(!plan.cadence, "an owed secondary never sets frame cadence");
            assert!(
                !plan.full,
                "the primary is not rebuilt for a secondary retry"
            );
            if plan.retry_only {
                attempts += 1;
                ledger.record(1, false, now);
            }
            now = next_secondary_retry([&ledger], now).expect("the retry stays scheduled");
        }
        // Retries at 0.1, 0.3, 0.7, 1.5, 3.1, 5.1, 7.1 and 9.1 s: 8 attempts
        // in 10 s, where frame cadence would have been 600.
        assert_eq!(attempts, 8);
    }

    #[test]
    fn scene_work_keeps_cadence_and_idle_without_owed_secondaries_sleeps() {
        let now = Instant::now();
        let healthy = PresentLedger::default();
        assert_eq!(
            frame_plan(true, [&healthy], now),
            FramePlan {
                full: true,
                retry_only: false,
                cadence: true
            }
        );
        assert_eq!(
            frame_plan(false, [&healthy], now),
            FramePlan {
                full: false,
                retry_only: false,
                cadence: false
            }
        );
        assert_eq!(next_secondary_retry([&healthy], now), None);
    }

    #[test]
    fn an_overdue_retry_still_wakes_but_never_spins() {
        let t0 = Instant::now();
        let mut ledger = PresentLedger::default();
        ledger.record(1, false, t0);
        let late = t0 + Duration::from_secs(1);
        assert_eq!(
            next_secondary_retry([&ledger], late),
            Some(late + PRESENT_RETRY_FLOOR)
        );
    }

    /// The sizes Windows left the overlays at during the owner's replug.
    #[test]
    fn overlay_geometry_and_visibility_recovery() {
        // DPI labels describe the layout; the requested dimensions are always
        // native physical pixels, including at 150% and 200% scaling.
        let primary_id = WindowId::from(1);
        let secondary_150_id = WindowId::from(2);
        let secondary_200_id = WindowId::from(3);
        let unknown_id = WindowId::from(4);
        let primary = MonitorSpec {
            width: 1920,
            height: 1080,
            scale: 1.0,
            ..spec("DPI100", 0, 0)
        };
        let secondary_150 = MonitorSpec {
            width: 2560,
            height: 1440,
            scale: 1.5,
            ..spec("DPI150", 1920, 0)
        };
        let secondary_200 = MonitorSpec {
            scale: 2.0,
            ..spec("DPI200", -3840, 0)
        };
        let registered_primary = Some((primary_id, &primary));
        let secondaries = [
            (secondary_150_id, &secondary_150),
            (secondary_200_id, &secondary_200),
        ];
        for (id, expected) in [
            (primary_id, PhysicalSize::new(1920, 1080)),
            (secondary_150_id, PhysicalSize::new(2560, 1440)),
            (secondary_200_id, PhysicalSize::new(3840, 2160)),
        ] {
            assert_eq!(
                scale_change_target(id, registered_primary, secondaries),
                Some(expected)
            );
        }
        assert_eq!(
            scale_change_target(unknown_id, registered_primary, secondaries),
            None,
            "an unknown or stale ID must not resize another overlay"
        );
        // The same creation-time ID receives no override until it is actually
        // registered, then resolves to its own monitor rather than the primary.
        assert_eq!(
            scale_change_target(secondary_200_id, registered_primary, [secondaries[0]]),
            None
        );
        assert_eq!(
            scale_change_target(secondary_200_id, registered_primary, secondaries),
            Some(PhysicalSize::new(3840, 2160))
        );
        for (primary_window, primary_spec) in [
            (None, Some(&primary)),
            (Some(primary_id), None),
            (None, None),
        ] {
            let registered_primary = primary_window.zip(primary_spec);
            assert_eq!(
                scale_change_target(primary_id, registered_primary, secondaries),
                None,
                "primary geometry alone or primary identity alone is insufficient"
            );
            assert_eq!(
                scale_change_target(secondary_150_id, registered_primary, secondaries),
                Some(PhysicalSize::new(2560, 1440)),
                "a registered secondary does not require a primary record"
            );
        }
        // Display sync first catches the surface up to the current window,
        // then the existing recovery plan corrects logical-size creation drift.
        for (monitor, logical_size, native_size) in [
            (&primary, (1920, 1080), (1920, 1080)),
            (&secondary_150, (1707, 960), (2560, 1440)),
            (&secondary_200, (1920, 1080), (3840, 2160)),
        ] {
            let position = (monitor.x, monitor.y);
            if logical_size != native_size {
                assert_eq!(
                    overlay_refit(Some(position), logical_size, monitor),
                    Some((position, native_size))
                );
                assert_eq!(
                    overlay_recovery(false, Some(position), logical_size, monitor),
                    OverlayRecovery::Refit(position, native_size)
                );
            }
            assert_eq!(overlay_refit(Some(position), native_size, monitor), None);
            assert_eq!(
                overlay_recovery(false, Some(position), native_size, monitor),
                OverlayRecovery::Matched,
                "native geometry converges without more work at DPI {}",
                monitor.scale
            );
        }

        let d8 = spec("DISPLAY8", 17, -2160);
        assert_eq!(overlay_refit(Some((17, -2160)), (3840, 2160), &d8), None);
        for drifted in [(3862, 2182), (237, 39)] {
            assert_eq!(
                overlay_refit(Some((17, -2160)), drifted, &d8),
                Some(((17, -2160), (3840, 2160))),
                "{drifted:?}"
            );
        }
        assert_eq!(
            overlay_refit(Some((6, -2171)), (3840, 2160), &d8),
            Some(((17, -2160), (3840, 2160))),
            "moved but the right size"
        );
        // Windows' maximized geometry from replug3.log: the monitor rect plus
        // its 11 px invisible resize borders on every side.
        let d7 = spec("DISPLAY7", 0, 0);
        assert_eq!(
            overlay_refit(Some((-11, -11)), (3862, 2182), &d7),
            Some(((0, 0), (3840, 2160)))
        );
        assert_eq!(
            overlay_refit(Some((6, -2171)), (3862, 2182), &d8),
            Some(((17, -2160), (3840, 2160)))
        );
        assert_eq!(
            overlay_refit(None, (3840, 2160), &d8),
            None,
            "no position reported: the size alone decides"
        );
        for (iconic, position, size) in [
            (true, Some((17, -2160)), (3840, 2160)),
            (true, None, (0, 0)),
            (false, Some((-32000, -32000)), (237, 39)),
        ] {
            assert_eq!(
                overlay_recovery(
                    windows_overlay_minimized(iconic, position, &d8),
                    position,
                    size,
                    &d8
                ),
                OverlayRecovery::Restore,
                "minimized windows are restored before geometry refitting"
            );
        }
        assert_eq!(
            overlay_recovery(false, Some((17, -2160)), (237, 39), &d8),
            OverlayRecovery::Refit((17, -2160), (3840, 2160)),
            "a genuine non-minimized small resize still needs a refit"
        );
        assert_eq!(
            overlay_recovery(false, None, (3840, 2160), &d8),
            OverlayRecovery::Matched
        );
        assert_eq!(
            overlay_recovery(false, Some((17, -2160)), (3840, 2160), &d8),
            OverlayRecovery::Matched,
            "the restored native rectangle needs no more work"
        );
        use crate::operator::status::OverlayWindowState;
        let healthy = OverlayWindowState {
            visible: true,
            iconic: false,
            topmost: true,
            below_normal: false,
            cloaked: Some(false),
        };
        // The topmost style alone does not keep the overlay above ordinary
        // windows; losing that band also queues a reassertion.
        for (visible, iconic, topmost, below_normal, cloaked, expected) in [
            (true, false, true, false, Some(false), false),
            (false, false, true, false, Some(false), true),
            (true, true, true, false, Some(false), true),
            (true, false, false, false, Some(false), true),
            (true, false, true, true, Some(false), true),
            (true, false, true, false, Some(true), true),
            (true, false, true, false, None, false),
        ] {
            let state = OverlayWindowState {
                visible,
                iconic,
                topmost,
                below_normal,
                cloaked,
            };
            assert_eq!(state.needs_reassert(), expected, "{state:?}");
        }
        assert_eq!(
            serde_json::to_value(healthy).unwrap(),
            serde_json::json!({
                "visible": true, "iconic": false, "topmost": true, "below_normal": false,
                "cloaked": false,
            })
        );
        let sentinel_monitor = spec("DISPLAY9", -32000, -32000);
        assert!(!windows_overlay_minimized(
            false,
            Some((-32000, -32000)),
            &sentinel_monitor
        ));
        assert_eq!(
            overlay_recovery(
                false,
                Some((-32000, -32000)),
                (3840, 2160),
                &sentinel_monitor
            ),
            OverlayRecovery::Matched,
            "a real monitor at the sentinel origin is not minimized"
        );
    }

    #[test]
    fn refits_are_bounded_when_the_os_keeps_resizing() {
        let t0 = Instant::now();
        let mut budget = RefitBudget::default();
        for i in 0..MAX_REFITS {
            assert!(budget.take(t0 + Duration::from_millis(u64::from(i))));
        }
        assert!(!budget.take(t0 + Duration::from_secs(1)), "budget spent");
        assert!(budget.take(t0 + REFIT_WINDOW), "a new window restores it");

        let d8 = spec("DISPLAY8", 17, -2160);
        let restore = overlay_recovery(true, Some((-32000, -32000)), (237, 39), &d8);
        let refit = overlay_recovery(false, Some((17, -2160)), (237, 39), &d8);
        let matched = overlay_recovery(false, Some((17, -2160)), (3840, 2160), &d8);
        let mut budget = RefitBudget::default();
        for i in 0..MAX_REFITS {
            let now = t0 + Duration::from_millis(u64::from(i));
            assert_eq!(budget.plan(restore, now), Some(OverlayRecovery::Restore));
            assert_eq!(budget.plan(matched, now), None);
            assert_eq!(
                budget.plan(refit, now),
                Some(refit),
                "restores did not spend a refit"
            );
        }
        let exhausted = t0 + Duration::from_secs(1);
        assert_eq!(budget.plan(refit, exhausted), None);
        for _ in 0..MAX_REFITS {
            assert_eq!(
                budget.plan(restore, exhausted),
                Some(OverlayRecovery::Restore)
            );
        }
        assert_eq!(budget.plan(matched, exhausted), None);
        assert_eq!(
            budget.plan(refit, exhausted),
            None,
            "restores did not reset an exhausted budget"
        );
        assert_eq!(budget.plan(refit, t0 + REFIT_WINDOW), Some(refit));
    }

    #[test]
    fn a_lost_display_is_reported_once() {
        let mut targets = DisplayTargets::default();
        targets.report_lost("DISPLAY6");
        targets.report_lost("DISPLAY6");
        targets.report_lost("DISPLAY8");
        assert_eq!(targets.lost, ["DISPLAY6", "DISPLAY8"]);
        targets.report_healthy("DISPLAY6");
        targets.report_healthy("DISPLAY6");
        assert_eq!(targets.healthy, ["DISPLAY6"]);
    }

    #[test]
    fn zones_on_disconnected_or_failed_displays_are_reported_unplaced() {
        let zones = HashMap::from([
            ("subtitle".to_string(), "DEL41A2-GONE".to_string()),
            ("alert-banner".to_string(), "DEL41A2-GONE".to_string()),
            ("pip".to_string(), "del41a2-s6".to_string()),
            ("ticker".to_string(), "ACI27A1-S7".to_string()),
        ]);
        let id = super::super::monitor_identity::test_identity;
        let identities = [
            id(r"\\.\DISPLAY6", "DEL", 0x41A2, "S6", None),
            id(r"\\.\DISPLAY7", "ACI", 0x27A1, "S7", None),
        ];
        let keyed = key_monitors(&["DISPLAY7", "DISPLAY6"], &identities);
        let resolved = resolve_zone_displays(&zones, &keyed);
        // One warning per unmatched configured key, listing its zones.
        assert_eq!(
            unmatched_display_keys(&zones, &resolved),
            vec![(
                "DEL41A2-GONE".to_string(),
                vec!["alert-banner".to_string(), "subtitle".to_string()]
            )]
        );
        let unplaced = |zone: &str, display: &str, reason| UnplacedZone {
            zone: zone.into(),
            display: display.into(),
            reason,
        };
        let gone = |zone| unplaced(zone, "DEL41A2-GONE", UnplacedReason::NotConnected);
        assert_eq!(
            unplaced_zones(&zones, &resolved, &["DISPLAY7", "DISPLAY6"], &[]),
            vec![gone("alert-banner"), gone("subtitle")]
        );
        assert_eq!(
            unplaced_zones(&zones, &resolved, &["DISPLAY6"], &["DISPLAY7"]),
            vec![
                gone("alert-banner"),
                gone("subtitle"),
                unplaced("ticker", "ACI27A1-S7", UnplacedReason::OverlayFailed),
            ]
        );
        // /admin/status shows each display's key beside its OS name.
        let status = crate::operator::status::DisplayStatus {
            key: keyed[0].key.key.clone(),
            name: keyed[0].name.clone(),
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
            primary: true,
            zones: vec!["ticker".into()],
            window_state: None,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(
            (&json["key"], &json["name"]),
            (&"ACI27A1-S7".into(), &"DISPLAY7".into())
        );

        // Legacy is a configuration disposition, independent of physical
        // presence, usable identity, or a failed overlay on that monitor.
        let raw = r"  \\.\dIsPlAy6  ";
        let legacy = HashMap::from([
            ("alert-banner".into(), raw.into()),
            ("subtitle".into(), raw.into()),
        ]);
        let unavailable = key_monitors(&["DISPLAY6"], &[]);
        let invalid = key_monitors(&["DISPLAY6"], &[id("DISPLAY6", "?", 0, "", None)]);
        let conflicting = key_monitors(
            &["DISPLAY6"],
            &[identities[0].clone(), identities[0].clone()],
        );
        let shared = key_monitors(
            &["DISPLAY6", "DISPLAY7"],
            &[
                id("DISPLAY6", "DEL", 0x41A2, "SAME", None),
                id("DISPLAY7", "DEL", 0x41A2, "SAME", None),
            ],
        );
        let duplicate_connector = key_monitors(
            &["DISPLAY6", "DISPLAY7"],
            &[
                id(
                    "DISPLAY6",
                    "DEL",
                    0x41A2,
                    "SAME",
                    Some(r"DISPLAY\DEL41A2\A"),
                ),
                id(
                    "DISPLAY7",
                    "DEL",
                    0x41A2,
                    "SAME",
                    Some(r"DISPLAY\DEL41A2\A"),
                ),
            ],
        );
        let oversized = key_monitors(
            &["DISPLAY6"],
            &[id(
                "DISPLAY6",
                "DEL",
                0x41A2,
                &"X".repeat(MAX_MIGRATION_KEY_BYTES),
                None,
            )],
        );
        let blank_serial = key_monitors(&["DISPLAY6"], &[id("DISPLAY6", "DEL", 0x41A2, "", None)]);
        for (snapshot, want) in [
            (&keyed[..], LegacyIdentity::Replacement("DEL41A2-S6".into())),
            (&[][..], LegacyIdentity::NotConnected),
            (&unavailable[..], LegacyIdentity::Unavailable),
            (&invalid[..], LegacyIdentity::Unavailable),
            (&conflicting[..], LegacyIdentity::Unavailable),
            (&shared[..], LegacyIdentity::Unavailable),
            (&duplicate_connector[..], LegacyIdentity::Unavailable),
            (&oversized[..], LegacyIdentity::Unavailable),
            (
                &blank_serial[..],
                LegacyIdentity::Replacement("DEL41A2".into()),
            ),
        ] {
            let resolved = resolve_zone_displays(&legacy, snapshot);
            assert!(resolved.is_empty());
            assert_eq!(legacy_identity(raw, snapshot), want);
            assert_eq!(unmatched_display_keys(&legacy, &resolved).len(), 1);
            for failed in [&[][..], &["DISPLAY6"][..]] {
                let output = unplaced_zones(&legacy, &resolved, &["DISPLAY6"], failed);
                assert_eq!(
                    output,
                    vec![
                        unplaced("alert-banner", raw, UnplacedReason::LegacyKey),
                        unplaced("subtitle", raw, UnplacedReason::LegacyKey),
                    ]
                );
            }
        }
        // Current connector-qualified keys are copied exactly, including a
        // suffix generated from all hardware rather than only live overlays.
        let suffixed = key_monitors(
            &["DISPLAY6", "DISPLAY7"],
            &[
                id(
                    "DISPLAY6",
                    "DEL",
                    0x41A2,
                    "SAME",
                    Some(r"DISPLAY\DEL41A2\A"),
                ),
                id(
                    "DISPLAY7",
                    "DEL",
                    0x41A2,
                    "SAME",
                    Some(r"DISPLAY\DEL41A2\B"),
                ),
            ],
        );
        assert_eq!(
            legacy_identity(raw, &suffixed),
            LegacyIdentity::Replacement(suffixed[0].key.key.clone())
        );
    }

    #[test]
    fn power_broadcast_parse_covers_display_states_short_payload_suspend_and_resumes() {
        let g = Some(CONSOLE_DISPLAY_STATE_GUID);
        let parse_display = |bytes: &[u8]| {
            parse_power_broadcast(WM_POWERBROADCAST_MSG, PBT_POWERSETTINGCHANGE_CODE, g, bytes)
        };
        assert_eq!(
            parse_display(&0u32.to_le_bytes()),
            Some(PowerEvent::ConsoleDisplay(DisplayState::Off))
        );
        assert_eq!(
            parse_display(&1u32.to_le_bytes()),
            Some(PowerEvent::ConsoleDisplay(DisplayState::On))
        );
        assert_eq!(
            parse_display(&2u32.to_le_bytes()),
            Some(PowerEvent::ConsoleDisplay(DisplayState::Dimmed))
        );
        assert_eq!(parse_display(&3u32.to_le_bytes()), None);
        for bad in [&[][..], &[1], &[1, 0, 0], &[1, 0, 0, 0, 0]] {
            assert_eq!(parse_display(bad), None, "payload len {}", bad.len());
        }
        assert_eq!(
            parse_power_broadcast(
                WM_POWERBROADCAST_MSG,
                PBT_POWERSETTINGCHANGE_CODE,
                Some((0, 0, 0, [0; 8])),
                &1u32.to_le_bytes(),
            ),
            None
        );
        assert_eq!(
            parse_power_broadcast(
                WM_POWERBROADCAST_MSG,
                PBT_POWERSETTINGCHANGE_CODE,
                None,
                &1u32.to_le_bytes(),
            ),
            None
        );
        assert_eq!(
            parse_power_broadcast(WM_POWERBROADCAST_MSG, PBT_APMSUSPEND_CODE, None, &[]),
            Some(PowerEvent::Suspend)
        );
        for code in [
            PBT_APMRESUMEAUTOMATIC_CODE,
            PBT_APMRESUMESUSPEND_CODE,
            PBT_APMRESUMECRITICAL_CODE,
        ] {
            assert_eq!(
                parse_power_broadcast(WM_POWERBROADCAST_MSG, code, None, &[]),
                Some(PowerEvent::Resume),
                "resume code {code:#x}"
            );
        }
        assert_eq!(
            parse_power_broadcast(0x0001, PBT_APMSUSPEND_CODE, None, &[]),
            None
        );
        assert_eq!(
            parse_power_broadcast(WM_POWERBROADCAST_MSG, 0x9999, None, &[]),
            None
        );
        assert!(power_event_wakes_displays(PowerEvent::Resume));
        assert!(power_event_wakes_displays(PowerEvent::ConsoleDisplay(
            DisplayState::On
        )));
        assert!(!power_event_wakes_displays(PowerEvent::Suspend));
        assert!(!power_event_wakes_displays(PowerEvent::ConsoleDisplay(
            DisplayState::Off
        )));
        assert!(!power_event_wakes_displays(PowerEvent::ConsoleDisplay(
            DisplayState::Dimmed
        )));
    }
}
