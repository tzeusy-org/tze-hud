//! Platform-specific window, input-capture, focus, and constrained-profile
//! helpers for the windowed runtime.

#[cfg(any(target_os = "windows", test))]
use std::cell::{Cell, RefCell};
#[cfg(any(target_os = "windows", test))]
use std::collections::VecDeque;
#[cfg(target_os = "windows")]
use std::ffi::c_void;
use std::marker::PhantomData;
use std::rc::Rc;
#[cfg(target_os = "windows")]
use std::rc::Weak;

use tze_hud_scene::render_wake::RenderWakeNotifier;
use tze_hud_telemetry::ConstrainedProfileIdentity;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{FALSE, HWND, LPARAM, LRESULT, TRUE, WPARAM};
#[cfg(target_os = "windows")]
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, GetProcessAffinityMask,
    GetProcessGroupAffinity, SetProcessAffinityMask,
};
#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, SetFocus, VK_LBUTTON, VK_SHIFT,
};
#[cfg(target_os = "windows")]
use windows::Win32::UI::Shell::{
    DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
};
#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId,
    IsWindow, MA_NOACTIVATE, SPI_GETFOREGROUNDLOCKTIMEOUT, SPI_SETFOREGROUNDLOCKTIMEOUT,
    STYLESTRUCT, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetWindowLongW,
    SystemParametersInfoW, WM_CANCELMODE, WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_NCDESTROY, WM_STYLECHANGING,
};
#[cfg(target_os = "windows")]
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

use crate::shell::control_panel::TrayFocusOrigin;

#[cfg(target_os = "windows")]
pub(super) fn hwnd_for_window(window: &Window) -> Option<HWND> {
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
    app_armed: Option<(u64, Rc<ChromeCapturePress>)>,
    last_retired: bool,
    installs: Vec<ChromeCaptureInstall>,
    active: Vec<ChromeCaptureReceipt>,
    completed: VecDeque<ChromeCaptureReceipt>,
}

#[cfg(any(target_os = "windows", test))]
struct ChromeCaptureInstall {
    nonce: u64,
    window: WindowId,
    enabled: bool,
    generation: u64,
    native: Option<Rc<ChromeCapturePress>>,
    app: Option<Rc<ChromeCapturePress>>,
    permit: bool,
    /// Native edges omitted from the bounded receipt queue still owe inert
    /// application delivery. None is counter exhaustion: never reauthorize it.
    quarantined_edges: Option<u64>,
}

#[cfg(any(target_os = "windows", test))]
struct ChromeCapturePress {
    generation: u64,
    cancelled: Cell<bool>,
    finished: Cell<bool>,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone)]
struct ChromeCaptureReceipt {
    frame: u64,
    nonce: u64,
    window: WindowId,
    down: bool,
    token: Option<Rc<ChromeCapturePress>>,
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

    pub(super) fn install(&mut self, window: WindowId) -> Option<u64> {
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
            if let Some(previous) = &install.native
                && !previous.finished.get()
            {
                previous.cancelled.set(true);
            }
            install.generation = generation;
            install.native = Some(Rc::new(ChromeCapturePress {
                generation,
                cancelled: Cell::new(false),
                finished: Cell::new(false),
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

    pub(super) fn consume(&mut self, window: WindowId, down: bool) -> bool {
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
                && Rc::ptr_eq(armed, &token)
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

    pub(super) fn permit(&self, window: WindowId) -> bool {
        !self.faulted
            && !self.has_quarantined_edges(window)
            && self
                .installs
                .iter()
                .rev()
                .find(|s| s.window == window && s.enabled)
                .is_some_and(|s| s.permit && s.app.as_ref().is_none_or(|t| !t.cancelled.get()))
    }

    pub(super) fn take_cancel(&mut self, window: WindowId) -> bool {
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

    pub(super) fn finish_synthetic(&mut self, window: WindowId) {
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

    fn has_quarantined_edges(&self, window: WindowId) -> bool {
        self.installs
            .iter()
            .any(|install| install.window == window && install.quarantined_edges != Some(0))
    }

    fn consume_quarantined_edge(&mut self, window: WindowId) -> bool {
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
    static CHROME_NATIVE_OWNER: RefCell<ChromeNativeOwner> =
        RefCell::new(ChromeNativeOwner::default());
    static CHROME_NATIVE_FAULT: Cell<bool> = const { Cell::new(false) };
    static CHROME_NATIVE_FAULT_NOTIFIED: Cell<bool> = const { Cell::new(false) };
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
    registrations: Vec<Weak<ChromeNativeRegistration>>,
}

// Exactly one raw Rc reference belongs to a successful native registration.
// This object deliberately stores no Arc<Window> or pointer to runtime state.
#[cfg(target_os = "windows")]
struct ChromeNativeRegistration {
    hwnd: HWND,
    nonce: u64,
    installed: Cell<bool>,
    remove_attempted: Cell<bool>,
    expected_normal_release: Cell<bool>,
    overlay: bool,
    wake: RenderWakeNotifier,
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
            .filter_map(Weak::upgrade)
            .map(|registration| registration.wake.clone())
            .collect::<Vec<_>>();
        #[cfg(not(target_os = "windows"))]
        let wakes: Vec<RenderWakeNotifier> = Vec::new();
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
        if CHROME_NATIVE_FAULT.with(Cell::get) {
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
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    ref_data: usize,
) -> LRESULT {
    let ptr = ref_data as *const ChromeNativeRegistration;
    // SAFETY: successful SetWindowSubclass owns a raw strong reference until
    // confirmed detach or WM_NCDESTROY. A callback retains its own reference
    // across DefSubclassProc, including nested destruction/removal.
    let registration = unsafe {
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    };
    if registration.overlay {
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
        && unsafe { GetCapture() } == hwnd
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
                drop(Rc::from_raw(ptr));
            }
        }
    }
    if CHROME_NATIVE_FAULT.with(Cell::get)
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
fn remove_chrome_registration(registration: &Rc<ChromeNativeRegistration>) {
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
        && current_data == Rc::as_ptr(registration) as usize;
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
                drop(Rc::from_raw(Rc::as_ptr(registration)));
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

#[cfg(target_os = "windows")]
fn live_chrome_registrations() -> Option<Vec<Rc<ChromeNativeRegistration>>> {
    CHROME_NATIVE_OWNER.with(|owner| {
        owner.try_borrow().ok().map(|owner| {
            owner
                .registrations
                .iter()
                .filter_map(Weak::upgrade)
                .collect()
        })
    })
}

#[cfg(test)]
std::thread_local! {
    static CHROME_CAPTURE_UNDER_TEST: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(super) fn chrome_capture_under_test() -> bool {
    CHROME_CAPTURE_UNDER_TEST.with(Cell::get)
}

/// Inject only the native message boundary; application routing, authorization
/// and callback delivery below remain the production implementations.
#[cfg(test)]
pub(super) struct ChromeCaptureTestScope {
    nonce: u64,
}

#[cfg(test)]
impl ChromeCaptureTestScope {
    pub(super) fn new(window: WindowId) -> Self {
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
        !CHROME_NATIVE_FAULT.with(Cell::get)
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
    pub(super) fn begin(window: WindowId, down: bool) -> Self {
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
                if CHROME_NATIVE_FAULT.with(Cell::get) {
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

pub(super) fn native_chrome_permits(window: Option<WindowId>) -> bool {
    #[cfg(all(test, not(target_os = "windows")))]
    if !chrome_capture_under_test() {
        return true;
    }
    #[cfg(any(target_os = "windows", test))]
    {
        if CHROME_NATIVE_FAULT.with(Cell::get) {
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
pub(super) fn native_chrome_available(window: Option<WindowId>) -> bool {
    #[cfg(all(test, not(target_os = "windows")))]
    if !chrome_capture_under_test() {
        return true;
    }
    #[cfg(any(target_os = "windows", test))]
    {
        !CHROME_NATIVE_FAULT.with(Cell::get)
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
pub(super) fn native_chrome_recover() {
    #[cfg(any(target_os = "windows", test))]
    if CHROME_NATIVE_FAULT.with(Cell::get) {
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

pub(super) fn native_chrome_take_cancel(window: Option<WindowId>) -> bool {
    #[cfg(any(target_os = "windows", test))]
    {
        let result = CHROME_NATIVE_OWNER.with(|owner| {
            let Ok(mut owner) = owner.try_borrow_mut() else {
                return None;
            };
            let faulted = CHROME_NATIVE_FAULT.with(Cell::get);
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

pub(super) fn native_chrome_finish_synthetic(window: Option<WindowId>) {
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
    registration: Option<Rc<ChromeNativeRegistration>>,
    published: bool,
}

impl ChromeWindowObserver {
    pub(super) fn install(window: &Window, wake: RenderWakeNotifier, overlay: bool) -> Self {
        #[cfg(target_os = "windows")]
        {
            let empty = || Self {
                registration: None,
                published: false,
            };
            let Some(hwnd) = hwnd_for_window(window) else {
                chrome_native_fault();
                return empty();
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
                return empty();
            }
            let Some(nonce) = chrome_native_update(|ledger| ledger.install(window.id())).flatten()
            else {
                return empty();
            };
            let registration = Rc::new(ChromeNativeRegistration {
                hwnd,
                nonce,
                installed: Cell::new(false),
                remove_attempted: Cell::new(false),
                expected_normal_release: Cell::new(false),
                overlay,
                wake,
            });
            let raw = Rc::into_raw(registration.clone());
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
                    drop(Rc::from_raw(raw));
                }
                let _ = chrome_native_update(|ledger| ledger.retire(nonce));
                chrome_native_fault();
                return empty();
            }
            registration.installed.set(true);
            let registered = CHROME_NATIVE_OWNER.with(|owner| {
                if let Ok(mut owner) = owner.try_borrow_mut() {
                    owner.registrations.push(Rc::downgrade(&registration));
                    true
                } else {
                    false
                }
            });
            if !registered {
                chrome_native_fault();
                remove_chrome_registration(&registration);
                return empty();
            }
            if overlay {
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
        if let Some(registrations) = live_chrome_registrations() {
            for registration in registrations
                .into_iter()
                .filter(|registration| Some(registration.hwnd) == hwnd)
            {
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
        if let Some(registrations) = live_chrome_registrations() {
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
    _ui_thread: PhantomData<Rc<()>>,
}

impl ChromeObserverScope {
    pub(super) fn new() -> Self {
        Self {
            detached: false,
            _ui_thread: PhantomData,
        }
    }

    pub(super) fn detach(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        #[cfg(target_os = "windows")]
        {
            if let Some(registrations) = live_chrome_registrations() {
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
        .filter_map(Weak::upgrade)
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
pub(super) fn tray_focus_return(source: TrayFocusOrigin) -> Option<isize> {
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
    CHROME_NATIVE_OWNER.with(|owner| {
        if let Ok(mut owner) = owner.try_borrow_mut() {
            owner.focus_origin.redirect(origin);
        }
    });
    #[cfg(not(target_os = "windows"))]
    let _ = origin;
}

/// Return focus only on an explicit outer HUD exit, and only if one of our
/// live primary/secondary HWNDs still holds it. A third-app switch wins.
pub(super) fn restore_foreground() {
    #[cfg(target_os = "windows")]
    {
        let foreground = foreground_window();
        let previous = CHROME_NATIVE_OWNER.with(|owner| {
            let mut owner = owner.try_borrow_mut().ok()?;
            let owned = owns_foreground(&owner, foreground);
            owner.focus_origin.leave(owned)
        });
        if let Some(previous) = previous {
            let previous = HWND(previous as *mut c_void);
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
    hwnd: HWND,
    may_continue: impl Fn(bool, HWND) -> bool,
    after_raise: impl FnOnce(),
) -> bool {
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
    if let Some(hwnd) = hwnd_for_window(window) {
        // SAFETY: The HWND is owned by this winit window on the event-loop thread.
        unsafe {
            let _ = SetCapture(hwnd);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

pub(super) fn end_os_mouse_capture() {
    #[cfg(target_os = "windows")]
    // SAFETY: Releases mouse capture for the current thread if held.
    unsafe {
        let _ = ReleaseCapture();
    }
}

pub(super) fn left_mouse_button_is_physically_down() -> Option<bool> {
    #[cfg(target_os = "windows")]
    {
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

pub(super) fn observed_constrained_profile() -> ConstrainedProfileIdentity {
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
pub(super) fn quiescent_cpu_mask(allowed: usize) -> Option<usize> {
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;

    fn run_lock_timeout_case(
        previous: Option<u32>,
        set_results: &[bool],
    ) -> (bool, ForegroundLockTimeoutAttempt, Vec<String>) {
        let calls = RefCell::new(Vec::new());
        let results = RefCell::new(VecDeque::from(set_results.to_vec()));
        let (focused, attempt) = with_temporary_foreground_lock_timeout(
            || {
                calls.borrow_mut().push("read".to_string());
                previous
            },
            |timeout| {
                calls.borrow_mut().push(format!("set:{timeout}"));
                results
                    .borrow_mut()
                    .pop_front()
                    .expect("clear and restore calls must be paired")
            },
            || {
                calls.borrow_mut().push("focus".to_string());
                true
            },
        );
        (focused, attempt, calls.into_inner())
    }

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
        let (focused, attempt, calls) = run_lock_timeout_case(Some(saved_timeout), &[true, true]);

        assert!(focused, "the existing focus sequence must still run");
        assert_eq!(
            calls,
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
        let (focused, attempt, calls) = run_lock_timeout_case(Some(0), &[]);

        assert!(focused, "the existing focus sequence must still run");
        assert_eq!(
            calls,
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
        let (focused, attempt, calls) = run_lock_timeout_case(None, &[]);

        assert!(
            focused,
            "a failed SPI read must preserve the existing focus path"
        );
        assert_eq!(
            calls,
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
        let (focused, attempt, calls) = run_lock_timeout_case(Some(saved_timeout), &[false, true]);

        assert!(
            focused,
            "a failed clear must preserve the existing focus path"
        );
        assert_eq!(
            calls,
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
        let (focused, attempt, calls) = run_lock_timeout_case(Some(saved_timeout), &[true, false]);

        assert!(focused, "the existing focus sequence must still run");
        assert_eq!(
            calls,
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
}
