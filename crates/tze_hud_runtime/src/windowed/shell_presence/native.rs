//! All HWND, menu, HICON and WTS ownership stays on display-change-watch.
//! No callback waits for a scene lock, an agent, or the main window thread.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{Value, json};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSDisconnected,
    WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSRegisterSessionNotification,
    WTSSessionInfoEx, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, DestroyWindow,
    GetCursorPos, HICON, HMENU, ICONINFO, MF_STRING, PostMessageW, RegisterWindowMessageW,
    SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_DPICHANGED, WM_NULL, WM_SETTINGCHANGE,
    WM_WTSSESSION_CHANGE,
};
use windows::core::{PCWSTR, PWSTR, w};

use super::{
    AwayInputs, GlyphColors, Inputs, Presentation, Registration, ShellIcon, ShellOperation,
    TrayClick, WindowFacts,
};
use crate::question_placement::Win32Probe;
use crate::shell::control_panel::{
    ControlPanelHandle, PanelEvent, TrayCommand, TrayFocusOrigin, TrayVisit,
};

const ICON_ID: u32 = 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const CALLBACK: u32 = WM_APP + 31;
const REFRESH: u32 = WM_APP + 32;
const STOP: u32 = WM_APP + 33;

#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    view: Presentation,
    colors: GlyphColors,
}

/// Latest-only delivery. A pre-window update is retained and reconciled at
/// attach. Posting never increments a HUD/compositor wake generation.
pub(in crate::windowed) struct Bridge {
    hwnd: AtomicIsize,
    pending: AtomicBool,
    latest: RwLock<Snapshot>,
    registered: AtomicBool,
    wts_registered: AtomicBool,
    menu_open: AtomicBool,
    stopping: AtomicBool,
    away_inputs: AtomicU8,
    session_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    panel: Option<ControlPanelHandle>,
    quit: crate::operator::handoff::Quit,
}

static BRIDGE: OnceLock<Arc<Bridge>> = OnceLock::new();

pub(in crate::windowed) fn bridge() -> Option<Arc<Bridge>> {
    BRIDGE.get().cloned()
}

pub(crate) fn status() -> Value {
    let Some(bridge) = BRIDGE.get() else {
        return json!({"registered": false, "glyph": "normal", "tooltip": "No questions\nNo agents", "click": "panel"});
    };
    let latest = bridge.latest.read().unwrap_or_else(|e| e.into_inner());
    json!({
        "registered": bridge.registered.load(Ordering::Acquire),
        "glyph": latest.view.glyph,
        "tooltip": latest.view.tooltip,
        "click": latest.view.click,
        "all_hidden": latest.view.all_hidden,
        // The hidden pill's text, for the tier-W harness (null: no pill).
        "hidden_notice": bridge
            .panel
            .as_ref()
            .and_then(|panel| panel.current_closed_notice())
            .map(|notice| notice.text),
        "menu_open": bridge.menu_open.load(Ordering::Acquire),
        // Admin-only native identity for the tier-W real-input harness.
        "hwnd": bridge.hwnd.load(Ordering::Acquire),
        "icon_id": ICON_ID,
    })
}

pub(crate) fn session_locked() -> bool {
    BRIDGE
        .get()
        .is_some_and(|b| b.away_inputs().session_locked())
}

pub(crate) fn owner_away_status() -> Value {
    BRIDGE
        .get()
        .map_or_else(AwayInputs::default, |b| b.away_inputs())
        .status_json()
}

pub(in crate::windowed) fn owner_away_if_installed() -> Option<bool> {
    BRIDGE.get().map(|b| b.away_inputs().away())
}

/// Re-query WTS once on a reply-field blur in case Winlogon delivered
/// `Focused(false)` before the watcher thread processed `WTS_SESSION_LOCK`.
/// Gated on `wts_registered` so an unlock event always clears any latched state.
pub(in crate::windowed) fn refresh_owner_away_on_blur() -> bool {
    let Some(bridge) = BRIDGE.get() else {
        return false;
    };
    if !bridge.wts_registered.load(Ordering::Acquire) {
        return false;
    }
    if bridge.away_inputs().away() {
        return true;
    }
    if let Some((locked, connected)) = initial_session()
        && (locked || !connected)
    {
        bridge.latch_wts_session(locked, connected);
        bridge.session_wake.notify();
        return true;
    }
    false
}

impl Bridge {
    pub(in crate::windowed) fn install(
        panel: Option<ControlPanelHandle>,
        colors: GlyphColors,
        quit: crate::operator::handoff::Quit,
        session_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    ) -> Arc<Self> {
        let bridge = Arc::new(Self {
            hwnd: AtomicIsize::new(0),
            pending: AtomicBool::new(false),
            latest: RwLock::new(Snapshot {
                view: Presentation::from(&Inputs::default()),
                colors,
            }),
            registered: AtomicBool::new(false),
            wts_registered: AtomicBool::new(false),
            menu_open: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            away_inputs: AtomicU8::new(AwayInputs::default().to_u8()),
            session_wake,
            panel,
            quit,
        });
        BRIDGE
            .set(Arc::clone(&bridge))
            .unwrap_or_else(|_| panic!("shell presence installed twice"));
        bridge
    }

    fn away_inputs(&self) -> AwayInputs {
        AwayInputs::from_u8(self.away_inputs.load(Ordering::Acquire))
    }

    fn store_away_inputs(&self, inputs: AwayInputs) {
        self.away_inputs.store(inputs.to_u8(), Ordering::Release);
    }

    fn swap_away_inputs(&self, inputs: AwayInputs) -> AwayInputs {
        AwayInputs::from_u8(self.away_inputs.swap(inputs.to_u8(), Ordering::AcqRel))
    }

    fn latch_wts_session(&self, locked: bool, connected: bool) {
        let _ = self
            .away_inputs
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                let mut inputs = AwayInputs::from_u8(bits);
                inputs.locked |= locked;
                inputs.connected &= connected;
                Some(inputs.to_u8())
            });
    }

    pub(in crate::windowed) fn publish(&self, input: Inputs, colors: GlyphColors) {
        let next = Snapshot {
            view: Presentation::from(&input),
            colors,
        };
        let mut latest = self.latest.write().unwrap_or_else(|e| e.into_inner());
        if *latest == next {
            return;
        }
        *latest = next;
        drop(latest);
        self.post_refresh();
    }

    fn post_refresh(&self) {
        let hwnd = self.hwnd.load(Ordering::Acquire);
        if hwnd != 0 && !self.pending.swap(true, Ordering::AcqRel) {
            // SAFETY: an integer HWND is used only to post; the owner clears it
            // before destroying the window. Failure leaves no pending debt.
            if unsafe { PostMessageW(HWND(hwnd as _), REFRESH, WPARAM(0), LPARAM(0)) }.is_err() {
                self.pending.store(false, Ordering::Release);
            }
        }
    }

    pub(in crate::windowed) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        let hwnd = self.hwnd.load(Ordering::Acquire);
        if hwnd != 0 {
            // SAFETY: no pointer payload, asynchronous owner-thread teardown.
            let _ = unsafe { PostMessageW(HWND(hwnd as _), STOP, WPARAM(0), LPARAM(0)) };
        }
    }

    fn command(&self, command: TrayCommand, visit: TrayVisit) {
        if let Some(panel) = &self.panel {
            panel.send(PanelEvent::Tray(command, visit));
        } else if command == TrayCommand::Quit {
            (self.quit)();
        }
    }

    pub(in crate::windowed) fn observe(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
        deps: crate::shell::control_panel::ControlPanelDeps,
        changes: Arc<tokio::sync::Notify>,
        shutdown: crate::threads::ShutdownToken,
    ) {
        let bridge = Arc::clone(self);
        runtime.spawn(async move {
            let mut shutdown_rx = shutdown.subscribe();
            // Subscribe before the first roster read, including connections
            // that publish nothing and removals owned by cancellation guards.
            let mut session_changes = match &deps.agents {
                Some(agents) => Some(agents.session_changes().await),
                None => None,
            };
            loop {
                if shutdown.is_triggered() {
                    bridge.stop();
                    break;
                }
                let agents = match &deps.agents {
                    Some(agents) => agents.active_names().await,
                    None => Vec::new(),
                };
                let (hidden, visible_questions, held_questions) = {
                    let scene = deps.scene.lock().await;
                    (
                        scene.owner_hidden(),
                        super::question_count(&scene),
                        super::held_question_count(&scene),
                    )
                };
                let colors = deps
                    .appearance
                    .as_ref()
                    .map(|appearance| GlyphColors::from_tokens(&appearance.live.resolved()))
                    .unwrap_or_else(|| {
                        bridge
                            .latest
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .colors
                            .clone()
                    });
                bridge.publish(
                    Inputs {
                        paused: deps.pause.is_paused(),
                        hidden,
                        visible_questions,
                        held_questions,
                        agents,
                    },
                    colors,
                );
                tokio::select! {
                    _ = changes.notified() => {},
                    changed = async {
                        match &mut session_changes {
                            Some(changes) => changes.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if changed.is_err() {
                            session_changes = None;
                        }
                    },
                    _ = shutdown_rx.recv() => { bridge.stop(); break; }
                }
            }
        });
    }
}

struct ShellCall<'a>(&'a mut NOTIFYICONDATAW);
impl ShellIcon for ShellCall<'_> {
    fn call(&mut self, operation: ShellOperation) -> bool {
        let message = match operation {
            ShellOperation::Add => NIM_ADD,
            ShellOperation::Modify => NIM_MODIFY,
            ShellOperation::Delete => NIM_DELETE,
            ShellOperation::Version4 => {
                self.0.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                NIM_SETVERSION
            }
        };
        // SAFETY: the owner supplies a full live-HWND structure and retains
        // its icon through this synchronous operation.
        unsafe { Shell_NotifyIconW(message, self.0) }.as_bool()
    }
}

struct Icon(HICON);
impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: this exclusively owned CreateIconIndirect result is no longer
        // used by the shell (NotifyIcon copied it) or an in-flight update.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

struct Menu(HMENU);
impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: this menu's synchronous modal loop has finished.
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

/// Interior state is borrowed only around local copies. In particular no
/// RefCell borrow crosses TrackPopupMenu's reentrant modal message loop.
pub(in crate::windowed) struct Host {
    hwnd: HWND,
    bridge: Arc<Bridge>,
    taskbar_created: u32,
    away: Cell<AwayInputs>,
    registration: Cell<Registration>,
    wts_registered: bool,
    applied: RefCell<Option<(Snapshot, bool, i32)>>,
    icon: RefCell<Option<Icon>>,
    stopped: Cell<bool>,
}

impl Host {
    pub(in crate::windowed) fn new(hwnd: HWND, bridge: Arc<Bridge>) -> Self {
        // SAFETY: registration and query belong to this live owner-thread HWND.
        let wts_registered =
            unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }
                .inspect_err(|e| tracing::warn!(%e, "Windows session notifications unavailable"))
                .is_ok();
        bridge
            .wts_registered
            .store(wts_registered, Ordering::Release);
        let mut away = AwayInputs {
            remote: crate::capture_exclusion::platform_remote(),
            ..Default::default()
        };
        if let Some((locked, connected)) = initial_session() {
            away.locked = locked;
            away.connected = connected;
        }
        if let Some(capture) = crate::capture_exclusion::global() {
            // Seeded at start; catch a connect before notifications began.
            capture.set_remote(away.remote);
        }
        bridge.store_away_inputs(away);
        if away.away() {
            bridge.session_wake.notify();
        }
        bridge.hwnd.store(hwnd.0 as isize, Ordering::Release);
        let host = Self {
            hwnd,
            bridge,
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            away: Cell::new(away),
            registration: Cell::new(Registration::default()),
            wts_registered,
            applied: RefCell::new(None),
            icon: RefCell::new(None),
            stopped: Cell::new(false),
        };
        if host.bridge.stopping.load(Ordering::Acquire) {
            host.stop();
            let _ = unsafe { DestroyWindow(hwnd) };
        } else {
            host.update(true);
        }
        host
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    fn update(&self, add: bool) {
        if self.stopped.get() {
            return;
        }
        let next = self
            .bridge
            .latest
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let light = light_taskbar();
        // The watcher is a primary-taskbar window. Windows reports the actual
        // small-icon metric rather than a HUD zoom or a hardcoded pixel size.
        let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(self.hwnd)) };
        if !add && self.applied.borrow().as_ref() == Some(&(next.clone(), light, size)) {
            return;
        }
        // A failed add waits for the next TaskbarCreated, never a retry timer.
        if !add && !self.bridge.registered.load(Ordering::Acquire) {
            return;
        }
        let pixels_changed =
            self.applied
                .borrow()
                .as_ref()
                .is_none_or(|(old, old_light, old_size)| {
                    old.colors != next.colors
                        || old.view.glyph != next.view.glyph
                        || *old_light != light
                        || *old_size != size
                });
        let replacement = if pixels_changed {
            match icon(&next.colors.svg(next.view.glyph, light), size) {
                Ok(icon) => Some(icon),
                Err(error) => {
                    tracing::error!(%error, "tray glyph rasterization failed");
                    return;
                }
            }
        } else {
            None
        };
        let mut data = self.data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = CALLBACK;
        data.hIcon = replacement
            .as_ref()
            .map(|i| i.0)
            .or_else(|| self.icon.borrow().as_ref().map(|i| i.0))
            .unwrap_or_default();
        for (out, unit) in data.szTip.iter_mut().zip(next.view.tooltip.encode_utf16()) {
            *out = unit;
        }
        let mut registration = self.registration.get();
        let ok = registration.apply(add, true, &mut ShellCall(&mut data));
        self.registration.set(registration);
        self.bridge.registered.store(ok, Ordering::Release);
        if !ok {
            tracing::warn!(
                add,
                "tray registration/update failed; retry on TaskbarCreated"
            );
            return;
        }
        if self.stopped.get() {
            registration.stop(&mut ShellCall(&mut data));
            self.registration.set(registration);
            self.bridge.registered.store(false, Ordering::Release);
            return;
        }
        if let Some(icon) = replacement {
            *self.icon.borrow_mut() = Some(icon);
        }
        *self.applied.borrow_mut() = Some((next, light, size));
        self.bridge.registered.store(true, Ordering::Release);
    }

    pub(in crate::windowed) fn message(
        &self,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match message {
            REFRESH => {
                self.bridge.pending.store(false, Ordering::Release);
                self.update(false);
            }
            STOP => {
                self.stop();
                // SAFETY: stop clears the cross-thread HWND before destruction.
                let _ = unsafe { DestroyWindow(self.hwnd) };
            }
            WM_WTSSESSION_CHANGE => {
                if let Some(capture) = crate::capture_exclusion::global() {
                    // A remote viewer always sees the HUD (spec R5.2 S7).
                    let remote = crate::capture_exclusion::remote_after(
                        wparam.0 as u32,
                        capture.is_remote(),
                    );
                    capture.set_remote(remote);
                }
                let mut away = self.away.get();
                let changed = away.wts_event(wparam.0 as u32);
                self.away.set(away);
                let prev = self.bridge.swap_away_inputs(away).away();
                let now = away.away();
                if changed || prev != now {
                    self.bridge.session_wake.notify();
                }
                // Let the display watcher also observe WTS_SESSION_UNLOCK and
                // call DefWindowProcW.
                return None;
            }
            WM_SETTINGCHANGE | WM_DPICHANGED => self.update(false),
            CALLBACK => {
                // VERSION_4: event in LOWORD(lParam), icon id in HIWORD.
                let event = lparam.0 as u32 & 0xffff;
                let id = (lparam.0 as u32 >> 16) & 0xffff;
                if id != ICON_ID {
                    return Some(LRESULT(0));
                }
                match event {
                    NIN_SELECT | NIN_KEYSELECT => self.click(wparam),
                    WM_CONTEXTMENU => self.menu(),
                    _ => {}
                }
            }
            n if self.taskbar_created != 0 && n == self.taskbar_created => {
                self.bridge.registered.store(false, Ordering::Release);
                self.update(true);
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn view(&self) -> Presentation {
        self.bridge
            .latest
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .view
            .clone()
    }

    /// Left click or Win+B Enter: answer while a click would, else the panel.
    fn click(&self, position: WPARAM) {
        let origin = sample_tray_origin();
        // VERSION_4 supplies the activation point, including the icon's
        // anchor when activated by keyboard.
        let point = POINT {
            x: position.0 as u16 as i16 as i32,
            y: (position.0 >> 16) as u16 as i16 as i32,
        };
        let command = if self.view().click == TrayClick::Answer {
            TrayCommand::AnswerNext
        } else {
            TrayCommand::TogglePanel
        };
        self.bridge.command(
            command,
            TrayVisit {
                display: Win32Probe::display_at(point),
                origin,
            },
        );
    }

    fn menu(&self) {
        let origin = sample_tray_origin();
        let view = self.view();
        // VERSION_4 does not specify a WM_CONTEXTMENU anchor in wParam.
        // Capture the pointer at invocation, before the native menu takes
        // focus or the pointer moves to one of its items.
        let mut point = POINT::default();
        let visit = TrayVisit {
            // SAFETY: point is a valid out-parameter.
            display: unsafe { GetCursorPos(&mut point) }
                .ok()
                .and_then(|()| Win32Probe::display_at(point)),
            origin,
        };
        let menu = match unsafe { CreatePopupMenu() } {
            Ok(menu) => Menu(menu),
            Err(error) => {
                tracing::warn!(%error, "tray menu unavailable");
                return;
            }
        };
        let items = super::menu_items(&view, crate::operator::status::hotkey);
        for (command, label) in &items {
            let wide: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
            if let Err(error) =
                unsafe { AppendMenuW(menu.0, MF_STRING, command.menu_id(), PCWSTR(wide.as_ptr())) }
            {
                tracing::warn!(%error, "tray menu item unavailable");
                return;
            }
        }
        let default = items
            .first()
            .map_or(0, |(command, _)| command.menu_id() as u32);
        // Notification menus require foreground ownership and the trailing
        // WM_NULL for reliable dismiss/reopen. TrackPopupMenu dispatches this
        // same thread's display/session messages while it is open.
        self.bridge.menu_open.store(true, Ordering::Release);
        let id = unsafe {
            let _ = SetMenuDefaultItem(menu.0, default, 0);
            let _ = SetForegroundWindow(self.hwnd);
            let id = TrackPopupMenu(
                menu.0,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                self.hwnd,
                None,
            )
            .0 as u32;
            let _ = PostMessageW(self.hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            id
        };
        self.bridge.menu_open.store(false, Ordering::Release);
        if let Some(command) = TrayCommand::from_menu_id(id) {
            self.bridge.command(command, visit);
        }
    }

    pub(in crate::windowed) fn on_power_event(&self, event: super::super::displays::PowerEvent) {
        let mut away = self.away.get();
        let changed = away.power_event(event);
        self.away.set(away);
        let prev = self.bridge.swap_away_inputs(away).away();
        let now = away.away();
        if changed || prev != now {
            self.bridge.session_wake.notify();
        }
    }

    pub(in crate::windowed) fn stop(&self) {
        if self.stopped.replace(true) {
            return;
        }
        self.bridge.hwnd.store(0, Ordering::Release);
        self.bridge.registered.store(false, Ordering::Release);
        self.bridge.wts_registered.store(false, Ordering::Release);
        self.bridge.store_away_inputs(AwayInputs::default());
        // SAFETY: all registrations and resources belong to this thread/HWND.
        unsafe {
            let mut registration = self.registration.get();
            registration.stop(&mut ShellCall(&mut self.data()));
            self.registration.set(registration);
            if self.wts_registered {
                let _ = WTSUnRegisterSessionNotification(self.hwnd);
            }
        }
        self.icon.borrow_mut().take();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

fn light_taskbar() -> bool {
    let mut value = 0u32;
    let mut bytes = std::mem::size_of_val(&value) as u32;
    // SAFETY: bounded DWORD read from the documented per-user theme value.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut bytes),
        )
    };
    result.is_ok() && value != 0
}

fn initial_session() -> Option<(bool, bool)> {
    let mut data = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: WTS allocates this query result; it is always freed below.
    if let Err(error) = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut data,
            &mut bytes,
        )
    } {
        tracing::warn!(%error, "initial Windows session state unavailable");
        return None;
    }
    let state = if !data.is_null() && bytes as usize >= std::mem::size_of::<WTSINFOEXW>() {
        let info = unsafe { &*data.0.cast::<WTSINFOEXW>() };
        if info.Level == 1 {
            let level = unsafe { info.Data.WTSInfoExLevel1 };
            Some((
                level.SessionFlags == 0,
                level.SessionState != WTSDisconnected,
            ))
        } else {
            None
        }
    } else {
        None
    };
    unsafe { WTSFreeMemory(data.0.cast()) };
    state
}

fn icon(svg: &str, size: i32) -> Result<Icon, String> {
    let size = u32::try_from(size)
        .ok()
        .filter(|n| *n > 0)
        .ok_or("invalid small-icon metric")?;
    let mut pixmap = super::rasterize(svg, size)?;
    // tiny-skia is premultiplied RGBA; a top-down Windows 32bpp DIB is
    // premultiplied BGRA. Preserve alpha while swapping only R and B.
    for pixel in pixmap.data_mut().chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: matching dimensions/format and exactly size²*4 bytes. Both GDI
    // bitmaps are temporary; CreateIconIndirect copies them on success.
    unsafe {
        let color = CreateDIBSection(None, &bitmap_info, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| e.to_string())?;
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, None);
        if mask.is_invalid() || bits.is_null() {
            let _ = DeleteObject(color);
            if !mask.is_invalid() {
                let _ = DeleteObject(mask);
            }
            return Err("tray bitmap allocation failed".into());
        }
        std::ptr::copy_nonoverlapping(pixmap.data().as_ptr(), bits.cast(), pixmap.data().len());
        let result = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmColor: color,
            hbmMask: mask,
            ..Default::default()
        })
        .map(Icon)
        .map_err(|e| e.to_string());
        let _ = DeleteObject(mask);
        let _ = DeleteObject(color);
        result
    }
}

/// Capture real focus before a menu or an overlay gets a chance to take it.
fn sample_tray_origin() -> TrayFocusOrigin {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
    };

    // SAFETY: the HWND is only queried, and the out-parameters are local.
    let foreground = unsafe {
        let window = GetForegroundWindow();
        (!window.is_invalid()).then(|| {
            let mut pid = 0;
            GetWindowThreadProcessId(window, Some(&mut pid));
            let mut class = [0u16; 64];
            let len = GetClassNameW(window, &mut class).max(0) as usize;
            WindowFacts {
                hwnd: window.0 as isize,
                hud: pid == std::process::id(),
                class: String::from_utf16_lossy(&class[..len]),
                ..Default::default()
            }
        })
    };
    super::tray_focus_origin(foreground, app_window_in_front)
}

/// One look, top to bottom in z-order, for the app window behind the tray.
fn app_window_in_front() -> Option<isize> {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the Vec below, alive for the synchronous enumeration.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(hwnd) };
        BOOL(1)
    }
    let mut list: Vec<HWND> = Vec::new();
    // SAFETY: the callback only appends to `list` during this call.
    if unsafe { EnumWindows(Some(collect), LPARAM(&mut list as *mut Vec<HWND> as isize)) }.is_err()
    {
        return None;
    }
    let hud = std::process::id();
    let facts = list.into_iter().map(|hwnd| {
        // SAFETY: read-only queries; a window closed meanwhile reads as absent.
        unsafe {
            let mut cloaked = 0u32;
            let cloaked = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0;
            let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut class = [0u16; 64];
            let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
            WindowFacts {
                hwnd: hwnd.0 as isize,
                visible: IsWindowVisible(hwnd).as_bool(),
                minimized: IsIconic(hwnd).as_bool(),
                cloaked,
                topmost: style & WS_EX_TOPMOST.0 != 0,
                tool: style & WS_EX_TOOLWINDOW.0 != 0,
                owned: GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()),
                hud: pid == hud,
                class: String::from_utf16_lossy(&class[..len]),
            }
        }
    });
    super::return_window(facts)
}
