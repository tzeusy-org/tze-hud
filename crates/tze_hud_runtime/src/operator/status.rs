//! `GET /admin/status`: one JSON object describing the running HUD.
//!
//! Carries no secrets: agents appear by id with an `admin` flag, never by PSK
//! or hash.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tze_hud_scene::config::{ChordRole, HudChords, SharedAgents};

use crate::idle_efficiency::IdleEfficiencyCounters;

#[cfg(windows)]
use crate::windowed::shell_presence::{
    owner_away_status as owner_away, session_locked, tray_status,
};

#[cfg(not(windows))]
fn tray_status() -> Value {
    Value::Null
}
#[cfg(not(windows))]
fn session_locked() -> bool {
    false
}
#[cfg(not(windows))]
fn owner_away() -> Value {
    Value::Null
}

/// Build identity, registered once by the binary at startup.
#[derive(Debug, Clone)]
pub struct BuildInfo {
    pub sha: String,
    pub channel: String,
}

/// Outcome of registering one global HUD chord ([`ChordRole`]).
///
/// Platform-neutral so the banner, `/admin/status`, and tests need no Windows
/// types. Only the Windows hotkey thread produces `Registered` / `Failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyStatus {
    /// No global hotkey on this platform (or it was never started).
    NotApplicable,
    Registered {
        chord: String,
    },
    /// Registration has not reported yet; the outcome is unknown, not a failure.
    Pending {
        chord: String,
    },
    /// The chord could not be registered (typically another program owns it);
    /// The tray remains an independent human pause path on Windows.
    Failed {
        chord: String,
        reason: String,
    },
}

impl HotkeyStatus {
    /// One banner line for `role`'s chord, or `None` when there is nothing to say.
    pub(crate) fn banner_line(&self, role: ChordRole) -> Option<String> {
        let (label, does, lost) = match role {
            ChordRole::Pause => ("safe", "pauses agents", "use the tray icon's Pause"),
            ChordRole::Panel => ("panel", "opens the control panel", "use the pause chord"),
            ChordRole::Pairing => ("pair", "opens Connect an agent", "use the control panel"),
            ChordRole::Answer => (
                "answer",
                "focuses the newest question",
                "use the card buttons",
            ),
            ChordRole::Hide => (
                "hide",
                "toggles Hide all",
                "use Hide all in the panel or tray",
            ),
        };
        match self {
            Self::NotApplicable => None,
            Self::Registered { chord } => Some(format!("   {label:<7}: {chord} {does}")),
            Self::Pending { chord } => Some(format!(
                "   {label:<7}: hotkey {chord} registration pending (see /admin/status)"
            )),
            Self::Failed { chord, reason } => Some(format!(
                "   {label:<7}: WARNING hotkey {chord} NOT registered ({reason}); {lost}"
            )),
        }
    }

    pub(crate) fn failure_detail(&self, role: ChordRole) -> Option<String> {
        match self {
            Self::Failed { reason, .. } if role == ChordRole::Pause => {
                Some(format!("{reason}; use the tray icon's Pause"))
            }
            Self::Failed { reason, .. } => Some(reason.clone()),
            _ => None,
        }
    }

    fn to_json_for(&self, role: ChordRole) -> Value {
        let mut value = self.to_json();
        if let Some(detail) = self.failure_detail(role) {
            value["error"] = Value::String(detail);
        }
        value
    }

    /// A `*_hotkey` value for `/admin/status`: `null` when not applicable.
    fn to_json(&self) -> Value {
        match self {
            Self::NotApplicable => Value::Null,
            Self::Registered { chord } => {
                json!({"chord": chord, "registered": true, "error": Value::Null})
            }
            Self::Pending { chord } => {
                json!({"chord": chord, "registered": Value::Null, "error": Value::Null})
            }
            Self::Failed { chord, reason } => {
                json!({"chord": chord, "registered": false, "error": reason})
            }
        }
    }
}

static HOTKEYS: Mutex<[HotkeyStatus; ChordRole::ALL.len()]> = Mutex::new([
    HotkeyStatus::NotApplicable,
    HotkeyStatus::NotApplicable,
    HotkeyStatus::NotApplicable,
    HotkeyStatus::NotApplicable,
    HotkeyStatus::NotApplicable,
]);

fn slot(role: ChordRole) -> usize {
    match role {
        ChordRole::Pause => 0,
        ChordRole::Panel => 1,
        ChordRole::Pairing => 2,
        ChordRole::Answer => 3,
        ChordRole::Hide => 4,
    }
}

/// Record `role`'s registration outcome and log it. Updateable: the hotkey
/// thread may report after the starter gave up waiting. A pause-chord failure
/// is logged at error level so the owner sees the tray fallback. A
/// `Pending` never replaces a definitive outcome (the thread can win the race
/// against the starter).
pub fn set_hotkey(role: ChordRole, status: HotkeyStatus) -> HotkeyStatus {
    let mut all = HOTKEYS.lock().unwrap_or_else(|e| e.into_inner());
    let cur = &mut all[slot(role)];
    if matches!(status, HotkeyStatus::Pending { .. })
        && matches!(
            *cur,
            HotkeyStatus::Registered { .. } | HotkeyStatus::Failed { .. }
        )
    {
        return cur.clone();
    }
    let key = role.config_key();
    match &status {
        HotkeyStatus::Failed { chord, reason } if role == ChordRole::Pause => {
            tracing::error!(%chord, %reason, key, "safe-mode hotkey NOT registered: use the tray icon's Pause");
        }
        HotkeyStatus::Failed { chord, reason } => {
            tracing::warn!(%chord, %reason, key, "global hotkey NOT registered");
        }
        HotkeyStatus::Pending { chord } => {
            tracing::warn!(%chord, key, "global hotkey registration pending");
        }
        HotkeyStatus::Registered { chord } => {
            tracing::info!(%chord, key, "global hotkey registered");
        }
        HotkeyStatus::NotApplicable => {}
    }
    *cur = status.clone();
    status
}

/// `role`'s outcome when the config left it unbound (its default is another
/// role's explicit chord): not registered, saying which key to set.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn unbound_status(chords: &HudChords, role: ChordRole) -> Option<HotkeyStatus> {
    if chords.is_bound(role) {
        return None;
    }
    let chord = chords.get(role);
    let taken = chords
        .role_of(&chord)
        .map_or("another chord", |owner| owner.config_key());
    Some(HotkeyStatus::Failed {
        chord: chord.to_string(),
        reason: format!(
            "not bound: {chord} is runtime.{taken}; set runtime.{} to bind one",
            role.config_key()
        ),
    })
}

/// Hand `role`'s outcome to the starter waiting on `tx`. If the starter has
/// already stopped waiting (timed out with `Pending`), record it directly so
/// the late result supersedes `Pending`.
pub fn report_outcome(
    tx: &std::sync::mpsc::Sender<(ChordRole, HotkeyStatus)>,
    role: ChordRole,
    status: HotkeyStatus,
) {
    if let Err(std::sync::mpsc::SendError((role, status))) = tx.send((role, status)) {
        set_hotkey(role, status);
    }
}

/// Native overlay observations, sampled on demand rather than per frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct OverlayWindowState {
    pub visible: bool,
    pub iconic: bool,
    pub topmost: bool,
    /// A visible, uncloaked window without the topmost style precedes this
    /// one in z-order: the overlay draws under ordinary windows.
    pub below_normal: bool,
    /// `None` when DWM cannot report its state.
    pub cloaked: Option<bool>,
}

impl OverlayWindowState {
    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn needs_reassert(self) -> bool {
        !self.visible
            || self.iconic
            || !self.topmost
            || self.below_normal
            || self.cloaked == Some(true)
    }
}

type WindowStateProbe =
    Arc<dyn Fn() -> std::collections::HashMap<String, OverlayWindowState> + Send + Sync>;
static WINDOW_STATE_PROBE: Mutex<Option<WindowStateProbe>> = Mutex::new(None);

/// The window thread installs a probe holding weak window references. The HTTP
/// thread only reads native state; any repair is queued back to the window thread.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn set_window_state_probe(probe: WindowStateProbe) {
    *WINDOW_STATE_PROBE.lock().unwrap_or_else(|e| e.into_inner()) = Some(probe);
}

#[cfg(test)]
pub(crate) fn clear_window_state_probe() {
    *WINDOW_STATE_PROBE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// One overlaid display for `/admin/status`; its list index is the
/// `/admin/screenshot?display=<i>` index (0 = primary).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(crate) struct DisplayStatus {
    /// Config key for `[displays."<key>"]`: EDID model+serial, with
    /// `@<connector>` when two monitors share one; the OS name when the
    /// monitor has no stable identity.
    pub key: String,
    /// OS display name (`DISPLAY6`).
    pub name: String,
    /// Origin in scene pixels (the primary's top-left is 0,0).
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Zones configured onto this display (`[displays."<key>"]`).
    pub zones: Vec<String>,
    /// Null outside Windows, or when the native window is unavailable.
    pub window_state: Option<OverlayWindowState>,
}

/// A configured zone placement (`[displays."<key>"]`) that has no overlay
/// window; the zone renders on the primary instead.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub(crate) struct UnplacedZone {
    pub zone: String,
    /// The display key the zone is configured for, as written in config.
    pub display: String,
    pub reason: UnplacedReason,
}

/// Why a configured display has no overlay window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnplacedReason {
    /// Retired Windows enumeration key; ignored even if that OS name is connected.
    LegacyKey,
    /// No connected monitor matches that key.
    NotConnected,
    /// The monitor is connected, but its overlay surface kept failing and the
    /// runtime stopped recreating it.
    OverlayFailed,
}

static DISPLAYS: Mutex<(Vec<DisplayStatus>, Vec<UnplacedZone>)> =
    Mutex::new((Vec::new(), Vec::new()));

/// Record the overlaid displays (main thread, on startup and every change).
pub(crate) fn set_displays(displays: Vec<DisplayStatus>, unplaced_zones: Vec<UnplacedZone>) {
    *DISPLAYS.lock().unwrap_or_else(|e| e.into_inner()) = (displays, unplaced_zones);
}

/// Overlaid display rects in scene pixels, in `/admin/status` order.
pub(crate) fn display_rects() -> Vec<tze_hud_scene::Rect> {
    DISPLAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .0
        .iter()
        .map(|d| tze_hud_scene::Rect::new(d.x as f32, d.y as f32, d.width as f32, d.height as f32))
        .collect()
}

/// The name of display `index` in `/admin/status` order, if connected.
pub(super) fn display_name(index: usize) -> Option<String> {
    DISPLAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .0
        .get(index)
        .map(|d| d.name.clone())
}

fn displays_json() -> (Value, Value) {
    let (mut displays, unplaced) = DISPLAYS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let probe = WINDOW_STATE_PROBE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(probe) = probe {
        let states = probe();
        for display in &mut displays {
            display.window_state = states.get(&display.name).copied();
        }
    }
    (json!(displays), json!(unplaced))
}

/// `role`'s recorded outcome, `NotApplicable` until one is set.
pub(crate) fn hotkey(role: ChordRole) -> HotkeyStatus {
    HOTKEYS.lock().unwrap_or_else(|e| e.into_inner())[slot(role)].clone()
}

/// Set by the installed dev app after two confirmed observations.
pub static DEV_LAG: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(false));

static BUILD_INFO: OnceLock<BuildInfo> = OnceLock::new();
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Record the build identity (first call wins) and the process start time.
pub fn set_build_info(info: BuildInfo) {
    process_start();
    let _ = BUILD_INFO.set(info);
}

/// Full git SHA of this build, `"unknown"` before [`set_build_info`].
pub(crate) fn build_sha() -> String {
    BUILD_INFO
        .get()
        .map_or_else(|| "unknown".to_owned(), |b| b.sha.clone())
}

/// The release channel this build came from (`dev`, `stable`, …),
/// `"dev"` before [`set_build_info`].
pub(crate) fn build_channel() -> String {
    BUILD_INFO
        .get()
        .map_or_else(|| "dev".to_owned(), |b| b.channel.clone())
}

/// `<channel>-<sha7>`, how toasts name this build.
pub(crate) fn build_label() -> String {
    BUILD_INFO.get().map_or_else(
        || "unknown".to_owned(),
        |b| super::update::label(&b.channel, &b.sha),
    )
}

/// Process start, as far as this crate can tell: the first time it is asked.
pub(crate) fn process_start() -> Instant {
    *PROCESS_START.get_or_init(Instant::now)
}

/// Active compositor adapter identity used to match DXGI video memory queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GpuAdapterIdentity {
    pub luid: Option<(u32, i32)>,
    pub vendor: u32,
    pub device: u32,
}

static GPU_ADAPTER: Mutex<Option<GpuAdapterIdentity>> = Mutex::new(None);

/// Record the active compositor adapter identity for DXGI VRAM matching.
pub(crate) fn set_gpu_adapter(info: &tze_hud_compositor::CompositorAdapterInfo) {
    *GPU_ADAPTER.lock().unwrap_or_else(|e| e.into_inner()) = Some(GpuAdapterIdentity {
        luid: None,
        vendor: info.vendor,
        device: info.device,
    });
}

#[cfg(any(target_os = "windows", test))]
type DxgiCandidate = ((u32, i32), u32, u32);

/// Match the active compositor adapter against enumerated DXGI adapters.
/// Prefers an exact LUID match; otherwise requires a unique non-zero PCI
/// vendor+device match. Never falls back to an arbitrary adapter.
#[cfg(any(target_os = "windows", test))]
fn match_dxgi_adapter(target: GpuAdapterIdentity, candidates: &[DxgiCandidate]) -> Option<usize> {
    let unique = |pred: &dyn Fn(&DxgiCandidate) -> bool| {
        let mut it = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| pred(c))
            .map(|(i, _)| i);
        let first = it.next()?;
        it.next().is_none().then_some(first)
    };
    if let Some(luid) = target.luid {
        return unique(&|(cand_luid, _, _)| *cand_luid == luid);
    }
    if target.vendor == 0 || target.device == 0 {
        return None;
    }
    unique(&|(_, v, d)| *v == target.vendor && *d == target.device)
}

#[derive(Default)]
struct ProcessCost {
    working_set_bytes: Option<u64>,
    private_bytes: Option<u64>,
    gpu_local_bytes: Option<u64>,
    threads: Option<u32>,
    timer_resolution_us: Option<u32>,
}

/// CPU seconds (user + kernel) consumed by this process so far.
fn process_cpu_secs() -> Option<f64> {
    imp::process_cpu_us().map(|us| us as f64 / 1e6)
}

#[cfg(target_os = "linux")]
mod imp {
    use super::ProcessCost;

    pub(super) fn process_cpu_us() -> Option<u64> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid out-pointer; `CLOCK_PROCESS_CPUTIME_ID` is standard on Linux.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
        (rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0)
            .then(|| (ts.tv_sec as u64).saturating_mul(1_000_000) + (ts.tv_nsec as u64) / 1_000)
    }

    pub(super) fn process_cost() -> ProcessCost {
        let kb = |l: &str| {
            l.split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
                .map(|k| k.saturating_mul(1024))
        };
        let mut cost = ProcessCost::default();
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
            return cost;
        };
        let mut vm_data = None;
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                cost.working_set_bytes = kb(line);
            } else if line.starts_with("RssAnon:") {
                cost.private_bytes = kb(line);
            } else if line.starts_with("VmData:") {
                vm_data = kb(line);
            } else if line.starts_with("Threads:") {
                cost.threads = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
            }
        }
        cost.private_bytes = cost.private_bytes.or(vm_data);
        cost
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{GPU_ADAPTER, ProcessCost, match_dxgi_adapter};
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
        DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory1,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessTimes,
    };
    use windows::core::Interface;

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryTimerResolution(min: *mut u32, max: *mut u32, cur: *mut u32) -> i32;
    }

    pub(super) fn process_cpu_us() -> Option<u64> {
        let raw = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let (mut created, mut exited, mut kernel, mut user) = Default::default();
        // SAFETY: the pseudo-handle is always valid and the out-pointers are live locals.
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        }
        .ok()?;
        Some(raw(kernel).saturating_add(raw(user)) / 10)
    }

    fn memory_bytes() -> (Option<u64>, Option<u64>) {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        // SAFETY: `pmc.cb` matches `PROCESS_MEMORY_COUNTERS_EX`.
        let ok = unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                pmc.cb,
            )
        }
        .is_ok();
        if ok {
            (
                Some(pmc.WorkingSetSize as u64),
                Some(pmc.PrivateUsage as u64),
            )
        } else {
            (None, None)
        }
    }

    fn thread_count() -> Option<u32> {
        struct OwnedHandle(HANDLE);
        impl Drop for OwnedHandle {
            fn drop(&mut self) {
                // SAFETY: `self.0` came from `CreateToolhelp32Snapshot`.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
        // SAFETY: snapshot handle is closed by `OwnedHandle`.
        let snap = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?);
        let pid = unsafe { GetCurrentProcessId() };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: `entry.dwSize` is initialized and `snap.0` is valid.
        if unsafe { Process32FirstW(snap.0, &mut entry) }.is_err() {
            return None;
        }
        loop {
            if entry.th32ProcessID == pid {
                return Some(entry.cntThreads);
            }
            if unsafe { Process32NextW(snap.0, &mut entry) }.is_err() {
                return None;
            }
        }
    }

    fn timer_resolution_us() -> Option<u32> {
        let (mut min, mut max, mut cur) = (0_u32, 0_u32, 0_u32);
        // SAFETY: out-pointers are valid locals.
        let status = unsafe { NtQueryTimerResolution(&mut min, &mut max, &mut cur) };
        (status >= 0 && cur > 0).then(|| cur.saturating_add(5) / 10)
    }

    fn gpu_local_bytes() -> Option<u64> {
        let target = (*GPU_ADAPTER.lock().unwrap_or_else(|e| e.into_inner()))?;
        // SAFETY: DXGI factory creation has no preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        let (mut adapters, mut candidates) = (Vec::new(), Vec::new());
        for i in 0_u32.. {
            // SAFETY: `i` enumerates adapters until `DXGI_ERROR_NOT_FOUND`.
            match unsafe { factory.EnumAdapters1(i) } {
                Ok(adapter) => {
                    let desc = unsafe { adapter.GetDesc1() }.ok()?;
                    candidates.push((
                        (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart),
                        desc.VendorId,
                        desc.DeviceId,
                    ));
                    adapters.push(adapter);
                }
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => return None,
            }
        }
        let idx = match_dxgi_adapter(target, &candidates)?;
        let adapter3: IDXGIAdapter3 = adapters[idx].cast().ok()?;
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: `adapter3` is valid and `info` is a live out-pointer.
        unsafe { adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }
            .ok()?;
        Some(info.CurrentUsage)
    }

    pub(super) fn process_cost() -> ProcessCost {
        let (working_set_bytes, private_bytes) = memory_bytes();
        ProcessCost {
            working_set_bytes,
            private_bytes,
            gpu_local_bytes: gpu_local_bytes(),
            threads: thread_count(),
            timer_resolution_us: timer_resolution_us(),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod imp {
    use super::ProcessCost;
    pub(super) fn process_cpu_us() -> Option<u64> {
        None
    }
    pub(super) fn process_cost() -> ProcessCost {
        ProcessCost::default()
    }
}

/// What `/admin/status` reads from. Cheap to clone.
#[derive(Clone)]
pub(crate) struct StatusSource {
    pub scene: Option<Arc<tokio::sync::Mutex<tze_hud_scene::SceneGraph>>>,
    pub portals: Option<tze_hud_mcp::PortalHandle>,
    /// Live MCP session scopes behind `sessions`.
    pub sessions: Option<Arc<tze_hud_mcp::scopes::Scopes>>,
    pub startup: Option<crate::operator::diagnostics::StartupDiagnostics>,
    pub agents: SharedAgents,
    pub binds: Arc<Mutex<Vec<SocketAddr>>>,
    pub safe_mode: Arc<AtomicBool>,
    pub presents: Option<Arc<IdleEfficiencyCounters>>,
    /// One admin-only UI snapshot (null blocks without a windowed runtime).
    pub surfaces: Option<crate::operator::surface_status::SurfaceProbe>,
    /// Log file served by `/admin/logs`.
    pub log_path: std::path::PathBuf,
    /// Compositor capture channel behind `/admin/screenshot`.
    pub capture: Option<crate::operator::screenshot::CaptureEndpoint>,
    /// Relaunch behind `POST /admin/restart`.
    pub restart: Option<crate::operator::handoff::RestartHandle>,
    /// Self-update behind `POST /admin/update`.
    pub update: Option<crate::operator::update::UpdateHandle>,
    /// First-run pairing behind `POST /pair`.
    pub pairing: Option<Arc<crate::pairing::Pairing>>,
    /// Windows Firewall check behind `tailnet_inbound`.
    pub firewall: Arc<crate::firewall::FirewallProbe>,
    /// Live design tokens behind `config_reload`.
    pub(crate) appearance: Option<Arc<crate::appearance::Appearance>>,
}

/// Window over which `cpu_pct_2s` is sampled.
pub(crate) const CPU_SAMPLE: Duration = Duration::from_secs(2);

fn pct(cpu_delta: f64, wall_delta: f64) -> Value {
    if wall_delta > 0.0 {
        json!((cpu_delta / wall_delta * 100.0 * 10.0).round() / 10.0)
    } else {
        Value::Null
    }
}

impl StatusSource {
    /// Each live MCP session: agent, label and how much it holds (zones,
    /// widgets and portals).
    async fn sessions_json(&self) -> Vec<Value> {
        let Some(sessions) = &self.sessions else {
            return Vec::new();
        };
        let live = sessions.list();
        let mut held: Vec<usize> = match &self.scene {
            Some(scene) => {
                let scene = scene.lock().await;
                live.iter()
                    .map(|s| {
                        let h = scene.scope_holdings(&s.namespace);
                        h.zones + h.widgets + h.callouts
                    })
                    .collect()
            }
            None => vec![0; live.len()],
        };
        if let Some(hub) = self.portals.as_ref().and_then(|p| p.hub.lock().ok()) {
            for (count, s) in held.iter_mut().zip(&live) {
                *count += hub.list(&s.namespace).len();
            }
        }
        let mut primaries = Vec::new();
        let mut siblings = HashMap::new();
        for (s, holdings) in live.into_iter().zip(held) {
            let row = json!({
                "agent": s.agent,
                "label": s.label,
                "holdings": holdings,
                "last_call_ms": s.last_call_ms,
                "state": s.presence.map(|presence| presence.state),
                "reason": s.presence.and_then(|presence| presence.reason),
                "since_ms": s.presence.map(|presence| presence.since_ms),
            });
            if let Some(parent) = s.parent_namespace {
                siblings.insert(parent, row);
            } else {
                primaries.push((s.namespace, row));
            }
        }
        primaries
            .into_iter()
            .map(|(namespace, mut row)| {
                if let Some(sibling) = siblings.remove(&namespace) {
                    row["sibling"] = sibling;
                }
                row
            })
            .collect()
    }

    /// Build the status object. With `sample_cpu`, sleeps [`CPU_SAMPLE`] to
    /// measure `cpu_pct_2s` (percent of one core over the window); without
    /// it, answers at once with `cpu_pct_2s` null (polling harnesses).
    pub(crate) async fn render(&self, sample_cpu: bool) -> Value {
        let (cpu0, t0) = (process_cpu_secs(), Instant::now());
        if sample_cpu {
            tokio::time::sleep(CPU_SAMPLE).await;
        }
        let (cpu1, t1) = (process_cpu_secs(), Instant::now());
        let cpu_pct_2s = match (cpu0, cpu1) {
            (Some(a), Some(b)) if sample_cpu => pct(b - a, (t1 - t0).as_secs_f64()),
            _ => Value::Null,
        };
        let uptime = process_start().elapsed();
        let cpu_pct_avg = cpu1.map_or(Value::Null, |c| pct(c, uptime.as_secs_f64()));
        let build = BUILD_INFO.get();
        let agents: Vec<Value> = self
            .agents
            .load()
            .summaries()
            .into_iter()
            .map(|(id, admin)| json!({"id": id, "admin": admin}))
            .collect();
        let binds: Vec<String> = self
            .binds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(ToString::to_string)
            .collect();
        // COM enumeration is slow on a cache miss; keep it off the async workers.
        let firewall = Arc::clone(&self.firewall);
        let tailnet_inbound = tokio::task::spawn_blocking(move || firewall.current())
            .await
            .unwrap_or_else(|e| crate::firewall::TailnetInbound::Unknown {
                error: e.to_string(),
            });
        let (displays, unplaced_zones) = displays_json();
        // Read off the async workers: the probe may wait briefly for the scene.
        let surfaces = match self.surfaces.clone() {
            Some(probe) => tokio::task::spawn_blocking(move || probe.read())
                .await
                .unwrap_or_default(),
            None => Default::default(),
        };
        let (holdings, warnings) = crate::operator::diagnostics::render(
            self.scene.as_ref(),
            self.portals.as_ref(),
            self.startup.as_ref(),
        );
        let sessions = self.sessions_json().await;
        let mut status = json!({
            "holdings": holdings,
            // Live MCP sessions, so a leaked scope is visible.
            "sessions": sessions,
            "warnings": warnings,
            "version": env!("CARGO_PKG_VERSION"),
            "sha": build.map_or("unknown", |b| b.sha.as_str()),
            "channel": build.map_or("local", |b| b.channel.as_str()),
            "pid": std::process::id(),
            "uptime_s": uptime.as_secs(),
            "binds": binds,
            "remote_agents": self.pairing.as_ref().is_none_or(|p| p.remote.is_on()),
            // Whether Windows Firewall lets remote agents reach the tailnet bind.
            "tailnet_inbound": tailnet_inbound.to_json(),
            "agents": agents,
            "safe_mode": self.safe_mode.load(Ordering::Relaxed),
            "tray": tray_status(),
            "panel_display": surfaces.panel_display,
            "session_locked": session_locked(),
            "safe_mode_hotkey": hotkey(ChordRole::Pause).to_json_for(ChordRole::Pause),
            "panel_hotkey": hotkey(ChordRole::Panel).to_json_for(ChordRole::Panel),
            "pairing_hotkey": hotkey(ChordRole::Pairing).to_json_for(ChordRole::Pairing),
            "answer_hotkey": hotkey(ChordRole::Answer).to_json_for(ChordRole::Answer),
            "hide_hotkey": hotkey(ChordRole::Hide).to_json_for(ChordRole::Hide),
            // Hide from screen capture: null off Windows.
            "capture_exclusion": crate::capture_exclusion::status(),
            "displays": displays,
            "unplaced_zones": unplaced_zones,
            "frames_presented": self.presents.as_ref().map(|c| c.snapshot().presents),
            // Milliseconds since the last presented frame: a settle signal.
            "idle_since_ms": self.presents.as_ref().map(|c| c.idle_since_ms()),
            // Portal UI state for out-of-process validation (admin only).
            "portals": surfaces.portals,
            "notifications": surfaces.notifications,
            "widgets": surfaces.widgets,
            "link_launches": surfaces.link_launches,
            "window_activations": surfaces.window_activations,
            "cursor": surfaces.cursor,
            "link_feedback": surfaces.link_feedback,
            "clipboard_writes": crate::clipboard::writes(),
            // The pairing card's drawn controls and copy feedback, never its text.
            "system_card": self.pairing.as_ref().map_or(Value::Null, |p| p.card_status()),
            "cpu_pct_2s": cpu_pct_2s,
            "cpu_pct_avg": cpu_pct_avg,
            // Outcome of the last update attempt: null, or {ok, sha, error}.
            "last_update": self
                .update
                .as_ref()
                .map_or(Value::Null, |u| u.last_json()),
            // Outcome of the last restart that did not hand over (a successful
            // one ends this process): null, or {ok, pid, error}.
            "last_restart": self
                .restart
                .as_ref()
                .map_or(Value::Null, |r| r.last_json()),
            // The last `[design_tokens]` reload from the config file that
            // changed something or failed: null, or {ok, error?, at_ms}.
            "config_reload": self
                .appearance
                .as_ref()
                .and_then(|a| a.reload_status())
                .map_or(Value::Null, |s| json!(s)),
            // The Windows preferences the tokens follow:
            // {text_scale, caret_blink_ms, caret_timeout_ms}; null without a config.
            "os_prefs": self
                .appearance
                .as_ref()
                .map_or(Value::Null, |a| a.os_prefs_json()),
        });
        // The last live visual-only widget bundle reload from `<config_dir>/widgets/`:
        // null, or {ok, error?, at_ms}.
        status["widget_reload"] = self
            .appearance
            .as_ref()
            .and_then(|a| a.widget_reload_status())
            .map_or(Value::Null, |s| json!(s));
        status["owner_away"] = owner_away();
        if let Some(dock) = surfaces.dock {
            status["dock"] = dock;
        }
        status["cost"] = self.render_cost().1;
        status
    }

    /// Lightweight non-waking cost snapshot for `GET /admin/status?cost_only=1`.
    /// Reads only atomics and OS process metrics — no sleep, no scene/hub lock,
    /// no `WINDOW_STATE_PROBE`, no `spawn_blocking`.
    pub(crate) fn render_cost_only(&self) -> Value {
        let build = BUILD_INFO.get();
        let (sample_monotonic_us, cost) = self.render_cost();
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "sha": build.map_or("unknown", |b| b.sha.as_str()),
            "pid": std::process::id(),
            "uptime_s": sample_monotonic_us / 1_000_000,
            "cost": cost,
        })
    }

    fn render_cost(&self) -> (u64, Value) {
        let (snap, raw_mouse, by_display) = self.presents.as_deref().map_or_else(
            || (Default::default(), 0, std::collections::BTreeMap::new()),
            IdleEfficiencyCounters::cost_snapshot,
        );
        let presents_total = by_display
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add);
        let proc_cost = imp::process_cost();
        let fine_timer_active = crate::windowed::fine_timer_active();
        let cpu_us = imp::process_cpu_us();
        let sample_monotonic_us =
            u64::try_from(process_start().elapsed().as_micros()).unwrap_or(u64::MAX);
        let cost = json!({
            "sample_monotonic_us": sample_monotonic_us,
            "cpu_us": cpu_us,
            "working_set_bytes": proc_cost.working_set_bytes,
            "private_bytes": proc_cost.private_bytes,
            "gpu_local_bytes": proc_cost.gpu_local_bytes,
            "threads": proc_cost.threads,
            "fine_timer_active": fine_timer_active,
            "timer_resolution_us": proc_cost.timer_resolution_us,
            "wakeups": {
                "main": snap.main_loop_wakeups,
                "compositor": snap.compositor_loop_wakeups,
                "raw_mouse": raw_mouse,
                "excluded_os": snap.excluded_operating_system_wakeups,
                "excluded_sampler": snap.excluded_sampler_wakeups,
                "by_source": snap.sources,
            },
            "presents": {
                "total": presents_total,
                "by_display": by_display,
            },
            "gpu_submissions": snap.gpu_queue_submissions,
            "surface_acquisitions": snap.surface_acquisitions,
            "publish_to_present_ms": Value::Null,
        });
        (sample_monotonic_us, cost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> HotkeyStatus {
        HotkeyStatus::Failed {
            chord: "Ctrl+Shift+F12".into(),
            reason: "already in use".into(),
        }
    }

    #[test]
    fn hotkey_status_json_and_banner() {
        let ok = HotkeyStatus::Registered {
            chord: "Ctrl+Shift+F12".into(),
        };
        assert_eq!(
            ok.to_json(),
            json!({"chord": "Ctrl+Shift+F12", "registered": true, "error": null})
        );
        assert_eq!(
            failed().to_json(),
            json!({"chord": "Ctrl+Shift+F12", "registered": false, "error": "already in use"})
        );
        assert_eq!(HotkeyStatus::NotApplicable.to_json(), Value::Null);
        let pending = HotkeyStatus::Pending {
            chord: "Ctrl+Shift+F12".into(),
        };
        assert_eq!(
            pending.to_json(),
            json!({"chord": "Ctrl+Shift+F12", "registered": null, "error": null})
        );
        assert!(
            pending
                .banner_line(ChordRole::Pause)
                .unwrap()
                .contains("pending")
        );
        assert!(
            HotkeyStatus::NotApplicable
                .banner_line(ChordRole::Pause)
                .is_none()
        );
        assert!(
            ok.banner_line(ChordRole::Pause)
                .unwrap()
                .contains("Ctrl+Shift+F12 pauses agents")
        );
        let answer = HotkeyStatus::Registered {
            chord: "Ctrl+Shift+F9".into(),
        };
        assert!(
            answer
                .banner_line(ChordRole::Answer)
                .unwrap()
                .contains("Ctrl+Shift+F9 focuses")
        );
        let line = failed().banner_line(ChordRole::Pause).unwrap();
        assert!(line.contains("NOT registered") && line.contains("already in use"));
        assert!(line.contains("use the tray icon's Pause"));
        assert_eq!(
            failed().to_json_for(ChordRole::Pause)["error"],
            "already in use; use the tray icon's Pause"
        );
        // R5.1 S6: a refused hide chord names the panel and tray paths.
        let hide = HotkeyStatus::Failed {
            chord: "Ctrl+Shift+F8".into(),
            reason: "already in use".into(),
        };
        let line = hide.banner_line(ChordRole::Hide).unwrap();
        assert!(
            line.contains("hide") && line.contains("NOT registered"),
            "{line}"
        );
        assert!(line.contains("use Hide all in the panel or tray"), "{line}");
        assert_eq!(
            hide.to_json_for(ChordRole::Hide),
            json!({"chord": "Ctrl+Shift+F8", "registered": false, "error": "already in use"})
        );
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(tray_status(), Value::Null);
            assert!(!session_locked());
            assert_eq!(owner_away(), Value::Null);
            assert_eq!(crate::capture_exclusion::status(), Value::Null);
        }
    }

    /// A role whose default another role took explicitly reports
    /// registered:false with the keys to change; bound roles report nothing.
    #[test]
    fn an_unbound_default_reports_why() {
        let mut chords = HudChords::default();
        chords.set(ChordRole::Answer, chords.hide);
        chords.unbind(ChordRole::Hide);
        assert_eq!(unbound_status(&chords, ChordRole::Answer), None);
        let status = unbound_status(&chords, ChordRole::Hide).unwrap();
        assert_eq!(
            status.to_json_for(ChordRole::Hide),
            json!({
                "chord": "Ctrl+Shift+F8",
                "registered": false,
                "error": "not bound: Ctrl+Shift+F8 is runtime.answer_hotkey; set runtime.hide_hotkey to bind one"
            })
        );
        assert!(
            status
                .banner_line(ChordRole::Hide)
                .unwrap()
                .contains("NOT registered (not bound")
        );
    }

    #[tokio::test]
    async fn hotkey_status_updates_after_pending() {
        let chord = || "Ctrl+Shift+F12".to_string();
        let pending = HotkeyStatus::Pending { chord: chord() };
        let ok = HotkeyStatus::Registered { chord: chord() };
        // Single test owns the global to avoid cross-test races.
        let pause = ChordRole::Pause;
        set_hotkey(pause, pending.clone());
        assert_eq!(hotkey(pause), pending);
        set_hotkey(pause, ok.clone());
        assert_eq!(hotkey(pause), ok);
        // Roles are independent slots.
        let answer = HotkeyStatus::Registered {
            chord: "Ctrl+Shift+F9".into(),
        };
        set_hotkey(ChordRole::Answer, answer.clone());
        assert_eq!(hotkey(ChordRole::Answer), answer);
        assert_eq!(hotkey(pause), ok);
        set_hotkey(ChordRole::Answer, HotkeyStatus::NotApplicable);
        assert_eq!(hotkey(ChordRole::Panel), HotkeyStatus::NotApplicable);
        // Late report: the starter's receiver is gone, so the thread records it.
        set_hotkey(pause, pending.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        report_outcome(&tx, pause, failed());
        assert_eq!(hotkey(pause), failed());
        // Receiver alive: the outcome is delivered, not recorded.
        let (tx, rx) = std::sync::mpsc::channel();
        report_outcome(&tx, pause, ok.clone());
        assert_eq!(rx.recv().unwrap(), (pause, ok.clone()));
        assert_eq!(hotkey(pause), failed());
        set_hotkey(pause, ok.clone());
        // A late Pending never downgrades a definitive outcome.
        set_hotkey(pause, pending.clone());
        assert_eq!(hotkey(pause), ok);
        set_hotkey(pause, failed());
        assert_eq!(hotkey(pause), failed());
        use crate::shell::control_panel::row::Section;
        let input = crate::shell::control_panel::InputSection::new(
            crate::shell::control_panel::chords::ChordControl::new(Default::default(), None),
            false,
            None,
        );
        let row = input
            .rows()
            .await
            .into_iter()
            .find(|row| row.id == "input.pause_chord")
            .unwrap();
        assert!(row.detail.unwrap().contains("use the tray icon's Pause"));
        set_hotkey(pause, HotkeyStatus::NotApplicable);
    }

    #[test]
    fn dxgi_adapter_matching_is_strict_and_never_falls_back() {
        let candidates = [
            ((10, 0), 0x8086, 0x9a49),
            ((20, 0), 0x10de, 0x2684),
            ((30, 0), 0x10de, 0x2684),
        ];
        // Exact LUID disambiguates identical dual GPUs.
        let by_luid = GpuAdapterIdentity {
            luid: Some((30, 0)),
            vendor: 0x10de,
            device: 0x2684,
        };
        assert_eq!(match_dxgi_adapter(by_luid, &candidates), Some(2));
        // Unique PCI vendor+device matches cleanly.
        let unique_pci = GpuAdapterIdentity {
            luid: None,
            vendor: 0x8086,
            device: 0x9a49,
        };
        assert_eq!(match_dxgi_adapter(unique_pci, &candidates), Some(0));
        // Ambiguous duplicate PCI without LUID returns None (no arbitrary fallback).
        let dup_pci = GpuAdapterIdentity {
            luid: None,
            vendor: 0x10de,
            device: 0x2684,
        };
        assert_eq!(match_dxgi_adapter(dup_pci, &candidates), None);
        // Zero or unmatched vendor/device returns None.
        assert_eq!(
            match_dxgi_adapter(
                GpuAdapterIdentity {
                    luid: None,
                    vendor: 0,
                    device: 0
                },
                &candidates
            ),
            None
        );
        assert_eq!(
            match_dxgi_adapter(
                GpuAdapterIdentity {
                    luid: None,
                    vendor: 0x1002,
                    device: 0x744c
                },
                &candidates
            ),
            None
        );
    }
}
