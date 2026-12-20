//! On-demand window-anchor tracking for ephemeral spatial callouts.
//!
//! Keeps idle overhead strictly zero: when no active or scheduled callout is
//! anchored to a window, no WinEvent hooks are installed. On `0 -> 1`, the
//! hidden `display-change-watch` message loop installs out-of-context
//! `SetWinEventHook` listeners and immediately unhooks them on `1 -> 0`.

use std::sync::Arc;
#[cfg(target_os = "windows")]
use tze_hud_scene::ForegroundWindowAnchor;
use tze_hud_scene::ForegroundWindowResolver;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::Rect;

/// Coalesced window-tracking events delivered from the platform observer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowAnchorEvent {
    ForegroundChanged(Option<isize>),
    Moved {
        hwnd: isize,
        pid: u32,
        rect: Rect,
    },
    VisibilityChanged {
        hwnd: isize,
        pid: u32,
        hidden_or_minimized: bool,
    },
    Destroyed {
        hwnd: isize,
    },
}

/// Platform-agnostic observer seam so headless/Linux tests deterministically
/// verify live follow, occlusion, destroy, PID reuse, and `0 -> 1 -> 0` arming.
pub trait WindowAnchorObserver: Send {
    /// Update the set of tracked `(hwnd, pid)` pairs. Empty disarms hooks;
    /// non-empty arms hooks.
    fn sync_tracked(&mut self, tracked: &[(isize, u32)]);
    /// Drain coalesced events observed since the previous turn.
    fn drain_events(&mut self) -> Vec<WindowAnchorEvent>;
}

/// Runtime controller bridging [`WindowAnchorObserver`] and [`SceneGraph`].
pub struct CalloutAnchorTracker {
    observer: Box<dyn WindowAnchorObserver>,
    last_tracked: Vec<(isize, u32)>,
}

impl CalloutAnchorTracker {
    pub fn new(observer: Box<dyn WindowAnchorObserver>) -> Self {
        Self {
            observer,
            last_tracked: Vec::new(),
        }
    }

    pub fn platform() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::new(Box::new(win::WindowsAnchorObserver))
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self::new(Box::new(NoopObserver))
        }
    }

    /// Apply any observed window events to `scene`. Returns true if any callout
    /// state changed.
    pub fn drain_into(&mut self, scene: &mut SceneGraph) -> bool {
        let mut changed = false;
        for event in self.observer.drain_events() {
            changed |= match event {
                WindowAnchorEvent::ForegroundChanged(fg) => scene.apply_callout_foreground(fg),
                WindowAnchorEvent::Moved { hwnd, pid, rect } => {
                    scene.apply_callout_window_rect(hwnd, pid, rect)
                }
                WindowAnchorEvent::VisibilityChanged {
                    hwnd,
                    pid,
                    hidden_or_minimized,
                } => scene.apply_callout_window_visibility(hwnd, pid, hidden_or_minimized),
                WindowAnchorEvent::Destroyed { hwnd } => scene.retire_callout_window(hwnd),
            };
        }
        changed
    }

    /// Arm/disarm the observer strictly when the tracked window set changes.
    pub fn sync(&mut self, scene: &SceneGraph) {
        let tracked = scene.tracked_callout_windows();
        if tracked != self.last_tracked {
            self.observer.sync_tracked(&tracked);
            self.last_tracked = tracked;
        }
    }
}

#[cfg(not(target_os = "windows"))]
struct NoopObserver;

#[cfg(not(target_os = "windows"))]
impl WindowAnchorObserver for NoopObserver {
    fn sync_tracked(&mut self, _tracked: &[(isize, u32)]) {}
    fn drain_events(&mut self) -> Vec<WindowAnchorEvent> {
        Vec::new()
    }
}

/// Platform foreground resolver attached to MCP on Windows (`None` on Linux).
pub fn platform_foreground_resolver() -> Option<Arc<dyn ForegroundWindowResolver>> {
    #[cfg(target_os = "windows")]
    {
        Some(Arc::new(win::WindowsForegroundResolver))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Coalesce a new event into a pending queue (replacing an earlier `Moved`,
/// `VisibilityChanged`, or `ForegroundChanged` for the same target; never
/// dropping `Destroyed` on queue pressure).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn push_coalesced(queue: &mut Vec<WindowAnchorEvent>, event: WindowAnchorEvent) {
    match event {
        WindowAnchorEvent::ForegroundChanged(_) => {
            if let Some(slot) = queue
                .iter_mut()
                .find(|e| matches!(e, WindowAnchorEvent::ForegroundChanged(_)))
            {
                *slot = event;
                return;
            }
        }
        WindowAnchorEvent::Moved { hwnd, .. } => {
            if let Some(slot) = queue
                .iter_mut()
                .find(|e| matches!(e, WindowAnchorEvent::Moved { hwnd: h, .. } if *h == hwnd))
            {
                *slot = event;
                return;
            }
        }
        WindowAnchorEvent::VisibilityChanged { hwnd, .. } => {
            if let Some(slot) = queue.iter_mut().find(
                |e| matches!(e, WindowAnchorEvent::VisibilityChanged { hwnd: h, .. } if *h == hwnd),
            ) {
                *slot = event;
                return;
            }
        }
        WindowAnchorEvent::Destroyed { hwnd } => {
            queue.retain(|e| {
                !matches!(
                    e,
                    WindowAnchorEvent::Moved { hwnd: h, .. }
                        | WindowAnchorEvent::VisibilityChanged { hwnd: h, .. }
                        | WindowAnchorEvent::Destroyed { hwnd: h }
                    if *h == hwnd
                )
            });
            if queue.len() >= 128 {
                if let Some(pos) = queue
                    .iter()
                    .position(|e| matches!(e, WindowAnchorEvent::Moved { .. }))
                {
                    queue.remove(pos);
                } else {
                    queue.remove(0);
                }
            }
            queue.push(event);
            return;
        }
    }
    if queue.len() < 128 {
        queue.push(event);
    }
}

#[cfg(target_os = "windows")]
pub(super) mod win {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Mutex;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
    };
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GetClassNameW, GetForegroundWindow,
        GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, OBJID_WINDOW, PostMessageW,
        WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
    };

    pub(in crate::windowed) const WM_APP_CALLOUT_HOOK: u32 = WM_APP + 0x41;

    struct WatcherSync {
        watcher_hwnd: isize,
        tracked: Vec<(isize, u32)>,
    }

    static WATCHER_SYNC: Mutex<WatcherSync> = Mutex::new(WatcherSync {
        watcher_hwnd: 0,
        tracked: Vec::new(),
    });
    static EVENT_QUEUE: Mutex<Vec<WindowAnchorEvent>> = Mutex::new(Vec::new());

    thread_local! {
        static INSTALLED_HOOKS: RefCell<Vec<HWINEVENTHOOK>> = const { RefCell::new(Vec::new()) };
        static COMPOSITOR_WAKE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    }

    pub(in crate::windowed) fn register_watcher(hwnd: HWND, wake_compositor: Box<dyn Fn() + Send>) {
        COMPOSITOR_WAKE.with(|slot| *slot.borrow_mut() = Some(wake_compositor));
        let tracked = {
            let mut sync = WATCHER_SYNC.lock().unwrap_or_else(|p| p.into_inner());
            sync.watcher_hwnd = hwnd.0 as isize;
            sync.tracked.clone()
        };
        // Avoid startup race: if a callout arrived before watcher registration, arm immediately.
        if !tracked.is_empty() {
            install_hooks();
            reprobe_tracked(&tracked);
        }
    }

    pub(in crate::windowed) fn unregister_watcher() {
        {
            let mut sync = WATCHER_SYNC.lock().unwrap_or_else(|p| p.into_inner());
            sync.watcher_hwnd = 0;
        }
        uninstall_hooks();
        COMPOSITOR_WAKE.with(|slot| *slot.borrow_mut() = None);
    }

    pub(in crate::windowed) fn handle_watcher_message(msg: u32, wparam: WPARAM) -> bool {
        if msg != WM_APP_CALLOUT_HOOK {
            return false;
        }
        if wparam.0 != 0 {
            install_hooks();
            let tracked = WATCHER_SYNC
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .tracked
                .clone();
            reprobe_tracked(&tracked);
        } else {
            uninstall_hooks();
        }
        true
    }

    fn install_hooks() {
        INSTALLED_HOOKS.with(|slot| {
            let mut hooks = slot.borrow_mut();
            if !hooks.is_empty() {
                return;
            }
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            // Narrow ranges avoid high-frequency unused accessibility events.
            let ranges = [
                (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
                (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
                (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
                (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
                (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
            ];
            for (min_ev, max_ev) in ranges {
                // SAFETY: out-of-context hook on this thread's message loop;
                // uninstalled on disarm (`0`) and on watcher teardown.
                let hook = unsafe {
                    SetWinEventHook(min_ev, max_ev, None, Some(win_event_proc), 0, 0, flags)
                };
                if !hook.is_invalid() {
                    hooks.push(hook);
                }
            }
        });
    }

    fn uninstall_hooks() {
        INSTALLED_HOOKS.with(|slot| {
            for hook in slot.borrow_mut().drain(..) {
                // SAFETY: hook was returned by SetWinEventHook on this thread.
                let _ = unsafe { UnhookWinEvent(hook) };
            }
        });
    }

    /// Close the admission-to-hook-install TOCTOU window by re-probing foreground
    /// and every tracked window's liveness, visibility, and extended frame bounds.
    fn reprobe_tracked(tracked: &[(isize, u32)]) {
        if tracked.is_empty() {
            return;
        }
        // SAFETY: GetForegroundWindow takes no arguments and only reads.
        let fg = unsafe { GetForegroundWindow() };
        let fg_raw = fg.0 as isize;
        emit(WindowAnchorEvent::ForegroundChanged(
            (fg_raw != 0).then_some(fg_raw),
        ));
        for &(raw, expected_pid) in tracked {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            // SAFETY: read-only liveness check.
            if !unsafe { IsWindow(hwnd).as_bool() } {
                emit(WindowAnchorEvent::Destroyed { hwnd: raw });
                continue;
            }
            let pid = window_pid(hwnd);
            if pid == 0 || pid != expected_pid {
                emit(WindowAnchorEvent::Destroyed { hwnd: raw });
                continue;
            }
            // SAFETY: read-only state checks.
            let hidden = unsafe { IsIconic(hwnd).as_bool() } || is_cloaked(hwnd);
            emit(WindowAnchorEvent::VisibilityChanged {
                hwnd: raw,
                pid,
                hidden_or_minimized: hidden,
            });
            if !hidden && let Some(rect) = window_visible_rect(hwnd) {
                emit(WindowAnchorEvent::Moved {
                    hwnd: raw,
                    pid,
                    rect,
                });
            }
        }
    }

    fn is_tracked(hwnd: isize) -> bool {
        WATCHER_SYNC
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .tracked
            .iter()
            .any(|(h, _)| *h == hwnd)
    }

    fn emit(event: WindowAnchorEvent) {
        {
            let mut q = EVENT_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
            push_coalesced(&mut q, event);
        }
        COMPOSITOR_WAKE.with(|slot| {
            if let Some(wake) = slot.borrow().as_ref() {
                wake();
            }
        });
    }

    fn window_pid(hwnd: HWND) -> u32 {
        let mut pid = 0u32;
        // SAFETY: valid out-pointer.
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        pid
    }

    fn window_visible_rect(hwnd: HWND) -> Option<Rect> {
        let mut rect = RECT::default();
        // Prefer DWM extended frame bounds so Win11 shadow margins do not skew placement.
        // SAFETY: `rect` is a valid out-pointer of size `size_of::<RECT>()`.
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                std::ptr::addr_of_mut!(rect).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                || GetWindowRect(hwnd, &mut rect).is_ok()
        };
        if !ok {
            return None;
        }
        let w = (rect.right - rect.left) as f32;
        let h = (rect.bottom - rect.top) as f32;
        (w > 1.0 && h > 1.0).then(|| Rect::new(rect.left as f32, rect.top as f32, w, h))
    }

    fn is_shell_desktop_class(hwnd: HWND) -> bool {
        let mut buf = [0u16; 64];
        // SAFETY: valid writable buffer.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
        if len == 0 {
            return false;
        }
        let name = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
        matches!(
            name.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        )
    }

    fn is_cloaked(hwnd: HWND) -> bool {
        let mut cloaked = 0u32;
        // SAFETY: valid out-pointer of size u32.
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                std::ptr::addr_of_mut!(cloaked).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
        };
        ok && cloaked != 0
    }

    unsafe extern "system" fn win_event_proc(
        _hook: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        id_object: i32,
        id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        let raw = hwnd.0 as isize;
        if event == EVENT_SYSTEM_FOREGROUND {
            emit(WindowAnchorEvent::ForegroundChanged(
                (raw != 0).then_some(raw),
            ));
            return;
        }
        if raw == 0 {
            return;
        }
        // Filter child/cursor/caret object events BEFORE acquiring WATCHER_SYNC.
        let is_object_event = matches!(
            event,
            EVENT_OBJECT_LOCATIONCHANGE
                | EVENT_OBJECT_DESTROY
                | EVENT_OBJECT_HIDE
                | EVENT_OBJECT_SHOW
                | EVENT_OBJECT_CLOAKED
                | EVENT_OBJECT_UNCLOAKED
        );
        if is_object_event && (id_object != OBJID_WINDOW.0 || id_child != 0) {
            return;
        }
        if !is_tracked(raw) {
            return;
        }
        match event {
            EVENT_OBJECT_LOCATIONCHANGE => {
                // Minimizing fires LOCATIONCHANGE at (-32000, -32000); ignore while iconic.
                // SAFETY: read-only state check.
                if unsafe { IsIconic(hwnd).as_bool() } {
                    return;
                }
                let pid = window_pid(hwnd);
                if let Some(rect) = window_visible_rect(hwnd) {
                    emit(WindowAnchorEvent::Moved {
                        hwnd: raw,
                        pid,
                        rect,
                    });
                }
            }
            EVENT_OBJECT_DESTROY => {
                emit(WindowAnchorEvent::Destroyed { hwnd: raw });
            }
            EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED | EVENT_SYSTEM_MINIMIZESTART => {
                emit(WindowAnchorEvent::VisibilityChanged {
                    hwnd: raw,
                    pid: window_pid(hwnd),
                    hidden_or_minimized: true,
                });
            }
            EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED | EVENT_SYSTEM_MINIMIZEEND => {
                let pid = window_pid(hwnd);
                emit(WindowAnchorEvent::VisibilityChanged {
                    hwnd: raw,
                    pid,
                    hidden_or_minimized: false,
                });
                if let Some(rect) = window_visible_rect(hwnd) {
                    emit(WindowAnchorEvent::Moved {
                        hwnd: raw,
                        pid,
                        rect,
                    });
                }
            }
            _ => {}
        }
    }

    pub(super) struct WindowsAnchorObserver;

    impl WindowAnchorObserver for WindowsAnchorObserver {
        fn sync_tracked(&mut self, tracked: &[(isize, u32)]) {
            let armed = !tracked.is_empty();
            let watcher = {
                let mut sync = WATCHER_SYNC.lock().unwrap_or_else(|p| p.into_inner());
                sync.tracked.clear();
                sync.tracked.extend_from_slice(tracked);
                sync.watcher_hwnd
            };
            if watcher != 0 {
                // SAFETY: `watcher` is registered only while the hidden window is live.
                let _ = unsafe {
                    PostMessageW(
                        HWND(watcher as *mut std::ffi::c_void),
                        WM_APP_CALLOUT_HOOK,
                        WPARAM(usize::from(armed)),
                        LPARAM(0),
                    )
                };
            }
        }

        fn drain_events(&mut self) -> Vec<WindowAnchorEvent> {
            let mut guard = EVENT_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        }
    }

    #[derive(Debug)]
    pub(super) struct WindowsForegroundResolver;

    impl ForegroundWindowResolver for WindowsForegroundResolver {
        fn resolve_foreground(&self) -> Option<ForegroundWindowAnchor> {
            // SAFETY: GetForegroundWindow takes no arguments and only reads.
            let hwnd = unsafe { GetForegroundWindow() };
            if hwnd.0.is_null() {
                return None;
            }
            let pid = window_pid(hwnd);
            if pid == 0 || pid == std::process::id() {
                return None;
            }
            // SAFETY: read-only window state checks.
            if unsafe { IsIconic(hwnd).as_bool() }
                || is_cloaked(hwnd)
                || is_shell_desktop_class(hwnd)
            {
                return None;
            }
            let rect = window_visible_rect(hwnd)?;
            Some(ForegroundWindowAnchor {
                hwnd: hwnd.0 as isize,
                pid,
                rect,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tze_hud_scene::{
        CalloutAnchor, CalloutPayload, CalloutShape, CalloutTargetSpec, CalloutTone, TestClock,
    };

    #[derive(Default)]
    struct FakeState {
        sync_calls: Vec<Vec<(isize, u32)>>,
        events: Vec<WindowAnchorEvent>,
    }

    struct FakeObserver(Arc<Mutex<FakeState>>);

    impl WindowAnchorObserver for FakeObserver {
        fn sync_tracked(&mut self, tracked: &[(isize, u32)]) {
            self.0.lock().unwrap().sync_calls.push(tracked.to_vec());
        }
        fn drain_events(&mut self) -> Vec<WindowAnchorEvent> {
            std::mem::take(&mut self.0.lock().unwrap().events)
        }
    }

    #[test]
    fn tracker_arms_disarms_symmetrically_and_applies_live_events() {
        let clock = Arc::new(TestClock::new(1_000));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        let state = Arc::new(Mutex::new(FakeState::default()));
        let mut tracker = CalloutAnchorTracker::new(Box::new(FakeObserver(Arc::clone(&state))));

        // Idle sync with zero callouts triggers zero hook installs
        tracker.sync(&scene);
        assert!(state.lock().unwrap().sync_calls.is_empty());

        // 0 -> 1 arms observer with (hwnd=11, pid=42)
        scene
            .publish_callout(
                "agent",
                None,
                Some("k".into()),
                CalloutPayload {
                    target: CalloutTargetSpec::Foreground,
                    shape: CalloutShape::Box {
                        rect: [0.1, 0.1, 0.2, 0.2],
                    },
                    label: None,
                    tone: CalloutTone::Accent,
                },
                CalloutAnchor::Window {
                    hwnd: 11,
                    pid: 42,
                    rect: Rect::new(0.0, 0.0, 400.0, 300.0),
                    occluded_by_foreground: false,
                    hidden_or_minimized: false,
                },
                5_000,
                0,
            )
            .unwrap();
        tracker.sync(&scene);
        tracker.sync(&scene); // unchanged set is a no-op
        assert_eq!(state.lock().unwrap().sync_calls, vec![vec![(11, 42)]]);

        // Coalesced moves + foreground occlusion + reappear
        {
            let mut st = state.lock().unwrap();
            push_coalesced(
                &mut st.events,
                WindowAnchorEvent::Moved {
                    hwnd: 11,
                    pid: 42,
                    rect: Rect::new(10.0, 10.0, 400.0, 300.0),
                },
            );
            push_coalesced(
                &mut st.events,
                WindowAnchorEvent::Moved {
                    hwnd: 11,
                    pid: 42,
                    rect: Rect::new(50.0, 60.0, 500.0, 350.0),
                },
            );
            assert_eq!(st.events.len(), 1, "rapid moves coalesce");
            push_coalesced(
                &mut st.events,
                WindowAnchorEvent::ForegroundChanged(Some(99)),
            );
        }
        assert!(tracker.drain_into(&mut scene));
        assert_eq!(scene.shown_callouts().count(), 0);

        // Foreground returns -> reappears at moved rect
        state
            .lock()
            .unwrap()
            .events
            .push(WindowAnchorEvent::ForegroundChanged(Some(11)));
        assert!(tracker.drain_into(&mut scene));
        let shown: Vec<_> = scene.shown_callouts().collect();
        assert_eq!(shown.len(), 1);
        assert!(matches!(
            shown[0].anchor,
            CalloutAnchor::Window { rect, .. } if rect == Rect::new(50.0, 60.0, 500.0, 350.0)
        ));

        // Destroy retires callout and 1 -> 0 disarms observer
        state
            .lock()
            .unwrap()
            .events
            .push(WindowAnchorEvent::Destroyed { hwnd: 11 });
        assert!(tracker.drain_into(&mut scene));
        tracker.sync(&scene);
        assert_eq!(
            state.lock().unwrap().sync_calls,
            vec![vec![(11, 42)], vec![]]
        );
    }
}
