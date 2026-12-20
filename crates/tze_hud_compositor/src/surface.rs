//! Surface abstraction — windowed or headless.
//!
//! The compositor renders to a surface without knowing which kind it is.
//!
//! # Design
//!
//! `CompositorSurface` is the trait that decouples the frame pipeline from the
//! display back-end.  Two implementations ship in v1:
//!
//! - [`HeadlessSurface`] — offscreen `wgpu::Texture` for testing and CI.
//!   `present()` is a no-op; pixel readback uses `copy_texture_to_buffer`.
//! - [`WindowSurface`] — window-backed surface via `wgpu::Surface`.
//!   Reserved for windowed mode; windowed rendering is post-vertical-slice.
//!
//! The surface is abstracted behind `CompositorSurface` with `acquire_frame()`,
//! `present()`, and `size()`.  `CompositorFrame` bundles the `TextureView` with
//! an ownership guard so the `SurfaceTexture` lives until after `present()`.
//!
//! ## Thread model
//! - `acquire_frame()` is called on the compositor thread.
//! - `present()` MUST be called on the main thread (macOS/Metal requirement).
//!   The compositor thread signals the main thread via `FrameReadySignal`;
//!   the main thread calls `surface.present()`.
//! - `size()` may be called from any thread (read-only).

use std::any::Any;

// ─── CompositorFrame ─────────────────────────────────────────────────────────

/// Shared swapchain-ownership state for a `WindowSurface`, guarded by a single
/// mutex (`WindowSurface::swapchain`).
///
/// Bundling the pending texture and the "encode in progress" marker under ONE
/// mutex is what closes the acquire→submit vs present/reconfigure race
/// (Bug B Layer-2). The previous design used a separate
/// `AtomicBool` checked *before* the pending-texture lock was taken, leaving a
/// check-then-act (TOCTOU) gap: the main thread could observe `encoding=false`,
/// then — before it acquired the lock — the compositor could begin the next
/// frame (`encoding=true`, reusing the same `SurfaceTexture`), after which the
/// main thread would take and present (destroy) that texture while the
/// compositor's `TextureView` was still mid-submit, producing the wgpu
/// validation error "Surface Texture has been destroyed".
///
/// With both fields under one lock and a condvar, the main thread checks
/// `encoding` *while holding the lock* and blocks on the condvar until the
/// compositor's submit completes, so the in-flight surface texture cannot be
/// destroyed mid-submit.
struct SwapchainSlot {
    /// `SurfaceTexture` acquired by the compositor thread and awaiting
    /// presentation on the main thread. `None` between present and the next
    /// acquire, or after a reconfigure cleared it.
    pending: Option<wgpu::SurfaceTexture>,
    /// The matching candidates rendered into this exact pending texture.
    notification_candidates: Vec<tze_hud_scene::SceneId>,
    dock_hover: Option<PendingDockHover>,
    dock_surface_epoch: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// `true` from the start of `acquire_frame()` until the `CompositorFrame`
    /// guard is dropped (after `queue.submit()`). While set, the compositor
    /// holds a `TextureView` referencing `pending`, so the texture MUST NOT be
    /// presented (taken/destroyed) or invalidated by a reconfigure.
    encoding: bool,
}

impl SwapchainSlot {
    fn begin_encoding(&mut self) {
        self.notification_candidates.clear();
        self.dock_hover = None;
        self.encoding = true;
    }
}

struct PendingDockHover {
    frame: std::sync::Arc<crate::renderer::DockHoverFrame>,
    tooltip: Option<std::sync::Arc<crate::renderer::DockTooltipRequest>>,
}

fn acknowledge_dock_hover(
    slot: &mut SwapchainSlot,
    presented: &arc_swap::ArcSwapOption<crate::renderer::PresentedDockHover>,
    was_presented: bool,
) {
    if let Some(PendingDockHover { frame, tooltip }) = slot.dock_hover.take() {
        if let Some(request) = tooltip
            && std::sync::Arc::ptr_eq(&request.surface_epoch, &slot.dock_surface_epoch)
        {
            request.acknowledge_present();
        }
        presented.store(Some(std::sync::Arc::new(
            crate::renderer::PresentedDockHover {
                frame,
                surface_epoch: slot.dock_surface_epoch.clone(),
            },
        )));
    } else if was_presented {
        invalidate_dock_surface_epoch(slot);
    }
}

fn invalidate_dock_hover(
    slot: &mut SwapchainSlot,
    presented: &arc_swap::ArcSwapOption<crate::renderer::PresentedDockHover>,
) {
    if slot.dock_hover.take().is_some() || presented.load().is_some() {
        invalidate_dock_surface_epoch(slot);
        presented.store(None);
    }
}

fn invalidate_dock_surface_epoch(slot: &mut SwapchainSlot) {
    use std::sync::atomic::{AtomicBool, Ordering};
    slot.dock_surface_epoch.store(false, Ordering::Release);
    slot.dock_surface_epoch = std::sync::Arc::new(AtomicBool::new(true));
}

/// RAII guard that marks the end of the compositor's encode→submit critical
/// section. Stored inside `CompositorFrame._guard` so it lives for the entire
/// encode+submit lifecycle; on drop (after `queue.submit()`) it clears
/// `encoding` under the swapchain mutex and wakes any main-thread presenter or
/// compositor reconfigure waiting on the condvar.
///
/// This is the release half of the acquire→submit serialization: holding the
/// `encoding` marker (not the raw `MutexGuard`, which is neither `Send` nor
/// `'static`) lets the compositor run encode+submit *without* keeping the
/// mutex locked — so unrelated GPU work is not serialized and the main thread
/// only blocks when it actually needs the in-flight texture.
struct EncodingGuard {
    slot: std::sync::Arc<std::sync::Mutex<SwapchainSlot>>,
    done: std::sync::Arc<std::sync::Condvar>,
    presented_dock: std::sync::Arc<arc_swap::ArcSwapOption<crate::renderer::PresentedDockHover>>,
}

impl Drop for EncodingGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.encoding = false;
        }
        // Wake the main thread (present) and/or compositor (reconfigure) that
        // may be waiting for the in-flight submit to finish.
        self.done.notify_all();
    }
}

/// A frame ready for rendering: a `TextureView` plus an ownership guard.
///
/// The `_guard` holds a heap-allocated value that keeps the underlying GPU
/// resource alive until this `CompositorFrame` is dropped.  For `HeadlessSurface`
/// the guard is a `()` no-op.  For `WindowSurface` it would hold the
/// `wgpu::SurfaceTexture`.
///
/// Bundles the TextureView with an ownership guard to keep the SurfaceTexture
/// alive until after present().
pub struct CompositorFrame {
    /// Render target for this frame.
    pub(crate) view: wgpu::TextureView,
    /// Ownership guard — keeps the backing resource alive until this frame is dropped.
    pub(crate) _guard: Box<dyn Any + Send>,
    /// Whether this build acquired a new surface texture or reused a pending one.
    pub(crate) acquisition: SurfaceFrameAcquisition,
}

impl CompositorFrame {
    pub(crate) fn record_dock_hover(
        &self,
        hover: Option<std::sync::Arc<crate::renderer::DockHoverFrame>>,
        tooltip: Option<std::sync::Arc<crate::renderer::DockTooltipRequest>>,
    ) {
        // Acquire already made an empty receipt explicit for this encode.
        if let Some(frame) = hover
            && let Some(guard) = self._guard.downcast_ref::<EncodingGuard>()
        {
            guard
                .slot
                .lock()
                .expect("swapchain lock poisoned")
                .dock_hover = Some(PendingDockHover { frame, tooltip });
        }
    }

    pub(crate) fn invalidate_dock_hover(&self) {
        if let Some(guard) = self._guard.downcast_ref::<EncodingGuard>() {
            let mut slot = guard.slot.lock().expect("swapchain lock poisoned");
            invalidate_dock_hover(&mut slot, &guard.presented_dock);
        }
    }

    pub(crate) fn record_notification_candidates(&self, ids: Vec<tze_hud_scene::SceneId>) {
        if !ids.is_empty()
            && let Some(guard) = self._guard.downcast_ref::<EncodingGuard>()
        {
            let mut slot = guard.slot.lock().expect("swapchain lock poisoned");
            slot.notification_candidates = ids;
        }
    }
}

/// How a compositor build obtained its renderable surface texture.
///
/// A windowed build may reuse the texture acquired by an earlier build while
/// the main thread has not presented it yet. That reuse remains render work but
/// is not another swapchain acquisition for idle-efficiency telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceFrameAcquisition {
    /// This build acquired a new texture from the surface boundary.
    Fresh,
    /// This build reused a texture that was already pending presentation.
    ReusedPending,
}

impl SurfaceFrameAcquisition {
    const fn from_pending_surface(has_pending_surface: bool) -> Self {
        if has_pending_surface {
            Self::ReusedPending
        } else {
            Self::Fresh
        }
    }

    /// Whether this build acquired a new surface texture.
    #[must_use]
    pub(crate) const fn is_fresh(self) -> bool {
        matches!(self, Self::Fresh)
    }
}

/// A non-timeout failure observed while acquiring a window-backed surface.
///
/// This deliberately mirrors the recoverability classes of
/// [`wgpu::SurfaceError`] without exposing wgpu's error type beyond the surface
/// boundary. It is compositor-private evidence for the runtime-owned recovery
/// lifecycle, not an agent-visible diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceAcquireFailure {
    /// The swapchain was lost and should be reconfigured once.
    Lost,
    /// The swapchain configuration is stale and should be reconfigured once.
    Outdated,
    /// The GPU cannot allocate the next surface texture.
    OutOfMemory,
    /// The surface reported an unclassified backend failure.
    Other,
}

/// Result of one production surface-recovery transition.
///
/// The runtime consumes the coarse control disposition. The detailed outcome
/// remains compositor-private lifecycle evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceRecoveryOutcome {
    /// A lost or outdated surface was successfully reconfigured and needs a
    /// fresh acquire before it is considered healthy again.
    Reconfigured { trigger: SurfaceAcquireFailure },
    /// The surface could not be recovered and requires terminal runtime
    /// handling.
    Terminal { trigger: SurfaceAcquireFailure },
}

/// One pending surface lifecycle transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceRecoveryRequest {
    Reconfigure { trigger: SurfaceAcquireFailure },
    Terminal { trigger: SurfaceAcquireFailure },
}

/// Small, compositor-thread-owned state machine for window-surface recovery.
///
/// `WindowSurface::acquire_retry_view` records actual wgpu acquire errors here;
/// the normal compositor loop later performs the queued reconfigure with its
/// owned `wgpu::Device`. Keeping the observation and device operation separate
/// preserves the `CompositorSurface` frame trait while making the transition
/// explicit and production-owned.
#[derive(Debug, Default)]
struct SurfaceRecoveryState {
    pending: Option<SurfaceRecoveryRequest>,
}

impl SurfaceRecoveryState {
    /// Classify an actual wgpu acquire error into this recovery state machine.
    ///
    /// This is the production entry point used by
    /// [`WindowSurface::acquire_retry_view`]. Keeping the mapping beside the
    /// queue makes the Lost/Outdated regression exercise the same path that a
    /// real surface error follows, rather than injecting a test-only request.
    fn observe_wgpu_acquire_failure(&mut self, err: &wgpu::SurfaceError) {
        let failure = match err {
            wgpu::SurfaceError::Timeout => return,
            wgpu::SurfaceError::Outdated => SurfaceAcquireFailure::Outdated,
            wgpu::SurfaceError::Lost => SurfaceAcquireFailure::Lost,
            wgpu::SurfaceError::OutOfMemory => SurfaceAcquireFailure::OutOfMemory,
            wgpu::SurfaceError::Other => SurfaceAcquireFailure::Other,
        };
        self.observe_acquire_failure(failure);
    }

    /// Record an actual non-timeout acquire failure.
    ///
    /// Lost and Outdated remain recoverable surface conditions. Fatal acquire
    /// classes, and a failed `Surface::configure` later, become terminal.
    fn observe_acquire_failure(&mut self, failure: SurfaceAcquireFailure) {
        if matches!(self.pending, Some(SurfaceRecoveryRequest::Terminal { .. })) {
            return;
        }

        let request = match failure {
            SurfaceAcquireFailure::Lost | SurfaceAcquireFailure::Outdated => {
                SurfaceRecoveryRequest::Reconfigure { trigger: failure }
            }
            SurfaceAcquireFailure::OutOfMemory | SurfaceAcquireFailure::Other => {
                SurfaceRecoveryRequest::Terminal { trigger: failure }
            }
        };
        self.pending = Some(request);
    }

    /// Consume a queued transition and execute its reconfigure action.
    ///
    /// The production `WindowSurface` calls this exact state machine from its
    /// compositor-thread recovery hook. The closure keeps the state machine
    /// GPU-free and lets its recovery semantics be regression-tested without a
    /// live window or swapchain.
    fn attempt_pending_recovery(
        &mut self,
        reconfigure: impl FnOnce() -> Result<(), ()>,
    ) -> Option<SurfaceRecoveryOutcome> {
        match self.pending.take()? {
            SurfaceRecoveryRequest::Reconfigure { trigger } => match reconfigure() {
                Ok(()) => Some(SurfaceRecoveryOutcome::Reconfigured { trigger }),
                Err(()) => Some(SurfaceRecoveryOutcome::Terminal { trigger }),
            },
            SurfaceRecoveryRequest::Terminal { trigger } => {
                Some(SurfaceRecoveryOutcome::Terminal { trigger })
            }
        }
    }
}

// ─── CompositorSurface trait ─────────────────────────────────────────────────

/// Trait for compositor render targets.
///
/// Implemented by both `HeadlessSurface` (offscreen) and `WindowSurface`
/// (display-connected).  The compositor uses this trait exclusively — no
/// `if headless { … } else { … }` branches in the frame pipeline.
///
/// - `acquire_frame()` → `Option<CompositorFrame>` containing the `TextureView`,
///   or `None` if the frame should be skipped (e.g., after a double swapchain-
///   acquire failure). Callers MUST skip rendering and signal frame-skip telemetry
///   on `None`; they MUST NOT panic.
/// - `present()` — submit/flip the frame.  No-op for headless.
/// - `size()` → `(width, height)` in pixels.
pub trait CompositorSurface: Send + 'static {
    /// Acquire a frame for rendering.  Returns `Some(CompositorFrame)` on
    /// success; `None` signals that this frame must be skipped (surface is
    /// temporarily unavailable — e.g., after a double swapchain-acquire
    /// failure on driver reset or device loss).
    ///
    /// Callers MUST handle `None` gracefully: skip the render pass, return
    /// early with a zeroed `FrameTelemetry`, and retry on the next frame.
    /// Treating `None` as a fatal error is an anti-pattern ("Treating
    /// graceful degradation as a bug").
    ///
    /// Called on the compositor thread (Stage 6 / Stage 7 boundary).
    fn acquire_frame(&self) -> Option<CompositorFrame>;

    /// Present (flip/submit) the current frame.
    ///
    /// For `HeadlessSurface` this is a no-op.
    /// For a real surface this submits the frame to the display.
    ///
    /// **MUST be called on the main thread** (macOS/Metal requirement).
    fn present(&self);

    /// Surface dimensions in pixels.
    fn size(&self) -> (u32, u32);

    /// Whether the compositor should synchronously wait (`Maintain::Wait`) after
    /// submitting to this surface. Headless/readback targets default to `true`;
    /// live window swapchains override to `false` so hardware GPUs can pipeline
    /// without blocking the compositor thread.
    fn prefers_sync_wait(&self) -> bool {
        true
    }
}

// ─── WindowSurface ─────────────────────────────────────────────────────────────

/// Window-backed swapchain surface.
///
/// Wraps a `wgpu::Surface` created from a `winit::window::Window`. Used by
/// `WindowedRuntime` to display rendered frames on a real screen.
///
/// ## Thread model
/// - `acquire_frame()` is called on the **compositor thread** — it calls
///   `surface.get_current_texture()` to obtain the next swapchain image.
///   The acquired `SurfaceTexture` is stored in `pending_texture` so the main
///   thread can retrieve and present it.
/// - `take_pending_texture()` is called on the **main thread** after the
///   compositor signals `FrameReadySignal`. The main thread calls
///   `SurfaceTexture::present()` on the returned texture, satisfying the
///   macOS/Metal requirement that `present()` runs on the main thread.
/// - `size()` may be called from any thread (stored atomically).
/// - `pending_resize` signals a pending resize from the main thread to the
///   compositor thread. The compositor calls `reconfigure()` using its owned
///   `wgpu::Device` before the next `acquire_frame()`.
///
/// ## Reconfiguration
/// On window resize, the main thread stores the new dimensions in
/// `pending_resize`. The compositor thread detects a non-zero pending resize at
/// the start of each frame cycle and calls `reconfigure()`.
pub struct WindowSurface {
    /// The underlying wgpu surface (window-backed swapchain). Dropped by hand
    /// (see `Drop`) so its swapchain teardown runs under [`gpu_queue_lock`].
    pub(crate) surface: std::mem::ManuallyDrop<wgpu::Surface<'static>>,
    /// Current surface configuration.
    pub config: std::sync::Mutex<wgpu::SurfaceConfiguration>,
    /// Current width in pixels (kept in sync with config).
    pub(crate) width: std::sync::atomic::AtomicU32,
    /// Current height in pixels (kept in sync with config).
    pub(crate) height: std::sync::atomic::AtomicU32,
    /// Swapchain-ownership state: the pending `SurfaceTexture` awaiting
    /// presentation plus the compositor's "encode in progress" marker, guarded
    /// by a single mutex.
    ///
    /// This is the swapchain-ownership mutex the acquire→submit critical
    /// section is serialized against (Bug B Layer-2). Folding both
    /// the pending texture and the encoding marker under one lock — rather than
    /// a separate `AtomicBool` checked before the lock — is what makes the
    /// main-thread present and the compositor reconfigure unable to destroy a
    /// surface texture that an in-flight submit still references.
    swapchain: std::sync::Arc<std::sync::Mutex<SwapchainSlot>>,
    /// Condition variable paired with `swapchain`. Signalled by the
    /// `EncodingGuard` drop when the compositor's encode→submit completes, so
    /// `present_pending_texture()` (main thread) and `reconfigure()`
    /// (compositor thread) can wait for an in-flight submit without spinning.
    swapchain_done: std::sync::Arc<std::sync::Condvar>,
    present_availability_waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Pending recovery lifecycle state, written by actual acquire failures and
    /// consumed by the compositor thread before its next frame build.
    surface_recovery: std::sync::Mutex<SurfaceRecoveryState>,
    /// Pending resize signalled from the main thread to the compositor
    /// thread, packed `width << 32 | height`; `0` means none. One atomic so a
    /// request is never torn, and taken with a swap so a request made while
    /// the compositor reconfigures for an older one is kept, not erased.
    /// See [`Self::request_resize`] / [`Self::take_pending_resize`].
    pending_resize: std::sync::atomic::AtomicU64,
    /// Number of swapchain textures actually presented by the main thread.
    ///
    /// Windowed benchmarks use this as the presentation acknowledgement; a
    /// compositor-side build or submit attempt is not itself a displayed frame.
    presented_frame_count: std::sync::atomic::AtomicU64,
    presented_dock: std::sync::Arc<arc_swap::ArcSwapOption<crate::renderer::PresentedDockHover>>,
    /// Rate limit for acquire-timeout logs: an occluded or asleep window
    /// times out on every attempt.
    timeout_log: LogThrottle,
}

/// Result of a main-thread swapchain presentation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingPresent {
    Presented,
    Empty,
    DeferredEncoding,
}

/// Coalesced availability of one window's actual swapchain encoding guard.
/// Different windows never wait behind one another's stalled encode.
#[derive(Clone)]
pub struct PresentAvailability {
    slot: std::sync::Arc<std::sync::Mutex<SwapchainSlot>>,
    done: std::sync::Arc<std::sync::Condvar>,
    waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PresentAvailability {
    /// Register one completion callback without blocking the event loop.
    /// Returns false if an existing registration already owns this dependency.
    pub fn notify_when_ready(&self, ready: impl FnOnce() + Send + 'static) -> bool {
        if self.waiting.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return false;
        }
        let availability = self.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("tze-present-availability".into())
            .spawn(move || {
                wait_for_encoding(&availability.slot, &availability.done);
                availability
                    .waiting
                    .store(false, std::sync::atomic::Ordering::Release);
                ready();
            })
        {
            self.waiting
                .store(false, std::sync::atomic::Ordering::Release);
            tracing::error!(%error, "failed to start present-availability waiter");
            return false;
        }
        true
    }
}

fn wait_for_encoding(slot: &std::sync::Mutex<SwapchainSlot>, done: &std::sync::Condvar) {
    let mut slot = slot.lock().expect("swapchain lock poisoned");
    while slot.encoding {
        slot = done.wait(slot).expect("swapchain condvar poisoned");
    }
}

/// Lets one log line through per `interval` and counts the ones it drops.
#[derive(Debug)]
pub(crate) struct LogThrottle {
    interval: std::time::Duration,
    state: std::sync::Mutex<(Option<std::time::Instant>, u64)>,
}

impl LogThrottle {
    pub(crate) fn new(interval: std::time::Duration) -> Self {
        Self {
            interval,
            state: std::sync::Mutex::new((None, 0)),
        }
    }

    /// `Some(suppressed)` when a line may be logged at `now` (with the count
    /// dropped since the last one), `None` when it should be dropped.
    pub(crate) fn allow(&self, now: std::time::Instant) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (last, suppressed) = &mut *state;
        if last.is_some_and(|at| now.duration_since(at) < self.interval) {
            *suppressed += 1;
            return None;
        }
        *last = Some(now);
        Some(std::mem::take(suppressed))
    }
}

/// `width << 32 | height`, or `None` for a zero dimension.
fn pack_resize(width: u32, height: u32) -> Option<u64> {
    (width > 0 && height > 0).then(|| (u64::from(width) << 32) | u64::from(height))
}

fn unpack_resize(packed: u64) -> Option<(u32, u32)> {
    (packed != 0).then_some(((packed >> 32) as u32, packed as u32))
}

/// Interval between acquire-timeout log lines for one window.
const ACQUIRE_TIMEOUT_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Serializes every swapchain operation that touches the device's one
/// `VkQueue` from more than one thread (hud-1pt5h).
///
/// wgpu-hal (Vulkan) tears a swapchain down -- on `Surface::configure` of a
/// configured surface and on `Surface` drop -- with `vkDeviceWaitIdle`, which
/// requires external synchronization of every queue on the device. wgpu only
/// orders `vkQueuePresentKHR` against its own submits, not against that wait.
/// With one window this was moot: the only present (main thread) was for the
/// same surface the compositor was reconfiguring, whose pending texture it had
/// just cleared. With one window per monitor the main thread presents window
/// B while the compositor reconfigures or drops window A, which is what a
/// monitor unplug/replug does to every window at once, and an unsynchronized
/// `vkDeviceWaitIdle` racing a present can hang the driver.
///
/// Held around main-thread `present()`, every `configure()` (compositor
/// reconfigure, new-surface creation) and the surface drop. Never held while
/// taking a swapchain slot lock: the order is always slot, then this.
pub(crate) fn gpu_queue_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Drop for WindowSurface {
    fn drop(&mut self) {
        // An acquired-but-unpresented texture must go before its swapchain.
        let pending = {
            let mut slot = self.swapchain.lock().unwrap_or_else(|e| e.into_inner());
            invalidate_dock_hover(&mut slot, &self.presented_dock);
            slot.pending.take()
        };
        let _queue = gpu_queue_lock();
        drop(pending);
        // SAFETY: dropped exactly once, here; `self.surface` is not used again.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.surface) };
    }
}

impl WindowSurface {
    /// Create a `WindowSurface` from an already-configured `wgpu::Surface`.
    ///
    /// The `config` must already have been applied to the surface via
    /// `surface.configure(&device, &config)` before calling this constructor.
    ///
    /// This constructor is called by `Compositor::new_windowed()` after adapter
    /// and device creation, so the surface and device are guaranteed compatible.
    pub(crate) fn new(surface: wgpu::Surface<'static>, config: wgpu::SurfaceConfiguration) -> Self {
        let width = config.width;
        let height = config.height;
        Self {
            surface: std::mem::ManuallyDrop::new(surface),
            config: std::sync::Mutex::new(config),
            width: std::sync::atomic::AtomicU32::new(width),
            height: std::sync::atomic::AtomicU32::new(height),
            swapchain: std::sync::Arc::new(std::sync::Mutex::new(SwapchainSlot {
                pending: None,
                notification_candidates: Vec::new(),
                dock_hover: None,
                dock_surface_epoch: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                encoding: false,
            })),
            swapchain_done: std::sync::Arc::new(std::sync::Condvar::new()),
            present_availability_waiting: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )),
            surface_recovery: std::sync::Mutex::new(SurfaceRecoveryState::default()),
            pending_resize: std::sync::atomic::AtomicU64::new(0),
            presented_frame_count: std::sync::atomic::AtomicU64::new(0),
            presented_dock: std::sync::Arc::default(),
            timeout_log: LogThrottle::new(ACQUIRE_TIMEOUT_LOG_INTERVAL),
        }
    }

    /// Ask the compositor thread to reconfigure to `width` x `height` (main
    /// thread, on `WindowEvent::Resized`). A newer request replaces an
    /// unconsumed one; a zero dimension is ignored.
    pub fn request_resize(&self, width: u32, height: u32) {
        if let Some(packed) = pack_resize(width, height) {
            self.pending_resize
                .store(packed, std::sync::atomic::Ordering::Release);
        }
    }

    /// Take the latest resize request, if any (compositor thread).
    pub fn take_pending_resize(&self) -> Option<(u32, u32)> {
        unpack_resize(
            self.pending_resize
                .swap(0, std::sync::atomic::Ordering::AcqRel),
        )
    }

    /// Texture format the swapchain is configured with.
    pub fn format(&self) -> wgpu::TextureFormat {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).format
    }

    /// Return the number of swapchain textures actually presented.
    pub fn presented_frame_count(&self) -> u64 {
        self.presented_frame_count
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn presented_dock_hover(
        &self,
    ) -> Option<std::sync::Arc<crate::renderer::PresentedDockHover>> {
        if self
            .pending_resize
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
        {
            return None;
        }
        self.presented_dock.load_full()
    }

    /// Attempt the recovery transition queued by a previous acquire failure.
    ///
    /// This is intentionally `pub(crate)`: the normal `Compositor` owns the
    /// device needed to call it, while the detailed lifecycle outcome remains
    /// internal to the compositor.
    ///
    /// Must run on the compositor thread, between frames. That is the same
    /// ownership boundary as [`Self::reconfigure`].
    pub(crate) fn attempt_pending_recovery(
        &self,
        device: &wgpu::Device,
    ) -> Option<SurfaceRecoveryOutcome> {
        let mut recovery = self
            .surface_recovery
            .lock()
            .expect("surface recovery lock poisoned");
        recovery.attempt_pending_recovery(|| self.reconfigure_current(device))
    }

    /// Reconfigure using the latest non-zero configuration dimensions and
    /// translate a wgpu panic into a terminal recovery result.
    fn reconfigure_current(&self, device: &wgpu::Device) -> Result<(), ()> {
        let (width, height) = {
            let config = self
                .config
                .lock()
                .expect("WindowSurface config lock poisoned");
            (config.width, config.height)
        };
        if width == 0 || height == 0 {
            tracing::error!(
                width,
                height,
                "WindowSurface recovery cannot reconfigure a zero-sized surface"
            );
            return Err(());
        }

        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.reconfigure(width, height, device);
        }))
        .map_err(|_| {
            tracing::error!("WindowSurface recovery reconfigure panicked");
        })
    }

    /// Reconfigure the surface after a window resize.
    ///
    /// MUST be called from the compositor thread (it owns the `wgpu::Device`).
    /// The main thread signals a resize via [`Self::request_resize`].
    pub fn reconfigure(&self, new_width: u32, new_height: u32, device: &wgpu::Device) {
        if new_width == 0 || new_height == 0 {
            // Zero-size surface is invalid — skip reconfiguration.
            return;
        }
        // Ensure the GPU has finished processing any command buffers that
        // reference the current surface texture before we drop it.  Without
        // this, queue::submit() may still be reading the texture asynchronously
        // when we destroy it below, causing a wgpu validation error:
        //   "Texture with '<Surface Texture>' label has been destroyed"
        device.poll(wgpu::Maintain::Wait);

        // Serialize against the compositor's acquire→submit critical section
        // (Bug B Layer-2). `reconfigure()` runs on the compositor
        // thread at the top of the frame loop, but `Surface::configure()` below
        // destroys every outstanding swapchain image. If a previous frame's
        // submit were still in flight (e.g. the main-thread present had not yet
        // released its `SurfaceTexture`), destroying it here would invalidate a
        // texture an in-flight `TextureView`/submit still references.
        //
        // We take the swapchain lock and block on the condvar until any
        // `encoding` is finished, then clear `pending` *while still holding the
        // lock* so no present can take a texture we are about to invalidate.
        // wgpu also requires all acquired `SurfaceTexture` images to be dropped
        // before `Surface::configure()`, so clearing `pending` here avoids
        // "SurfaceOutput must be dropped before a new Surface is made".
        {
            let mut slot = self.swapchain.lock().expect("swapchain lock poisoned");
            // `reconfigure` runs at the top of the compositor frame loop, BEFORE
            // `acquire_frame`/`render_frame` for this cycle, so no `CompositorFrame`
            // guard is alive on this thread and `encoding` is normally already
            // `false`. The wait is bounded purely as a defense-in-depth guard: if
            // a future refactor ever called this with an in-flight encode on the
            // SAME thread, an unbounded `wait` would deadlock (the thread that must
            // drop the guard is the one parked here). On timeout we surface the
            // contract violation loudly rather than hang forever; we still avoid
            // taking `pending` while `encoding` is true so we never destroy a
            // texture an in-flight submit references.
            let wait_start = std::time::Instant::now();
            while slot.encoding {
                let (next, timeout) = self
                    .swapchain_done
                    .wait_timeout(slot, std::time::Duration::from_millis(250))
                    .expect("swapchain condvar poisoned");
                slot = next;
                if timeout.timed_out() && slot.encoding {
                    tracing::error!(
                        elapsed_ms = wait_start.elapsed().as_millis() as u64,
                        "reconfigure: encoding still in progress after timeout — \
                         unexpected (reconfigure must run between frames); leaving \
                         pending texture intact and proceeding without clearing it"
                    );
                    break;
                }
            }
            invalidate_dock_hover(&mut slot, &self.presented_dock);
            // Only clear (drop) the pending texture if no encode references it.
            if !slot.encoding {
                let _ = slot.pending.take();
            }
        }
        // Clamp to adapter's max texture dimension to avoid wgpu validation errors
        // on GPUs with limits below the requested window size.
        let max_dim = device.limits().max_texture_dimension_2d;
        let w = new_width.min(max_dim);
        let h = new_height.min(max_dim);
        let mut cfg = self
            .config
            .lock()
            .expect("WindowSurface config lock poisoned");
        cfg.width = w;
        cfg.height = h;
        {
            let _queue = gpu_queue_lock();
            self.surface.configure(device, &cfg);
        }
        self.width.store(w, std::sync::atomic::Ordering::Release);
        self.height.store(h, std::sync::atomic::Ordering::Release);
        tracing::info!(width = w, height = h, "WindowSurface reconfigured");
    }

    /// Present the currently pending swapchain image, if any.
    ///
    /// Called from the **main thread** after the compositor signals
    /// `FrameReadySignal`. Returns `true` if a texture was presented, `false`
    /// if no texture was pending.
    ///
    /// ## Serialization (Bug B Layer-2)
    /// The take+present is performed *while holding the swapchain mutex*, and
    /// the wait for the compositor's encode→submit to finish happens under that
    /// same lock via the condvar. This is the fix for the acquire→submit race:
    /// because the `encoding` check and the `pending.take()` are now atomic
    /// w.r.t. the compositor (no check-then-act gap), the main thread can never
    /// take and destroy a `SurfaceTexture` that an in-flight submit's
    /// `TextureView` still references — which previously produced
    /// "Surface Texture has been destroyed" on `queue.submit()`.
    pub fn present_pending_texture(&self) -> bool {
        self.present_pending_texture_status() == PendingPresent::Presented
    }

    /// Preserve the distinction between no owed image and an image whose
    /// encode is still in flight. A deferred owner must retry on availability.
    pub fn present_pending_texture_status(&self) -> PendingPresent {
        self.present_pending_texture_with_cards().0
    }

    /// Return card IDs from the texture we actually presented, atomically
    /// with taking it. An absent or deferred image carries no receipt.
    pub fn present_pending_texture_with_cards(
        &self,
    ) -> (PendingPresent, Vec<tze_hud_scene::SceneId>) {
        let mut slot = self.swapchain.lock().expect("swapchain lock poisoned");

        // Wait for the compositor thread to finish encoding + submitting before
        // we take (and destroy) the SurfaceTexture. The condvar releases the
        // lock while parked and re-acquires it on wake, so the compositor can
        // make progress and the wakeup is observed atomically (no spin, no
        // TOCTOU). The wait is bounded in practice: the EncodingGuard clears
        // `encoding` right after queue.submit() + device.poll() (sub-ms).
        let wait_start = std::time::Instant::now();
        while slot.encoding {
            // Safety valve: don't block the main thread forever if the
            // compositor thread died mid-encode without dropping its guard.
            let (next, timeout) = self
                .swapchain_done
                .wait_timeout(slot, std::time::Duration::from_millis(250))
                .expect("swapchain condvar poisoned");
            slot = next;
            if timeout.timed_out() && slot.encoding {
                // The encode→submit is STILL in flight after the timeout. We must
                // NOT take+present (destroy) the texture here — the compositor's
                // `TextureView` may still reference it, which would reopen the
                // exact "Surface Texture has been destroyed" race this lock fixes
                // (a 250ms encode means a driver stall / shader compile / loaded
                // CI, not necessarily a dead thread). Skip presenting this tick
                // and leave `pending` in place; the next event-loop tick will
                // present it once the compositor finishes and clears `encoding`.
                tracing::warn!(
                    elapsed_ms = wait_start.elapsed().as_millis() as u64,
                    "present_pending_texture: encoding still in progress after timeout; \
                     skipping present this tick (compositor may be stalled)"
                );
                return (PendingPresent::DeferredEncoding, Vec::new());
            }
        }

        if let Some(texture) = slot.pending.take() {
            let _queue = gpu_queue_lock();
            // A panic while presenting must not leave the prior card authorized.
            let was_presented = self.presented_dock.load().is_some();
            if was_presented {
                self.presented_dock.store(None);
            }
            texture.present();
            acknowledge_dock_hover(&mut slot, &self.presented_dock, was_presented);
            self.presented_frame_count
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            (
                PendingPresent::Presented,
                std::mem::take(&mut slot.notification_candidates),
            )
        } else {
            (PendingPresent::Empty, Vec::new())
        }
    }

    /// Obtain the per-window dependency that deferred presentation.
    /// EncodingGuard closes this predicate under the same mutex and notifies
    /// the condvar, including when an encode unwinds. No timer or scene work.
    pub fn present_availability(&self) -> PresentAvailability {
        PresentAvailability {
            slot: self.swapchain.clone(),
            done: self.swapchain_done.clone(),
            waiting: self.present_availability_waiting.clone(),
        }
    }

    /// Exercise the real encoding guard and availability predicate without a
    /// native swapchain. Only the final GPU resource is absent in this fixture.
    #[cfg(feature = "dev-mode")]
    pub fn pending_encoding_for_test() -> (PresentAvailability, impl Send) {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(SwapchainSlot {
            pending: None,
            notification_candidates: Vec::new(),
            dock_hover: None,
            dock_surface_epoch: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            encoding: true,
        }));
        let done = std::sync::Arc::new(std::sync::Condvar::new());
        let guard = EncodingGuard {
            slot: slot.clone(),
            done: done.clone(),
            presented_dock: std::sync::Arc::default(),
        };
        (
            PresentAvailability {
                slot,
                done,
                waiting: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            guard,
        )
    }

    /// Finish a successful acquire: release the swapchain lock, then build the
    /// `EncodingGuard` and the `CompositorFrame`.
    ///
    /// The guard is created **after** `drop(slot)` because its `Drop` re-locks
    /// `self.swapchain`; constructing/holding it while `slot` is still locked
    /// would deadlock on the non-reentrant `std::sync::Mutex`. The `encoding`
    /// flag was already set under the lock by `acquire_frame`, so the critical
    /// section stays open continuously across this hand-off — the guard's drop
    /// (after `queue.submit()`) is what closes it.
    fn finish_frame(
        &self,
        slot: std::sync::MutexGuard<'_, SwapchainSlot>,
        view: wgpu::TextureView,
        acquisition: SurfaceFrameAcquisition,
    ) -> Option<CompositorFrame> {
        drop(slot);
        let guard = EncodingGuard {
            slot: self.swapchain.clone(),
            done: self.swapchain_done.clone(),
            presented_dock: self.presented_dock.clone(),
        };
        Some(CompositorFrame {
            view,
            _guard: Box::new(guard),
            acquisition,
        })
    }

    /// Handle a `get_current_texture()` error during `acquire_frame`.
    ///
    /// Called while holding the swapchain lock (`slot`). Differentiates by
    /// error variant to avoid wasted GPU calls and log noise during normal
    /// resize/minimize cycles:
    ///
    /// - `Timeout`     — transient; retry once (GPU may have been busy). On a
    ///   successful retry the texture is stored in `slot.pending` and a view is
    ///   returned.
    /// - `Outdated` / `Lost` — surface changed (resize/DPI) or swapchain lost;
    ///   reconfiguration is required before the next acquire succeeds, so an
    ///   immediate retry would fail again. Skip the frame.
    /// - `OutOfMemory` / `Other` — log and skip the frame.
    ///
    /// Returns `Some(view)` if a texture was (re)acquired, `None` to skip the
    /// frame. The caller closes the critical section on `None`.
    fn acquire_retry_view(
        &self,
        slot: &mut SwapchainSlot,
        err: wgpu::SurfaceError,
    ) -> Option<wgpu::TextureView> {
        // This is the only acquire-error ingress for window surfaces. It
        // ignores a transient timeout, queues Lost/Outdated recovery, and
        // marks terminal failures before this frame is skipped.
        self.observe_wgpu_acquire_failure(&err);
        match err {
            wgpu::SurfaceError::Timeout => {
                // One throttle covers both lines: a window that keeps timing
                // out (occluded, asleep) would otherwise log every attempt.
                let log = self.timeout_log.allow(std::time::Instant::now());
                if let Some(suppressed) = log {
                    tracing::warn!(
                        error = %err,
                        suppressed,
                        "WindowSurface::acquire_frame: timeout acquiring texture; retrying once"
                    );
                }
                match self.surface.get_current_texture() {
                    Ok(t) => {
                        let v = t
                            .texture
                            .create_view(&wgpu::TextureViewDescriptor::default());
                        slot.pending = Some(t);
                        Some(v)
                    }
                    Err(e2) => {
                        self.observe_wgpu_acquire_failure(&e2);
                        if log.is_some() {
                            tracing::error!(
                                first_error = %err,
                                second_error = %e2,
                                "WindowSurface::acquire_frame: retry after timeout also failed; \
                                 skipping frame (runtime will retry later)"
                            );
                        }
                        None
                    }
                }
            }
            wgpu::SurfaceError::Outdated => {
                tracing::warn!(
                    error = %err,
                    "WindowSurface::acquire_frame: surface outdated or lost; \
                     skipping frame to allow reconfiguration"
                );
                None
            }
            wgpu::SurfaceError::Lost => {
                tracing::warn!(
                    error = %err,
                    "WindowSurface::acquire_frame: surface outdated or lost; \
                     skipping frame to allow reconfiguration"
                );
                None
            }
            wgpu::SurfaceError::OutOfMemory => {
                tracing::error!(
                    error = %err,
                    "WindowSurface::acquire_frame: out of GPU memory; skipping frame"
                );
                None
            }
            wgpu::SurfaceError::Other => {
                tracing::error!(
                    error = %err,
                    "WindowSurface::acquire_frame: unexpected surface error; skipping frame"
                );
                None
            }
        }
    }

    /// Classify a failed retry through the same production recovery transition
    /// as a first-attempt acquire failure.
    fn observe_wgpu_acquire_failure(&self, err: &wgpu::SurfaceError) {
        self.surface_recovery
            .lock()
            .expect("surface recovery lock poisoned")
            .observe_wgpu_acquire_failure(err);
    }
}

/// Creates [`WindowSurface`]s for additional display windows on the same
/// instance, adapter and device as the compositor's primary surface, with the
/// primary's format, present mode and alpha mode (one compositor renders all
/// of them, so the format must match its pipelines).
#[derive(Clone)]
pub struct SurfaceFactory {
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) template: wgpu::SurfaceConfiguration,
}

impl SurfaceFactory {
    /// Create and configure a surface for `window` at `width` x `height`.
    pub fn create(
        &self,
        window: std::sync::Arc<winit::window::Window>,
        width: u32,
        height: u32,
    ) -> Result<WindowSurface, String> {
        let surface = self
            .instance
            .create_surface(window)
            .map_err(|e| format!("create_surface: {e}"))?;
        let caps = surface.get_capabilities(&self.adapter);
        if !caps.formats.contains(&self.template.format) {
            return Err(format!(
                "display surface does not support the primary format {:?}",
                self.template.format
            ));
        }
        let mut config = self.template.clone();
        if !caps.alpha_modes.contains(&config.alpha_mode) {
            config.alpha_mode = caps
                .alpha_modes
                .first()
                .copied()
                .ok_or("display surface reports no alpha modes")?;
        }
        if !caps.present_modes.contains(&config.present_mode) {
            config.present_mode = wgpu::PresentMode::Fifo;
        }
        let max_dim = self.device.limits().max_texture_dimension_2d;
        config.width = width.clamp(1, max_dim);
        config.height = height.clamp(1, max_dim);
        {
            let _queue = gpu_queue_lock();
            surface.configure(&self.device, &config);
        }
        Ok(WindowSurface::new(surface, config))
    }
}

impl CompositorSurface for WindowSurface {
    /// Acquire the next swapchain image from the OS compositor.
    ///
    /// Called on the compositor thread (Stage 6 / Stage 7 boundary).
    ///
    /// Returns `Some(CompositorFrame)` on success. Returns `None` when the
    /// surface is temporarily unavailable (double consecutive acquire failure,
    /// e.g., on driver reset or device loss on resume). The caller MUST skip
    /// the render pass and retry on the next frame — this is not a fatal error.
    ///
    /// The acquired `SurfaceTexture` is stored in `swapchain.pending` so the
    /// main thread can present it via `present_pending_texture()`, satisfying
    /// the macOS/Metal requirement. The `CompositorFrame._guard` holds an
    /// `EncodingGuard` that marks the encode→submit critical section and, on
    /// drop, releases it — it does NOT own the `SurfaceTexture` (ownership stays
    /// in `swapchain.pending` so the frame is not discarded on the compositor
    /// thread).
    ///
    /// A `Timeout` retries once. `Outdated` and `Lost` queue the explicit
    /// compositor-thread recovery transition that reconfigures before the next
    /// fresh acquire. If a frame cannot be acquired, `None` is returned and the
    /// `encoding` marker is cleared (and waiters woken) so the main thread is
    /// not blocked.
    fn acquire_frame(&self) -> Option<CompositorFrame> {
        // Serialize acquire/pending-state handoff through the swapchain-
        // ownership mutex used by the main-thread present path and the
        // compositor reconfigure path. If a texture is still pending, reuse
        // that same acquired image instead of trying a second acquire.
        let mut slot = self.swapchain.lock().expect("swapchain lock poisoned");

        // Mark the encode→submit critical section open BEFORE creating the
        // TextureView and while still holding the lock. This is the acquire
        // half of the serialization: present_pending_texture() and
        // reconfigure() both check `encoding` under this same lock and wait on
        // the condvar, so neither can destroy the SurfaceTexture while the
        // compositor holds a TextureView referencing it.
        // A reused image takes its receipt from the newest successful
        // encode. An incomplete encode cannot acknowledge the old receipt.
        slot.begin_encoding();
        let acquisition = SurfaceFrameAcquisition::from_pending_surface(slot.pending.is_some());

        // Build the frame's TextureView (if any) while holding the lock. On the
        // success paths we hand off `slot` to `finish_frame`, which constructs
        // the `EncodingGuard` AFTER the lock has been released — the guard's
        // drop re-locks `swapchain`, so it must never drop while we still hold
        // `slot` (`std::sync::Mutex` is non-reentrant → that would deadlock).
        //
        // On the skip paths we clear `encoding` directly under the held lock
        // (no guard is created), so the critical section closes immediately and
        // any present/reconfigure waiter is woken below.
        let view = if let Some(existing) = slot.pending.as_ref() {
            Some(
                existing
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default()),
            )
        } else {
            match self.surface.get_current_texture() {
                Ok(surface_texture) => {
                    let v = surface_texture
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
                    // Store the SurfaceTexture so the main thread can present
                    // it. Do NOT box it inside CompositorFrame._guard — that
                    // would drop it (without calling.present()) when the frame
                    // is dropped on the compositor thread, discarding the
                    // rendered frame.
                    slot.pending = Some(surface_texture);
                    Some(v)
                }
                Err(e) => self.acquire_retry_view(&mut slot, e),
            }
        };

        match view {
            Some(view) => self.finish_frame(slot, view, acquisition),
            None => {
                invalidate_dock_hover(&mut slot, &self.presented_dock);
                // Skip this frame: close the critical section under the held
                // lock and wake any waiter (present/reconfigure) before
                // releasing it. `slot` is dropped on return.
                slot.encoding = false;
                self.swapchain_done.notify_all();
                None
            }
        }
    }

    /// Present the current frame to the display.
    ///
    /// On macOS/Metal this MUST be called on the main thread. The
    /// `WindowedRuntime` main thread calls `present_pending_texture()`, which
    /// takes the pending `SurfaceTexture` and calls `SurfaceTexture::present()`
    /// directly. This trait method is a no-op for `WindowSurface` because the
    /// actual present happens via the pending-texture handoff, NOT through this
    /// `present()` call (which runs on the compositor thread alongside
    /// `render_frame()`).
    fn present(&self) {
        // No-op. The actual SurfaceTexture::present() is called by the main
        // thread via take_pending_texture(). See WindowedRuntime::maybe_present_frame().
    }

    fn size(&self) -> (u32, u32) {
        (
            self.width.load(std::sync::atomic::Ordering::Acquire),
            self.height.load(std::sync::atomic::Ordering::Acquire),
        )
    }

    fn prefers_sync_wait(&self) -> bool {
        false
    }
}

// ─── HeadlessSurface ─────────────────────────────────────────────────────────

/// Headless offscreen surface for testing, CI and offline rendering.
pub struct HeadlessSurface {
    pub(crate) texture: wgpu::Texture,
    /// Retained view ownership; frame acquisition creates its own render view.
    _view: wgpu::TextureView,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Output buffer for pixel readback.
    pub(crate) output_buffer: wgpu::Buffer,
    pub(crate) bytes_per_row: u32,
}

impl HeadlessSurface {
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("headless_target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        // Buffer for readback
        let bytes_per_row = Self::aligned_bytes_per_row(width);
        let buffer_size = (bytes_per_row * height) as u64;
        let output_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("headless_readback"),
            size: buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        Self {
            texture,
            _view: view,
            width,
            height,
            output_buffer,
            bytes_per_row,
        }
    }

    /// Bytes per row aligned to wgpu's 256-byte requirement.
    fn aligned_bytes_per_row(width: u32) -> u32 {
        let unaligned = width * 4; // RGBA8 = 4 bytes per pixel
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        unaligned.div_ceil(align) * align
    }

    /// Copy the rendered texture to the readback buffer.
    ///
    /// Call this after the render pass, before submitting the command buffer.
    pub(crate) fn copy_to_buffer(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.output_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.bytes_per_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Read back pixels from the buffer. Returns RGBA8 data.
    /// This is a blocking call (waits for GPU to finish).
    ///
    /// pixel readback is on-demand via
    /// `copy_texture_to_buffer`.
    pub fn read_pixels(&self, device: &wgpu::Device) -> Vec<u8> {
        let buffer_slice = self.output_buffer.slice(..);

        let (tx, rx) = std::sync::mpsc::channel();
        buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        device.poll(wgpu::Maintain::Wait);
        rx.recv().unwrap().unwrap();

        let data = buffer_slice.get_mapped_range();
        let mut pixels = Vec::with_capacity((self.width * self.height * 4) as usize);

        // Remove row padding
        for y in 0..self.height {
            let offset = (y * self.bytes_per_row) as usize;
            let row_end = offset + (self.width * 4) as usize;
            pixels.extend_from_slice(&data[offset..row_end]);
        }

        drop(data);
        self.output_buffer.unmap();

        pixels
    }
}

// ─── CompositorSurface impl for HeadlessSurface ────────────────────────────────

/// `HeadlessSurface` implements `CompositorSurface`.
///
/// - `acquire_frame()` creates a new `TextureView` from the offscreen texture; guard is `()`.
///   Always returns `Some` — headless surfaces never fail to acquire a frame.
/// - `present()` is a no-op ("Headless surface present() MUST be a no-op").
/// - `size()` returns `(width, height)`.
impl CompositorSurface for HeadlessSurface {
    fn acquire_frame(&self) -> Option<CompositorFrame> {
        // Re-create the view from the texture (the stored view can't be Clone).
        // We return a new TextureView pointing at the same texture.
        // The guard is a no-op `()` because the texture is owned by HeadlessSurface.
        // HeadlessSurface never fails — always returns Some.
        let view = self
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        Some(CompositorFrame {
            view,
            _guard: Box::new(()), // no-op guard — HeadlessSurface owns the texture
            acquisition: SurfaceFrameAcquisition::Fresh,
        })
    }

    /// No-op — headless mode does not present to a display.
    fn present(&self) {}

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_hover_receipt_follows_latest_pending_image() {
        use crate::renderer::{DockHoverCard, DockHoverFrame, DockTooltipRequest};
        use std::num::NonZeroU64;
        use std::sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;
        use tze_hud_scene::{
            ContentionPolicy, GeometryPolicy, Rect, SceneId, WidgetDefinition,
            dock::{DockLayout, DockMetrics, DockProjection},
            graph::SceneGraph,
        };

        let mut scene = SceneGraph::new(600.0, 400.0);
        let display = Rect::new(0.0, 0.0, 600.0, 400.0);
        scene.create_tab("Main", 0).unwrap();
        scene.widget_registry.register_definition(WidgetDefinition {
            id: "test".into(),
            name: "test".into(),
            description: String::new(),
            parameter_schema: vec![],
            layers: vec![],
            gpu_layers: Vec::new(),
            view_box: None,
            default_geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.0,
                y_pct: 0.0,
                width_pct: 0.2,
                height_pct: 0.1,
            },
            default_rendering_policy: Default::default(),
            default_contention_policy: ContentionPolicy::LatestWins,
            max_publishers: WidgetDefinition::default_max_publishers(),
            ephemeral: false,
            hover_behavior: None,
        });
        let layout = DockLayout::new(
            display,
            4,
            DockMetrics {
                row_height: 30.0,
                caption_width: 40.0,
                gap: 8.0,
            },
            [2.0],
        );
        scene.set_dock_projection(
            &["test".into()],
            Some(DockProjection {
                target: Some("X".into()),
                layout,
                pixels_per_dp: 1.0,
                aspect_ratios: vec![("test".into(), 2.0)],
            }),
            NonZeroU64::new(5_000).unwrap(),
        );
        scene
            .publish_to_dock("test", Default::default(), "owner", None, 0, 0)
            .unwrap();
        scene.certify_dock_passive_column("X", display);
        let column = scene.dock_passive_column().unwrap();
        let epoch = Arc::new(AtomicBool::new(true));
        let make_pending = |label, pixel, epoch: &Arc<AtomicBool>| {
            let card = Arc::new(DockHoverCard {
                instance: SceneId::new(),
                label: Arc::from(label),
                bounds: layout.column,
                delay: Duration::from_millis(180),
                pixels: [pixel; 32],
            });
            let popup = Arc::new(DockTooltipRequest::new(
                column.clone(),
                card.clone(),
                epoch.clone(),
                display,
            ));
            let frame = Arc::new(DockHoverFrame {
                column: column.clone(),
                cards: vec![card],
                runtime_targets: Vec::new(),
                captions: Vec::new(),
            });
            (
                popup.clone(),
                PendingDockHover {
                    frame,
                    tooltip: Some(popup),
                },
            )
        };
        let slot = Arc::new(Mutex::new(SwapchainSlot {
            pending: None,
            notification_candidates: Vec::new(),
            dock_hover: None,
            dock_surface_epoch: epoch.clone(),
            encoding: false,
        }));
        let presented = Arc::new(arc_swap::ArcSwapOption::empty());
        let guard = EncodingGuard {
            slot: slot.clone(),
            done: Arc::new(Condvar::new()),
            presented_dock: presented.clone(),
        };
        let (a, pending_a) = make_pending("A", 1, &epoch);
        let (b, pending_b) = make_pending("B", 2, &epoch);
        {
            let mut slot = slot.lock().unwrap();
            slot.begin_encoding();
            slot.dock_hover = Some(pending_a);
            assert!(slot.encoding);
            assert!(presented.load().is_none() && !a.is_presented());

            slot.begin_encoding();
            assert!(slot.dock_hover.is_none());
            slot.dock_hover = Some(pending_b);
        }
        drop(guard);
        let mut slot = slot.lock().unwrap();
        assert!(!slot.encoding);
        assert!(presented.load().is_none() && !b.is_presented());
        acknowledge_dock_hover(&mut slot, &presented, false);
        assert_eq!(
            presented.load().as_ref().unwrap().frame.cards[0]
                .label
                .as_ref(),
            "B"
        );
        assert!(!a.is_presented() && b.is_presented());

        slot.begin_encoding();
        let was_presented = presented.swap(None).is_some();
        acknowledge_dock_hover(&mut slot, &presented, was_presented);
        assert!(presented.load().is_none() && !epoch.load(Ordering::Acquire));
        let newer_epoch = slot.dock_surface_epoch.clone();
        assert!(!Arc::ptr_eq(&epoch, &newer_epoch));
        let (c, pending_c) = make_pending("C", 3, &newer_epoch);
        slot.dock_hover = Some(pending_c);
        acknowledge_dock_hover(&mut slot, &presented, false);
        assert!(c.is_presented());
        let (abandoned, pending_abandoned) = make_pending("abandoned", 4, &newer_epoch);
        slot.dock_hover = Some(pending_abandoned);
        invalidate_dock_hover(&mut slot, &presented);
        assert!(slot.dock_hover.is_none());
        assert!(presented.load().is_none() && !newer_epoch.load(Ordering::Acquire));
        assert!(!abandoned.is_presented());
        assert!(!Arc::ptr_eq(&newer_epoch, &slot.dock_surface_epoch));
    }

    #[test]
    fn resize_requests_pack_whole_and_ignore_zero() {
        assert_eq!(
            pack_resize(3840, 2160).and_then(unpack_resize),
            Some((3840, 2160))
        );
        assert_eq!(
            pack_resize(u32::MAX, 1).and_then(unpack_resize),
            Some((u32::MAX, 1))
        );
        assert_eq!(pack_resize(0, 2160), None);
        assert_eq!(pack_resize(3840, 0), None);
        assert_eq!(unpack_resize(0), None);
    }

    /// The replug lost-update: a request made while the compositor is
    /// reconfiguring for an older one must survive (the old code read, then
    /// reconfigured, then stored 0, erasing the newer request).
    #[test]
    fn a_resize_requested_during_a_reconfigure_is_not_lost() {
        let pending = std::sync::atomic::AtomicU64::new(0);
        let request = |w, h| {
            pending.store(
                pack_resize(w, h).unwrap(),
                std::sync::atomic::Ordering::Release,
            )
        };
        let take = || unpack_resize(pending.swap(0, std::sync::atomic::Ordering::AcqRel));
        request(3862, 2182);
        let first = take();
        //... compositor reconfigures to `first`; meanwhile the re-fit lands:
        request(3840, 2160);
        assert_eq!(first, Some((3862, 2182)));
        assert_eq!(take(), Some((3840, 2160)));
        assert_eq!(take(), None);
    }

    #[test]
    fn log_throttle_passes_one_line_per_interval_and_counts_drops() {
        let throttle = LogThrottle::new(std::time::Duration::from_secs(10));
        let t0 = std::time::Instant::now();
        assert_eq!(throttle.allow(t0), Some(0));
        for i in 1..=119 {
            let at = t0 + std::time::Duration::from_millis(i * 8);
            assert_eq!(throttle.allow(at), None, "attempt {i} inside the interval");
        }
        assert_eq!(
            throttle.allow(t0 + std::time::Duration::from_secs(10)),
            Some(119)
        );
        assert_eq!(
            throttle.allow(t0 + std::time::Duration::from_secs(11)),
            None
        );
    }

    #[test]
    fn pixel_tolerance_is_inclusive_and_reports_the_failing_channel() {
        let pixels = [100, 200, 50, 255, 10, 20, 30, 255];
        for (x, expected, tolerance) in [(1, [10, 20, 30, 255], 0), (0, [102, 200, 50, 255], 2)] {
            crate::test_pixels::assert_pixel_color(&pixels, 2, x, 0, expected, tolerance, "sample")
                .unwrap();
        }
        let error = crate::test_pixels::assert_pixel_color(
            &pixels,
            2,
            0,
            0,
            [103, 200, 50, 255],
            2,
            "outside",
        )
        .unwrap_err();
        assert!(error.contains("channel 0"), "{error}");
    }

    #[test]
    fn wgpu_acquire_errors_choose_the_surface_recovery_action_once() {
        use SurfaceAcquireFailure::{Lost, Other, OutOfMemory, Outdated};
        use SurfaceRecoveryOutcome::{Reconfigured, Terminal};
        use wgpu::SurfaceError;

        for (error, configure, expected, attempts) in [
            (
                SurfaceError::Lost,
                Ok(()),
                Some(Reconfigured { trigger: Lost }),
                1,
            ),
            (
                SurfaceError::Outdated,
                Ok(()),
                Some(Reconfigured { trigger: Outdated }),
                1,
            ),
            (
                SurfaceError::Lost,
                Err(()),
                Some(Terminal { trigger: Lost }),
                1,
            ),
            (
                SurfaceError::OutOfMemory,
                Ok(()),
                Some(Terminal {
                    trigger: OutOfMemory,
                }),
                0,
            ),
            (
                SurfaceError::Other,
                Ok(()),
                Some(Terminal { trigger: Other }),
                0,
            ),
            (SurfaceError::Timeout, Ok(()), None, 0),
        ] {
            let mut recovery = SurfaceRecoveryState::default();
            recovery.observe_wgpu_acquire_failure(&error);
            let mut calls = 0;
            assert_eq!(
                recovery.attempt_pending_recovery(|| {
                    calls += 1;
                    configure
                }),
                expected,
                "{error:?}",
            );
            assert_eq!(calls, attempts, "{error:?}");
            assert_eq!(recovery.attempt_pending_recovery(|| unreachable!()), None);
        }
    }

    #[test]
    fn pending_texture_reuse_does_not_count_as_a_fresh_acquisition() {
        for (pending, expected) in [
            (false, SurfaceFrameAcquisition::Fresh),
            (true, SurfaceFrameAcquisition::ReusedPending),
        ] {
            let acquisition = SurfaceFrameAcquisition::from_pending_surface(pending);
            assert_eq!(acquisition, expected);
            assert_eq!(acquisition.is_fresh(), !pending);
        }
    }

    #[test]
    fn present_availability_wakes_after_the_real_encoding_guard_releases() {
        use std::sync::{Arc, Condvar, Mutex, atomic::AtomicBool, mpsc};
        use std::time::Duration;

        let slot = Arc::new(Mutex::new(SwapchainSlot {
            pending: None,
            notification_candidates: Vec::new(),
            dock_hover: None,
            dock_surface_epoch: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            encoding: true,
        }));
        let done = Arc::new(Condvar::new());
        let guard = EncodingGuard {
            slot: slot.clone(),
            done: done.clone(),
            presented_dock: Arc::default(),
        };
        let availability = PresentAvailability {
            slot: slot.clone(),
            done,
            waiting: Arc::new(AtomicBool::new(false)),
        };
        let (send, receive) = mpsc::channel();
        assert!(availability.notify_when_ready(move || {
            let encoding = slot.lock().unwrap().encoding;
            send.send(encoding).unwrap();
        }));
        assert!(!availability.notify_when_ready(|| unreachable!("one waiter per window")));
        assert_eq!(
            receive.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "presentation must stay deferred while encoding owns the swapchain slot"
        );
        drop(guard);
        assert!(!receive.recv_timeout(Duration::from_secs(2)).unwrap());
    }
}
