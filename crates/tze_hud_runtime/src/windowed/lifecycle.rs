#[cfg(test)]
use std::collections::VecDeque;
#[cfg(test)]
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use winit::window::Window;

use tze_hud_input::{
    DragPhase, PointerEvent, PointerEventKind, PortalRect, PortalWindowTokens, hit_affordance,
};
use tze_hud_scene::HitResult;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::ZoneInteractionKind;
use tze_hud_telemetry::{
    ConstrainedProfileIdentity, EfficiencyGpuCounters, EfficiencyPacingIdentity,
    EfficiencyPacingMode, EfficiencyRendererIdentity, EfficiencyRuntimeIdentity,
    EfficiencyScenarioIdentity, EfficiencyViewport, EfficiencyWakeupCounters, EfficiencyWindowMode,
    QUIESCENT_EFFICIENCY_SCHEMA_VERSION, QUIESCENT_INTERVAL_MIN_MS, QUIESCENT_SCENARIO_NAME,
    QUIESCENT_SCENARIO_VERSION, QUIESCENT_SETTLING_MIN_MS, QuiescentEfficiencyArtifact,
    QuiescentEfficiencyValidation, QuiescentMeasurementStatus,
};

use crate::window::WindowMode;

use super::portal::{
    DragRelease, DragTarget, PortalResizePointerOutcome, PrimaryDragGesture,
    apply_drag_handle_pointer_event, apply_portal_resize_pointer_event, drag_feedback_target,
    reconcile_drag_feedback,
};
use super::window_go_to::GoToOrigin;
use super::{WindowedQuiescentEfficiencyConfig, WinitApp};

#[cfg(target_os = "windows")]
pub(super) fn hwnd_for_window(window: &Window) -> Option<windows::Win32::Foundation::HWND> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return None;
    };
    Some(HWND(handle.hwnd.get() as *mut c_void))
}

// Native capture history is retained until its matching application edge is
// delivered. This domain is UI-thread-only; no app/scene pointer crosses FFI.
#[cfg(any(target_os = "windows", test))]
#[derive(Default)]
pub(super) struct ChromeCaptureLedger {
    faulted: bool,
    next_install: u64,
    next_frame: u64,
    app_armed: Option<(u64, std::rc::Rc<ChromeCapturePress>)>,
    last_retired: bool,
    installs: Vec<ChromeCaptureInstall>,
    active: Vec<ChromeCaptureReceipt>,
    completed: std::collections::VecDeque<ChromeCaptureReceipt>,
}

#[cfg(any(target_os = "windows", test))]
struct ChromeCaptureInstall {
    nonce: u64,
    window: winit::window::WindowId,
    enabled: bool,
    generation: u64,
    native: Option<std::rc::Rc<ChromeCapturePress>>,
    app: Option<std::rc::Rc<ChromeCapturePress>>,
    permit: bool,
    /// Native edges omitted from the bounded receipt queue still owe inert
    /// application delivery. None is counter exhaustion: never reauthorize it.
    quarantined_edges: Option<u64>,
}

#[cfg(any(target_os = "windows", test))]
struct ChromeCapturePress {
    generation: u64,
    cancelled: std::cell::Cell<bool>,
    finished: std::cell::Cell<bool>,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone)]
struct ChromeCaptureReceipt {
    frame: u64,
    nonce: u64,
    window: winit::window::WindowId,
    down: bool,
    token: Option<std::rc::Rc<ChromeCapturePress>>,
    consumed: bool,
}

#[cfg(any(target_os = "windows", test))]
impl ChromeCaptureLedger {
    const MAX_INSTALLATIONS: usize = 64;
    const MAX_RECEIPTS: usize = 256;

    pub(super) fn fault(&mut self) {
        self.faulted = true;
        for install in &mut self.installs {
            install.permit = false;
            for token in install.native.iter().chain(install.app.iter()) {
                token.cancelled.set(true);
            }
        }
        for receipt in self.active.iter().chain(self.completed.iter()) {
            if let Some(token) = &receipt.token {
                token.cancelled.set(true);
            }
        }
    }

    pub(super) fn install(&mut self, window: winit::window::WindowId) -> Option<u64> {
        self.prune();
        if self.faulted || self.installs.len() == Self::MAX_INSTALLATIONS {
            self.fault();
            return None;
        }
        let Some(nonce) = self.next_install.checked_add(1) else {
            self.fault();
            return None;
        };
        self.next_install = nonce;
        self.installs.push(ChromeCaptureInstall {
            nonce,
            window,
            enabled: true,
            generation: 0,
            native: None,
            app: None,
            permit: false,
            quarantined_edges: Some(0),
        });
        Some(nonce)
    }

    pub(super) fn begin(&mut self, nonce: u64, down: bool) -> Option<u64> {
        let i = self
            .installs
            .iter()
            .position(|s| s.nonce == nonce && s.enabled)?;
        if self.faulted || self.has_quarantined_edges(self.installs[i].window) {
            self.quarantine_edge(i);
            return None;
        }
        if self.active.len() + self.completed.len() >= Self::MAX_RECEIPTS {
            self.fault();
            self.quarantine_edge(i);
            return None;
        }
        let Some(frame) = self.next_frame.checked_add(1) else {
            self.fault();
            self.quarantine_edge(i);
            return None;
        };
        if down {
            let Some(generation) = self.installs[i].generation.checked_add(1) else {
                self.fault();
                self.quarantine_edge(i);
                return None;
            };
            let install = &mut self.installs[i];
            if let Some(previous) = &install.native {
                if !previous.finished.get() {
                    previous.cancelled.set(true);
                }
            }
            install.generation = generation;
            install.native = Some(std::rc::Rc::new(ChromeCapturePress {
                generation,
                cancelled: std::cell::Cell::new(false),
                finished: std::cell::Cell::new(false),
            }));
        }
        self.next_frame = frame;
        let install = &self.installs[i];
        self.active.push(ChromeCaptureReceipt {
            frame,
            nonce,
            window: install.window,
            down,
            token: install.native.clone(),
            consumed: false,
        });
        Some(frame)
    }

    pub(super) fn complete(&mut self, frame: u64) {
        let Some(i) = self.active.iter().position(|r| r.frame == frame) else {
            self.fault();
            return;
        };
        let receipt = self.active.remove(i);
        if !receipt.consumed {
            self.completed.push_back(receipt);
        }
        self.prune();
    }

    pub(super) fn consume(&mut self, window: winit::window::WindowId, down: bool) -> bool {
        self.last_retired = false;
        let pending = self.completed.iter().position(|r| r.window == window);
        let active = self
            .active
            .iter()
            .rposition(|r| r.window == window && !r.consumed);
        if pending.is_some() && active.is_some() {
            // Ambiguous delivery cannot authorize either press. It still
            // retires one matching, now-cancelled edge: that application event
            // has arrived and must not leave phantom debt behind recovery.
            self.fault();
        }
        let receipt = if let Some(i) = pending.filter(|&i| self.completed[i].down == down) {
            self.completed.remove(i).expect("selected receipt exists")
        } else if let Some(i) = active.filter(|&i| self.active[i].down == down) {
            self.active[i].consumed = true;
            self.active[i].clone()
        } else if self.consume_quarantined_edge(window) {
            return false;
        } else {
            // Keep a differently directed receipt for its actual application
            // edge. Removing it here could lend a future receipt to stale input.
            self.fault();
            return false;
        };
        let Some(i) = self.installs.iter().position(|s| s.nonce == receipt.nonce) else {
            self.fault();
            return false;
        };
        if !self.installs[i].enabled {
            self.last_retired = true;
            self.prune();
            return false;
        }
        self.installs[i].permit = false;
        if self.faulted || self.has_quarantined_edges(window) {
            return false;
        }
        let Some(token) = receipt.token else {
            return false;
        };
        if token.cancelled.get() || token.finished.get() {
            return false;
        }
        if down {
            // Only one physical left press is application-armed. Old tokens
            // retain their history, but cannot later clear the newer press.
            for install in &mut self.installs {
                install.app = None;
            }
            self.installs[i].app = Some(token.clone());
            self.app_armed = Some((receipt.nonce, token));
            self.installs[i].permit = true;
        } else if self.app_armed.as_ref().is_some_and(|(nonce, armed)| {
            *nonce == receipt.nonce
                && std::rc::Rc::ptr_eq(armed, &token)
                && armed.generation == token.generation
        }) {
            token.finished.set(true);
            self.installs[i].app = None;
            self.app_armed = None;
            self.installs[i].permit = true;
        }
        self.installs[i].permit
    }

    pub(super) fn lose(&mut self, nonce: u64) -> bool {
        let Some(install) = self.installs.iter_mut().find(|s| s.nonce == nonce) else {
            return false;
        };
        let Some(token) = &install.native else {
            return false;
        };
        if token.finished.get() || token.cancelled.replace(true) {
            return false;
        }
        install.permit = false;
        true
    }

    pub(super) fn permit(&self, window: winit::window::WindowId) -> bool {
        !self.faulted
            && !self.has_quarantined_edges(window)
            && self
                .installs
                .iter()
                .rev()
                .find(|s| s.window == window && s.enabled)
                .is_some_and(|s| s.permit && s.app.as_ref().is_none_or(|t| !t.cancelled.get()))
    }

    pub(super) fn take_cancel(&mut self, window: winit::window::WindowId) -> bool {
        let Some((nonce, token)) = &self.app_armed else {
            return false;
        };
        if !self
            .installs
            .iter()
            .any(|s| s.nonce == *nonce && s.window == window)
            || (!self.faulted && !token.cancelled.get())
        {
            return false;
        }
        let nonce = *nonce;
        self.app_armed = None;
        if let Some(install) = self.installs.iter_mut().find(|s| s.nonce == nonce) {
            install.app = None;
            install.permit = false;
        }
        self.prune();
        true
    }

    pub(super) fn finish_synthetic(&mut self, window: winit::window::WindowId) {
        let Some((nonce, token)) = &self.app_armed else {
            return;
        };
        if !self
            .installs
            .iter()
            .any(|s| s.nonce == *nonce && s.window == window)
        {
            return;
        }
        token.finished.set(true);
        let nonce = *nonce;
        self.app_armed = None;
        if let Some(install) = self.installs.iter_mut().find(|s| s.nonce == nonce) {
            install.app = None;
        }
    }

    pub(super) fn retire(&mut self, nonce: u64) {
        if let Some(install) = self.installs.iter_mut().find(|s| s.nonce == nonce) {
            install.enabled = false;
            install.permit = false;
            for token in install.native.iter().chain(install.app.iter()) {
                token.cancelled.set(true);
            }
        }
        for receipt in self
            .active
            .iter()
            .chain(self.completed.iter())
            .filter(|r| r.nonce == nonce)
        {
            if let Some(token) = &receipt.token {
                token.cancelled.set(true);
            }
        }
        self.prune();
    }

    /// Between event-loop turns, cancel desynchronized presses while retaining
    /// their unmatched delivery history. Winit may still hold application edges.
    /// Installation and frame identities remain monotonic; every old press
    /// stays cancelled, including a held press whose Up arrives later.
    pub(super) fn recover(&mut self) -> bool {
        if !self.faulted || !self.active.is_empty() {
            return false;
        }
        self.fault();
        self.app_armed = None;
        for install in &mut self.installs {
            install.app = None;
            install.permit = false;
        }
        self.faulted = false;
        self.prune();
        true
    }

    fn quarantine_edge(&mut self, install: usize) {
        let install = &mut self.installs[install];
        install.quarantined_edges = install.quarantined_edges.and_then(|n| n.checked_add(1));
        install.permit = false;
    }

    fn has_quarantined_edges(&self, window: winit::window::WindowId) -> bool {
        self.installs
            .iter()
            .any(|install| install.window == window && install.quarantined_edges != Some(0))
    }

    fn consume_quarantined_edge(&mut self, window: winit::window::WindowId) -> bool {
        let Some(install) = self
            .installs
            .iter_mut()
            .find(|install| install.window == window && install.quarantined_edges != Some(0))
        else {
            return false;
        };
        install.quarantined_edges = install.quarantined_edges.map(|n| n - 1);
        self.last_retired = !install.enabled;
        self.prune();
        true
    }

    fn prune(&mut self) {
        self.installs.retain(|s| {
            s.enabled
                || s.app.is_some()
                || s.quarantined_edges != Some(0)
                || self.active.iter().any(|r| r.nonce == s.nonce)
                || self.completed.iter().any(|r| r.nonce == s.nonce)
        });
    }
}

#[cfg(any(target_os = "windows", test))]
std::thread_local! {
    static CHROME_NATIVE_OWNER: std::cell::RefCell<ChromeNativeOwner> =
        std::cell::RefCell::new(ChromeNativeOwner::default());
    static CHROME_NATIVE_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CHROME_NATIVE_FAULT_NOTIFIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(any(target_os = "windows", test))]
#[derive(Default)]
struct ChromeNativeOwner {
    ledger: ChromeCaptureLedger,
    app_edge: Option<bool>,
    fault_delivered: bool,
    #[cfg(target_os = "windows")]
    focus_origin: FocusOrigin,
    #[cfg(target_os = "windows")]
    registrations: Vec<std::rc::Weak<ChromeNativeRegistration>>,
}

// Exactly one raw Rc reference belongs to a successful native registration.
// This object deliberately stores no Arc<Window> or pointer to runtime state.
#[cfg(target_os = "windows")]
struct ChromeNativeRegistration {
    hwnd: windows::Win32::Foundation::HWND,
    nonce: u64,
    installed: std::cell::Cell<bool>,
    remove_attempted: std::cell::Cell<bool>,
    expected_normal_release: std::cell::Cell<bool>,
    overlay: bool,
    wake: tze_hud_scene::render_wake::RenderWakeNotifier,
}

#[cfg(target_os = "windows")]
const CHROME_CAPTURE_SUBCLASS_ID: usize = 0x545a4348;

#[cfg(any(target_os = "windows", test))]
fn chrome_native_fault() {
    let first = CHROME_NATIVE_FAULT.with(|fault| !fault.replace(true));
    let wakes = CHROME_NATIVE_OWNER.with(|owner| {
        let Ok(mut owner) = owner.try_borrow_mut() else {
            return Vec::new();
        };
        owner.ledger.fault();
        #[cfg(target_os = "windows")]
        let wakes = owner
            .registrations
            .iter()
            .filter_map(std::rc::Weak::upgrade)
            .map(|registration| registration.wake.clone())
            .collect::<Vec<_>>();
        #[cfg(not(target_os = "windows"))]
        let wakes: Vec<tze_hud_scene::render_wake::RenderWakeNotifier> = Vec::new();
        wakes
    });
    if first {
        tracing::error!(
            "notification capture history unavailable; notification actions paused until resynchronized"
        );
    }
    if !wakes.is_empty() && CHROME_NATIVE_FAULT_NOTIFIED.with(|notified| !notified.replace(true)) {
        for wake in wakes {
            wake.notify();
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn chrome_native_update<T>(update: impl FnOnce(&mut ChromeCaptureLedger) -> T) -> Option<T> {
    let result = CHROME_NATIVE_OWNER.with(|owner| {
        let Ok(mut owner) = owner.try_borrow_mut() else {
            return None;
        };
        if CHROME_NATIVE_FAULT.with(std::cell::Cell::get) {
            owner.ledger.fault();
        }
        let result = update(&mut owner.ledger);
        Some((result, owner.ledger.faulted))
    });
    match result {
        Some((result, faulted)) => {
            if faulted {
                chrome_native_fault();
            }
            Some(result)
        }
        None => {
            chrome_native_fault();
            None
        }
    }
}

#[cfg(target_os = "windows")]
fn chrome_native_loss(registration: &ChromeNativeRegistration) {
    if chrome_native_update(|ledger| ledger.lose(registration.nonce)).unwrap_or(false) {
        registration.wake.notify();
    }
}

#[cfg(any(target_os = "windows", test))]
fn overlay_extended_style(style: u32) -> u32 {
    // Win32 WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, and WS_EX_APPWINDOW.
    const REQUIRED: u32 = 0x0800_0080;
    const APP_WINDOW: u32 = 0x0004_0000;
    (style | REQUIRED) & !APP_WINDOW
}

#[cfg(any(target_os = "windows", test))]
fn overlay_extended_style_ready(style: u32) -> bool {
    style == overlay_extended_style(style)
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn chrome_capture_subclass(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
    _subclass_id: usize,
    ref_data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_CANCELMODE, WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_NCDESTROY,
    };
    let ptr = ref_data as *const ChromeNativeRegistration;
    // SAFETY: successful SetWindowSubclass owns a raw strong reference until
    // confirmed detach or WM_NCDESTROY. A callback retains its own reference
    // across DefSubclassProc, including nested destruction/removal.
    let registration = unsafe {
        std::rc::Rc::increment_strong_count(ptr);
        std::rc::Rc::from_raw(ptr)
    };
    if registration.overlay {
        use windows::Win32::Foundation::LRESULT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, MA_NOACTIVATE, STYLESTRUCT, WM_MOUSEACTIVATE, WM_STYLECHANGING,
        };
        if message == WM_MOUSEACTIVATE {
            // Deliver the click without automatic activation. The ordinary
            // pointer path explicitly focuses only a successfully hit text
            // field, after releasing scene locks and recording the origin.
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if message == WM_STYLECHANGING && wparam.0 as i32 == GWL_EXSTYLE.0 && lparam.0 != 0 {
            // winit regenerates the entire exstyle on cursor-hittest changes.
            // Preserve this policy before application, leaving all proposed
            // TRANSPARENT/LAYERED and other bits intact. No runtime lock here.
            // SAFETY: WM_STYLECHANGING supplies a live writable STYLESTRUCT.
            unsafe {
                let style = &mut (*(lparam.0 as *mut STYLESTRUCT)).styleNew;
                *style = overlay_extended_style(*style);
            }
        }
    }
    let edge = match message {
        WM_LBUTTONDOWN => Some(true),
        WM_LBUTTONUP => Some(false),
        _ => None,
    };
    let frame = edge.and_then(|down| {
        chrome_native_update(|ledger| ledger.begin(registration.nonce, down)).flatten()
    });
    let normal_up = message == WM_LBUTTONUP
        && unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() } == hwnd
        && chrome_native_update(|ledger| {
            ledger
                .installs
                .iter()
                .find(|s| s.nonce == registration.nonce && s.enabled)
                .and_then(|s| s.native.as_ref())
                .is_some_and(|token| !token.cancelled.get() && !token.finished.get())
        })
        .unwrap_or(false);
    // This saved value scopes nested Up forwarding independently. No mutable
    // registry/RefCell borrow is held while calling winit's native procedure.
    let previous_expected = if message == WM_LBUTTONUP {
        Some(registration.expected_normal_release.replace(normal_up))
    } else {
        None
    };
    if message == WM_CAPTURECHANGED && lparam.0 != hwnd.0 as isize {
        let expected = lparam.0 == 0 && registration.expected_normal_release.replace(false);
        if !expected {
            chrome_native_loss(&registration);
        }
    } else if message == WM_CANCELMODE {
        chrome_native_loss(&registration);
    }
    if message == WM_NCDESTROY {
        let _ = chrome_native_update(|ledger| ledger.retire(registration.nonce));
        if registration.installed.replace(false) {
            if !registration.remove_attempted.replace(true) {
                // Destruction is terminal even if this final removal refuses.
                unsafe {
                    let _ = RemoveWindowSubclass(
                        hwnd,
                        Some(chrome_capture_subclass),
                        CHROME_CAPTURE_SUBCLASS_ID,
                    );
                }
            }
            // SAFETY: release only the installed ownership reference. The
            // callback's temporary strong reference remains live below.
            unsafe {
                drop(std::rc::Rc::from_raw(ptr));
            }
        }
    }
    if CHROME_NATIVE_FAULT.with(std::cell::Cell::get)
        && CHROME_NATIVE_FAULT_NOTIFIED.with(|notified| !notified.replace(true))
    {
        // A reentrant borrow refusal may not have obtained the owner list.
        // The callback's retained registration still provides a safe wake.
        registration.wake.notify();
    }
    // SAFETY: pass the original message unchanged to the next native owner.
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if let Some(previous) = previous_expected {
        registration.expected_normal_release.set(previous);
    }
    if let Some(frame) = frame {
        let _ = chrome_native_update(|ledger| ledger.complete(frame));
    }
    result
}

#[cfg(target_os = "windows")]
fn remove_chrome_registration(registration: &std::rc::Rc<ChromeNativeRegistration>) {
    use windows::Win32::UI::Shell::{GetWindowSubclass, RemoveWindowSubclass};
    let _ = chrome_native_update(|ledger| ledger.retire(registration.nonce));
    if !registration.installed.get() || registration.remove_attempted.replace(true) {
        return;
    }
    // HWND can be reused. Never remove a replacement installation merely
    // because the numeric handle and subclass id happen to match.
    let mut current_data = 0usize;
    let same_registration = unsafe {
        GetWindowSubclass(
            registration.hwnd,
            Some(chrome_capture_subclass),
            CHROME_CAPTURE_SUBCLASS_ID,
            Some(&mut current_data),
        )
    }
    .as_bool()
        && current_data == std::rc::Rc::as_ptr(registration) as usize;
    if !same_registration {
        chrome_native_fault();
        return; // Keep the disabled raw owner valid; replaced refdata may retain it until process exit.
    }
    // SAFETY: all callers run on the window-owning winit UI thread, with a
    // retained registration reference and confirmed original native identity.
    let removed = unsafe {
        RemoveWindowSubclass(
            registration.hwnd,
            Some(chrome_capture_subclass),
            CHROME_CAPTURE_SUBCLASS_ID,
        )
    }
    .as_bool();
    if removed {
        if registration.installed.replace(false) {
            // SAFETY: confirmed removal ends the single raw installed owner.
            unsafe {
                drop(std::rc::Rc::from_raw(std::rc::Rc::as_ptr(registration)));
            }
        }
    } else {
        // Keep the disabled raw owner valid until its destruction callback or process exit. No retry
        // from scope Drop, no free while native code can still call refdata.
        tracing::error!(
            "notification capture observer detach refused; disabled state retained until window destruction"
        );
    }
}

#[cfg(test)]
std::thread_local! {
    static CHROME_CAPTURE_UNDER_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn chrome_capture_under_test() -> bool {
    CHROME_CAPTURE_UNDER_TEST.with(std::cell::Cell::get)
}

/// Inject only the native message boundary; application routing, authorization
/// and callback delivery below remain the production implementations.
#[cfg(test)]
pub(super) struct ChromeCaptureTestScope {
    nonce: u64,
}

#[cfg(test)]
impl ChromeCaptureTestScope {
    pub(super) fn new(window: winit::window::WindowId) -> Self {
        assert!(!CHROME_CAPTURE_UNDER_TEST.with(|active| active.replace(true)));
        CHROME_NATIVE_OWNER.with(|owner| *owner.borrow_mut() = ChromeNativeOwner::default());
        CHROME_NATIVE_FAULT.with(|fault| fault.set(false));
        CHROME_NATIVE_FAULT_NOTIFIED.with(|fault| fault.set(false));
        Self {
            nonce: chrome_native_update(|ledger| ledger.install(window))
                .flatten()
                .unwrap(),
        }
    }

    pub(super) fn begin(&self, down: bool) -> Option<u64> {
        chrome_native_update(|ledger| ledger.begin(self.nonce, down)).flatten()
    }

    pub(super) fn complete(&self, frame: Option<u64>) {
        if let Some(frame) = frame {
            chrome_native_update(|ledger| ledger.complete(frame)).unwrap();
        }
    }

    pub(super) fn lose(&self) {
        assert!(chrome_native_update(|ledger| ledger.lose(self.nonce)).unwrap());
    }

    pub(super) fn healthy(&self) -> bool {
        !CHROME_NATIVE_FAULT.with(std::cell::Cell::get)
    }
}

#[cfg(test)]
impl Drop for ChromeCaptureTestScope {
    fn drop(&mut self) {
        CHROME_CAPTURE_UNDER_TEST.with(|active| active.set(false));
        CHROME_NATIVE_OWNER.with(|owner| *owner.borrow_mut() = ChromeNativeOwner::default());
        CHROME_NATIVE_FAULT.with(|fault| fault.set(false));
        CHROME_NATIVE_FAULT_NOTIFIED.with(|fault| fault.set(false));
    }
}

/// Application delivery scope; native callbacks may update tokens, but never
/// borrow the application's state. Retired-window edges do not release a newer
/// HUD press. Faulted current edges still forward unrelated pointer input.
pub(super) struct ChromeAppEdge {
    retired: bool,
    #[cfg(any(target_os = "windows", test))]
    previous: Option<bool>,
}

impl ChromeAppEdge {
    pub(super) fn begin(window: winit::window::WindowId, down: bool) -> Self {
        #[cfg(all(test, not(target_os = "windows")))]
        if !chrome_capture_under_test() {
            return Self {
                retired: false,
                previous: None,
            };
        }
        #[cfg(any(target_os = "windows", test))]
        {
            let result = CHROME_NATIVE_OWNER.with(|owner| {
                let Ok(mut owner) = owner.try_borrow_mut() else {
                    return None;
                };
                if CHROME_NATIVE_FAULT.with(std::cell::Cell::get) {
                    owner.ledger.fault();
                }
                let permit = owner.ledger.consume(window, down);
                let retired = owner.ledger.last_retired;
                let previous = owner.app_edge.replace(permit);
                Some((retired, previous, owner.ledger.faulted))
            });
            if let Some((retired, previous, faulted)) = result {
                if faulted {
                    chrome_native_fault();
                }
                Self { retired, previous }
            } else {
                chrome_native_fault();
                Self {
                    retired: false,
                    previous: None,
                }
            }
        }
        #[cfg(not(any(target_os = "windows", test)))]
        {
            let _ = (window, down);
            Self { retired: false }
        }
    }

    pub(super) fn retired(&self) -> bool {
        self.retired
    }
}

impl Drop for ChromeAppEdge {
    fn drop(&mut self) {
        #[cfg(any(target_os = "windows", test))]
        CHROME_NATIVE_OWNER.with(|owner| {
            if let Ok(mut owner) = owner.try_borrow_mut() {
                owner.app_edge = self.previous;
            } else {
                CHROME_NATIVE_FAULT.with(|fault| fault.set(true));
            }
        });
    }
}

fn native_chrome_permits(window: Option<winit::window::WindowId>) -> bool {
    #[cfg(all(test, not(target_os = "windows")))]
    if !chrome_capture_under_test() {
        return true;
    }
    #[cfg(any(target_os = "windows", test))]
    {
        if CHROME_NATIVE_FAULT.with(std::cell::Cell::get) {
            return false;
        }
        CHROME_NATIVE_OWNER.with(|owner| {
            owner.try_borrow().ok().is_some_and(|owner| {
                owner
                    .app_edge
                    .unwrap_or_else(|| window.is_some_and(|window| owner.ledger.permit(window)))
            })
        })
    }
    #[cfg(not(any(target_os = "windows", test)))]
    {
        let _ = window;
        true
    }
}

/// Hover needs an installed observer, not an already armed press. A missing
/// or retired observer stays inert even after another window resynchronizes.
fn native_chrome_available(window: Option<winit::window::WindowId>) -> bool {
    #[cfg(all(test, not(target_os = "windows")))]
    if !chrome_capture_under_test() {
        return true;
    }
    #[cfg(any(target_os = "windows", test))]
    {
        !CHROME_NATIVE_FAULT.with(std::cell::Cell::get)
            && CHROME_NATIVE_OWNER.with(|owner| {
                owner.try_borrow().ok().is_some_and(|owner| {
                    !owner.ledger.faulted
                        && !window.is_some_and(|window| owner.ledger.has_quarantined_edges(window))
                        && owner.ledger.active.len() + owner.ledger.completed.len()
                            < ChromeCaptureLedger::MAX_RECEIPTS
                        && owner
                            .ledger
                            .installs
                            .iter()
                            .any(|install| install.enabled && Some(install.window) == window)
                })
            })
    }
    #[cfg(not(any(target_os = "windows", test)))]
    {
        let _ = window;
        true
    }
}

/// Only called at the between-turn settle boundary, after fault cancellation
/// reached the scene. No native delivery or application edge may be in flight.
fn native_chrome_recover() {
    #[cfg(any(target_os = "windows", test))]
    if CHROME_NATIVE_FAULT.with(std::cell::Cell::get) {
        let recovered = CHROME_NATIVE_OWNER.with(|owner| {
            let Ok(mut owner) = owner.try_borrow_mut() else {
                return false;
            };
            owner.ledger.fault();
            if !owner.fault_delivered || owner.app_edge.is_some() || !owner.ledger.recover() {
                return false;
            }
            owner.fault_delivered = false;
            true
        });
        if recovered {
            CHROME_NATIVE_FAULT.with(|fault| fault.set(false));
            CHROME_NATIVE_FAULT_NOTIFIED.with(|notified| notified.set(false));
            tracing::info!(
                "notification capture fault cleared; cancelled delivery history retained"
            );
        }
    }
}

fn native_chrome_take_cancel(window: Option<winit::window::WindowId>) -> bool {
    #[cfg(any(target_os = "windows", test))]
    {
        let result = CHROME_NATIVE_OWNER.with(|owner| {
            let Ok(mut owner) = owner.try_borrow_mut() else {
                return None;
            };
            let faulted = CHROME_NATIVE_FAULT.with(std::cell::Cell::get);
            let fault = faulted && !owner.fault_delivered;
            owner.fault_delivered |= faulted;
            Some(window.is_some_and(|window| owner.ledger.take_cancel(window)) || fault)
        });
        result.unwrap_or_else(|| {
            chrome_native_fault();
            true
        })
    }
    #[cfg(not(any(target_os = "windows", test)))]
    {
        let _ = window;
        false
    }
}

fn native_chrome_finish_synthetic(window: Option<winit::window::WindowId>) {
    #[cfg(any(target_os = "windows", test))]
    if let Some(window) = window {
        let _ = chrome_native_update(|ledger| ledger.finish_synthetic(window));
    }
    #[cfg(not(any(target_os = "windows", test)))]
    let _ = window;
}

/// A temporary construction owner; it contains no Window reference/cycle.
/// Successful publication hands native lifetime to the outer runtime scope.
pub(super) struct ChromeWindowObserver {
    #[cfg(target_os = "windows")]
    registration: Option<std::rc::Rc<ChromeNativeRegistration>>,
    published: bool,
}

impl ChromeWindowObserver {
    pub(super) fn install(
        window: &Window,
        wake: tze_hud_scene::render_wake::RenderWakeNotifier,
        overlay: bool,
    ) -> Self {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::Shell::SetWindowSubclass;
            let Some(hwnd) = hwnd_for_window(window) else {
                chrome_native_fault();
                return Self {
                    registration: None,
                    published: false,
                };
            };
            // Failed native removals retain their installed raw owners even
            // after ledger debt is empty. Bound those registrations as well.
            let admitted = CHROME_NATIVE_OWNER.with(|owner| {
                let Ok(mut owner) = owner.try_borrow_mut() else {
                    return false;
                };
                owner.registrations.retain(|r| r.strong_count() > 0);
                owner.registrations.len() < ChromeCaptureLedger::MAX_INSTALLATIONS
            });
            if !admitted {
                chrome_native_fault();
                return Self {
                    registration: None,
                    published: false,
                };
            }
            let Some(nonce) = chrome_native_update(|ledger| ledger.install(window.id())).flatten()
            else {
                return Self {
                    registration: None,
                    published: false,
                };
            };
            let registration = std::rc::Rc::new(ChromeNativeRegistration {
                hwnd,
                nonce,
                installed: std::cell::Cell::new(false),
                remove_attempted: std::cell::Cell::new(false),
                expected_normal_release: std::cell::Cell::new(false),
                overlay,
                wake,
            });
            let raw = std::rc::Rc::into_raw(registration.clone());
            // SAFETY: this UI-thread-created window is live, and raw owns one
            // stable strong reference for the installed callback's refdata.
            let installed = unsafe {
                SetWindowSubclass(
                    hwnd,
                    Some(chrome_capture_subclass),
                    CHROME_CAPTURE_SUBCLASS_ID,
                    raw as usize,
                )
            }
            .as_bool();
            if !installed {
                unsafe {
                    drop(std::rc::Rc::from_raw(raw));
                }
                let _ = chrome_native_update(|ledger| ledger.retire(nonce));
                chrome_native_fault();
                return Self {
                    registration: None,
                    published: false,
                };
            }
            registration.installed.set(true);
            let registered = CHROME_NATIVE_OWNER.with(|owner| {
                if let Ok(mut owner) = owner.try_borrow_mut() {
                    owner
                        .registrations
                        .push(std::rc::Rc::downgrade(&registration));
                    true
                } else {
                    false
                }
            });
            if !registered {
                chrome_native_fault();
                remove_chrome_registration(&registration);
                return Self {
                    registration: None,
                    published: false,
                };
            }
            if overlay {
                use windows::Win32::UI::WindowsAndMessaging::{
                    GWL_EXSTYLE, GetWindowLongW, SetWindowLongW,
                };
                // SAFETY: this live HWND belongs to the current UI thread;
                // the installed subclass reapplies the policy on later rewrites.
                unsafe {
                    let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                    SetWindowLongW(hwnd, GWL_EXSTYLE, overlay_extended_style(style) as i32);
                }
            }
            Self {
                registration: Some(registration),
                published: false,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (window, wake, overlay);
            Self { published: false }
        }
    }

    /// A Windows overlay stays hidden if its native overlay styles could
    /// not be installed. Fullscreen and other platforms retain their policy.
    pub(super) fn activation_ready(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongW};
            self.registration.as_ref().is_some_and(|registration| {
                !registration.overlay
                    || unsafe {
                        overlay_extended_style_ready(
                            GetWindowLongW(registration.hwnd, GWL_EXSTYLE) as u32
                        )
                    }
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            true
        }
    }

    pub(super) fn publish(mut self) {
        self.published = true;
    }
}

impl Drop for ChromeWindowObserver {
    fn drop(&mut self) {
        if !self.published {
            #[cfg(target_os = "windows")]
            if let Some(registration) = &self.registration {
                remove_chrome_registration(registration);
            }
        }
    }
}

pub(super) fn remove_chrome_observer(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        let hwnd = hwnd_for_window(window);
        let registrations = CHROME_NATIVE_OWNER.with(|owner| {
            owner.try_borrow().ok().map(|owner| {
                owner
                    .registrations
                    .iter()
                    .filter_map(std::rc::Weak::upgrade)
                    .filter(|registration| Some(registration.hwnd) == hwnd)
                    .collect::<Vec<_>>()
            })
        });
        if let Some(registrations) = registrations {
            for registration in registrations {
                remove_chrome_registration(&registration);
            }
        } else {
            chrome_native_fault();
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

pub(super) fn disable_all_chrome_observers() {
    #[cfg(target_os = "windows")]
    {
        let registrations = CHROME_NATIVE_OWNER.with(|owner| {
            owner.try_borrow().ok().map(|owner| {
                owner
                    .registrations
                    .iter()
                    .filter_map(std::rc::Weak::upgrade)
                    .collect::<Vec<_>>()
            })
        });
        if let Some(registrations) = registrations {
            for registration in registrations {
                let _ = chrome_native_update(|ledger| ledger.retire(registration.nonce));
            }
        } else {
            chrome_native_fault();
        }
    }
}

/// Declared after WinitApp and before run_app: Drop runs before app/window
/// fields on an EventLoopError or startup unwind. Normal return detaches early.
pub(super) struct ChromeObserverScope {
    detached: bool,
    _ui_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl ChromeObserverScope {
    pub(super) fn new() -> Self {
        Self {
            detached: false,
            _ui_thread: std::marker::PhantomData,
        }
    }
    pub(super) fn detach(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        #[cfg(target_os = "windows")]
        {
            let registrations = CHROME_NATIVE_OWNER.with(|owner| {
                owner.try_borrow().ok().map(|owner| {
                    owner
                        .registrations
                        .iter()
                        .filter_map(std::rc::Weak::upgrade)
                        .collect::<Vec<_>>()
                })
            });
            if let Some(registrations) = registrations {
                for registration in registrations {
                    remove_chrome_registration(&registration);
                }
            } else {
                chrome_native_fault();
            }
        }
    }
}

impl Drop for ChromeObserverScope {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ForegroundLockTimeoutAttempt {
    previous_timeout: Option<u32>,
    lock_cleared: bool,
    lock_restored: Option<bool>,
}

#[cfg(any(target_os = "windows", test))]
impl ForegroundLockTimeoutAttempt {
    fn setting_may_be_left_altered(self) -> bool {
        self.lock_cleared && self.lock_restored != Some(true)
    }
}

/// Run focus acquisition while the foreground-lock timeout is temporarily zero.
///
/// The prior value must be captured before it is changed. If the capture fails,
/// the caller keeps its normal focus path rather than risk leaving a system-wide
/// setting altered without a value to restore.
#[cfg(any(target_os = "windows", test))]
fn with_temporary_foreground_lock_timeout<T>(
    read_timeout: impl FnOnce() -> Option<u32>,
    mut set_timeout: impl FnMut(u32) -> bool,
    focus: impl FnOnce() -> T,
) -> (T, ForegroundLockTimeoutAttempt) {
    let previous_timeout = read_timeout();
    let lock_cleared = match previous_timeout {
        Some(0) => true,
        Some(_) => set_timeout(0),
        None => false,
    };
    let focus_result = focus();
    let lock_restored = match previous_timeout {
        Some(0) => Some(true),
        Some(timeout) => Some(set_timeout(timeout)),
        None => None,
    };

    (
        focus_result,
        ForegroundLockTimeoutAttempt {
            previous_timeout,
            lock_cleared,
            lock_restored,
        },
    )
}

#[cfg(target_os = "windows")]
fn read_foreground_lock_timeout() -> Option<u32> {
    use std::ffi::c_void;
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETFOREGROUNDLOCKTIMEOUT, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut timeout = 0;
    // SAFETY: The caller is on the event-loop thread. This reads the current
    // foreground-lock timeout and has no persistent or broadcast side effect.
    unsafe {
        SystemParametersInfoW(
            SPI_GETFOREGROUNDLOCKTIMEOUT,
            0,
            Some(&mut timeout as *mut u32 as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        .then_some(timeout)
    }
}

#[cfg(target_os = "windows")]
fn set_foreground_lock_timeout(timeout: u32) -> bool {
    use std::ffi::c_void;
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_SETFOREGROUNDLOCKTIMEOUT, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    // SAFETY: SPI_SETFOREGROUNDLOCKTIMEOUT reads its value from pvParam. The
    // zero flags keep this temporary change out of the user profile and avoid a
    // WM_SETTINGCHANGE broadcast.
    unsafe {
        SystemParametersInfoW(
            SPI_SETFOREGROUNDLOCKTIMEOUT,
            0,
            Some(timeout as usize as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    }
}

/// Whether `window` has keyboard focus now. On Windows this asks the OS
/// directly (winit's focus flag lags `SetForegroundWindow`).
pub(super) fn window_is_foreground(window: &Window) -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        // SAFETY: GetForegroundWindow takes no arguments and only reads.
        let foreground = unsafe { GetForegroundWindow() };
        hwnd_for_window(window).is_some_and(|hwnd| hwnd == foreground)
    }
    #[cfg(not(target_os = "windows"))]
    {
        window.has_focus()
    }
}

/// The current foreground window, so focus can be handed back later.
#[cfg(target_os = "windows")]
pub(super) fn foreground_window() -> Option<isize> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    // SAFETY: GetForegroundWindow takes no arguments and only reads.
    let foreground = unsafe { GetForegroundWindow() };
    (!foreground.0.is_null()).then_some(foreground.0 as isize)
}

/// One outer focus take, shared by composer, panel and card keyboard focus.
/// Nested HUD takes keep the original app; a later explicit take from another
/// app starts a new session. Nontext pointer input never enters this state.
#[cfg(any(target_os = "windows", test))]
#[derive(Default)]
struct FocusOrigin {
    previous: Option<isize>,
}

#[cfg(any(target_os = "windows", test))]
impl FocusOrigin {
    fn acquire(&mut self, foreground: Option<isize>, owned: bool) {
        if !owned {
            self.previous = foreground;
        }
    }

    fn leave(&mut self, still_owned: bool) -> Option<isize> {
        self.previous.take().filter(|_| still_owned)
    }

    /// A tray-started visit returns to the window sampled at the click, or
    /// leaves focus to Windows when there was none.
    fn redirect(&mut self, origin: Option<isize>) {
        self.previous = origin;
    }
}

#[cfg(target_os = "windows")]
fn owns_foreground(owner: &ChromeNativeOwner, foreground: Option<isize>) -> bool {
    owner
        .registrations
        .iter()
        .filter_map(std::rc::Weak::upgrade)
        .any(|registration| {
            registration.installed.get() && Some(registration.hwnd.0 as isize) == foreground
        })
}

#[cfg(target_os = "windows")]
pub(super) fn hud_owned_foreground(foreground: Option<isize>) -> bool {
    CHROME_NATIVE_OWNER.with(|owner| {
        owner
            .try_borrow()
            .is_ok_and(|owner| owns_foreground(&owner, foreground))
    })
}

pub(super) fn hud_owns_foreground() -> bool {
    #[cfg(target_os = "windows")]
    {
        hud_owned_foreground(foreground_window())
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Resolve the tray origin before taking focus, so a native tray menu in
/// front of an existing HUD visit cannot replace that visit's original app.
pub(super) fn tray_focus_return(
    source: crate::shell::control_panel::TrayFocusOrigin,
) -> Option<isize> {
    use crate::shell::control_panel::TrayFocusOrigin;

    match source {
        #[cfg(any(target_os = "windows", test))]
        TrayFocusOrigin::Replace(origin) => origin,
        TrayFocusOrigin::Preserve => {
            #[cfg(target_os = "windows")]
            return CHROME_NATIVE_OWNER
                .with(|owner| owner.try_borrow().ok()?.focus_origin.previous);
            #[cfg(not(target_os = "windows"))]
            None
        }
    }
}

/// A tray-started visit returns to the app sampled before the tray took focus.
pub(super) fn redirect_focus_return(origin: Option<isize>) {
    #[cfg(target_os = "windows")]
    {
        CHROME_NATIVE_OWNER.with(|owner| {
            if let Ok(mut owner) = owner.try_borrow_mut() {
                owner.focus_origin.redirect(origin);
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = origin;
}

/// Return focus only on an explicit outer HUD exit, and only if one of our
/// live primary/secondary HWNDs still holds it. A third-app switch wins.
pub(super) fn restore_foreground() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{IsWindow, SetForegroundWindow};
        let foreground = foreground_window();
        let previous = CHROME_NATIVE_OWNER.with(|owner| {
            let mut owner = owner.try_borrow_mut().ok()?;
            let owned = owns_foreground(&owner, foreground);
            owner.focus_origin.leave(owned)
        });
        if let Some(previous) = previous {
            let previous = HWND(previous as *mut std::ffi::c_void);
            // SAFETY: this saved HWND is queried before use; closure leaves
            // focus with Windows. No native call runs inside the owner borrow.
            if unsafe { IsWindow(previous) }.as_bool() {
                let _ = unsafe { SetForegroundWindow(previous) };
            }
        }
    }
}

pub(super) fn focus_window_for_text_input(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        let foreground = foreground_window();
        let recorded = CHROME_NATIVE_OWNER.with(|owner| {
            let Ok(mut owner) = owner.try_borrow_mut() else {
                return false;
            };
            let owned = owns_foreground(&owner, foreground);
            owner.focus_origin.acquire(foreground, owned);
            true
        });
        if !recorded {
            return;
        }
    }
    window.focus_window();
    window.set_ime_allowed(true);

    #[cfg(target_os = "windows")]
    if let Some(hwnd) = hwnd_for_window(window) {
        use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
        acquire_window_foreground(
            hwnd,
            |_, _| true,
            || {
                // SAFETY: This is the overlay's live HWND on the winit thread.
                let _ = unsafe { SetFocus(hwnd) };
            },
        );
    }
}

/// Foreground acquisition shared by text focus and the card's native handoff.
/// Text-only focus and IME steps belong to the caller. The guard can allow
/// this HWND after the first raise attempt.
#[cfg(target_os = "windows")]
pub(super) fn acquire_window_foreground(
    hwnd: windows::Win32::Foundation::HWND,
    may_continue: impl Fn(bool, windows::Win32::Foundation::HWND) -> bool,
    after_raise: impl FnOnce(),
) -> bool {
    use windows::Win32::Foundation::{FALSE, TRUE};
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };

    // This topmost, taskbar-hidden overlay can be denied foreground activation
    // even following an input gesture. Attach to the current foreground thread
    // and temporarily clear the lock timeout without saving or broadcasting it.
    // SAFETY: The caller supplies an overlay HWND owned by this winit thread.
    // AttachThreadInput is paired and never attaches to the destination app.
    unsafe {
        if !may_continue(false, GetForegroundWindow()) {
            return false;
        }
        let _ = BringWindowToTop(hwnd);
        let fg = GetForegroundWindow();
        let our_thread = GetCurrentThreadId();
        let fg_thread = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let attach_required = fg_thread != 0 && fg_thread != our_thread;
        let attached = attach_required && {
            let current = GetForegroundWindow();
            may_continue(true, current)
                && current == fg
                && AttachThreadInput(our_thread, fg_thread, TRUE).as_bool()
        };

        // The first write attempts the temporary change. Once attempted, its
        // matching cleanup still runs if the owner has moved focus meanwhile.
        let mut timeout_write_attempted = false;
        let (sfw, timeout_attempt) = with_temporary_foreground_lock_timeout(
            read_foreground_lock_timeout,
            |timeout| {
                if !timeout_write_attempted && !may_continue(true, GetForegroundWindow()) {
                    return false;
                }
                timeout_write_attempted = true;
                set_foreground_lock_timeout(timeout)
            },
            || {
                if !may_continue(true, GetForegroundWindow()) {
                    return false;
                }
                let sfw = SetForegroundWindow(hwnd).as_bool();
                after_raise();
                sfw
            },
        );
        if attached {
            let _ = AttachThreadInput(our_thread, fg_thread, FALSE);
        }

        let timeout_may_be_left_altered = timeout_attempt.setting_may_be_left_altered();
        let fg_after = GetForegroundWindow();
        if !sfw || (attach_required && !attached) || timeout_may_be_left_altered {
            crate::diag::diag_write(&format!(
                "FOCUS-WARN: foreground focus repair incomplete for overlay \
                 hwnd={:?} fg_before={:?} attached={} attach_required={} \
                 prev_lock_timeout={:?} lock_cleared={} lock_restored={:?} \
                 timeout_may_be_left_altered={} set_foreground_window={} \
                 fg_after={:?} fg_after_is_ours={}",
                hwnd.0,
                fg.0,
                attached,
                attach_required,
                timeout_attempt.previous_timeout,
                timeout_attempt.lock_cleared,
                timeout_attempt.lock_restored,
                timeout_may_be_left_altered,
                sfw,
                fg_after.0,
                fg_after == hwnd,
            ));
        }
        may_continue(true, fg_after) && fg_after == hwnd
    }
}

pub(super) fn discard_foreground_origin() {
    #[cfg(target_os = "windows")]
    CHROME_NATIVE_OWNER.with(|owner| {
        if let Ok(mut owner) = owner.try_borrow_mut() {
            owner.focus_origin.redirect(None);
        }
    });
}

pub(super) fn begin_os_mouse_capture(window: &Window) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;

        if let Some(hwnd) = hwnd_for_window(window) {
            // SAFETY: The HWND is owned by this winit window on the event-loop thread.
            unsafe {
                let _ = SetCapture(hwnd);
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
    }
}

pub(super) fn end_os_mouse_capture() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;

        // SAFETY: Releases mouse capture for the current thread if held.
        unsafe {
            let _ = ReleaseCapture();
        }
    }
}

pub(super) fn left_mouse_button_is_physically_down() -> Option<bool> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};

        // SAFETY: GetAsyncKeyState reads the current global key state.
        let state = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) };
        Some((state & 0x8000u16 as i16) != 0)
    }

    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Physical Shift state across processes: an unfocused `WS_EX_NOACTIVATE`
/// Windows overlay does not receive `ModifiersChanged` when Shift was pressed
/// while another app owned keyboard focus.
pub(super) fn shift_key_is_physically_down() -> Option<bool> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};

        // SAFETY: GetAsyncKeyState reads the current global key state.
        let state = unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) };
        Some((state & 0x8000u16 as i16) != 0)
    }

    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

pub(super) fn read_windows_clipboard_text() -> Option<String> {
    crate::clipboard::read_text().ok().flatten()
}

/// Drive the drag-handle long-press state machine for a single pointer event.
///
/// Must be called while both the `SharedState` lock **and** the inner scene
/// `Mutex<SceneGraph>` are held (i.e., inside the lock block in
/// [`WinitApp::enqueue_pointer_event`]).
///
/// Returns `Some(DragReleasedData)` when a drag completes and the caller must
/// persist the new geometry after releasing the locks.  Returns `None` for all
/// other outcomes (including in-flight moves, which are written directly to
/// `scene.tiles`).
///
/// ## Hysteresis and click-focus coexistence
///
/// The state machine uses a 250 ms long-press threshold (mouse/pointer) or 1000 ms
/// (touch) before activating the drag.  A quick press-release cycle (tap/click)
/// never reaches the `Activated` phase and therefore does not interfere with the
/// click-to-focus path wired in [`WinitApp::enqueue_pointer_event`].
/// Time budget for the main-thread interactive-feedback lock acquisition
/// (an active drag move or a live resize step).
///
/// Sized at roughly one 60 fps frame: long enough to outlast the compositor's
/// per-frame scene-lock hold (it releases at the Stage-4 `drop(scene)` every
/// frame), short enough that a pathological lock holder cannot stall the UI
/// thread for more than a frame before we fall back to dropping the update.
pub(super) const INTERACTION_LOCK_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(12);

/// Bounded-spin acquisition of a [`tokio::sync::Mutex`] from the synchronous
/// main (UI) thread.
///
/// The main-thread input path only ever uses `try_lock` — it must not `.await`
/// (it is not async) and must not `blocking_lock` (that panics inside an async
/// runtime context).  For interactive gestures, dropping the local feedback on
/// a single contended `try_lock` is exactly what makes a dragged window jump in
/// bursts instead of tracking the pointer, and makes a `Ctrl+`/`-` resize step
/// silently no-op — both violations of the local-feedback-first contract.
///
/// This retries `try_lock`, yielding to the scheduler so the current holder
/// (the compositor render thread or a publish handler) can finish, until it
/// succeeds or `budget` elapses.  The wait is inherently bounded because the
/// compositor releases the scene lock at the end of every frame, so under
/// normal operation acquisition succeeds within a fraction of one frame.
/// Returns `None` only when the budget elapses, in which case the caller falls
/// back to the prior drop-the-update behaviour (no regression on a true stall).
pub(super) fn spin_acquire<T>(
    mutex: &Mutex<T>,
    budget: std::time::Duration,
) -> Option<tokio::sync::MutexGuard<'_, T>> {
    if let Ok(guard) = mutex.try_lock() {
        return Some(guard);
    }
    let start = Instant::now();
    loop {
        std::thread::yield_now();
        if let Ok(guard) = mutex.try_lock() {
            return Some(guard);
        }
        if start.elapsed() >= budget {
            return None;
        }
    }
}

/// [`spin_acquire`] plus interaction-feedback miss telemetry.
///
/// Identical acquisition semantics to [`spin_acquire`], but on a budget timeout
/// (the guaranteed-feedback gesture is about to drop a scene update) it bumps
/// `misses` and, throttled, records the drop through the best-effort `diag` log.
///
/// This is the confirmation lever for the lock-scope fix: with the compositor no
/// longer holding the scene lock across the vsync-blocking present, a live drag
/// should never time out here, so `misses` should stay at 0. It is kept a free
/// function (not a method) so it can be called from the `if`-scrutinee position
/// without extending any `self` borrow past the if-let.
pub(super) fn spin_acquire_recording<'a, T>(
    mutex: &'a Mutex<T>,
    budget: std::time::Duration,
    misses: &std::sync::atomic::AtomicU64,
) -> Option<tokio::sync::MutexGuard<'a, T>> {
    let guard = spin_acquire(mutex, budget);
    if guard.is_none() {
        let n = misses.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        // First miss, then every 30th (~0.5s of dropped drag at 60Hz) — noisy
        // only while genuinely broken, which is exactly the signal we want.
        if n == 1 || n % 30 == 0 {
            crate::diag::diag_write(&format!(
                "INTERACTION-FEEDBACK-MISS: guaranteed-feedback gesture dropped a scene \
                 update (spin_acquire exceeded {}ms budget) — cumulative {n}",
                budget.as_millis(),
            ));
        }
    }
    guard
}

/// Decide whether an initiating `PointerDown` should acquire the scene lock with
/// the bounded interactive-feedback spin ([`spin_acquire`]) instead of a one-shot
/// `try_lock`, so a drag-move or resize gesture reliably starts even while the
/// compositor or an adapter briefly holds the scene lock.
///
/// Returns true for a runtime chrome drag handle (whole-portal move) and for a
/// portal frame's resize affordance.
///
/// The resize case MUST mirror [`super::portal::apply_portal_resize_pointer_event`]'s
/// pointer-down path: the gesture is resolved from the tile UNDER THE
/// POINTER — not the focused tile — and starts for a portal *frame*: the topmost
/// hit tile that is itself scrollable (raw-tile portal) OR that spatially
/// contains a scrollable same-namespace constituent surface (the non-scrollable
/// frame of a first-class / multi-surface portal). Keying this off the focused
/// tile — as it once did — dropped the initiating Down to a one-shot `try_lock`
/// in exactly the frame-corner state resize now supports, making resize
/// intermittently inert under scene-lock contention.
///
/// It runs against the lock-free [`crate::pipeline::HitTestSnapshot`], which
/// carries no lease/group data, so it approximates `resolve_portal_group`'s
/// lease-scoped membership with same-namespace spatial containment. A rare false
/// positive only costs a bounded spin; a false negative would reintroduce the
/// dropped-feedback bug, so the check deliberately biases toward inclusion.
pub(super) fn pointer_down_starts_guaranteed_feedback_gesture(
    snapshot: &crate::pipeline::HitTestSnapshot,
    x: f32,
    y: f32,
    portal_tokens: PortalWindowTokens,
    active_drag_hover: Option<tze_hud_scene::SceneId>,
) -> bool {
    if snapshot
        .active_drag_handles(x, y, active_drag_hover)
        .next()
        .is_some()
    {
        return true;
    }

    let Some(tile) = snapshot.hit_test(x, y) else {
        return false;
    };
    let is_portal_frame = tile.has_scroll_config
        || snapshot.tiles.iter().any(|other| {
            other.has_scroll_config
                && other.namespace == tile.namespace
                && super::portal::rect_contains(&tile.bounds, &other.bounds, 1.0)
        });
    if !is_portal_frame {
        return false;
    }

    let rect = PortalRect {
        x: tile.bounds.x,
        y: tile.bounds.y,
        width: tile.bounds.width,
        height: tile.bounds.height,
    };
    hit_affordance(x, y, &rect, portal_tokens.affordance_px).is_some()
}

/// Convert a pointer event's window-space `(x, y)` into coordinates local to
/// `tile_id`'s bounds (composer hit-test). Falls back to the raw
/// pointer coordinates when the tile is not currently in the scene (e.g. a
/// drag that outlives the tile it started on).
fn tile_local_pointer_xy(
    scene: &SceneGraph,
    tile_id: &tze_hud_scene::SceneId,
    pointer_event: &PointerEvent,
) -> (f32, f32) {
    match scene.tiles.get(tile_id) {
        Some(tile) => (
            pointer_event.x - tile.bounds.x,
            pointer_event.y - tile.bounds.y,
        ),
        None => (pointer_event.x, pointer_event.y),
    }
}

pub(super) use crate::input_latency::{
    PendingInputLatencySamples, drain_pending_input_latency, record_pending_input_latency,
};

/// Finish local input latency at the actual primary queue submission.
/// The stage duration is an aggregate-success sentinel, not submission evidence.
pub(super) fn drain_windowed_input_latency(
    pending: &PendingInputLatencySamples,
    submitted_batch_ids: &[tze_hud_scene::SceneId],
    gpu_submitted: bool,
) -> Option<(u64, u64, u64)> {
    drain_pending_input_latency(
        pending,
        submitted_batch_ids,
        gpu_submitted.then(Instant::now),
    )
}

#[cfg(test)]
use crate::pipeline::frame_needs_render;
pub(super) use crate::pipeline::update_surface_repaint_pending;

/// Maximum time to wait for the first real surface presentation before the
/// bounded measurement emits a fail-closed diagnostic artifact.
pub(super) const QUIESCENT_FIRST_PRESENT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
enum QuiescentMeasurementPhase {
    AwaitingFirstPresent {
        deadline: Instant,
    },
    Settling {
        first_present_at: Instant,
        deadline: Instant,
    },
    Measuring {
        first_present_at: Instant,
        settled_at: Instant,
        baseline: crate::idle_efficiency::IdleEfficiencySnapshot,
        deadline: Instant,
    },
    Complete,
}

/// Completion information kept separate from the file write so deterministic
/// unit tests can prove the artifact is derived from a counter delta rather
/// than a fabricated JSON fixture.
#[derive(Clone, Debug)]
pub(super) struct QuiescentMeasurementCompletion {
    pub(super) artifact: QuiescentEfficiencyArtifact,
    pub(super) validation: QuiescentEfficiencyValidation,
}

/// Bounded event-driven measurement state for a real windowed compositor.
///
/// The state starts only after `maybe_present_frame` has confirmed a main-thread
/// `SurfaceTexture::present()`. Its two `WaitUntil` sampling wakes are explicitly
/// excluded from runtime work accounting; no sampling path requests a redraw or
/// wakes the compositor.
pub(super) struct WindowedQuiescentEfficiencyRunState {
    config: WindowedQuiescentEfficiencyConfig,
    effective_mode: WindowMode,
    width: u32,
    height: u32,
    adapter: tze_hud_compositor::CompositorAdapterInfo,
    phase: QuiescentMeasurementPhase,
}

impl WindowedQuiescentEfficiencyRunState {
    pub(super) fn new(
        config: WindowedQuiescentEfficiencyConfig,
        effective_mode: WindowMode,
        width: u32,
        height: u32,
        adapter: tze_hud_compositor::CompositorAdapterInfo,
        started_at: Instant,
    ) -> Self {
        Self {
            config,
            effective_mode,
            width,
            height,
            adapter,
            phase: QuiescentMeasurementPhase::AwaitingFirstPresent {
                deadline: started_at + QUIESCENT_FIRST_PRESENT_TIMEOUT,
            },
        }
    }

    /// Start settling only after an actual main-thread presentation succeeded.
    pub(super) fn record_first_present(&mut self, presented_at: Instant) {
        if matches!(
            self.phase,
            QuiescentMeasurementPhase::AwaitingFirstPresent { .. }
        ) {
            self.phase = QuiescentMeasurementPhase::Settling {
                first_present_at: presented_at,
                deadline: presented_at + Duration::from_millis(QUIESCENT_SETTLING_MIN_MS),
            };
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        match self.phase {
            QuiescentMeasurementPhase::AwaitingFirstPresent { deadline }
            | QuiescentMeasurementPhase::Settling { deadline, .. }
            | QuiescentMeasurementPhase::Measuring { deadline, .. } => Some(deadline),
            QuiescentMeasurementPhase::Complete => None,
        }
    }

    pub(super) fn emit_path(&self) -> &std::path::Path {
        &self.config.emit_path
    }

    /// Advance a due sampler deadline. Returns only after a final artifact can
    /// be written. Early or unrelated event-loop turns are intentionally inert.
    pub(super) fn advance(
        &mut self,
        now: Instant,
        counters: &crate::idle_efficiency::IdleEfficiencyCounters,
    ) -> Option<QuiescentMeasurementCompletion> {
        match self.phase.clone() {
            QuiescentMeasurementPhase::AwaitingFirstPresent { deadline } if now >= deadline => {
                counters.record_excluded_sampler_wakeup();
                self.phase = QuiescentMeasurementPhase::Complete;
                Some(self.complete(
                    counters.snapshot(),
                    0,
                    0,
                    QuiescentMeasurementStatus::Invalid,
                ))
            }
            QuiescentMeasurementPhase::Settling {
                first_present_at,
                deadline,
            } if now >= deadline => {
                counters.record_excluded_sampler_wakeup();
                let baseline = counters.snapshot();
                self.phase = QuiescentMeasurementPhase::Measuring {
                    first_present_at,
                    settled_at: now,
                    baseline,
                    deadline: now + Duration::from_millis(QUIESCENT_INTERVAL_MIN_MS),
                };
                None
            }
            QuiescentMeasurementPhase::Measuring {
                first_present_at,
                settled_at,
                baseline,
                deadline,
            } if now >= deadline => {
                counters.record_excluded_sampler_wakeup();
                let current = counters.snapshot();
                self.phase = QuiescentMeasurementPhase::Complete;
                match current.delta_since(&baseline) {
                    Ok(delta) => Some(self.complete(
                        delta,
                        millis_since(first_present_at, settled_at),
                        millis_since(settled_at, now),
                        QuiescentMeasurementStatus::Complete,
                    )),
                    Err(error) => {
                        tracing::error!(%error, "quiescent measurement counters were not monotonic");
                        Some(self.complete(
                            current,
                            millis_since(first_present_at, settled_at),
                            millis_since(settled_at, now),
                            QuiescentMeasurementStatus::Invalid,
                        ))
                    }
                }
            }
            _ => None,
        }
    }

    pub(super) fn write(&self, completion: &QuiescentMeasurementCompletion) -> std::io::Result<()> {
        if let Some(parent) = self.config.emit_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            &self.config.emit_path,
            serde_json::to_vec_pretty(&completion.artifact)
                .expect("quiescent efficiency artifact serialization must succeed"),
        )
    }

    fn complete(
        &self,
        delta: crate::idle_efficiency::IdleEfficiencySnapshot,
        settling_duration_ms: u64,
        interval_duration_ms: u64,
        status: QuiescentMeasurementStatus,
    ) -> QuiescentMeasurementCompletion {
        let artifact = QuiescentEfficiencyArtifact {
            schema_version: QUIESCENT_EFFICIENCY_SCHEMA_VERSION,
            scenario: EfficiencyScenarioIdentity {
                name: QUIESCENT_SCENARIO_NAME.to_string(),
                version: QUIESCENT_SCENARIO_VERSION,
            },
            runtime: EfficiencyRuntimeIdentity {
                build: self.config.build.clone(),
                window_mode: efficiency_window_mode(self.effective_mode),
            },
            pacing: EfficiencyPacingIdentity {
                mode: EfficiencyPacingMode::EventDriven,
                requested_cadence_hz: None,
            },
            renderer: EfficiencyRendererIdentity {
                backend: self.adapter.backend.clone(),
                adapter: self.adapter.name.clone(),
                software: self.adapter.device_type.eq_ignore_ascii_case("cpu"),
            },
            viewport: EfficiencyViewport {
                width: self.width,
                height: self.height,
            },
            constrained_profile: Some(observed_constrained_profile()),
            settling_duration_ms,
            interval_duration_ms,
            status,
            wakeups: EfficiencyWakeupCounters {
                combined_runtime_driven: delta.combined_runtime_wakeups(),
                main_loop: delta.main_loop_wakeups,
                compositor_loop: delta.compositor_loop_wakeups,
                sources: delta.sources,
                excluded_sampler: delta.excluded_sampler_wakeups,
                excluded_operating_system: delta.excluded_operating_system_wakeups,
            },
            gpu: EfficiencyGpuCounters {
                queue_submissions: delta.gpu_queue_submissions,
                surface_acquisitions: delta.surface_acquisitions,
                presents: delta.presents,
            },
        };
        let validation = artifact.validate(true);
        QuiescentMeasurementCompletion {
            artifact,
            validation,
        }
    }
}

fn millis_since(start: Instant, end: Instant) -> u64 {
    end.saturating_duration_since(start)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn efficiency_window_mode(mode: WindowMode) -> EfficiencyWindowMode {
    match mode {
        WindowMode::Overlay => EfficiencyWindowMode::Overlay,
        WindowMode::Fullscreen => EfficiencyWindowMode::Fullscreen,
    }
}

fn observed_constrained_profile() -> ConstrainedProfileIdentity {
    let (logical_cpu_limit, cpu_limit_enforcement) = observed_cpu_affinity();
    ConstrainedProfileIdentity {
        operating_system: std::env::consts::OS.to_string(),
        cpu_model: observed_cpu_model(),
        logical_cpu_limit,
        cpu_limit_enforcement,
        memory_limit_bytes: observed_memory_limit_bytes(),
    }
}

fn observed_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Some(model) = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|contents| {
                contents.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    (key.trim() == "model name").then(|| value.trim().to_string())
                })
            })
        {
            return model;
        }
    }
    std::env::var("PROCESSOR_IDENTIFIER")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| std::env::consts::ARCH.to_string())
}

#[cfg(target_os = "linux")]
fn observed_memory_limit_bytes() -> Option<u64> {
    std::fs::read_to_string("/sys/fs/cgroup/memory.max")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
}

#[cfg(not(target_os = "linux"))]
fn observed_memory_limit_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn observed_cpu_affinity() -> (u32, String) {
    let mut affinity: libc::cpu_set_t = unsafe {
        // SAFETY: `cpu_set_t` is a plain C output buffer. Zero is the required
        // initial state before `sched_getaffinity` fills it.
        std::mem::zeroed()
    };
    let result = unsafe {
        // SAFETY: `affinity` points to a valid writable `cpu_set_t` of the exact
        // size advertised to libc; pid 0 asks for the current process only.
        libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut affinity)
    };
    if result != 0 {
        return (0, "sched_getaffinity:error".to_string());
    }

    let bytes = unsafe {
        // SAFETY: `affinity` is initialized by the successful syscall above and
        // remains live for this immutable byte-level inspection.
        std::slice::from_raw_parts(
            (&affinity as *const libc::cpu_set_t).cast::<u8>(),
            std::mem::size_of::<libc::cpu_set_t>(),
        )
    };
    let cpus: Vec<usize> = bytes
        .iter()
        .enumerate()
        .flat_map(|(byte_index, byte)| {
            (0..8).filter_map(move |bit| ((byte & (1 << bit)) != 0).then_some(byte_index * 8 + bit))
        })
        .collect();
    let rendered = cpus
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    (
        cpus.len().try_into().unwrap_or(u32::MAX),
        format!("sched_getaffinity:{rendered}"),
    )
}

/// Choose two CPUs without broadening the process's existing allowed mask.
#[cfg(any(target_os = "windows", test))]
fn quiescent_cpu_mask(allowed: usize) -> Option<usize> {
    if allowed.count_ones() < 2 {
        return None;
    }
    let first = 1usize << allowed.trailing_zeros();
    let remaining = allowed & !first;
    Some(first | (1usize << remaining.trailing_zeros()))
}

/// Constrain this opt-in measurement before any runtime initialization.
#[cfg(target_os = "windows")]
pub(super) fn admit_quiescent_cpu_affinity(emit_path: &std::path::Path) -> std::io::Result<()> {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessAffinityMask, GetProcessGroupAffinity, SetProcessAffinityMask,
    };

    // A primary-group mask alone cannot qualify a multi-group process.
    let mut group_count = 1u16;
    let mut group = 0u16;
    let mut process_mask = 0usize;
    let mut system_mask = 0usize;
    // SAFETY: all outputs are writable and the group buffer has group_count
    // entries. The pseudo-handle refers only to this process; no handle is owned.
    unsafe {
        GetProcessGroupAffinity(GetCurrentProcess(), &mut group_count, &mut group)
            .ok()
            .map_err(|error| {
                std::io::Error::other(format!("quiescent CPU group query failed: {error}"))
            })?;
        if group_count != 1 {
            return Err(std::io::Error::other(
                "quiescent measurement requires one CPU group",
            ));
        }
        GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask).map_err(
            |error| std::io::Error::other(format!("quiescent CPU affinity query failed: {error}")),
        )?;
    }
    if process_mask & !system_mask != 0 {
        return Err(std::io::Error::other(
            "quiescent process CPU mask is outside the system mask",
        ));
    }
    let selected = quiescent_cpu_mask(process_mask).ok_or_else(|| {
        std::io::Error::other("quiescent measurement requires at least two already-allowed CPUs")
    })?;
    let mut observed = 0usize;
    // SAFETY: selected is a two-bit subset of the observed process/system mask.
    // Both read-back pointers are valid; this changes only this process's threads.
    unsafe {
        if selected != process_mask {
            SetProcessAffinityMask(GetCurrentProcess(), selected).map_err(|error| {
                std::io::Error::other(format!("quiescent CPU affinity setup failed: {error}"))
            })?;
        }
        GetProcessAffinityMask(GetCurrentProcess(), &mut observed, &mut system_mask).map_err(
            |error| {
                std::io::Error::other(format!("quiescent CPU affinity read-back failed: {error}"))
            },
        )?;
    }
    if observed != selected || observed.count_ones() != 2 {
        return Err(std::io::Error::other(format!(
            "quiescent CPU affinity read-back mismatch: expected {selected:#x}, got {observed:#x}"
        )));
    }
    tracing::info!(
        cpu_mask = observed,
        logical_cpus = observed.count_ones(),
        "quiescent two-CPU affinity admitted before runtime initialization"
    );
    let admission = format!(
        "quiescent-admission pid={} cpu_mask={observed:#x} logical_cpus={} phase=before_runtime_init",
        std::process::id(),
        observed.count_ones()
    );
    if let Some(parent) = emit_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let admission_path = emit_path.with_extension("admission.log");
    std::fs::write(admission_path, format!("{admission}\n"))?;
    eprintln!("{admission}");
    Ok(())
}

#[cfg(target_os = "windows")]
fn observed_cpu_affinity() -> (u32, String) {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};

    let mut process_mask = 0usize;
    let mut system_mask = 0usize;
    let result = unsafe {
        // SAFETY: both masks are valid writable pointers and `GetCurrentProcess`
        // returns the pseudo-handle for this process, whose affinity we own.
        GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask)
    };
    match result {
        Ok(()) => (
            process_mask.count_ones(),
            format!("GetProcessAffinityMask:0x{process_mask:x}"),
        ),
        Err(_) => (0, "GetProcessAffinityMask:error".to_string()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn observed_cpu_affinity() -> (u32, String) {
    (0, "unsupported".to_string())
}

/// Duration of a local chosen exit. Theme reduced motion resolves exit to zero;
/// explicit zone transition settings otherwise retain their existing precedence.
pub(super) fn notification_exit_ms(
    scene: &SceneGraph,
    zone: &str,
    tokens: &std::collections::HashMap<String, String>,
) -> u32 {
    let duration = tze_hud_config::tokens::resolve_motion_duration_ms(tokens, "motion.exit.ms");
    if duration == 0 {
        return 0;
    }
    scene
        .zone_registry
        .zones
        .get(zone)
        .and_then(|zone| zone.rendering_policy.transition_out_ms)
        .unwrap_or(duration)
}

impl WinitApp {
    /// Best-effort per-frame reconvergence of the lock-free `active_tab_mirror`
    /// from the authoritative scene. Non-blocking: uses `try_lock`
    /// on both the shared-state and scene mutexes and silently skips this frame
    /// if either is busy.  This is a safety net — the mirror is primarily kept
    /// fresh at the point of each active_tab change — so it must never stall the
    /// event loop.
    pub(super) fn refresh_active_tab_mirror_opportunistic(&self) {
        let Ok(state) = self.state.shared_state.try_lock() else {
            return;
        };
        let Ok(scene) = state.scene.try_lock() else {
            return;
        };
        state.refresh_active_tab_mirror(&scene);
    }

    /// Drop keyboard focus from a tile that lease revocation, expiry, or a
    /// portal clear removed. A composer on that tile is blurred and its local
    /// echo cleared; otherwise the compositor keeps blinking a caret for a
    /// composer that no longer exists, presenting a frame per blink on an
    /// otherwise idle HUD.
    /// Non-blocking: skips this frame if the scene lock is busy.
    pub(super) fn clear_focus_on_removed_tile(&mut self) {
        let composer_lost = {
            let Ok(state) = self.state.shared_state.try_lock() else {
                return;
            };
            let Ok(mut scene) = state.scene.try_lock() else {
                return;
            };
            let Some(tab_id) = scene.active_tab else {
                return;
            };
            let was_active = self.state.input_processor.is_composer_active();
            self.state.input_processor.clear_focus_on_missing_tile(
                &mut self.state.focus_manager,
                &mut scene,
                tab_id,
            );
            was_active && !self.state.input_processor.is_composer_active()
        };
        if composer_lost {
            self.clear_local_composer_echo();
            self.state.composer_pointer_drag_anchor = None;
        }
    }

    /// Publish the active tab's current keyboard-focus owner to the compositor's
    /// chrome-layer focus-ring pass.
    ///
    /// Maps the `FocusManager` owner to a [`FocusRingOwner`]: a focusable node
    /// (`Some(node_id)`) or a tile-level stop (`None`). `FocusOwner::None` and
    /// chrome owners publish `None`, clearing the ring. Uses the lock-free
    /// active-tab mirror so it never stalls the event loop.
    pub(super) fn push_focus_ring_owner(&self) {
        let owner = self
            .active_tab_for_keyboard_dispatch()
            .flatten()
            .map(|tab_id| {
                (
                    tab_id,
                    self.state.focus_manager.current_owner(tab_id).clone(),
                )
            });
        let ring_owner = owner.and_then(|(tab_id, focus)| match focus {
            tze_hud_input::FocusOwner::Node { tile_id, node_id } => {
                Some(tze_hud_compositor::FocusRingOwner {
                    tab_id,
                    tile_id,
                    node_id: Some(node_id),
                })
            }
            tze_hud_input::FocusOwner::Tile(tile_id) => Some(tze_hud_compositor::FocusRingOwner {
                tab_id,
                tile_id,
                node_id: None,
            }),
            tze_hud_input::FocusOwner::None | tze_hud_input::FocusOwner::ChromeElement(_) => None,
        });
        let drafts = self
            .state
            .input_processor
            .composer_drafts()
            .map(|(node, draft)| (node, draft.text().chars().count()))
            .collect();
        *self
            .state
            .surface_ui
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = crate::operator::surface_status::UiMirror {
            panel_display: self.panel_display_name(),
            focus: ring_owner.as_ref().map(|o| (o.tile_id, o.node_id)),
            drafts,
            reading: self.reading_ui(),
            cursor: self.applied_cursor_name(),
            link_feedback: self.link_feedback_name(),
            window_activations: self.state.window_go_to.activations,
            hover_targets: self
                .state
                .widget_hover_trackers
                .iter()
                .map(|(name, tracker)| {
                    let r = &tracker.region;
                    (
                        name.clone(),
                        tze_hud_scene::Rect::new(r.x, r.y, r.width, r.height),
                    )
                })
                .collect(),
        };
        if let Ok(mut slot) = self.state.focus_ring_owner_state.lock() {
            *slot = ring_owner;
        }
    }

    /// Send the compositor the kept drafts of unfocused composers when that set
    /// changes, from the same reading as `draft_chars`; idle sends nothing.
    pub(super) fn push_kept_composer_drafts(&mut self) {
        let focused = self.state.input_processor.composer_focused_node();
        let ip = &self.state.input_processor;
        let kept = || {
            ip.composer_drafts()
                .filter(|(node, _)| Some(*node) != focused)
        };
        let drawn = &self.state.kept_drafts_drawn;
        if kept().count() == drawn.len()
            && kept()
                .all(|(node, draft)| drawn.iter().any(|(n, t)| *n == node && t == draft.text()))
        {
            return;
        }
        let kept: Vec<_> = kept().map(|(n, d)| (n, d.text().to_owned())).collect();
        self.state.kept_drafts_drawn = kept.clone();
        if let Ok(mut slot) = self.state.kept_composer_drafts_state.lock() {
            *slot = Some(kept);
        }
        if let Some(window) = &self.state.window {
            window.request_redraw();
        }
    }

    /// Publish the portal tile whose bottom-right resize corner the pointer is
    /// over to the compositor's grip pass.
    ///
    /// Per-frame + latest-wins, exactly like [`WinitApp::push_focus_ring_owner`]:
    /// the compositor swaps that tile's resize-grip mark to `hover_color` and
    /// recomputes the grip geometry from the live scene, so the highlight tracks
    /// pointer moves and portal resize/drag without instrumenting every input
    /// site. `None` (pointer off the corner, or no focused portal) leaves every
    /// grip resting.
    pub(super) fn push_resize_grip_hover(&self) {
        let target = self.resize_grip_hover_target();
        if let Ok(mut slot) = self.state.resize_grip_hover_state.lock() {
            *slot = target;
        }
    }

    /// Publish the tile under the pointer to the compositor so it shows that
    /// tile's viewer close button.
    ///
    /// Resolved from the polled cursor and the lock-free hit-test snapshot, so
    /// it works in passthrough overlay mode (where the OS delivers no pointer
    /// events and `refresh_cursor_position_from_os` supplies the cursor) and
    /// needs no scene lock. Latest-wins: the compositor renders only when the
    /// target changes, so an idle HUD stays idle.
    pub(super) fn push_tile_close_hover(&self) {
        let target = self.close_hover_target();
        if let Ok(mut slot) = self.state.tile_close_hover_state.lock() {
            *slot = target;
        }
    }

    /// Publish only the element identity; repeated motion inside it stays quiet.
    pub(super) fn push_drag_handle_hover(&self) {
        let next = self.drag_handle_hover_target();
        if let Ok(mut slot) = self.state.drag_handle_hover_state.lock() {
            *slot = next;
        }
    }

    /// The scene committed this outcome; no shared-state or scene guard survives.
    pub(super) fn deliver_notification_activation(
        &mut self,
        outcome: tze_hud_scene::graph::NotificationActivation,
        go_to_origin: GoToOrigin,
    ) {
        match outcome {
            tze_hud_scene::graph::NotificationActivation::Callback(wake) => wake.notify(),
            tze_hud_scene::graph::NotificationActivation::Reply(region) => {
                self.open_notification_reply(region);
            }
            tze_hud_scene::graph::NotificationActivation::Copy {
                text,
                publication_id,
                index,
            } => self.copy_notification_text(publication_id, index, &text),
            tze_hud_scene::graph::NotificationActivation::OpenUrl {
                url,
                publication_id,
                index,
            } => self.launch_link(
                url,
                tze_hud_scene::LinkFeedbackTarget::CardAction {
                    publication_id,
                    index,
                },
            ),
            tze_hud_scene::graph::NotificationActivation::GoTo {
                publication_id,
                token,
                attempted_at_mono_us,
                bounds,
            } => self.press_go_to(
                publication_id,
                token,
                attempted_at_mono_us,
                bounds,
                go_to_origin,
            ),
        }
    }

    /// Launch a pressed link and show its feedback, replacing any older one.
    /// Drawn by this turn's settle; nothing reaches an agent.
    fn launch_link(&mut self, url: String, target: tze_hud_scene::LinkFeedbackTarget) {
        let done = self.state.notification_link_opener.launch(url);
        let hold = crate::shell::link::feedback_hold(&self.state.global_tokens);
        self.state.link_feedback = Some(crate::shell::link::LinkFeedback::start(
            target,
            done,
            Instant::now(),
            hold,
        ));
        self.state
            .wake
            .mark_main_work_pending(crate::idle_efficiency::RuntimeWakeupSource::SceneChange);
    }

    /// Advance and draw the link feedback: take a finished worker's result,
    /// end a shown result at its deadline, and drop it with its card or
    /// portal. Returns whether the scene changed. Idle (no feedback) costs
    /// one check; a busy scene retries through the availability wake.
    pub(super) fn settle_link_feedback(&mut self, now: Instant) -> bool {
        let hold = crate::shell::link::feedback_hold(&self.state.global_tokens);
        let Some(feedback) = self.state.link_feedback.as_mut() else {
            return false;
        };
        feedback.advance(now, hold);
        let Ok(shared) = self.state.shared_state.try_lock() else {
            return false;
        };
        let Ok(mut scene) = shared.scene.try_lock() else {
            return false;
        };
        let before = scene.geometry_epoch;
        let alive = match &feedback.target {
            tze_hud_scene::LinkFeedbackTarget::CardAction { publication_id, .. } => scene
                .zone_registry
                .active_publishes
                .values()
                .flatten()
                .any(|record| record.publication_id == *publication_id),
            tze_hud_scene::LinkFeedbackTarget::PortalLink { tile, .. } => {
                scene.tiles.contains_key(tile) && !scene.tile_id_hidden(*tile)
            }
        };
        let portal = matches!(
            feedback.target,
            tze_hud_scene::LinkFeedbackTarget::PortalLink { .. }
        );
        if feedback.expired(now) || !alive {
            self.state.link_feedback = None;
            scene.set_link_feedback(None);
        } else {
            feedback.drawn = true;
            scene.set_link_feedback(Some((feedback.target.clone(), feedback.state)));
        }
        if portal
            || scene
                .overlay
                .portal_reading
                .values()
                .any(|d| d.hint_feedback.is_some())
        {
            self.state.input_processor.sync_output_reading(&mut scene);
        }
        let changed = scene.geometry_epoch != before;
        drop(scene);
        drop(shared);
        self.state
            .surface_ui
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .link_feedback = self.link_feedback_name();
        changed
    }

    fn link_feedback_name(&self) -> Option<&'static str> {
        self.state
            .link_feedback
            .as_ref()
            .map(|f| crate::operator::surface_status::link_feedback_name(f.state))
    }

    /// The admin `cursor`: the shape last applied, or `None` while the app
    /// beneath a click-through overlay owns the pointer.
    pub(super) fn applied_cursor_name(&self) -> Option<&'static str> {
        let beneath = self.state.effective_mode == crate::window::WindowMode::Overlay
            && !self.state.overlay_capturing;
        (!beneath).then(|| {
            crate::operator::surface_status::cursor_name(self.state.cursor_tracker.current())
        })
    }

    /// Admin OUTPUT reading observations per portal (hud-ljhku.2).
    fn reading_ui(
        &self,
    ) -> std::collections::HashMap<tze_hud_scene::SceneId, crate::operator::surface_status::ReadingUi>
    {
        let ip = &self.state.input_processor;
        let reader = &ip.output_reading;
        let pointer_tile = reader.press_tile().or(reader.hover_tile());
        ip.portal_output_tiles()
            .filter_map(|tile| {
                let layout = ip.portal_output_layout(tile)?;
                let cursor = match (pointer_tile == Some(tile))
                    .then_some(self.state.reading_cursor)
                    .flatten()
                {
                    Some(tze_hud_input::PortalCursor::Text) => "ibeam",
                    Some(tze_hud_input::PortalCursor::Pointer) => "hand",
                    _ => "arrow",
                };
                Some((
                    tile,
                    crate::operator::surface_status::ReadingUi {
                        cursor,
                        link_hint: reader.link_hint(tile, layout),
                        selection_chars: reader.selection_chars(tile, layout),
                    },
                ))
            })
            .collect()
    }

    /// Perform an OUTPUT reading effect once every scene/state guard dropped:
    /// the link worker (never logs the URL) or the clipboard writer.
    pub(super) fn perform_reading_effect(
        &mut self,
        effect: tze_hud_input::portal_reading::ReadingEffect,
    ) {
        match effect {
            tze_hud_input::portal_reading::ReadingEffect::Open { tile, href } => {
                // Defense in depth: only a valid HTTPS target ever launches,
                // whatever produced the effect.
                if let Some(url) = tze_hud_scene::https_link_target(&href) {
                    self.launch_link(
                        url,
                        tze_hud_scene::LinkFeedbackTarget::PortalLink { tile, href },
                    );
                }
            }
            tze_hud_input::portal_reading::ReadingEffect::Copy(text) => {
                if let Err(error) = crate::clipboard::write_text(&text) {
                    tracing::debug!(%error, "portal output copy not written");
                }
            }
        }
    }

    pub(super) fn notification_pointer_permitted(&self) -> bool {
        if self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return false;
        }
        #[cfg(test)]
        if chrome_capture_under_test() {
            return native_chrome_permits(self.state.press_window);
        }
        self.state.window.is_none() || native_chrome_permits(self.state.press_window)
    }

    fn notification_feedback_permitted(&self, down: bool) -> bool {
        if down {
            return self.notification_pointer_permitted();
        }
        if self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return false;
        }
        let window = self
            .state
            .cursor_window
            .or(self.state.press_window)
            .or_else(|| self.state.window.as_ref().map(|window| window.id()));
        #[cfg(test)]
        if chrome_capture_under_test() {
            return native_chrome_available(window);
        }
        self.state.window.is_none() || native_chrome_available(window)
    }

    pub(super) fn recover_chrome_capture(&mut self) {
        if !self.state.input_processor.chrome_feedback_cancel_pending
            && self.state.pending_pointer_buttons.is_empty()
        {
            native_chrome_recover();
        }
    }

    /// Disarm in-flight scene gestures and hover when safe mode starts so
    /// non-panel displays become click-through immediately.
    pub(super) fn sync_safe_mode_interaction(&mut self) {
        let paused = self.is_safe_mode_active();
        if std::mem::replace(&mut self.state.safe_mode_was_active, paused) || !paused {
            return;
        }
        let s = &mut self.state;
        let had_drag = !s.input_processor.drag_states.is_empty();
        s.input_processor.drag_states.clear();
        s.primary_drag_gesture = None;
        s.portal_resize_states.clear();
        s.input_processor.output_reading.cancel_press();
        s.reading_cursor = None;
        s.pending_pointer_move = false;
        s.pending_pointer_buttons.clear();
        (s.notification_reveal.hover, s.notification_reveal.pending) = (None, None);
        s.widget_hover_trackers
            .values_mut()
            .for_each(|t| t.hover_started_at = None);
        if s.panel_input.pressed.is_none() && s.system_card_input.press.is_none() {
            (s.left_button_down, s.press_window) = (false, None);
            end_os_mouse_capture();
        }
        self.cancel_chrome_feedback();
        if had_drag
            && let Some(shared) = spin_acquire(&self.state.shared_state, INTERACTION_LOCK_BUDGET)
            && let Some(mut scene) = spin_acquire(&shared.scene, INTERACTION_LOCK_BUDGET)
        {
            reconcile_drag_feedback(&self.state.input_processor, &mut scene);
        }
        self.invalidate_dock_cursor();
        self.update_overlay_cursor_hittest();
        self.update_portal_cursor_icon();
    }

    /// Route a delivered mouse edge through the reveal panel, panel ownership
    /// and native chrome authorization before ordinary scene input.
    pub(super) fn handle_mouse_button(
        &mut self,
        button: winit::event::MouseButton,
        pressed: bool,
        window_id: winit::window::WindowId,
        secondary: Option<usize>,
    ) {
        let paused = self.is_safe_mode_active();
        // The reveal panel swallows its own clicks.
        let revealed = !paused
            && self.notification_reveal_panel_under_cursor().is_some()
            && (pressed || !self.state.left_button_down);
        if button == winit::event::MouseButton::Left {
            // Every delivered left edge owes its native receipt, including
            // swallowed and panel-owned input. A receipt left queued stays
            // debt: every later notification edge then reads as lost history.
            self.drain_chrome_capture_cancellation();
            let chrome_edge = ChromeAppEdge::begin(window_id, pressed);
            // The pairing card draws in the final pass, so it hits first.
            if self.system_card_button(button, pressed, secondary)
                || revealed
                || self.panel_left_button(pressed, secondary)
                || paused
            {
                return;
            }
            if !chrome_edge.retired() {
                self.handle_left_button(pressed, window_id, secondary);
            }
        } else if !self.system_card_button(button, pressed, secondary)
            && !revealed
            && !self.panel_other_button(button, pressed, secondary)
            && !paused
            && button == winit::event::MouseButton::Right
            && !pressed
        {
            // Right-click: show context menu if cursor is on a drag handle.
            self.handle_right_click_on_drag_handle(secondary);
        }
    }

    /// A winit left-button press or release on `window_id` (`secondary` = the
    /// secondary overlay index, `None` for the primary).
    pub(super) fn handle_left_button(
        &mut self,
        pressed: bool,
        window_id: winit::window::WindowId,
        secondary: Option<usize>,
    ) {
        // Finish the preceding delivered press before admitting a new owner.
        // A missing old Up still needs its ordinary terminal even when the new
        // Down belongs to a menu; native cancellation only disarms chrome.
        if pressed && self.state.left_button_down {
            if self.state.context_menu_press.take().is_some() {
                self.cancel_context_menu();
            } else {
                self.enqueue_pointer_event(PointerEventKind::Up);
            }
            end_os_mouse_capture();
        }
        if self.handle_context_menu_edge(pressed, window_id) {
            if pressed {
                self.state.left_button_down = true;
                self.state.press_window = Some(window_id);
                let window = secondary
                    .and_then(|i| self.state.secondaries.get(i).map(|s| &s.window))
                    .or(self.state.window.as_ref());
                if let Some(window) = window {
                    begin_os_mouse_capture(window);
                }
            } else {
                self.state.left_button_down = false;
                self.state.press_window = None;
                end_os_mouse_capture();
            }
            self.update_overlay_cursor_hittest();
            return;
        }
        if pressed {
            self.state.left_button_down = true;
            self.state.press_window = Some(window_id);
            let window = match secondary {
                Some(i) => Some(&self.state.secondaries[i].window),
                None => self.state.window.as_ref(),
            };
            if let Some(window) = window {
                begin_os_mouse_capture(window);
            }
            self.update_overlay_cursor_hittest();
            self.enqueue_pointer_event(PointerEventKind::Down);
            return;
        }
        // The press already ended: `synthesize_left_release_if_physically_up`
        // saw the button up before this event arrived and sent the Up. A
        // second Up would repeat the release.
        if !self.state.left_button_down {
            return;
        }
        self.enqueue_pointer_event(PointerEventKind::Up);
        self.state.left_button_down = false;
        self.state.press_window = None;
        end_os_mouse_capture();
        self.update_overlay_cursor_hittest();
    }

    /// Winit keyboard-focus transition. Global keyboard chrome survives an
    /// owned monitor handoff; only leaving the whole HUD ends that interaction.
    pub(super) fn handle_window_focus(&mut self, secondary: Option<usize>, focused: bool) {
        self.handle_window_focus_with_foreground(secondary, focused, hud_owns_foreground());
    }

    /// The OS foreground observation is passed explicitly so the event-loop
    /// regression parent can exercise owned handoff and external loss alike.
    pub(super) fn handle_window_focus_with_foreground(
        &mut self,
        secondary: Option<usize>,
        focused: bool,
        hud_foreground: bool,
    ) {
        self.panel_window_focus(secondary, focused);
        if focused {
            self.select_text_input_window(secondary);
        }
        if !focused {
            // A key hold ends when the HUD loses keyboard focus.
            self.state.answer_keyboard.hold_key = None;
            let window = match secondary {
                Some(index) => self.state.secondaries.get(index).map(|d| d.window.id()),
                None => self.state.window.as_ref().map(|w| w.id()),
            };
            if secondary.is_none() || window.is_some() {
                self.cancel_captured_zone_drag(window);
            }
            if hud_foreground {
                self.cancel_context_menu();
                self.state.zone_press = None;
            } else {
                self.state.answer_keyboard.focus = None;
                self.state.answer_keyboard.return_key = None;
                self.blur_notification_reply();
                self.state.input_processor.output_reading.cancel_press();
                self.cancel_chrome_feedback();
            }
        }
    }

    /// Disarm only runtime chrome. This is not an Up and cannot activate a
    /// callback or human X; ordinary button/capture ownership remains intact.
    pub(super) fn cancel_chrome_feedback(&mut self) {
        self.cancel_context_menu();
        self.state.zone_press = None;
        self.state.input_processor.chrome_feedback_cancel_pending = true;
    }

    /// Disarm the captured Zone before taking any scene lock. Dropping its
    /// retained terminal cannot activate, move or persist anything. The ordinary
    /// chrome settle/prune turn reconciles feedback via its availability wake.
    /// CursorLeft only clears notification feedback: crossing an overlay while
    /// still captured is not a native cancellation.
    fn cancel_captured_zone_drag(&mut self, window: Option<winit::window::WindowId>) {
        let Some(gesture) = self.state.primary_drag_gesture.as_ref() else {
            return;
        };
        if !matches!(gesture.target, DragTarget::Zone(_) | DragTarget::Widget(_))
            || gesture.window_id != window
        {
            return;
        }
        if self
            .state
            .input_processor
            .drag_states
            .get(&0)
            .is_some_and(|drag| gesture.matches(drag))
        {
            self.state.input_processor.drag_states.remove(&0);
        }
        self.state.primary_drag_gesture = None;
    }

    pub(super) fn drain_chrome_capture_cancellation(&mut self) {
        if native_chrome_take_cancel(self.state.press_window) {
            self.cancel_captured_zone_drag(self.state.press_window);
            self.state.input_processor.output_reading.cancel_press();
            self.cancel_chrome_feedback();
        }
    }

    pub(super) fn synthesize_left_release_if_physically_up(&mut self) -> bool {
        self.drain_chrome_capture_cancellation();
        if self.state.left_button_down
            && matches!(left_mouse_button_is_physically_down(), Some(false))
        {
            self.release_left_press();
            return true;
        }
        false
    }

    /// End the current left press with an Up, as if its release arrived.
    pub(super) fn release_left_press(&mut self) {
        self.drain_chrome_capture_cancellation();
        if self.state.context_menu_press.take().is_some() {
            self.cancel_context_menu();
        } else {
            self.enqueue_pointer_event(PointerEventKind::Up);
        }
        native_chrome_finish_synthetic(self.state.press_window);
        self.state.left_button_down = false;
        self.state.press_window = None;
        end_os_mouse_capture();
        self.update_overlay_cursor_hittest();
    }

    /// Map a composer-node-local pointer position to a draft byte offset
    /// (pointer caret hit-test). `tile_local_x`/`tile_local_y` are
    /// pointer coordinates already converted to the owning tile's local space
    /// (see `tile_local_pointer_xy`); this clamps them into the node's bounds
    /// before hit-testing. Returns `None` when `node_id` does not resolve to a
    /// composer `HitRegion` in `scene`.
    ///
    /// Prefers the real glyph-geometry hit-test: `byte_at_point` against the
    /// wrapped visual-row layout the compositor already publishes for
    /// ArrowUp/ArrowDown (`self.state.composer_visual_layout`).
    /// That layout is measured with the composer's content x origin inset by
    /// `portal.spacing.content_inset_px`, so the node-local x is de-inset to
    /// match before the lookup. Mirrors the arrow-key path's freshness guard
    /// (`layout.text_len == draft.text().len()`) so a layout measured for a
    /// since-edited draft is rejected rather than mis-locating the click.
    ///
    /// The node-local `local_y` is passed straight through: `byte_at_point` maps
    /// it to a visual row via the input-box geometry the compositor publishes in
    /// the same layout (bottom-anchored short box on a tall projection portal,
    /// ), and `node_h` serves only as the even-split fallback height
    /// when no geometry is present.
    ///
    /// Falls back to the previous linear `(local_x / node_width) *
    /// text_byte_len` proportion when there is no fresh layout — the
    /// single-line composer profile (`portal.composer.max_lines == 1`,
    /// ) never publishes one, and a multi-line composer may not have
    /// one yet on the first frame after focus gain.
    ///
    /// `layout.h_scroll_px` is folded back into the de-inset screen-space x
    /// before the lookup: the single-line profile's `glyph_x`
    /// table is measured in UNSCROLLED draft space
    /// (`TextRasterizer::measure_composer_single_line_layout`), but once a
    /// long draft triggers caret-follow horizontal scroll the
    /// on-screen glyphs are shifted left by `h_scroll_px` — the inverse of
    /// the chrome-layer caret quad's `caret_x - h_scroll_px`
    /// (`append_composer_caret_vertices`) and `composer_ime_caret_anchor`'s
    /// identical correction: draft-space x = screen-space x + `h_scroll_px`.
    /// `h_scroll_px` is always `0.0` for the multi-line profile (it wraps
    /// instead of scrolling horizontally), so this is a no-op there. No upper
    /// clamp is applied after folding in the scroll: `byte_at_x`'s
    /// nearest-glyph search already clamps its BYTE result to the row's
    /// range, so an unclamped pixel value past the scrolled draft's visible
    /// end still resolves to the correct (rightmost) glyph — a pixel-space
    /// clamp sized to the box (not the scrolled draft) would instead
    /// truncate a valid far-scrolled x back onto an earlier, wrong glyph.
    fn composer_pointer_byte_offset(
        &self,
        scene: &SceneGraph,
        node_id: tze_hud_scene::SceneId,
        tile_local_x: f32,
        tile_local_y: f32,
    ) -> Option<usize> {
        let node = scene.nodes.get(&node_id)?;
        let tze_hud_scene::NodeData::HitRegion(hr) = &node.data else {
            return None;
        };
        let node_w = hr.bounds.width.max(1.0);
        let node_h = hr.bounds.height.max(1.0);
        let local_x = (tile_local_x - hr.bounds.x).clamp(0.0, node_w);
        let local_y = (tile_local_y - hr.bounds.y).clamp(0.0, node_h);

        let draft_text_len = self
            .state
            .input_processor
            .composer_draft_snapshot()
            .map(|(text, _, _, _, _, _)| text.len());

        let layout = self
            .state
            .composer_visual_layout
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let fresh_layout = layout
            .filter(|l| !l.lines.is_empty() && draft_text_len.is_some_and(|len| l.text_len == len));
        if let Some(layout) = fresh_layout {
            let content_inset =
                tze_hud_config::resolve_portal_tokens(&self.state.global_tokens).content_inset_px;
            let text_x = (local_x - content_inset + layout.h_scroll_px).max(0.0);
            return Some(layout.byte_at_point(text_x, local_y, node_h));
        }

        // Fallback: the previous crude linear proportion.
        let frac = (local_x / node_w) as f64;
        Some((frac * draft_text_len.unwrap_or(0) as f64).round() as usize)
    }

    /// Handle one pointer event: local feedback, drags and agent dispatch.
    ///
    /// In overlay mode, dynamically toggles cursor hittest based on whether the
    /// cursor is inside any active hit-region:
    /// - Inside a hit-region → `set_cursor_hittest(true)` (window captures events).
    /// - Outside all hit-regions → `set_cursor_hittest(false)` (events pass through).
    pub(super) fn enqueue_pointer_event(&mut self, kind: PointerEventKind) {
        // A press or release behind retained ones waits its turn:
        // replaying them in order is what keeps a click a click.
        let shift =
            self.state.modifiers.shift_key() || shift_key_is_physically_down().unwrap_or(false);
        if !self.state.pending_pointer_buttons.is_empty() {
            if kind == PointerEventKind::Move {
                // Hover follows once the buttons ahead of it have replayed.
                self.state.pending_pointer_move = true;
                self.schedule_shared_scene_availability_wake();
            } else {
                self.retain_pointer_button(
                    kind,
                    Instant::now(),
                    shift,
                    self.pointer_notification_observation(),
                );
            }
            return;
        }
        self.process_pointer_event(kind, true, Instant::now(), shift, None);
    }

    /// Retain a press or release the scene lock could not take,
    /// with everything it arrived with: cursor position, pressed window and
    /// time. Bounded: under pathological contention the oldest entry is
    /// dropped rather than growing memory.
    fn retain_pointer_button(
        &mut self,
        kind: PointerEventKind,
        at: Instant,
        shift: bool,
        notification: PointerNotificationObservation,
    ) {
        let event = RetainedPointerEvent::Button {
            kind,
            x: self.state.cursor_x,
            y: self.state.cursor_y,
            press_window: self.state.press_window,
            at,
            shift,
            notification,
        };
        self.retain_pointer(event);
    }

    fn retain_pointer(&mut self, event: RetainedPointerEvent) {
        if self.state.pending_pointer_buttons.len() >= RETAINED_BUTTON_MAX {
            // Shed wheel input before any press or release.
            let evict = self
                .state
                .pending_pointer_buttons
                .iter()
                .position(|r| matches!(r.event, RetainedPointerEvent::Wheel(_)))
                .unwrap_or(0);
            self.state.pending_pointer_buttons.remove(evict);
        }
        // Keys already waiting arrived first and replay first.
        let keys_ahead = self.state.pending_keyboard_events.len();
        self.state
            .pending_pointer_buttons
            .push_back(RetainedButton { keys_ahead, event });
        self.schedule_shared_scene_availability_wake();
    }

    /// Keyboard events drained ahead of retained pointer input no longer
    /// precede it.
    pub(super) fn note_keys_drained(&mut self, drained: usize) {
        for retained in &mut self.state.pending_pointer_buttons {
            retained.keys_ahead = retained.keys_ahead.saturating_sub(drained);
        }
    }

    /// Run one pointer event through hit-testing and the scene. Returns false
    /// when a press or release could not reach the scene; with `retain` it is
    /// then queued, while a replay leaves it at the queue's front.
    fn pointer_notification_observation(&self) -> PointerNotificationObservation {
        PointerNotificationObservation {
            permitted: self.notification_pointer_permitted(),
            foreground: self.state.window_go_to.foreground(),
        }
    }

    fn process_pointer_event(
        &mut self,
        kind: PointerEventKind,
        retain: bool,
        at: Instant,
        shift: bool,
        notification: Option<PointerNotificationObservation>,
    ) -> bool {
        let notification = (kind != PointerEventKind::Move)
            .then(|| notification.unwrap_or_else(|| self.pointer_notification_observation()));
        if kind == PointerEventKind::Down && self.state.answer_keyboard.focus.take().is_some() {
            self.state.answer_keyboard.invalidate_visit();
            self.state.input_processor.chrome_feedback_cancel_pending = true;
        }
        if self.state.context_menu_press.is_some() {
            // The context menu owns the pointer; a retained Move is moot and
            // must not keep the deferred-work wake alive.
            self.state.pending_pointer_move = false;
            return true;
        }
        // A press or release hit-tests the content the earlier wheel
        // notches scrolled to, so settle them first when the lock allows.
        if kind != PointerEventKind::Move {
            let _ = self.apply_retained_scroll();
        }
        // Settle the old terminal before admitting any newer drag. If the lock
        // is still busy, retain the original Up instead of retargeting it to a
        // new Down or moving the already-released gesture.
        if self
            .state
            .primary_drag_gesture
            .as_ref()
            .is_some_and(|gesture| gesture.terminal.is_some())
        {
            self.drain_pending_drag_terminal();
            if self
                .state
                .primary_drag_gesture
                .as_ref()
                .is_some_and(|gesture| gesture.terminal.is_some())
            {
                self.schedule_shared_scene_availability_wake();
                if kind == PointerEventKind::Move {
                    self.state.pending_pointer_move = true;
                    return true;
                }
                if retain {
                    self.retain_pointer_button(
                        kind,
                        at,
                        shift,
                        notification.expect("button observation"),
                    );
                }
                return false;
            }
        }
        let original_window_is_live = self.primary_drag_window_is_live();
        self.refresh_widget_hover_tracking();
        let x = self.state.cursor_x;
        let y = self.state.cursor_y;

        // In overlay mode, update cursor hittest based on hit-region membership.
        // This implements per-region passthrough: pointer events outside all
        // active hit-regions are passed through to the underlying desktop, while
        // events inside any hit-region are captured by the runtime.
        //
        // We toggle on every CursorMoved so the hittest tracks the cursor as it
        // moves in/out of regions continuously.
        self.update_overlay_cursor_hittest();

        self.tick_widget_hover_tracking();

        // Also feed the InputProcessor for local feedback (Stage 2).
        // This happens synchronously on the main thread per Stage 2.
        let input_started_at = Instant::now();
        let pointer_event = PointerEvent {
            x,
            y,
            kind,
            device_id: 0,
            // A replayed press keeps its arrival time, so retained clicks
            // never merge into a multi-click they were not.
            timestamp: Some(at),
        };
        self.state.input_processor.notification_actions_enabled = self
            .notification_feedback_permitted(pointer_event.kind == PointerEventKind::Down)
            && (pointer_event.kind != PointerEventKind::Down
                || notification.is_some_and(|observed| observed.permitted));
        // Acquire the scene lock directly (without going through SharedState) so that
        // the main-thread input path does not contend with session handlers that hold
        // both the SharedState lock and the scene lock.
        //
        // `drag_released` carries the geometry payload that must be persisted to the
        // element store after the locks are released (avoids holding locks during
        // disk I/O in the `DragEventOutcome::Released` path).
        //
        // `portal_resize_outcome` carries the geometry snapshot from a pointer-driven
        // portal resize step for terminal persistence after releasing the scene lock.
        let mut pending_notification_outcomes = Vec::new();
        let drag_released: Option<DragRelease>;
        let portal_resize_outcome: Option<PortalResizePointerOutcome>;
        // Flag set when a composer focus-lost transition is detected inside the
        // locked block below; consumed after the lock is released to call
        // clear_local_composer_echo() without a borrow conflict.
        let mut composer_focus_lost = false;
        // Flag set when a pointer caret placement / drag-select mutates the
        // composer draft selection inside the locked block below; consumed
        // after the lock is released to push the updated echo to the
        // compositor (which renders caret/selection from the local echo slot,
        // not the input processor) without a borrow conflict.
        let mut composer_selection_changed = false;
        let mut take_text_focus = false;
        let mut reading_effect = None;
        let mut pointer_processed = false;
        // Interactive gestures require guaranteed same-frame local feedback
        // (local-feedback-first).  For those events, acquire the locks with a
        // bounded spin instead of a single `try_lock`, so a contended scene lock
        // cannot drop the local state/bounds update.  This covers active
        // Move/Up events from already-started gestures and, narrowly, the
        // initiating PointerDown for drag handles / portal resize affordances.
        // Ordinary content PointerDown stays on the single try_lock path to
        // preserve click-to-focus latency.
        let active_gesture_needs_guaranteed_feedback = matches!(
            pointer_event.kind,
            PointerEventKind::Move | PointerEventKind::Up
        ) && (self
            .state
            .input_processor
            .drag_states
            .values()
            .any(|s| s.phase == DragPhase::Activated)
            || self
                .state
                .portal_resize_states
                .values()
                .any(|s| s.gesture_active()));
        let active_drag_hover = (pointer_event.kind == PointerEventKind::Down)
            .then(|| self.active_drag_hover())
            .flatten();
        let initiating_down_needs_guaranteed_feedback =
            pointer_event.kind == PointerEventKind::Down && {
                let snapshot = self.state.pipeline.hit_test_snapshot.load();
                let portal_part = tze_hud_config::resolve_portal_tokens(&self.state.global_tokens);
                let portal_tokens = PortalWindowTokens {
                    min_width_px: portal_part.window_min_width_px,
                    min_height_px: portal_part.window_min_height_px,
                    resize_step_px: portal_part.window_resize_step_px,
                    affordance_px: portal_part.window_resize_affordance_px,
                };
                pointer_down_starts_guaranteed_feedback_gesture(
                    &snapshot,
                    pointer_event.x,
                    pointer_event.y,
                    portal_tokens,
                    active_drag_hover,
                )
            };
        let needs_guaranteed_feedback =
            active_gesture_needs_guaranteed_feedback || initiating_down_needs_guaranteed_feedback;
        // Inlined into the if-let scrutinee (not a named `let`) so the guard's
        // borrow of `self` is released at the end of this if-let/else — the
        // post-lock section below needs `&mut self` (drag-release persist,
        // composer-echo clear).
        // The interaction-feedback miss counter is bumped inside
        // `spin_acquire_recording`, which wraps `spin_acquire` and — on a budget
        // timeout during a guaranteed-feedback gesture — records the dropped scene
        // update. Kept in the `if`-scrutinee position (not a named `let`) so the
        // returned guard remains a temporary whose borrow ends with the if-let,
        // leaving `&mut self` free for the post-lock work below. This counter is
        // the confirmation lever: after the lock-scope fix it must hold at 0
        // during a live drag.
        let mut reply_focus_point: Option<(f32, f32)> = None;
        if let Some(state) = if needs_guaranteed_feedback {
            spin_acquire_recording(
                &self.state.shared_state,
                INTERACTION_LOCK_BUDGET,
                &self.state.interaction_feedback_lock_misses,
            )
        } else {
            self.state.shared_state.try_lock().ok()
        } {
            let scene_guard = if needs_guaranteed_feedback {
                spin_acquire_recording(
                    &state.scene,
                    INTERACTION_LOCK_BUDGET,
                    &self.state.interaction_feedback_lock_misses,
                )
            } else {
                state.scene.try_lock().ok()
            };
            if let Some(mut scene) = scene_guard {
                pointer_processed = true;
                // ── Click-to-focus (Stage 2) ─────────────────────────────────
                // Use process_with_focus on every pointer event so that a
                // pointer-down on a focusable HitRegionNode transfers keyboard
                // focus before the AgentDispatch is produced.  The returned
                // FocusTransition carries the lost/gained events and a
                // compositor ring-update hint; local focus state is already
                // updated, and we log the transition below.
                // Resolve the tab that should receive focus for this pointer
                // event. Click-to-focus is per-tab, so the
                // authoritative tab is the one that OWNS the tile under the
                // pointer — not the global `active_tab`.  A resident gRPC /
                // projection session (e.g. a text-stream portal) creates tiles
                // into the active tab at create time, but configs whose default
                // tab carries no widgets boot with `active_tab == None`, and
                // tab activation can otherwise drift; in either case keying focus
                // off the stale/absent global `active_tab` silently drops focus
                // acquisition. Pointer-down on a tile therefore
                // activates that tile's tab so focus + keyboard routing (which
                // reads `active_tab`) target the surface the operator clicked.
                if pointer_event.kind == PointerEventKind::Down {
                    if let HitResult::NodeHit { tile_id, .. } | HitResult::TileHit { tile_id } =
                        scene.hit_test(pointer_event.x, pointer_event.y)
                    {
                        if let Some(hit_tab) = scene.tiles.get(&tile_id).map(|t| t.tab_id) {
                            if scene.active_tab != Some(hit_tab) {
                                // Prefer the validated switch path (emits the
                                // active-tab-changed bookkeeping); fall back to a
                                // direct assignment if the tab is the first/only
                                // one and switch_active_tab is unavailable.
                                if scene.switch_active_tab(hit_tab).is_err() {
                                    scene.active_tab = Some(hit_tab);
                                }
                                // Keep the lock-free keyboard-dispatch mirror in
                                // sync with the tab we just activated.
                                state.refresh_active_tab_mirror(&scene);
                                tracing::debug!(
                                    tab_id = ?hit_tab,
                                    "click-to-focus: activated tab owning clicked tile"
                                );
                            }
                        }
                    }
                }

                let active_tab = scene.active_tab;
                let (result, focus_transition) = if let Some(tab_id) = active_tab {
                    self.state.input_processor.process_with_focus(
                        &pointer_event,
                        &mut scene,
                        &mut self.state.focus_manager,
                        tab_id,
                    )
                } else {
                    // No active tab AND the pointer did not land on any tile —
                    // fall back to focus-unaware processing.
                    let r = self
                        .state
                        .input_processor
                        .process(&pointer_event, &mut scene);
                    (r, None)
                };
                // An old composer focus is insufficient: this exact accepted
                // Down must hit its text node. OUTPUT, buttons and lock misses
                // cannot activate the native window.
                take_text_focus = pointer_event.kind == PointerEventKind::Down
                    && matches!(result.hit, HitResult::NodeHit { node_id, .. }
                        if self.state.input_processor.composer_focused_node() == Some(node_id)
                            && scene.nodes.get(&node_id).is_some_and(|node|
                                matches!(&node.data, tze_hud_scene::NodeData::HitRegion(hit)
                                    if hit.accepts_composer_input)));

                // Log the local focus transition.
                // Local state is already updated in focus_manager above.
                if let Some(ref transition) = focus_transition {
                    if let Some((ev, ns)) = &transition.gained {
                        tracing::debug!(
                            namespace = %ns,
                            tile_id = ?ev.tile_id,
                            node_id = ?ev.node_id,
                            source = ?ev.source,
                            "click-to-focus: focus gained"
                        );
                    }
                    if let Some((ev, ns)) = &transition.lost {
                        tracing::debug!(
                            namespace = %ns,
                            tile_id = ?ev.tile_id,
                            node_id = ?ev.node_id,
                            reason = ?ev.reason,
                            "click-to-focus: focus lost"
                        );
                        // Mark that the local echo should be cleared after this
                        // borrow scope ends (cannot call clear_local_composer_echo
                        // here because we hold the shared_state lock).
                        // Cleared below after the lock is released.
                        composer_focus_lost = true;
                    }
                }

                // ── Composer pointer-selection routing  ──
                // On pointer-Down, if a composer region is focused and the hit
                // landed on that same node, position the draft cursor via a
                // real glyph-geometry hit-test (`byte_at_point`, backed by the
                // wrapped visual-row layout the compositor already publishes
                // for ArrowUp/ArrowDown — ), falling back to the
                // previous linear (local_x / node_width) * text_len
                // approximation when no layout is available yet (single-line
                // composer profile, or the first frame after focus). See
                // `composer_pointer_byte_offset`. While the resulting drag
                // anchor is set, PointerMove extends the selection to the byte
                // under the pointer and PointerUp ends the drag — the
                // selection itself is untouched by Up.
                if pointer_event.kind == PointerEventKind::Down {
                    if let Some(focused_node_id) =
                        self.state.input_processor.composer_focused_node()
                    {
                        if let HitResult::NodeHit {
                            node_id, tile_id, ..
                        } = &result.hit
                        {
                            if *node_id == focused_node_id {
                                let (tile_local_x, tile_local_y) =
                                    tile_local_pointer_xy(&scene, tile_id, &pointer_event);
                                if let Some(byte_offset) = self.composer_pointer_byte_offset(
                                    &scene,
                                    *node_id,
                                    tile_local_x,
                                    tile_local_y,
                                ) {
                                    self.state
                                        .input_processor
                                        .route_pointer_selection_to_composer(
                                            byte_offset,
                                            byte_offset,
                                        );
                                    self.state.composer_pointer_drag_anchor =
                                        Some((*tile_id, byte_offset));
                                    composer_selection_changed = true;
                                    tracing::debug!(
                                        byte_offset,
                                        "composer: pointer-down positioned cursor via byte-geometry hit-test"
                                    );
                                }
                            }
                        }
                    }
                } else if pointer_event.kind == PointerEventKind::Move {
                    if let Some((anchor_tile_id, anchor_byte)) =
                        self.state.composer_pointer_drag_anchor
                    {
                        if let Some(focused_node_id) =
                            self.state.input_processor.composer_focused_node()
                        {
                            let (tile_local_x, tile_local_y) =
                                tile_local_pointer_xy(&scene, &anchor_tile_id, &pointer_event);
                            if let Some(byte_offset) = self.composer_pointer_byte_offset(
                                &scene,
                                focused_node_id,
                                tile_local_x,
                                tile_local_y,
                            ) {
                                self.state
                                    .input_processor
                                    .route_pointer_selection_to_composer(anchor_byte, byte_offset);
                                composer_selection_changed = true;
                            }
                        }
                    }
                } else if pointer_event.kind == PointerEventKind::Up {
                    self.state.composer_pointer_drag_anchor = None;
                }
                let safe_mode = self
                    .state
                    .safe_mode_atomic
                    .load(std::sync::atomic::Ordering::Acquire);
                reply_focus_point = self.state.notification_reply.route_pointer(
                    &mut scene,
                    &self.state.notification_reply_visual_layout,
                    safe_mode,
                    &pointer_event,
                    &result.hit,
                    shift,
                );

                // ── Portal OUTPUT reading (hud-ljhku.2) ──────────────────────
                // Links open on a release within the drag threshold; a drag or
                // double/triple click selects, which takes keyboard focus so
                // Ctrl+C and Esc reach the HUD. Nothing reaches the agent.
                let over_output = match result.hit {
                    HitResult::NodeHit { tile_id, .. } | HitResult::TileHit { tile_id }
                        if scene.portal_document_at(tile_id, pointer_event.x, pointer_event.y)
                            == Some(tze_hud_scene::PortalPartKind::Transcript) =>
                    {
                        Some(tile_id)
                    }
                    _ => None,
                };
                let reading = self.state.input_processor.route_output_pointer(
                    &pointer_event.kind,
                    over_output,
                    &mut scene,
                    (pointer_event.x, pointer_event.y),
                    shift,
                    pointer_event.timestamp.unwrap_or_else(Instant::now),
                );
                take_text_focus |= reading.selection_started;
                reading_effect = reading.effect;
                let reader = &self.state.input_processor.output_reading;
                self.state.reading_cursor = reader
                    .press_tile()
                    .or(over_output)
                    .map(|tile| reader.cursor(tile))
                    .or_else(|| {
                        (matches!(result.hit, HitResult::NodeHit { node_id, .. }
                            if scene.nodes.get(&node_id).is_some_and(|node|
                                matches!(&node.data, tze_hud_scene::NodeData::HitRegion(hit)
                                    if hit.accepts_composer_input)))
                            || self.notification_reply_text_cursor(&result.hit))
                        .then_some(tze_hud_input::PortalCursor::Text)
                    });

                // ── Zone interaction dispatch (local feedback first) ──────────
                // On pointer-up, check whether the hit landed on a compositor-
                // managed zone interaction element (e.g. a notification dismiss
                // button).  Dismiss actions are applied synchronously here so the
                // stale affordance disappears before the next rendered frame —
                // satisfying the "local feedback first" rule.
                //
                // Callback and human-X events enter their publisher's retained
                // MCP input lane; notification tokens are delivered unlocked.
                //
                // Button semantics: a release activates an
                // affordance only when the press began on that same
                // affordance, so a release that lands elsewhere (the cursor
                // moved, or a press that started off the button) never fires
                // an action the user did not press.
                // A pointer hold ends when the pointer leaves its button.
                if scene
                    .overlay
                    .notification_hold
                    .as_ref()
                    .is_some_and(|hold| {
                        hold.key.is_none()
                            && !matches!(&result.hit, HitResult::ZoneInteraction { interaction_id, .. }
                                if *interaction_id == hold.region.interaction_id)
                    })
                {
                    super::notification_hold::cancel_hold(&mut scene, &self.state.global_tokens);
                }
                if pointer_event.kind == PointerEventKind::Move {
                    let pt = (!self.state.cursor_left_window)
                        .then_some((pointer_event.x, pointer_event.y));
                    let dock_column = scene.dock_passive_column();
                    let dock_pt = pt.filter(|(x, y)| {
                        dock_column
                            .as_ref()
                            .is_some_and(|column| column.column.contains_point(*x, *y))
                    });
                    self.state.dock_pointer_point = dock_pt;
                    self.state.dock_hovered_row_dirty = false;
                    if let Some(column) = dock_column {
                        let contact = match pt {
                            Some((x, y)) if column.column.contains_point(x, y) => {
                                tze_hud_scene::dock::DockPointer::Inside
                            }
                            Some(_) => tze_hud_scene::dock::DockPointer::Outside,
                            None => tze_hud_scene::dock::DockPointer::Unknown,
                        };
                        column.observe(contact);
                    }
                    let hovered = pt.and_then(|(x, y)| {
                        scene.dock_roster_view().and_then(|roster| {
                            roster
                                .rows
                                .into_iter()
                                .find(|row| {
                                    row.drawn
                                        && row.row_rect.is_some_and(|r| r.contains_point(x, y))
                                })
                                .map(|row| row.namespace)
                        })
                    });
                    scene.set_dock_hovered_row(hovered);
                }
                // A card an agent just put under a resting pointer ignores
                // presses on its controls; the keyboard never passes here.
                let guard_ended = self.state.press_guard.observe(
                    &mut scene,
                    (!self.state.cursor_left_window).then_some((pointer_event.x, pointer_event.y)),
                    &self.state.global_tokens,
                );
                super::press_guard::show_hover_after_guard(
                    &mut self.state.input_processor,
                    &mut scene,
                    (pointer_event.x, pointer_event.y),
                    guard_ended,
                );
                let guarded_press = pointer_event.kind == PointerEventKind::Down
                    && match &result.hit {
                        HitResult::ZoneInteraction {
                            interaction_id,
                            kind:
                                ZoneInteractionKind::Dismiss
                                | ZoneInteractionKind::GoTo
                                | ZoneInteractionKind::Action { .. },
                            ..
                        } => scene
                            .overlay
                            .zone_hit_regions
                            .iter()
                            .find(|r| r.interaction_id == *interaction_id)
                            .is_some_and(|r| {
                                self.state.press_guard.drop_press(
                                    &scene,
                                    r.publication_id,
                                    &self.state.global_tokens,
                                )
                            }),
                        _ => false,
                    };
                if guarded_press
                    && let HitResult::ZoneInteraction { interaction_id, .. } = &result.hit
                {
                    scene.set_chrome_pressed(interaction_id, false);
                    tracing::debug!("press guard: dropped a press on a card that just arrived");
                }
                if pointer_event.kind == PointerEventKind::Down {
                    scene.focus_notification(None);
                    self.state.zone_press = match &result.hit {
                        _ if guarded_press => None,
                        HitResult::ZoneInteraction {
                            interaction_id,
                            kind,
                            ..
                        } => {
                            let is_notification = matches!(
                                kind,
                                ZoneInteractionKind::Dismiss
                                    | ZoneInteractionKind::GoTo
                                    | ZoneInteractionKind::Action { .. }
                            );
                            let allowed = self.notification_pointer_permitted()
                                && notification.is_some_and(|observed| observed.permitted);
                            (!is_notification || allowed).then(|| interaction_id.clone())
                        }
                        _ => None,
                    };
                    self.state.window_go_to.pointer_foreground = self
                        .state
                        .zone_press
                        .as_ref()
                        .filter(|id| {
                            scene.overlay.zone_hit_regions.iter().any(|region| {
                                region.interaction_id == **id
                                    && region.kind == ZoneInteractionKind::GoTo
                            })
                        })
                        .map(|_| notification.expect("down observation").foreground);
                    // A destructive action starts a hold instead of firing on Up.
                    let held = self.state.zone_press.as_ref().and_then(|id| {
                        scene
                            .overlay
                            .zone_hit_regions
                            .iter()
                            .find(|region| region.interaction_id == *id)
                            .filter(|region| {
                                super::notification_hold::needs_hold(
                                    &scene,
                                    region,
                                    &self.state.global_tokens,
                                )
                            })
                            .cloned()
                    });
                    if let Some(region) = held {
                        scene.begin_notification_hold(region, None);
                    }
                    // An accepted press on an action or × can keep its card
                    // past the answer-window deadline until it ends.
                    let pressed = self.state.zone_press.as_ref().and_then(|id| {
                        scene
                            .overlay
                            .zone_hit_regions
                            .iter()
                            .find(|region| region.interaction_id == *id)
                            .cloned()
                    });
                    match pressed {
                        Some(region) => scene.begin_notification_press(&region),
                        None => {
                            scene.end_notification_press();
                        }
                    }
                }
                if pointer_event.kind == PointerEventKind::Up {
                    let pressed = self.state.zone_press.take();
                    let go_to_origin = self.state.window_go_to.pointer_foreground.take();
                    let current_go_to = go_to_origin.is_some_and(|foreground| {
                        notification.is_some_and(|up| up.foreground == foreground)
                            && self.state.window_go_to.foreground() == foreground
                    });
                    // Releasing before the hold completes fires nothing.
                    if scene
                        .overlay
                        .notification_hold
                        .as_ref()
                        .is_some_and(|hold| hold.key.is_none())
                    {
                        super::notification_hold::cancel_hold(
                            &mut scene,
                            &self.state.global_tokens,
                        );
                    }
                    if let HitResult::ZoneInteraction {
                        ref zone_name,
                        published_at_wall_us,
                        ref publisher_namespace,
                        ref kind,
                        ref interaction_id,
                    } = result.hit
                        && pressed.as_deref() == Some(interaction_id.as_str())
                        && (*kind != ZoneInteractionKind::GoTo || current_go_to)
                        && (!matches!(
                            kind,
                            ZoneInteractionKind::Dismiss
                                | ZoneInteractionKind::GoTo
                                | ZoneInteractionKind::Action { .. }
                        ) || (self.notification_pointer_permitted()
                            && notification.is_some_and(|observed| observed.permitted)))
                    {
                        match kind {
                            ZoneInteractionKind::Dismiss
                            | ZoneInteractionKind::GoTo
                            | ZoneInteractionKind::Action { .. } => {
                                let region = scene
                                    .overlay
                                    .zone_hit_regions
                                    .iter()
                                    .find(|region| {
                                        region.interaction_id == *interaction_id
                                            && region.zone_name == *zone_name
                                            && region.published_at_wall_us == published_at_wall_us
                                            && region.publisher_namespace == *publisher_namespace
                                    })
                                    .cloned();
                                if let Some(region) = region.filter(|region| {
                                    !super::notification_hold::needs_hold(
                                        &scene,
                                        region,
                                        &self.state.global_tokens,
                                    )
                                }) {
                                    let exit_ms = notification_exit_ms(
                                        &scene,
                                        zone_name,
                                        &self.state.global_tokens,
                                    );
                                    if let Some(wake) =
                                        scene.activate_pressed_notification(&region, exit_ms)
                                    {
                                        pending_notification_outcomes.push(wake);
                                    }
                                }
                            }
                            ZoneInteractionKind::DragHandle { .. } => {
                                // Handled by the drag state machine below — not here.
                            }
                            ZoneInteractionKind::ReplyField => {}
                            ZoneInteractionKind::DismissTile { tile_id } => {
                                // Human override: reclaim the tile's lease on
                                // this thread's own scene lock, so the tile is
                                // gone before the next frame, without waiting
                                // for the agent.
                                let dismissed = self
                                    .state
                                    .portal_projection_driver
                                    .viewer_dismiss_tile(&mut scene, *tile_id);
                                tracing::debug!(
                                    tile_id = ?tile_id,
                                    reclaimed = dismissed.expiry.is_some(),
                                    "viewer dismiss: tile close button pressed"
                                );
                            }
                            ZoneInteractionKind::JumpToLatest { tile_id } => {
                                // Local feedback first: snap the tile's
                                // viewport back to the tail synchronously, in
                                // the same pointer-up dispatch that produced
                                // the hit — no adapter roundtrip.
                                let changed = self
                                    .state
                                    .input_processor
                                    .reset_tile_scroll_to_tail(*tile_id, &mut scene);
                                tracing::debug!(
                                    tile_id = ?tile_id,
                                    changed,
                                    "jump-to-latest: pill clicked, scroll reset to tail"
                                );
                            }
                            ZoneInteractionKind::DockCloseSession { namespace } => {
                                scene.overlay.dock_hovered_row = None;
                                if !self.state.scope_closer.close(namespace.clone()) {
                                    // Fallback when no MCP server is attached (unit harnesses).
                                    scene.release_scope(namespace);
                                }
                                tracing::debug!(
                                    namespace = %namespace,
                                    "dock row close: scope release requested"
                                );
                            }
                            ZoneInteractionKind::DockExpandRoster => {
                                let expanded = scene.expand_dock_roster();
                                tracing::debug!(
                                    expanded,
                                    "dock roster summary pressed: expand requested"
                                );
                            }
                        }
                    }
                    // Its own activation came first; any other ending
                    // expires a card it held past the deadline.
                    scene.end_notification_press();
                }

                // ── Drag-to-move: long-press drag state machine ──────────────
                // Drives the per-device long-press drag recogniser.  On Down on a
                // drag handle, starts accumulating.  On Move/Up while a drag is
                // active, moves the tile (Moved) or finalised it (Released).
                //
                // Hysteresis: the 250 ms hold threshold means a quick tap (click)
                // never reaches Activated, so click-to-focus (wired above) is
                // unaffected.  Movement > 10dp during accumulation cancels the
                // long-press recognition (Cancelled).
                let display_w = self.state.config.window.width as f32;
                let display_h = self.state.config.window.height as f32;
                if self
                    .state
                    .primary_drag_gesture
                    .as_ref()
                    .is_some_and(|gesture| {
                        !original_window_is_live || !gesture.target_is_live(&scene)
                    })
                {
                    if let Some(gesture) = self.state.primary_drag_gesture.take()
                        && self
                            .state
                            .input_processor
                            .drag_states
                            .get(&0)
                            .is_some_and(|drag| gesture.matches(drag))
                    {
                        self.state.input_processor.drag_states.remove(&0);
                    }
                    reconcile_drag_feedback(&self.state.input_processor, &mut scene);
                }
                let snapshot = self.state.pipeline.hit_test_snapshot.load();
                let (drag_hit, resize_min) = super::widget_drag::prepare_drag_hit(
                    &snapshot,
                    &self.state.input_processor,
                    &pointer_event,
                    &result.hit,
                    active_drag_hover,
                    &self.state.global_tokens,
                );
                drag_released = apply_drag_handle_pointer_event(
                    &mut self.state.input_processor,
                    &pointer_event,
                    drag_hit,
                    &mut scene,
                    display_w,
                    display_h,
                    resize_min,
                );
                if pointer_event.kind == PointerEventKind::Down {
                    self.state.primary_drag_gesture = self
                        .state
                        .input_processor
                        .drag_states
                        .get(&0)
                        .and_then(|drag| {
                            DragTarget::capture(&scene, drag.element_id, drag.element_kind).map(
                                |target| PrimaryDragGesture {
                                    element_id: drag.element_id,
                                    target,
                                    feedback_target: drag_feedback_target(&scene, drag.element_id),
                                    interaction_id: drag.interaction_id.clone(),
                                    press_start: drag.press_start,
                                    window_id: self.state.press_window,
                                    window_allocation: self
                                        .primary_drag_window_allocation(self.state.press_window),
                                    terminal: None,
                                },
                            )
                        });
                } else if !self.state.input_processor.drag_states.contains_key(&0) {
                    self.state.primary_drag_gesture = None;
                }

                // ── Pointer-affordance portal resize ─────────────────
                // Hit-test the focused portal's resize affordance strip on every
                // pointer event.  On PointerDown inside an affordance, starts the
                // drag gesture (gesture_active = true → adapter publishes blocked).
                // On PointerMove/Up while a gesture is active, updates tile bounds
                // immediately (local-first) and carries a snapshot out of the lock
                // for terminal persistence after releasing the scene lock.
                let portal_part = tze_hud_config::resolve_portal_tokens(&self.state.global_tokens);
                let portal_tokens = PortalWindowTokens {
                    min_width_px: portal_part.window_min_width_px,
                    min_height_px: portal_part.window_min_height_px,
                    resize_step_px: portal_part.window_resize_step_px,
                    affordance_px: portal_part.window_resize_affordance_px,
                };
                portal_resize_outcome = apply_portal_resize_pointer_event(
                    &pointer_event,
                    &mut self.state.portal_resize_states,
                    active_tab,
                    &self.state.focus_manager,
                    &mut scene,
                    display_w,
                    display_h,
                    portal_tokens,
                );

                // Local state is already in the shared scene. Re-arm the idle
                // gate for changed feedback without invalidating content caches.
                if !result.local_patch.is_empty() {
                    scene.bump_geometry_epoch();
                }
                record_pending_input_latency(
                    &self.state.pending_input_latency,
                    input_started_at,
                    result.local_ack_us,
                );
            } else {
                drag_released = None;
                portal_resize_outcome = None;
            }
        } else {
            drag_released = None;
            portal_resize_outcome = None;
        }

        // The accepted input is committed and both scene/state guards are gone.
        if take_text_focus {
            self.take_overlay_text_focus();
        }
        if let Some((x, y)) = reply_focus_point {
            self.focus_native_window_at(x, y);
        }
        for outcome in pending_notification_outcomes {
            let foreground = notification.and_then(|observed| observed.foreground);
            self.deliver_notification_activation(outcome, GoToOrigin::Pointer(foreground));
        }
        if let Some(effect) = reading_effect {
            self.perform_reading_effect(effect);
        }

        // A busy scene lock must not lose hover/hit-test: retain the
        // Move and replay it at the then-current cursor when the lock frees.
        // Any processed pointer event subsumes a retained Move.
        if pointer_processed {
            self.state.pending_pointer_move = false;
        } else if pointer_event.kind == PointerEventKind::Move {
            self.state.pending_pointer_move = true;
            self.schedule_shared_scene_availability_wake();
        }

        // A press the scene lock never saw cannot arm a zone affordance.
        if !pointer_processed && pointer_event.kind == PointerEventKind::Down {
            self.state.zone_press = None;
        }
        // Nor may it be lost: a dropped Down left focus and buttons untouched
        // while the Up still landed. Retain it, and the Up that
        // follows, for an in-order replay once the lock frees. A drag's Up is
        // already retained as the gesture's terminal below.
        let retained_as_terminal =
            pointer_event.kind == PointerEventKind::Up && self.state.primary_drag_gesture.is_some();
        let retain_button = (!pointer_processed
            && pointer_event.kind != PointerEventKind::Move
            && !retained_as_terminal)
            .then(|| pointer_event.kind.clone());

        if !pointer_processed
            && pointer_event.kind == PointerEventKind::Up
            && let Some(gesture) = self.state.primary_drag_gesture.as_mut()
        {
            gesture.terminal = Some(pointer_event);
            self.schedule_shared_scene_availability_wake();
        }

        // ── Post-lock: persist geometry override after drag release ───────────
        // The drag state machine has already updated tile.bounds for live visual
        // feedback.  Here we also write the geometry_override to the element store
        // for durable restoration on the next launch.
        if let Some(released) = drag_released {
            self.persist_drag_release(released);
        }

        // ── Post-lock: persist completed pointer-affordance resize ────────────
        // Live tile bounds were updated inside the lock. Only terminal outcomes
        // persist the completed member geometry to the element store.
        if let Some(outcome) = portal_resize_outcome {
            self.finish_portal_resize_members(
                &outcome.members,
                outcome.display_w,
                outcome.display_h,
                outcome.persist,
            );
        }

        // Post-lock: clear local composer echo if composer focus was lost inside
        // the shared_state lock scope above. A stale pointer
        // drag-select anchor from that same composer must not leak into
        // whatever region focuses next.
        if composer_focus_lost {
            self.clear_local_composer_echo();
            self.state.composer_pointer_drag_anchor = None;
        } else if composer_selection_changed {
            // A pointer caret placement or drag-select changed the draft
            // selection; publish the refreshed snapshot so the compositor
            // renders the new caret/highlight on the next frame rather than
            // leaving it stale until the next keystroke.
            self.push_local_composer_echo(input_started_at);
        }

        // Update the OS resize/move cursor to reflect the affordance under the
        // pointer. Runs after the gesture state machines above so
        // `active_edge`/`drag_active` reflect the event we just processed; the
        // CursorIconTracker suppresses redundant winit calls on the move stream.
        self.update_portal_cursor_icon();

        let reached = retain_button.is_none();
        if let Some(kind) = retain_button
            && retain
        {
            self.retain_pointer_button(kind, at, shift, notification.expect("button observation"));
        }
        reached
    }

    /// Acquire overlay keyboard focus for a newly started text/selection edit
    /// after releasing scene and shared-state guards.
    fn take_overlay_text_focus(&mut self) {
        self.blur_notification_reply();
        if let Some(window) = self.state.press_window {
            let secondary = super::displays::secondary_index(&self.state.secondaries, window);
            self.select_text_input_window(secondary);
        }
        let window = self
            .state
            .window
            .iter()
            .chain(self.state.secondaries.iter().map(|display| &display.window))
            .find(|window| Some(window.id()) == self.state.press_window);
        if let Some(window) = window {
            focus_window_for_text_input(window);
        }
    }

    /// Advance a held OUTPUT edge-drag scroll by one step when its 50 ms
    /// deadline arrives. Disarmed in safe mode, while the control panel is
    /// open, on release/cancel, on re-entry and at transcript ends.
    pub(super) fn settle_output_edge_scroll(&mut self, now: Instant) -> bool {
        if self
            .state
            .safe_mode_atomic
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .state
                .control_panel
                .as_ref()
                .is_some_and(|panel| panel.is_open())
        {
            self.state.input_processor.output_reading.cancel_press();
            return false;
        }
        let Some(due) = self.state.input_processor.output_reading.next_edge_scroll() else {
            return false;
        };
        if now < due {
            return false;
        }
        let Ok(shared) = self.state.shared_state.try_lock() else {
            self.schedule_shared_scene_availability_wake();
            return false;
        };
        let Ok(mut scene) = shared.scene.try_lock() else {
            self.schedule_shared_scene_availability_wake();
            return false;
        };
        let tick = self
            .state
            .input_processor
            .tick_output_edge_scroll(&mut scene, now);
        drop(scene);
        drop(shared);
        if tick.selection_started {
            self.take_overlay_text_focus();
        }
        if tick.changed {
            self.state
                .surface_ui
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reading = self.reading_ui();
        }
        tick.changed
    }

    /// Enqueue and process a local-first scroll event.
    ///
    /// Applies the offset locally (< 4ms p99 path). A busy scene lock retains the delta instead of
    /// dropping it; it applies, in order, on the next successful
    /// lock via one coalesced availability wake.
    /// `delta_y` is in `step` units (hud-ljhku.13); the target sizes lines
    /// and pages when the delta applies.
    pub(super) fn enqueue_scroll_event(
        &mut self,
        delta_x: f32,
        delta_y: f32,
        step: tze_hud_input::WheelStep,
    ) {
        self.refresh_widget_hover_tracking();
        let scroll = RetainedScroll {
            x: self.state.cursor_x,
            y: self.state.cursor_y,
            delta_x,
            delta_y,
            step,
            reveal: self.notification_reveal_panel_under_cursor(),
        };
        self.update_overlay_cursor_hittest();

        // Earlier keyboard work and retained clicks keep their place ahead of
        // this wheel, including a post-edit INPUT reset still awaiting the scene.
        if !self.state.pending_keyboard_events.is_empty()
            || !self.state.pending_pointer_buttons.is_empty()
        {
            // Consecutive notches share one entry and coalesce there, so a
            // burst of wheel input can never evict the click ahead of it.
            let keys_ahead = self.state.pending_keyboard_events.len();
            if let Some(RetainedButton {
                keys_ahead: back_keys,
                event: RetainedPointerEvent::Wheel(deltas),
            }) = self.state.pending_pointer_buttons.back_mut()
                && *back_keys == keys_ahead
            {
                retain_scroll(deltas, scroll);
                return;
            }
            self.retain_pointer(RetainedPointerEvent::Wheel(
                std::collections::VecDeque::from([scroll]),
            ));
            return;
        }

        retain_scroll(&mut self.state.pending_scroll, scroll);
        if self.apply_retained_scroll().is_none() {
            // A later key must see this wheel in the same arrival-order FIFO.
            let deltas = std::mem::take(&mut self.state.pending_scroll);
            self.retain_pointer(RetainedPointerEvent::Wheel(deltas));
        }
    }

    /// Apply every retained wheel delta under one lock acquisition.
    /// `None` when the lock is still busy (the deltas stay queued);
    /// otherwise whether any delta was applied.
    fn apply_retained_scroll(&mut self) -> Option<bool> {
        if self.state.pending_scroll.is_empty() {
            return Some(false);
        }
        self.apply_scroll_with(std::collections::VecDeque::new())
    }

    /// Apply retained wheel deltas, then `later` ones, under one scene lock.
    /// None leaves both untouched for a retry.
    fn apply_scroll_with(
        &mut self,
        later: std::collections::VecDeque<RetainedScroll>,
    ) -> Option<bool> {
        let state = self.state.shared_state.try_lock().ok()?;
        let mut scene = state.scene.try_lock().ok()?;
        for scroll in later {
            retain_scroll(&mut self.state.pending_scroll, scroll);
        }
        for retained in std::mem::take(&mut self.state.pending_scroll) {
            if let Some(target) = retained.reveal {
                if let Some(panel) = scene
                    .overlay
                    .notification_reveal_panel
                    .filter(|panel| panel.target == target)
                {
                    let dy = retained.step.to_px(
                        retained.delta_y,
                        tze_hud_input::WHEEL_LINE_PX,
                        panel.bounds.height,
                    );
                    super::notification_reveal::scroll_panel(&mut scene, dy);
                }
                continue;
            }
            if scene.overlay.zone_hit_regions.iter().any(|r| {
                r.kind == ZoneInteractionKind::ReplyField
                    && r.bounds.contains_point(retained.x, retained.y)
            }) {
                let safe_mode = self
                    .state
                    .safe_mode_atomic
                    .load(std::sync::atomic::Ordering::Acquire);
                self.state.notification_reply.handle_wheel(
                    &mut scene,
                    &self.state.notification_reply_visual_layout,
                    safe_mode,
                    retained.delta_y,
                    retained.step,
                );
                continue;
            }
            self.state.input_processor.process_wheel_event(
                &tze_hud_input::ScrollEvent {
                    x: retained.x,
                    y: retained.y,
                    delta_x: retained.delta_x,
                    delta_y: retained.delta_y,
                },
                retained.step,
                &mut scene,
            );
        }
        Some(true)
    }

    /// Retry pointer input a busy scene lock deferred: retained
    /// wheel deltas first (they arrived at their own positions), then one
    /// Move at the current cursor. True when either reached the scene.
    pub(super) fn drain_retained_pointer_input(&mut self) -> bool {
        let scrolled = self.apply_retained_scroll().unwrap_or(false);
        // Presses and releases replay in arrival order, each at the position
        // it arrived at; the first that still finds the lock busy
        // stops the replay and keeps its place.
        let mut pressed = false;
        while let Some(retained) = self.state.pending_pointer_buttons.front().cloned() {
            if retained.keys_ahead > 0 {
                // Keys typed before this pointer input go first.
                self.drain_pending_keyboard_events();
                if self
                    .state
                    .pending_pointer_buttons
                    .front()
                    .is_some_and(|front| front.keys_ahead > 0)
                {
                    break;
                }
            }
            let reached = match retained.event {
                RetainedPointerEvent::Wheel(deltas) => {
                    // Earlier wheel deltas are already ahead of these in
                    // `pending_scroll`; joining them keeps their order. A busy
                    // lock keeps the entry, and what follows it, in place.
                    self.apply_scroll_with(deltas).is_some()
                }
                RetainedPointerEvent::Button {
                    kind,
                    x,
                    y,
                    press_window,
                    at,
                    shift,
                    notification,
                } => {
                    let live = (
                        self.state.cursor_x,
                        self.state.cursor_y,
                        self.state.press_window,
                    );
                    (
                        self.state.cursor_x,
                        self.state.cursor_y,
                        self.state.press_window,
                    ) = (x, y, press_window);
                    // A release first moves to where it happened, so a
                    // press-drag whose moves were deferred still travels.
                    let reached = (kind != PointerEventKind::Up
                        || self.process_pointer_event(
                            PointerEventKind::Move,
                            false,
                            at,
                            shift,
                            None,
                        ))
                        && self.process_pointer_event(kind, false, at, shift, Some(notification));
                    (
                        self.state.cursor_x,
                        self.state.cursor_y,
                        self.state.press_window,
                    ) = live;
                    reached
                }
            };
            if !reached {
                break;
            }
            self.state.pending_pointer_buttons.pop_front();
            pressed = true;
        }
        if pressed {
            // Replay hit-tested at past positions and windows; re-derive
            // overlay capture from the live pointer.
            self.update_overlay_cursor_hittest();
        }
        if pressed && self.state.pending_pointer_buttons.is_empty() {
            // Keys typed after the replayed pointer input follow it now.
            self.drain_pending_keyboard_events();
        }
        let mut moved = false;
        if self.state.pending_pointer_move {
            self.enqueue_pointer_event(PointerEventKind::Move);
            moved = !self.state.pending_pointer_move;
        }
        scrolled || pressed || moved
    }
}

/// Pointer input retained in arrival order behind a press or release that
/// found the scene lock busy.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RetainedButton {
    /// Keyboard events queued before this input arrived; they replay first.
    pub(super) keys_ahead: usize,
    pub(super) event: RetainedPointerEvent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PointerNotificationObservation {
    /// A denied edge cannot inherit a later native press's authorization.
    permitted: bool,
    /// An old Go to press cannot adopt a foreground observed during replay.
    foreground: Option<isize>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum RetainedPointerEvent {
    Button {
        kind: PointerEventKind,
        x: f32,
        y: f32,
        press_window: Option<winit::window::WindowId>,
        at: Instant,
        shift: bool,
        notification: PointerNotificationObservation,
    },
    /// Wheel deltas that arrived behind a retained press or release,
    /// coalesced as `pending_scroll` coalesces them.
    Wheel(std::collections::VecDeque<RetainedScroll>),
}

/// Upper bound on retained presses and releases.
const RETAINED_BUTTON_MAX: usize = 16;

/// One wheel delta retained across a busy scene lock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RetainedScroll {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) delta_x: f32,
    pub(super) delta_y: f32,
    /// Unit of `delta_y` (hud-ljhku.13); only equal units coalesce.
    pub(super) step: tze_hud_input::WheelStep,
    /// A wheel aimed at a reveal panel never reaches content underneath it.
    reveal: Option<tze_hud_scene::graph::overlay::NotificationRevealTarget>,
}

/// Upper bound on retained wheel entries, so contention can never grow memory.
const RETAINED_SCROLL_MAX: usize = 32;

/// Whether two deltas can be summed without changing what applying them in
/// turn does: scroll clamps per application and follow-tail flips on the
/// sign of each delta, so only same-direction deltas per axis combine.
fn same_direction(a: f32, b: f32) -> bool {
    a == 0.0 || b == 0.0 || a.signum() == b.signum()
}

/// Queue `next`, summing it into the newest entry when the pointer has not
/// moved and the direction is unchanged (a notch burst). At the bound the
/// oldest entry can combine into the next entry for the same surface target.
fn retain_scroll(pending: &mut std::collections::VecDeque<RetainedScroll>, next: RetainedScroll) {
    if let Some(last) = pending.back_mut()
        && last.x == next.x
        && last.y == next.y
        && last.step == next.step
        && last.reveal == next.reveal
        && same_direction(last.delta_x, next.delta_x)
        && same_direction(last.delta_y, next.delta_y)
    {
        last.delta_x += next.delta_x;
        last.delta_y += next.delta_y;
        return;
    }
    if pending.len() >= RETAINED_SCROLL_MAX
        && let Some(oldest) = pending.pop_front()
        && let Some(second) = pending.front_mut()
        && oldest.reveal == second.reveal
    {
        second.delta_x += oldest.delta_x;
        second.delta_y += oldest.delta_y;
    }
    pending.push_back(next);
}

impl WinitApp {
    /// Check the `FrameReadySignal` and present the frame if the compositor
    /// has signalled one.
    ///
    /// "WHEN a frame is ready for presentation THEN the compositor thread MUST
    /// signal the main thread via FrameReadySignal, and only the main thread
    /// SHALL call surface.present()."
    ///
    /// The compositor thread stores the rendered `SurfaceTexture` in
    /// `WindowSurface::pending_texture` during `acquire_frame()`. This method
    /// retrieves that exact texture via `take_pending_texture()` and calls
    /// `SurfaceTexture::present()` on it — satisfying the macOS/Metal requirement
    /// that `present()` runs on the main thread, and ensuring we present the
    /// texture the compositor actually rendered into.
    pub(super) fn maybe_present_frame(&mut self) {
        let surface = self.state.window_surface.clone();
        self.maybe_present_frame_with_secondaries(
            || {
                use tze_hud_compositor::surface::PendingPresent;
                let (status, cards) = surface?.present_pending_texture_with_cards();
                match status {
                    PendingPresent::Presented => Some((true, cards)),
                    PendingPresent::Empty => None,
                    PendingPresent::DeferredEncoding => Some((false, Vec::new())),
                }
            },
            Self::present_secondaries,
        );
    }

    pub(super) fn defer_present_until_available(
        &self,
        availability: tze_hud_compositor::surface::PresentAvailability,
    ) -> bool {
        let wake = self.state.wake.clone();
        availability.notify_when_ready(move || {
            tracing::debug!(target: "tze_hud_delay_diagnostic", event = "present_availability_ready");
            wake.notify_main(crate::idle_efficiency::RuntimeWakeupSource::FrameReady);
        })
    }

    /// Keep signal consumption and actual-present accounting on the production
    /// path while the headless harness substitutes only the swapchain operation.
    /// `Some(false)` means deferred encoding; `None` means no pending image.
    /// A newer ready generation arriving during this attempt remains unread.
    #[cfg(test)]
    pub(super) fn maybe_present_frame_with(
        &mut self,
        present_primary: impl FnOnce() -> Option<bool>,
    ) {
        self.maybe_present_frame_with_secondaries(
            || present_primary().map(|presented| (presented, Vec::new())),
            Self::present_secondaries,
        );
    }

    /// Substitute only final swapchain operations in the headless harness.
    /// Consume the observed ready generation before either display operation:
    /// a new secondary submission during a slow present must remain unread.
    pub(super) fn maybe_present_frame_with_secondaries(
        &mut self,
        present_primary: impl FnOnce() -> Option<(bool, Vec<tze_hud_scene::SceneId>)>,
        present_secondaries: impl FnOnce(&Self) -> super::displays::SecondaryPresentation,
    ) {
        let ready = self.state.frame_ready_rx.has_changed().unwrap_or(false);
        if ready || self.state.deferred_present {
            // Consume only the observed generation before presenting. A newer
            // submission racing with this attempt remains changed for next turn.
            if ready {
                let _ = self.state.frame_ready_rx.borrow_and_update();
            }
            let (secondary_presented, mut deferred, mut cards) = present_secondaries(self);
            self.state.deferred_present = false;
            let mut primary_presented = false;
            if let Some((presented, primary_cards)) = present_primary() {
                // Present under the same mutex that guards pending swapchain
                // ownership so acquire/present cannot interleave into a
                // double-acquire validation error on some backends.
                if presented {
                    primary_presented = true;
                    cards.extend(primary_cards);
                    self.state.wake.counters().record_present();
                    if let Some(measurement) = self.state.quiescent_efficiency.as_mut() {
                        measurement.record_first_present(Instant::now());
                    }
                } else {
                    self.state.deferred_present = true;
                    if let Some(surface) = &self.state.window_surface {
                        deferred.push(surface.present_availability());
                    }
                }
            }
            if !cards.is_empty() {
                self.go_to_presented(cards);
            }
            if primary_presented || secondary_presented {
                // Re-anchor the portal composer IME area once the presented frame has
                // published its fresh visual layout (e.g. immediately after Shift+Enter).
                self.update_composer_ime_cursor_area();
            }
            self.state.deferred_present |= !deferred.is_empty();
            for availability in deferred {
                self.defer_present_until_available(availability);
            }
            tracing::debug!(
                target: "tze_hud_delay_diagnostic",
                event = "ordinary_present_poll",
                ready,
                deferred = self.state.deferred_present,
                secondary_presented,
                primary_presented,
            );
        }
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use tokio::sync::Mutex;

    use super::*;

    #[test]
    fn overlay_extended_style_requires_toolwindow_and_noactivate_without_appwindow() {
        const NOACTIVATE: u32 = 0x0800_0000;
        const TOOLWINDOW: u32 = 0x0000_0080;
        const APPWINDOW: u32 = 0x0004_0000;
        // Topmost, transparent, layered, no-redirection bitmap.
        const UNRELATED: u32 = 0x0028_0028;
        let ready = UNRELATED | NOACTIVATE | TOOLWINDOW;

        assert_eq!(overlay_extended_style(UNRELATED | APPWINDOW), ready);
        assert_eq!(overlay_extended_style(ready), ready);
        assert!(overlay_extended_style_ready(ready));
        assert!(!overlay_extended_style_ready(ready & !NOACTIVATE));
        assert!(!overlay_extended_style_ready(ready & !TOOLWINDOW));
        assert!(!overlay_extended_style_ready(ready | APPWINDOW));
    }

    #[test]
    fn outer_focus_return_preserves_origin_and_user_switches() {
        let mut origin = FocusOrigin::default();
        assert_eq!(origin.leave(true), None, "nontext clicks never acquire");
        origin.acquire(Some(10), false); // External editor -> composer.
        origin.acquire(Some(20), true); // Primary -> secondary HUD.
        origin.acquire(Some(21), true); // Composer -> panel -> card.
        assert_eq!(origin.leave(true), Some(10));
        assert_eq!(origin.leave(true), None, "return is consumed once");

        origin.acquire(Some(10), false);
        assert_eq!(
            origin.leave(false),
            None,
            "third-app switch wins over late exit"
        );
        assert_eq!(
            origin.leave(true),
            None,
            "late exit cannot resurrect old origin"
        );
        origin.acquire(Some(10), false);
        origin.acquire(Some(30), false); // A new explicit take from a third app.
        assert_eq!(origin.leave(true), Some(30));
        origin.acquire(None, false);
        assert_eq!(origin.leave(true), None);

        // A tray visit: the taskbar was in front, the sampled app gets keys.
        origin.acquire(Some(40), false);
        origin.redirect(Some(10));
        assert_eq!(origin.leave(true), Some(10));
        origin.acquire(Some(40), false);
        origin.redirect(Some(10));
        assert_eq!(origin.leave(false), None, "a switch during the visit wins");
        origin.acquire(Some(40), false);
        origin.redirect(None);
        assert_eq!(origin.leave(true), None, "no app window: Windows decides");

        origin.acquire(Some(10), false);
        let outer = origin.previous;
        origin.acquire(Some(40), false); // The tray menu took the foreground.
        origin.redirect(outer);
        assert_eq!(
            origin.leave(true),
            Some(10),
            "nested tray preserves outer origin"
        );
    }

    #[test]
    fn foreground_lock_timeout_is_restored_after_focus() {
        let saved_timeout = 2_147_483_647;
        let calls = RefCell::new(Vec::new());
        let (focused, attempt) = with_temporary_foreground_lock_timeout(
            || {
                calls.borrow_mut().push("read".to_string());
                Some(saved_timeout)
            },
            |timeout| {
                calls.borrow_mut().push(format!("set:{timeout}"));
                true
            },
            || {
                calls.borrow_mut().push("focus".to_string());
                true
            },
        );

        assert!(focused, "the existing focus sequence must still run");
        assert_eq!(
            calls.into_inner(),
            vec![
                "read".to_string(),
                "set:0".to_string(),
                "focus".to_string(),
                format!("set:{saved_timeout}"),
            ],
            "the saved timeout must be restored after foreground acquisition"
        );
        assert_eq!(
            attempt,
            ForegroundLockTimeoutAttempt {
                previous_timeout: Some(saved_timeout),
                lock_cleared: true,
                lock_restored: Some(true),
            }
        );
        assert!(
            !attempt.setting_may_be_left_altered(),
            "a complete SPI bracket must remain silent in the failure-only diagnostic path"
        );
    }

    #[test]
    fn foreground_lock_timeout_zero_is_not_rewritten() {
        let calls = RefCell::new(Vec::new());
        let (focused, attempt) = with_temporary_foreground_lock_timeout(
            || {
                calls.borrow_mut().push("read".to_string());
                Some(0)
            },
            |timeout| {
                calls.borrow_mut().push(format!("set:{timeout}"));
                true
            },
            || {
                calls.borrow_mut().push("focus".to_string());
                true
            },
        );

        assert!(focused, "the existing focus sequence must still run");
        assert_eq!(
            calls.into_inner(),
            vec!["read".to_string(), "focus".to_string()],
            "an already-clear lock must not incur redundant global SPI writes"
        );
        assert_eq!(
            attempt,
            ForegroundLockTimeoutAttempt {
                previous_timeout: Some(0),
                lock_cleared: true,
                lock_restored: Some(true),
            }
        );
        assert!(
            !attempt.setting_may_be_left_altered(),
            "an already-clear lock must not enter the failure-only diagnostic path"
        );
    }

    #[test]
    fn foreground_lock_timeout_is_not_changed_without_a_saved_value() {
        let calls = RefCell::new(Vec::new());
        let (focused, attempt) = with_temporary_foreground_lock_timeout(
            || {
                calls.borrow_mut().push("read".to_string());
                None
            },
            |timeout| {
                calls.borrow_mut().push(format!("set:{timeout}"));
                true
            },
            || {
                calls.borrow_mut().push("focus".to_string());
                true
            },
        );

        assert!(
            focused,
            "a failed SPI read must preserve the existing focus path"
        );
        assert_eq!(
            calls.into_inner(),
            vec!["read".to_string(), "focus".to_string()],
            "without the previous timeout, the helper must not make an un-restorable change"
        );
        assert!(
            !attempt.setting_may_be_left_altered(),
            "a failed read cannot leave the setting altered and must not produce a false foreground-acquisition warning"
        );
        assert_eq!(
            attempt,
            ForegroundLockTimeoutAttempt {
                previous_timeout: None,
                lock_cleared: false,
                lock_restored: None,
            }
        );
    }

    #[test]
    fn foreground_lock_timeout_is_restored_after_a_failed_clear() {
        let saved_timeout = 2_147_483_647;
        let calls = RefCell::new(Vec::new());
        let set_results = RefCell::new(VecDeque::from([false, true]));
        let (focused, attempt) = with_temporary_foreground_lock_timeout(
            || {
                calls.borrow_mut().push("read".to_string());
                Some(saved_timeout)
            },
            |timeout| {
                calls.borrow_mut().push(format!("set:{timeout}"));
                set_results
                    .borrow_mut()
                    .pop_front()
                    .expect("clear and restore calls must be paired")
            },
            || {
                calls.borrow_mut().push("focus".to_string());
                true
            },
        );

        assert!(
            focused,
            "a failed clear must preserve the existing focus path"
        );
        assert_eq!(
            calls.into_inner(),
            vec![
                "read".to_string(),
                "set:0".to_string(),
                "focus".to_string(),
                format!("set:{saved_timeout}"),
            ],
            "a captured timeout must be restored even when the clear call reports failure"
        );
        assert_eq!(
            attempt,
            ForegroundLockTimeoutAttempt {
                previous_timeout: Some(saved_timeout),
                lock_cleared: false,
                lock_restored: Some(true),
            }
        );
        assert!(
            !attempt.setting_may_be_left_altered(),
            "a failed clear followed by a successful restore cannot leave the setting altered"
        );
    }

    #[test]
    fn foreground_lock_timeout_restore_failure_is_reported() {
        let saved_timeout = 2_147_483_647;
        let calls = RefCell::new(Vec::new());
        let set_results = RefCell::new(VecDeque::from([true, false]));
        let (focused, attempt) = with_temporary_foreground_lock_timeout(
            || {
                calls.borrow_mut().push("read".to_string());
                Some(saved_timeout)
            },
            |timeout| {
                calls.borrow_mut().push(format!("set:{timeout}"));
                set_results
                    .borrow_mut()
                    .pop_front()
                    .expect("clear and restore calls must be paired")
            },
            || {
                calls.borrow_mut().push("focus".to_string());
                true
            },
        );

        assert!(focused, "the existing focus sequence must still run");
        assert_eq!(
            calls.into_inner(),
            vec![
                "read".to_string(),
                "set:0".to_string(),
                "focus".to_string(),
                format!("set:{saved_timeout}"),
            ],
            "a successful clear must still be followed by restoration after focus"
        );
        assert_eq!(
            attempt,
            ForegroundLockTimeoutAttempt {
                previous_timeout: Some(saved_timeout),
                lock_cleared: true,
                lock_restored: Some(false),
            }
        );
        assert!(
            attempt.setting_may_be_left_altered(),
            "only a successful clear followed by a failed restore warrants a foreground-repair warning"
        );
    }

    #[test]
    fn pending_input_latency_drains_into_split_latency_fields() {
        use crate::input_latency::record_committed_input_response;

        let pending = Arc::new(StdMutex::new(VecDeque::new()));
        let started = Instant::now() - std::time::Duration::from_millis(3);
        let scene_commit_at = Instant::now() - std::time::Duration::from_millis(1);
        let batch_id = tze_hud_scene::SceneId::new();
        record_pending_input_latency(&pending, started, 125);
        record_committed_input_response(&pending, started, 125, batch_id, scene_commit_at);
        // Repeating an outstanding response does not append another sample.
        record_committed_input_response(&pending, started, 999, batch_id, scene_commit_at);
        assert!(drain_pending_input_latency(&pending, &[batch_id], None).is_none());
        let mut failed_telemetry = tze_hud_telemetry::FrameTelemetry::new(1);
        failed_telemetry.stage7_gpu_submit_us = 17;
        let failed_outcome = tze_hud_compositor::renderer::frame::WindowedPresentOutcome {
            telemetry: failed_telemetry,
            surface_acquired: true,
            gpu_submitted: false,
            signature_current: true,
        };
        // A duration must never substitute for the actual submission result.
        assert!(
            drain_windowed_input_latency(&pending, &[batch_id], failed_outcome.gpu_submitted)
                .is_none()
        );
        assert_eq!(failed_outcome.telemetry.stage7_gpu_submit_us, 17);
        assert_eq!(
            pending.lock().unwrap().len(),
            2,
            "failed submit retains samples"
        );
        let unrelated = tze_hud_scene::SceneId::new();
        // Inject the production post-submit present/poll failure shape; this is
        // outcome-to-drain coverage, not a GPU panic reproduction.
        let submitted_outcome = tze_hud_compositor::renderer::frame::WindowedPresentOutcome {
            telemetry: tze_hud_telemetry::FrameTelemetry::new(2),
            surface_acquired: true,
            gpu_submitted: true,
            signature_current: true,
        };
        let gpu_submitted = submitted_outcome.gpu_submitted;
        let skipped_stage_telemetry = submitted_outcome.telemetry;
        assert_eq!(skipped_stage_telemetry.stage7_gpu_submit_us, 0);
        assert_eq!(
            drain_windowed_input_latency(&pending, &[unrelated], gpu_submitted),
            Some((125, 0, 0)),
            "anonymous input is local ack only; an unrelated batch is not a response"
        );
        assert_eq!(pending.lock().unwrap().len(), 1);

        let (local_ack, scene_commit, next_present) =
            drain_pending_input_latency(&pending, &[batch_id], Some(Instant::now()))
                .expect("sample drains");

        assert_eq!(local_ack, 125);
        assert!(scene_commit >= 2_000);
        assert!(next_present >= 3_000);
        assert!(scene_commit < next_present);
        assert!(
            drain_pending_input_latency(&pending, &[batch_id], Some(Instant::now())).is_none(),
            "sample should be consumed exactly once"
        );
        // An invalid commit ordering is refused, rather than becoming a zero sample.
        record_committed_input_response(&pending, Instant::now(), 125, batch_id, started);
        assert!(drain_pending_input_latency(&pending, &[batch_id], Some(Instant::now())).is_none());
    }

    #[test]
    fn pending_input_latency_clamps_sub_microsecond_local_ack_to_nonzero_sample() {
        let pending = Arc::new(StdMutex::new(VecDeque::new()));
        let started = Instant::now() - std::time::Duration::from_millis(1);
        record_pending_input_latency(&pending, started, 0);

        let (local_ack, _, _) = drain_pending_input_latency(&pending, &[], Some(Instant::now()))
            .expect("sample drains");

        assert_eq!(local_ack, 1);
    }

    #[test]
    fn quiescent_measurement_uses_only_the_post_settle_runtime_counter_delta() {
        for (allowed, expected) in [
            (0, None),
            (1, None),
            (8, None),
            (3, Some(3)),
            (0x50, Some(0x50)),
            (0xf, Some(3)),
            (usize::MAX, Some(3)),
        ] {
            let selected = quiescent_cpu_mask(allowed);
            assert_eq!(selected, expected);
            if let Some(mask) = selected {
                assert_eq!(mask.count_ones(), 2);
                assert_eq!(mask & !allowed, 0, "admission must never widen affinity");
            }
        }

        let now = Instant::now();
        let config = WindowedQuiescentEfficiencyConfig {
            emit_path: std::env::temp_dir().join("quiescent-efficiency-test.json"),
            build: "test-build".to_string(),
        };
        let adapter = tze_hud_compositor::CompositorAdapterInfo {
            name: "Microsoft Basic Render Driver (WARP)".to_string(),
            backend: "Dx12".to_string(),
            device_type: "Cpu".to_string(),
            driver: "test-driver".to_string(),
            driver_info: "test-driver-info".to_string(),
            vendor: 0,
            device: 0,
        };
        let mut measurement = WindowedQuiescentEfficiencyRunState::new(
            config,
            WindowMode::Overlay,
            640,
            360,
            adapter,
            now,
        );
        let counters = crate::idle_efficiency::IdleEfficiencyCounters::default();

        measurement.record_first_present(now);
        assert_eq!(
            measurement.next_deadline(),
            Some(now + Duration::from_secs(5)),
            "the mandatory five-second settle must begin after an actual present"
        );
        assert!(
            measurement
                .advance(now + Duration::from_millis(4_999), &counters)
                .is_none()
        );

        let settled_at = now + Duration::from_secs(5);
        assert!(measurement.advance(settled_at, &counters).is_none());
        counters.record_main_wakeup(crate::idle_efficiency::RuntimeWakeupSource::SceneChange);
        counters.record_gpu_submission();

        let completed = measurement
            .advance(settled_at + Duration::from_secs(60), &counters)
            .expect("the mandatory sixty-second interval must emit a result");
        assert_eq!(
            completed.artifact.runtime.window_mode,
            EfficiencyWindowMode::Overlay
        );
        assert_eq!(completed.artifact.settling_duration_ms, 5_000);
        assert_eq!(completed.artifact.interval_duration_ms, 60_000);
        assert_eq!(completed.artifact.wakeups.main_loop, 1);
        assert_eq!(completed.artifact.gpu.queue_submissions, 1);
        assert_eq!(completed.artifact.wakeups.excluded_sampler, 1);
        assert!(
            !completed.validation.passed,
            "a real post-settle GPU submission must make the runtime artifact fail"
        );
    }

    #[test]
    fn unchanged_windowed_scene_sleeps_after_animation_completes() {
        assert!(!frame_needs_render(false, false, false, false, false));
        for (scene, geometry, animation, composer) in [
            (true, false, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, false, true),
        ] {
            assert!(frame_needs_render(
                scene, geometry, animation, composer, false
            ));
        }
        assert!(
            !frame_needs_render(false, false, false, false, false),
            "the same production consumer sleeps after the transition lands"
        );
    }

    #[test]
    fn successful_surface_recovery_repaints_an_unchanged_scene() {
        assert!(
            frame_needs_render(false, false, false, false, true),
            "a reconfigured surface needs one fresh frame even when scene state is unchanged"
        );
    }

    #[test]
    fn surface_repaint_requirement_survives_lock_miss_until_submit() {
        let pending_after_recovery = update_surface_repaint_pending(false, true, false);
        assert!(pending_after_recovery);
        assert!(
            frame_needs_render(false, false, false, false, pending_after_recovery),
            "the recovered surface must request a fresh frame even for an unchanged scene"
        );

        let pending_after_lock_miss =
            update_surface_repaint_pending(pending_after_recovery, false, false);
        assert!(
            pending_after_lock_miss,
            "a scene-lock miss must not discard the recovered-surface repaint requirement"
        );

        assert!(
            !update_surface_repaint_pending(pending_after_lock_miss, false, true),
            "the repaint requirement clears only after a frame submits"
        );
    }

    /// `spin_acquire` is the bounded-wait acquisition used on the main-thread
    /// interactive-feedback path (active drag move / resize step).  It must:
    /// acquire immediately when free, wait out a brief contending holder and
    /// still acquire within budget, and give up (return `None`) — never
    /// hard-block — once a holder outlasts the budget.  This is what keeps a
    /// dragged window tracking the pointer instead of jumping in bursts, and a
    /// `Ctrl+`/`-` resize landing the same frame, without ever freezing the UI
    /// thread on a pathological lock holder. Deliberately a plain
    /// `#[test]` (no runtime) to also assert it works off the async runtime.
    #[test]
    fn spin_acquire_waits_out_brief_holder_but_yields_on_overrun() {
        // Free lock → immediate Some.
        let m: Arc<Mutex<u32>> = Arc::new(Mutex::new(7));
        {
            let g =
                spin_acquire(&m, Duration::from_millis(50)).expect("free mutex acquires at once");
            assert_eq!(*g, 7);
        }

        // Holder releases after a brief hold → spin_acquire waits it out.
        let m2 = Arc::clone(&m);
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let g = m2.try_lock().expect("holder takes the free lock");
            acquired_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(10));
            drop(g);
        });
        acquired_rx.recv().unwrap(); // ensure the holder owns the lock first
        assert!(
            spin_acquire(&m, Duration::from_secs(2)).is_some(),
            "spin_acquire must wait out a brief holder and acquire within budget"
        );
        holder.join().unwrap();

        // Holder outlasts the budget → spin_acquire gives up promptly.
        let m3 = Arc::clone(&m);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let g = m3.try_lock().expect("holder takes the free lock");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap(); // hold until the assertion completes
            drop(g);
        });
        held_rx.recv().unwrap();
        let start = Instant::now();
        let guard = spin_acquire(&m, Duration::from_millis(10));
        let elapsed = start.elapsed();
        assert!(
            guard.is_none(),
            "spin_acquire must return None once the budget elapses"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "spin_acquire must return promptly after the budget, not hard-block"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    use super::super::portal::PortalProjectionDrain;
    use super::super::test_support::{
        make_windowed_keyboard_test_app, multi_surface_portal_scene, portal_scene_with_focus,
        scene_with_capture_tile, scene_with_drag_handle_tile,
    };
    use tze_hud_input::{FocusManager, InputProcessor, PointerEventKind};

    /// Retained wheel input keeps order across positions, sums a burst at one
    /// position, and stays bounded however long the lock is held.
    #[test]
    fn retained_scroll_coalesces_bursts_and_stays_bounded() {
        use super::{RETAINED_SCROLL_MAX, RetainedScroll, retain_scroll};
        let at = |x: f32, dy: f32| RetainedScroll {
            x,
            y: 0.0,
            delta_x: 0.0,
            delta_y: dy,
            step: tze_hud_input::WheelStep::Pixels,
            reveal: None,
        };
        let mut pending = std::collections::VecDeque::new();
        retain_scroll(&mut pending, at(1.0, 10.0));
        retain_scroll(&mut pending, at(1.0, 10.0));
        retain_scroll(&mut pending, at(2.0, -5.0));
        assert_eq!(pending, [at(1.0, 20.0), at(2.0, -5.0)]);

        // A reversal at the same position stays separate: summing 60 down and
        // 3 up would hide the upward notch that leaves the tail.
        retain_scroll(&mut pending, at(2.0, 5.0));
        assert_eq!(pending.len(), 3);
        retain_scroll(&mut pending, at(2.0, -5.0));
        assert_eq!(pending.len(), 4);

        for i in 0..200 {
            retain_scroll(&mut pending, at(10.0 + i as f32, 1.0));
        }
        assert_eq!(pending.len(), RETAINED_SCROLL_MAX);
        let total: f32 = pending.iter().map(|r| r.delta_y).sum();
        assert_eq!(
            total,
            20.0 - 5.0 + 5.0 - 5.0 + 200.0,
            "bounding never discards a delta"
        );

        // Line and pixel deltas never sum: their sizes differ per target
        // (hud-ljhku.13).
        let mut pending = std::collections::VecDeque::new();
        retain_scroll(&mut pending, at(1.0, 10.0));
        retain_scroll(
            &mut pending,
            RetainedScroll {
                step: tze_hud_input::WheelStep::Lines,
                ..at(1.0, 5.0)
            },
        );
        assert_eq!(pending.len(), 2);
    }

    #[test]
    fn empty_portal_ingress_drain_does_not_create_a_compositor_generation() {
        let mut scene = tze_hud_scene::SceneGraph::new(1920.0, 1080.0);
        scene.create_tab("Main", 0).unwrap();
        let mut app =
            make_windowed_keyboard_test_app(scene, FocusManager::new(), InputProcessor::new());
        app.state.wake.main_work_notifier().notify();
        let checkpoint = app.state.wake.main_work_checkpoint();
        let compositor_generation = app.state.wake.compositor().checkpoint();

        let drain = app.drain_portal_projection();
        let scene_changed = drain.scene_changed();

        assert!(!scene_changed);
        assert!(!drain.is_deferred());
        assert!(
            !app.state
                .wake
                .finish_main_work_after_settle(checkpoint, scene_changed)
        );
        assert_eq!(
            app.state.wake.compositor().checkpoint(),
            compositor_generation
        );
    }

    /// Portal work deferred by a held scene lock must wait for the one
    /// availability completion, not manufacture periodic retry wakes from its
    /// already-due portal deadline.
    #[test]
    fn held_scene_lock_retries_portal_drain_only_after_availability() {
        use std::time::{Duration, Instant};

        let mut app = make_windowed_app_with_pending_portal_publish("proj-availability-wake");
        let shared_state = Arc::clone(&app.state.shared_state);
        let guard = shared_state
            .try_lock()
            .expect("shared scene must be free before inducing contention");
        let portals = app.state.portal_projection_driver.portal_handle();
        let key = tze_hud_portal::hub::PortalKey::new("wake-test", "proj-availability-wake");
        let before = format!("{:?}", portals.hub.lock().unwrap().get(&key).unwrap());
        let compositor_before = app.state.wake.compositor().checkpoint();
        let main_work_before = app.state.wake.main_work_generation();

        let drain = app.drain_portal_projection();
        assert_eq!(drain, PortalProjectionDrain::Deferred);
        assert_eq!(
            format!("{:?}", portals.hub.lock().unwrap().get(&key).unwrap()),
            before,
            "deferred Scene availability consumes neither due nor dirty/unread state"
        );
        app.schedule_shared_scene_availability_wake();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            app.state.wake.main_work_generation(),
            main_work_before,
            "held scene lock must cause zero periodic portal retry wakes"
        );
        assert_eq!(
            app.state.wake.compositor().checkpoint(),
            compositor_before,
            "held scene lock must not create compositor retry work"
        );

        drop(guard);

        let deadline = Instant::now() + Duration::from_secs(1);
        while app.state.wake.main_work_generation() == main_work_before {
            assert!(
                Instant::now() < deadline,
                "availability release must schedule the deferred portal drain"
            );
            std::thread::yield_now();
        }

        let drain = app.drain_portal_projection();
        assert_eq!(
            drain,
            PortalProjectionDrain::Completed {
                scene_changed: true
            }
        );
        let checkpoint = app.state.wake.main_work_checkpoint();
        assert!(app.state.wake.finish_main_work(checkpoint));
        assert_eq!(
            app.state.wake.compositor().checkpoint(),
            compositor_before + 1,
            "the release-driven portal drain owns exactly one compositor wake"
        );
    }

    #[test]
    fn main_only_portal_publish_drains_to_one_post_mutation_scene_wake() {
        let mut app = make_windowed_app_with_pending_portal_publish("proj-scene-wake");
        app.state.wake.main_work_notifier().notify();
        let checkpoint = app.state.wake.main_work_checkpoint();
        let compositor_generation = app.state.wake.compositor().checkpoint();
        let (scene_version_before, tile_count_before) = {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            (scene.version, scene.tiles.len())
        };

        let drain = app.drain_portal_projection();
        let scene_changed = drain.scene_changed();

        assert!(scene_changed);
        assert!(!drain.is_deferred());
        {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            assert!(scene.version > scene_version_before);
            assert!(scene.tiles.len() > tile_count_before);
        }
        assert!(
            app.state
                .wake
                .finish_main_work_after_settle(checkpoint, scene_changed)
        );
        assert_eq!(
            app.state.wake.compositor().checkpoint(),
            compositor_generation + 1
        );
        let observed = app
            .state
            .wake
            .compositor()
            .wait(compositor_generation, None);
        assert_eq!(
            observed.source,
            crate::idle_efficiency::RuntimeWakeupSource::SceneChange
        );
    }

    #[test]
    fn typed_portal_deadline_owns_the_single_post_mutation_wake() {
        use crate::idle_efficiency::RuntimeWakeupSource;
        use crate::portal::{PortalTimedAuthority, PortalWakeDeadline};
        use tze_hud_portal::hub::DeadlineKind;
        for (authority, expected) in [
            (None, RuntimeWakeupSource::SceneChange),
            (
                Some(PortalTimedAuthority::Hub(DeadlineKind::Render)),
                RuntimeWakeupSource::AnimationDeadline,
            ),
            (
                Some(PortalTimedAuthority::Hub(DeadlineKind::ActivityCue)),
                RuntimeWakeupSource::AnimationDeadline,
            ),
            (
                Some(PortalTimedAuthority::Hub(DeadlineKind::Liveness)),
                RuntimeWakeupSource::TtlDeadline,
            ),
            (
                Some(PortalTimedAuthority::Hub(DeadlineKind::InputExpiry)),
                RuntimeWakeupSource::TtlDeadline,
            ),
            (
                Some(PortalTimedAuthority::Scene),
                RuntimeWakeupSource::TtlDeadline,
            ),
        ] {
            let now = std::time::Instant::now();
            let deadline = super::super::portal_deadline_after_drain(
                PortalWakeDeadline {
                    wall_us: 100,
                    authority,
                },
                now,
                100,
                super::super::PortalProjectionDrain::Completed {
                    scene_changed: false,
                },
            )
            .unwrap();
            assert_eq!(deadline, super::super::wake::Deadline::new(now, expected));
        }
        let mut app = make_windowed_app_with_pending_portal_publish("proj-typed-wake");
        app.state
            .wake
            .mark_main_work_pending(crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline);
        let checkpoint = app.state.wake.main_work_checkpoint();
        let compositor_generation = app.state.wake.compositor().checkpoint();

        let drain = app.drain_portal_projection();
        let scene_changed = drain.scene_changed();

        assert!(scene_changed);
        assert!(!drain.is_deferred());
        assert!(
            app.state
                .wake
                .finish_main_work_after_settle(checkpoint, scene_changed)
        );
        assert_eq!(
            app.state.wake.compositor().checkpoint(),
            compositor_generation + 1
        );
        let observed = app
            .state
            .wake
            .compositor()
            .wait(compositor_generation, None);
        assert_eq!(
            observed.source,
            crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline
        );
    }

    #[test]
    fn cancelled_wait_claims_a_deadline_crossed_before_settle_checkpoint() {
        let mut scene = tze_hud_scene::SceneGraph::new(1920.0, 1080.0);
        scene.create_tab("Main", 0).unwrap();
        let mut app =
            make_windowed_keyboard_test_app(scene, FocusManager::new(), InputProcessor::new());
        let deadline_at = std::time::Instant::now() + std::time::Duration::from_millis(10);
        app.state.scheduled_main_deadline = Some(crate::windowed::wake::Deadline::new(
            deadline_at,
            crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline,
        ));
        let counters_before = app.state.wake.counters().snapshot();

        assert!(
            app.claim_due_scheduled_main_deadline(
                deadline_at - std::time::Duration::from_millis(1)
            )
            .is_none(),
            "a WaitCancelled turn just before T must leave the deadline scheduled"
        );
        assert!(
            app.claim_due_scheduled_main_deadline(
                deadline_at + std::time::Duration::from_millis(1)
            )
            .is_some()
        );
        assert_eq!(
            app.state.wake.counters().snapshot().main_loop_wakeups,
            counters_before.main_loop_wakeups,
            "a deadline piggybacked on a cancelled wait must not count a second main wake"
        );
        let checkpoint = app.state.wake.main_work_checkpoint();
        let compositor_generation = app.state.wake.compositor().checkpoint();
        assert!(
            app.state
                .wake
                .finish_main_work_after_settle(checkpoint, false)
        );
        assert_eq!(
            app.state.wake.compositor().checkpoint(),
            compositor_generation + 1
        );
        let observed = app
            .state
            .wake
            .compositor()
            .wait(compositor_generation, None);
        assert_eq!(
            observed.source,
            crate::idle_efficiency::RuntimeWakeupSource::TtlDeadline
        );
        assert!(app.state.scheduled_main_deadline.is_none());
    }

    #[test]
    fn pointer_down_on_drag_handle_requests_guaranteed_feedback_from_snapshot_gate() {
        let (scene, _tile_id, _element_id, _interaction_id) =
            scene_with_drag_handle_tile(400.0, 300.0, 600.0, 200.0);
        let snapshot = crate::pipeline::HitTestSnapshot::from_scene(&scene);

        assert!(
            pointer_down_starts_guaranteed_feedback_gesture(
                &snapshot,
                700.0,
                300.0,
                PortalWindowTokens::default(),
                None,
            ),
            "PointerDown on a drag handle must spin-acquire so the drag state can start under contention"
        );
    }

    #[test]
    fn pointer_down_on_resize_affordance_requests_guaranteed_feedback_from_snapshot_gate() {
        let (scene, _tab_id, _tile_id, _fm) = portal_scene_with_focus();
        let snapshot = crate::pipeline::HitTestSnapshot::from_scene(&scene);

        assert!(
            pointer_down_starts_guaranteed_feedback_gesture(
                &snapshot,
                496.0,
                250.0,
                PortalWindowTokens::default(),
                None,
            ),
            "PointerDown on a portal resize affordance must spin-acquire so the resize gesture can start under contention"
        );
    }

    /// the pre-lock guaranteed-feedback predicate must also fire when
    /// the pointer is on the resize corner of a NON-scrollable portal *frame*
    /// that contains scrollable panes — the first-class / multi-surface layout.
    /// Before the fix this keyed off the focused tile being scrollable, so a
    /// frame-corner Down fell back to a one-shot `try_lock` and could be dropped
    /// under scene-lock contention, leaving the new resize path intermittently
    /// inert.
    #[test]
    fn pointer_down_on_multi_surface_frame_corner_requests_guaranteed_feedback() {
        let (scene, _tab_id, _frame_id, _transcript_id, _composer_id, _shield_id, _fm) =
            multi_surface_portal_scene();
        let snapshot = crate::pipeline::HitTestSnapshot::from_scene(&scene);

        // Frame is (100,100,400,300) → bottom-right corner (500,400); (498,398)
        // sits in the affordance band. The frame itself is NOT scrollable.
        assert!(
            pointer_down_starts_guaranteed_feedback_gesture(
                &snapshot,
                498.0,
                398.0,
                PortalWindowTokens::default(),
                None,
            ),
            "PointerDown on a multi-surface portal frame's resize corner must spin-acquire \
             even though the frame tile is not itself scrollable"
        );
    }

    #[test]
    fn ordinary_pointer_down_does_not_request_guaranteed_feedback_spin() {
        let (scene, _tile_id) = scene_with_capture_tile();
        let snapshot = crate::pipeline::HitTestSnapshot::from_scene(&scene);

        assert!(
            !pointer_down_starts_guaranteed_feedback_gesture(
                &snapshot,
                320.0,
                420.0,
                PortalWindowTokens::default(),
                None,
            ),
            "ordinary content PointerDown must stay on the single try_lock path to preserve click-to-focus latency"
        );
    }

    /// regression (end-to-end): drive the *full* pointer pipeline
    /// (`WinitApp::enqueue_pointer_event`) so click-to-focus and the resize
    /// handler run in their real order on one pointer-down — the coverage the
    /// live OS-injection sweep found was missing.
    ///
    /// The frame carries a focusable region, so the corner pointer-down moves
    /// keyboard focus onto the (non-scrollable) frame — reproducing the live
    /// state where the initiating click disqualified the old focus-gated resize.
    /// A subsequent move must then grow the whole portal. Under the old gate the
    /// gesture never started, so the move found nothing to update and the frame
    /// stayed put.
    #[test]
    fn enqueue_pointer_corner_drag_resizes_whole_portal_after_click_to_focus() {
        use tze_hud_scene::types::{HitRegionNode, Node, NodeData};
        use tze_hud_scene::{Rect, SceneId};

        let (mut scene, tab_id, frame_id, _transcript_id, composer_id, _shield_id, fm) =
            multi_surface_portal_scene();

        // Make the frame focusable so the corner-click moves focus onto it (the
        // live click-to-focus behaviour). Focus starts on the composer (set by
        // the scene helper); the corner-down must pull it to the frame.
        let frame_region_id = SceneId::new();
        scene
            .set_tile_root(
                frame_id,
                Node {
                    layout: Default::default(),
                    id: frame_region_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0.0, 0.0, 400.0, 300.0),
                        interaction_id: "portal-frame-focus".to_string(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();

        assert_eq!(
            fm.current_owner(tab_id).tile_id(),
            Some(composer_id),
            "focus must start on the scrollable composer pane"
        );

        let mut app = make_windowed_keyboard_test_app(scene, fm, InputProcessor::new());

        let read = |app: &WinitApp, id: tze_hud_scene::SceneId| {
            let shared = app.state.shared_state.try_lock().unwrap();
            let scene = shared.scene.try_lock().unwrap();
            scene.tiles.get(&id).unwrap().bounds
        };
        let frame_before = read(&app, frame_id);

        // PointerDown on the frame's bottom-right resize corner (500,400 corner;
        // 498,398 within the band). This ONE event runs click-to-focus (moving
        // focus composer → frame) and THEN the resize handler, in the real order.
        app.state.cursor_x = 498.0;
        app.state.cursor_y = 398.0;
        app.enqueue_pointer_event(PointerEventKind::Down);

        assert_eq!(
            app.state.focus_manager.current_owner(tab_id).tile_id(),
            Some(frame_id),
            "the corner click-to-focus must move focus onto the non-scrollable frame — \
             the exact state that made the old focus-gated resize inert"
        );

        // PointerMove outward: the active gesture must grow the whole portal.
        app.state.cursor_x = 570.0;
        app.state.cursor_y = 470.0;
        app.enqueue_pointer_event(PointerEventKind::Move);

        let frame_after = read(&app, frame_id);
        assert!(
            frame_after.width > frame_before.width && frame_after.height > frame_before.height,
            "dragging the frame corner must grow the whole portal even though \
             click-to-focus moved focus off the scrollable pane"
        );

        // Release the gesture.
        app.enqueue_pointer_event(PointerEventKind::Up);
    }

    /// hud-ljhku.13 R13.2 S1: `Ime::Preedit` reaches the composer draw path
    /// (the echo slot) without entering the draft; an empty preedit clears
    /// it; only committed text is drafted.
    #[test]
    fn ime_preedit_is_drawn_not_drafted() {
        use tze_hud_input::{FocusManager, InputProcessor};

        let (scene, tab_id) = scene_with_pointer_composer();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let mut app = make_windowed_keyboard_test_app(scene, fm, InputProcessor::new());
        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        app.state.input_processor.route_character_to_composer("ab");
        app.push_local_composer_echo(std::time::Instant::now());
        let take_echo = |app: &mut WinitApp| {
            app.state
                .local_composer_state
                .lock()
                .unwrap()
                .take()
                .flatten()
                .expect("composer echo")
        };
        take_echo(&mut app);

        // "かん" with the IME cursor after its first character.
        app.set_composer_preedit("かん".into(), Some((3, 3)));
        let echo = take_echo(&mut app);
        assert_eq!(echo.text, "ab", "preedit never enters the draft");
        assert_eq!(
            echo.preedit,
            Some(tze_hud_compositor::ComposerPreedit {
                text: "かん".into(),
                cursor: Some((3, 3)),
            })
        );
        let drawn = echo.with_preedit_applied();
        assert_eq!(drawn.text, "abかん");
        assert_eq!(drawn.preedit_range, Some(2..8));
        assert_eq!(drawn.cursor_byte, 5, "caret at the IME cursor");
        assert_eq!(drawn.selection_anchor, drawn.cursor_byte);
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "ab"
        );

        // A repeated identical preedit is not re-sent.
        app.set_composer_preedit("かん".into(), Some((3, 3)));
        assert!(app.state.local_composer_state.lock().unwrap().is_none());

        // Cancel: an empty preedit clears what is drawn.
        app.set_composer_preedit(String::new(), None);
        let echo = take_echo(&mut app);
        assert_eq!(echo.preedit, None);
        assert_eq!(echo.with_preedit_applied().text, "ab");

        // Compose again, then commit: winit sends an empty preedit before
        // Ime::Commit, whose text alone is drafted.
        app.set_composer_preedit("かん".into(), None);
        app.set_composer_preedit(String::new(), None);
        app.dispatch_character_event(&tze_hud_input::keyboard::RawCharacterEvent {
            character: "漢".into(),
            timestamp_mono_us: tze_hud_scene::MonoUs(1),
        });
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "ab漢"
        );
        assert!(app.state.composer_preedit.is_none());

        // Blur drops any composition with the echo.
        app.set_composer_preedit("x".into(), None);
        app.clear_local_composer_echo();
        assert!(app.state.composer_preedit.is_none());
    }

    #[test]
    fn composer_ime_anchor_preserves_preedit_and_suppresses_redundant_updates() {
        use tze_hud_input::{
            ComposerInputBoxGeometry, ComposerVisualLayout, ComposerVisualLine, FocusManager,
            InputProcessor,
        };

        let (scene, tab_id) = scene_with_pointer_composer();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let mut app = make_windowed_keyboard_test_app(scene, fm, InputProcessor::new());
        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        app.state.input_processor.route_character_to_composer("hi");

        let layout_row0 = ComposerVisualLayout {
            lines: vec![ComposerVisualLine {
                start_byte: 0,
                end_byte: 2,
                glyph_x: vec![(0, 0.0), (2, 18.0)],
            }],
            text_len: 2,
            input_box: Some(ComposerInputBoxGeometry {
                box_top: 40.0,
                box_height: 32.0,
                row0_top: 46.0,
                line_height: 20.0,
                first_visible_row: 0,
                visible_rows: 1,
            }),
            h_scroll_px: 0.0,
        };
        *app.state.composer_visual_layout.lock().unwrap() = Some(layout_row0);

        let win = winit::window::WindowId::dummy();
        let first = app
            .next_composer_ime_anchor(win)
            .expect("initial focus/layout emits IME anchor");
        assert!(first.x > 0.0 && first.y > 0.0);

        // Unchanged frames (500ms caret blink / streaming frames) suppress redundant OS IME calls.
        assert_eq!(
            app.next_composer_ime_anchor(win),
            None,
            "unchanged anchor must not spam set_ime_cursor_area"
        );

        // During active IME preedit composition, post-present refresh must bail out
        // and preserve the pre-composition anchor instead of yanking the candidate window.
        app.set_composer_preedit("かん".into(), Some((3, 3)));
        *app.state.composer_visual_layout.lock().unwrap() = None;
        let saved = app.state.composer_ime_anchor;
        assert_eq!(
            app.next_composer_ime_anchor(win),
            None,
            "active preedit must preserve the existing OS IME anchor"
        );
        assert_eq!(app.state.composer_ime_anchor, saved);

        // Once preedit ends and a new trailing newline layout lands, anchor updates immediately.
        app.set_composer_preedit(String::new(), None);
        app.state
            .input_processor
            .route_key_down_to_composer("Enter", "Enter", true, false, false);
        *app.state.composer_visual_layout.lock().unwrap() = Some(ComposerVisualLayout {
            lines: vec![
                ComposerVisualLine {
                    start_byte: 0,
                    end_byte: 2,
                    glyph_x: vec![(0, 0.0), (2, 18.0)],
                },
                ComposerVisualLine {
                    start_byte: 3,
                    end_byte: 3,
                    glyph_x: vec![(3, 0.0)],
                },
            ],
            text_len: 3,
            input_box: Some(ComposerInputBoxGeometry {
                box_top: 20.0,
                box_height: 52.0,
                row0_top: 26.0,
                line_height: 20.0,
                first_visible_row: 0,
                visible_rows: 2,
            }),
            h_scroll_px: 0.0,
        });
        let moved = app
            .next_composer_ime_anchor(win)
            .expect("trailing newline row emits updated IME anchor");
        assert!(moved.x < first.x, "caret returned to column 0 on empty row");
        assert_eq!(app.next_composer_ime_anchor(win), None);

        // Focus/blur clears the cached anchor so refocus re-emits even at the same caret.
        app.update_text_input_ime_focus(win, false);
        assert_eq!(app.next_composer_ime_anchor(win), Some(moved));
        app.clear_local_composer_echo();
        assert!(app.state.composer_ime_anchor.is_none());
    }

    /// hud-ljhku.13 R13.2 S1 (review B2): while an IME composes, Backspace,
    /// Enter and arrows edit the composition, not the draft. winit reports
    /// them as `KeyboardInput` (logical key `Process` on Windows), so the OS
    /// key path must not route them: Backspace must not delete "b", Enter
    /// must not submit "ab" ahead of the commit, an arrow must not move the
    /// caret. Once the composition ends, the same keys edit the draft again.
    #[test]
    fn keys_during_ime_composition_leave_the_draft_alone() {
        use tze_hud_input::{FocusManager, InputProcessor};

        let (scene, tab_id) = scene_with_pointer_composer();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let mut app = make_windowed_keyboard_test_app(scene, fm, InputProcessor::new());
        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        app.state.input_processor.route_character_to_composer("ab");
        let key = |name: &str| tze_hud_input::keyboard::RawKeyDownEvent {
            key_code: name.into(),
            key: name.into(),
            modifiers: tze_hud_input::KeyboardModifiers::NONE,
            repeat: false,
            timestamp_mono_us: tze_hud_scene::MonoUs(1),
        };
        let draft = |app: &WinitApp| {
            let (text, cursor, ..) = app.state.input_processor.composer_draft_snapshot().unwrap();
            (text, cursor)
        };
        assert_eq!(draft(&app), ("ab".into(), 2));

        app.set_composer_preedit("かん".into(), None);
        for name in ["Backspace", "Enter", "ArrowLeft"] {
            assert!(!app.dispatch_os_key_down(&key(name)), "{name} is the IME's");
            assert_eq!(draft(&app), ("ab".into(), 2), "{name} left the draft alone");
        }
        // The first key of a composition arrives as `Process` before any
        // preedit: also not routed.
        app.set_composer_preedit(String::new(), None);
        let mut process = key("Backspace");
        process.key = "Process".into();
        assert!(!app.dispatch_os_key_down(&process));
        assert_eq!(draft(&app), ("ab".into(), 2));

        // Composition over: keys edit the draft again.
        assert!(app.dispatch_os_key_down(&key("ArrowLeft")));
        assert_eq!(draft(&app), ("ab".into(), 1));
        assert!(app.dispatch_os_key_down(&key("Backspace")));
        assert_eq!(draft(&app), ("b".into(), 0));
    }

    /// Removing the tile that holds a focused composer (agent clears its
    /// portal, or the lease expires) must blur the composer and clear the
    /// local echo. Otherwise the compositor keeps a caret blinking for a
    /// composer that no longer exists and presents a frame per blink on an
    /// otherwise idle HUD.
    #[test]
    fn removing_focused_composer_tile_clears_local_echo() {
        use tze_hud_input::{FocusManager, InputProcessor};

        let (scene, tab_id) = scene_with_pointer_composer();
        let tile_id = *scene.tiles.keys().next().unwrap();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let mut app = make_windowed_keyboard_test_app(scene, fm, InputProcessor::new());

        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        app.state.input_processor.route_character_to_composer("a");
        app.push_local_composer_echo(std::time::Instant::now());
        assert!(
            matches!(
                *app.state.local_composer_state.lock().unwrap(),
                Some(Some(_))
            ),
            "a focused composer publishes its echo"
        );

        {
            let state = app.state.shared_state.try_lock().unwrap();
            let mut scene = state.scene.try_lock().unwrap();
            scene.delete_tile(tile_id, "agent").unwrap();
        }
        app.clear_focus_on_removed_tile();

        assert!(
            !app.state.input_processor.is_composer_active(),
            "the removed tile's composer must be blurred"
        );
        assert!(
            matches!(*app.state.local_composer_state.lock().unwrap(), Some(None)),
            "the compositor must be told to drop the composer (and its caret blink)"
        );
        // Also retire a saved draft while a different composer is active.
        let (mut scene, tab_id) = scene_with_pointer_composer();
        let old_tile = scene.tiles.values().next().unwrap().clone();
        let old_node = scene.nodes[&old_tile.root_node.unwrap()].clone();
        let peer_tile = scene
            .create_tile(
                tab_id,
                "agent",
                old_tile.lease_id,
                tze_hud_scene::Rect::new(500.0, 0.0, 400.0, 100.0),
                2,
            )
            .unwrap();
        let mut peer_node = old_node.clone();
        peer_node.id = tze_hud_scene::SceneId::new();
        let peer_id = peer_node.id;
        scene.set_tile_root(peer_tile, peer_node).unwrap();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let mut processor = InputProcessor::new();
        processor.recover_composer_focus(&mut fm, &mut scene, tab_id, old_tile.id, old_node.id);
        processor.route_character_to_composer("retained old text");
        processor.recover_composer_focus(&mut fm, &mut scene, tab_id, peer_tile, peer_id);
        processor.route_character_to_composer("live peer text");
        scene.delete_tile(old_tile.id, "agent").unwrap();
        let mut app = make_windowed_keyboard_test_app(scene, fm, processor);
        app.push_local_composer_echo(std::time::Instant::now());
        app.clear_focus_on_removed_tile();
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "live peer text"
        );
        assert!(matches!(
            *app.state.local_composer_state.lock().unwrap(),
            Some(Some(_))
        ));
        {
            let state = app.state.shared_state.try_lock().unwrap();
            let mut scene = state.scene.try_lock().unwrap();
            // Even accidental reuse of the removed node ID cannot revive its draft.
            let replacement = scene
                .create_tile(tab_id, "agent", old_tile.lease_id, old_tile.bounds, 3)
                .unwrap();
            let old_id = old_node.id;
            scene.set_tile_root(replacement, old_node).unwrap();
            app.state.input_processor.recover_composer_focus(
                &mut app.state.focus_manager,
                &mut scene,
                tab_id,
                replacement,
                old_id,
            );
        }
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            ""
        );
    }

    /// Hiding the tile that holds a focused composer (control panel, CP-6)
    /// blurs it the same way, so typing can never reach a hidden surface; the
    /// tile itself stays in the scene. Clicking where it was passes through.
    #[test]
    fn hiding_focused_composer_tile_blurs_it_and_passes_clicks_through() {
        use tze_hud_input::{FocusManager, InputProcessor};
        use tze_hud_scene::graph::SurfaceClasses;

        let (scene, tab_id) = scene_with_pointer_composer();
        let tile_id = *scene.tiles.keys().next().unwrap();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let mut app = make_windowed_keyboard_test_app(scene, fm, InputProcessor::new());

        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        app.state.input_processor.route_character_to_composer("a");
        app.push_local_composer_echo(std::time::Instant::now());
        assert!(app.state.input_processor.is_composer_active());

        {
            let state = app.state.shared_state.try_lock().unwrap();
            let mut scene = state.scene.try_lock().unwrap();
            scene.set_owner_hidden(SurfaceClasses::ALL);
        }
        app.clear_focus_on_removed_tile();

        assert!(
            !app.state.input_processor.is_composer_active(),
            "the hidden tile's composer must be blurred"
        );
        assert!(
            matches!(*app.state.local_composer_state.lock().unwrap(), Some(None)),
            "the compositor must drop the hidden composer's caret"
        );
        let state = app.state.shared_state.try_lock().unwrap();
        let scene = state.scene.try_lock().unwrap();
        assert!(scene.tiles.contains_key(&tile_id), "hiding keeps the tile");
        assert_eq!(
            scene.hit_test(200.0, 50.0),
            tze_hud_scene::types::HitResult::Passthrough
        );
    }

    /// PointerDown on the focused composer must place the caret via the real
    /// glyph-geometry hit-test (`byte_at_point`/`byte_at_x`) once the
    /// compositor has published a fresh wrapped visual-row layout — not the
    /// old `(local_x / node_width) * text_byte_len` linear guess, which for
    /// this fixture (draft "abcdef", click at node-local x=20 on row 0, text
    /// content width ~388px after the 6px inset) would land near byte 0 or 1
    /// instead of the glyph-accurate byte 2.
    ///
    /// Then a drag (PointerMove to row 1 at the same x) must extend the
    /// selection from that anchor to the byte under the new position —
    /// asserted at the byte/selection layer, not pixels — and PointerUp must
    /// end the drag gesture without disturbing the selection it produced.
    #[test]
    fn composer_pointer_down_then_drag_selects_byte_range_via_glyph_hit_test() {
        use tze_hud_input::{
            ComposerVisualLayout, ComposerVisualLine, FocusManager, InputProcessor,
        };

        let (scene, tab_id) = scene_with_pointer_composer();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let processor = InputProcessor::new();
        let mut app = make_windowed_keyboard_test_app(scene, fm, processor);

        // ── Focus the composer (empty draft) via an initial click+release. ──
        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        assert!(
            app.state.input_processor.is_composer_active(),
            "pointer-down on the composer HitRegion must focus and activate the draft"
        );

        // ── Type "abcdef" so the draft has real content to hit-test against. ──
        for ch in ["a", "b", "c", "d", "e", "f"] {
            app.state.input_processor.route_character_to_composer(ch);
        }
        assert_eq!(
            app.state
                .input_processor
                .composer_draft_snapshot()
                .unwrap()
                .0,
            "abcdef"
        );

        // ── Publish the wrapped visual-row layout the compositor would emit
        // for "abcdef" wrapped as "abc" / "def", with non-uniform (proportional)
        // per-glyph advances so the test cannot pass via a uniform-width
        // shortcut. `text_len` must match the draft (6) to be considered fresh.
        let layout = ComposerVisualLayout {
            lines: vec![
                ComposerVisualLine {
                    start_byte: 0,
                    end_byte: 3,
                    glyph_x: vec![(0, 0.0), (1, 5.0), (2, 15.0), (3, 30.0)],
                },
                ComposerVisualLine {
                    start_byte: 3,
                    end_byte: 6,
                    glyph_x: vec![(3, 0.0), (4, 8.0), (5, 20.0), (6, 30.0)],
                },
            ],
            text_len: 6,
            input_box: None,
            h_scroll_px: 0.0,
        };
        *app.state.composer_visual_layout.lock().unwrap() = Some(layout);

        // ── PointerDown at node-local (x=26, y=10): row 0 (top half of the
        // 100px-tall node), text_x = 26 - 6px content inset = 20 → nearest
        // glyph boundary on row 0's table is byte 2 (glyph_x distances 20, 15,
        // 5, 10 → byte 2 wins). ──────────────────────────────────────────────
        app.state.cursor_x = 26.0;
        app.state.cursor_y = 10.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        let snapshot = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .expect("composer draft must still be active");
        assert_eq!(
            (snapshot.1, snapshot.2),
            (2, 2),
            "pointer-down must place the caret at the glyph-accurate byte (2), \
             not a selection, and not the old linear-guess byte"
        );
        assert_eq!(
            app.state.composer_pointer_drag_anchor.map(|(_, b)| b),
            Some(2),
            "pointer-down must record a drag anchor at the placed byte"
        );
        // The compositor renders the caret/selection from the local echo slot,
        // not the input processor, so the pointer caret must be published there
        // too (local-feedback-first) or the visible caret stays stale
        // until the next keystroke.
        let echo = app
            .state
            .local_composer_state
            .lock()
            .unwrap()
            .clone()
            .flatten()
            .expect("pointer-down must publish the composer echo");
        assert_eq!(
            (echo.cursor_byte, echo.selection_anchor),
            (2, 2),
            "pointer-down must push the placed caret into the local echo slot"
        );

        // ── PointerMove to node-local (x=26, y=90): row 1 (bottom half), same
        // text_x=20 → row 1's table nearest byte is 5 (distances 20, 12, 0, 10
        // → byte 5 wins). Must extend the selection from the anchor (2) to 5,
        // not collapse or jump to an unrelated byte. ───────────────────────
        app.state.cursor_x = 26.0;
        app.state.cursor_y = 90.0;
        app.enqueue_pointer_event(PointerEventKind::Move);
        let snapshot = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .expect("composer draft must still be active");
        assert_eq!(
            (snapshot.1, snapshot.2),
            (5, 2),
            "drag must extend the selection from anchor byte 2 to byte 5 under \
             the new pointer position"
        );
        // The drag-extended selection must also reach the local echo slot so
        // the highlight repaints live during the drag, not only
        // after a later keystroke.
        let echo = app
            .state
            .local_composer_state
            .lock()
            .unwrap()
            .clone()
            .flatten()
            .expect("drag-move must publish the composer echo");
        assert_eq!(
            (echo.cursor_byte, echo.selection_anchor),
            (5, 2),
            "drag-move must push the extended selection into the local echo slot"
        );

        // ── PointerUp ends the drag gesture but must not disturb the
        // selection it produced. ────────────────────────────────────────────
        app.enqueue_pointer_event(PointerEventKind::Up);
        assert_eq!(
            app.state.composer_pointer_drag_anchor, None,
            "pointer-up must clear the drag anchor"
        );
        let snapshot = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .expect("composer draft must still be active");
        assert_eq!(
            (snapshot.1, snapshot.2),
            (5, 2),
            "pointer-up must not change the selection established by the drag"
        );
    }

    /// The single-line profile's `glyph_x` table is measured in
    /// unscrolled draft space (`measure_composer_single_line_layout`); once a
    /// long draft triggers caret-follow horizontal scroll (`h_scroll_px`),
    /// `composer_pointer_byte_offset` must fold that scroll back
    /// into the de-inset screen-space x before consulting the glyph table —
    /// otherwise a click's screen x is looked up directly against unscrolled
    /// draft coordinates and lands on the WRONG byte.
    ///
    /// One row `[0, 6)` ("abcdef") with the SAME non-uniform per-glyph table
    /// as the sibling multi-line drag test, published with `h_scroll_px:
    /// 20.0` (`input_box: None`, matching what the single-line profile
    /// actually publishes). A click at node-local x=26 de-insets to
    /// screen-space text_x=20:
    /// - WITHOUT the h_scroll correction (the previous bug), 20 is
    ///   nearest to byte 2 (glyph x=15, distance 5) — the exact wrong byte
    ///   the sibling multi-line test's row 0 also resolves to at this same
    ///   pixel, proving this is a real, distinct mismatch and not a fixture
    ///   artifact.
    /// - WITH the correction, draft-space x = 20 + 20 (h_scroll_px) = 40,
    ///   nearest to byte 4 (glyph x=45, distance 5) — a DIFFERENT byte,
    ///   proving the fix actually changes the outcome (mutation-checked).
    #[test]
    fn composer_pointer_down_folds_h_scroll_into_single_line_hit_test() {
        use tze_hud_input::{
            ComposerVisualLayout, ComposerVisualLine, FocusManager, InputProcessor,
        };

        let (scene, tab_id) = scene_with_pointer_composer();
        let mut fm = FocusManager::new();
        fm.add_tab(tab_id);
        let processor = InputProcessor::new();
        let mut app = make_windowed_keyboard_test_app(scene, fm, processor);

        app.state.cursor_x = 200.0;
        app.state.cursor_y = 50.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        app.enqueue_pointer_event(PointerEventKind::Up);
        assert!(app.state.input_processor.is_composer_active());

        for ch in ["a", "b", "c", "d", "e", "f"] {
            app.state.input_processor.route_character_to_composer(ch);
        }

        let layout = ComposerVisualLayout {
            lines: vec![ComposerVisualLine {
                start_byte: 0,
                end_byte: 6,
                glyph_x: vec![
                    (0, 0.0),
                    (1, 5.0),
                    (2, 15.0),
                    (3, 30.0),
                    (4, 45.0),
                    (5, 60.0),
                    (6, 75.0),
                ],
            }],
            text_len: 6,
            input_box: None,
            h_scroll_px: 20.0,
        };
        *app.state.composer_visual_layout.lock().unwrap() = Some(layout);

        app.state.cursor_x = 26.0;
        app.state.cursor_y = 10.0;
        app.enqueue_pointer_event(PointerEventKind::Down);
        let snapshot = app
            .state
            .input_processor
            .composer_draft_snapshot()
            .expect("composer draft must still be active");
        assert_eq!(
            (snapshot.1, snapshot.2),
            (4, 4),
            "pointer-down at screen text_x=20 with h_scroll_px=20 must resolve \
             to draft-space x=40 -> byte 4, not byte 2 (the wrong answer a \
             missing h_scroll correction would produce)"
        );
    }

    fn make_windowed_app_with_pending_portal_publish(projection_id: &str) -> WinitApp {
        let mut scene = tze_hud_scene::SceneGraph::new(1920.0, 1080.0);
        let driver = crate::portal::PortalDriver::new(tze_hud_mcp::PortalHandle::new(
            tze_hud_portal::hub::PortalHub::default(),
            scene.clock(),
        ));
        driver
            .hub_mut()
            .publish(
                &tze_hud_portal::hub::PortalKey::new("wake-test", projection_id),
                tze_hud_portal::hub::Publish {
                    text: Some("actual portal mutation".to_string()),
                    ..Default::default()
                },
                1_001,
            )
            .expect("publish accepted");

        scene.create_tab("Main", 0).unwrap();
        let mut app =
            make_windowed_keyboard_test_app(scene, FocusManager::new(), InputProcessor::new());
        app.state.portal_projection_driver = driver;
        app
    }

    /// Build a scene with one focusable composer `HitRegion` spanning
    /// `(0, 0, 400, 100)` in a single active tab, ready for
    /// `WinitApp::enqueue_pointer_event` pointer-down/move/up dispatch.
    fn scene_with_pointer_composer() -> (tze_hud_scene::graph::SceneGraph, tze_hud_scene::SceneId) {
        use tze_hud_scene::types::HitRegionNode;
        use tze_hud_scene::{Node, NodeData, Rect, SceneGraph, SceneId};

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let tab_id = scene.create_tab("Main", 0).unwrap();
        let lease_id = scene.grant_lease("agent", 60_000);
        let tile_id = scene
            .create_tile(
                tab_id,
                "agent",
                lease_id,
                Rect::new(0.0, 0.0, 400.0, 100.0),
                1,
            )
            .unwrap();
        let composer_id = SceneId::new();
        scene
            .set_tile_root(
                tile_id,
                Node {
                    layout: Default::default(),
                    id: composer_id,
                    children: vec![],
                    data: NodeData::HitRegion(HitRegionNode {
                        bounds: Rect::new(0.0, 0.0, 400.0, 100.0),
                        interaction_id: "portal-composer-focus".to_string(),
                        accepts_focus: true,
                        accepts_pointer: true,
                        accepts_composer_input: true,
                        ..Default::default()
                    }),
                },
            )
            .unwrap();
        (scene, tab_id)
    }
}
