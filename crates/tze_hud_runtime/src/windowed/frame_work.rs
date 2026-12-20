//! The compositor turn's idle gate, frame builds, and primary-submit ledger.
//!
//! Capture shares the real build path but has no presentation side effects.
//! Keeping this boundary independent of a window lets the event-loop harness
//! drive it with only the final GPU/swapchain operations substituted.

use std::time::Instant;

use tze_hud_compositor::renderer::frame::{WindowedFrameBuild, WindowedPresentOutcome};
use tze_hud_compositor::{CaptureError, CapturedFrame, Compositor};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_telemetry::FrameTelemetry;

use super::displays::{FramePlan, PresentLedger};
use super::wake::WindowedWake;
use crate::operator::screenshot::{CaptureInbox, CaptureRequest};
use crate::pipeline::{FrameTurnBuild, FrameTurnRequest, FrameTurnState};

/// Retained owned build for lock-free replay when scene/geometry are unchanged.
struct CachedWindowedBuild {
    build: WindowedFrameBuild,
    versions: (u64, u64),
    size: (u32, u32),
}

pub(super) struct WindowedFrameWork {
    turn: FrameTurnState,
    wake: WindowedWake,
    frame_ready: crate::channels::FrameReadyTx,
    primary_ledger: PresentLedger,
    cached_build: Option<CachedWindowedBuild>,
}

impl WindowedFrameWork {
    pub(super) fn new(wake: WindowedWake, frame_ready: crate::channels::FrameReadyTx) -> Self {
        // Both content and position-only mutations must render on startup.
        Self {
            turn: FrameTurnState::default(),
            wake,
            frame_ready,
            primary_ledger: PresentLedger::default(),
            cached_build: None,
        }
    }

    /// Called only on a pixel-only wake with no ordinary deadline due. Never
    /// acknowledge scene changes or a capture by replaying a cached image.
    pub(super) fn replay_pixels(
        &mut self,
        compositor: &mut Compositor,
        primary: &dyn tze_hud_compositor::CompositorSurface,
        secondaries: &mut [super::displays::SecondaryTarget],
        targets: &super::displays::SharedDisplayTargets,
    ) -> Option<FrameTelemetry> {
        let cached = self.cached_build.as_ref()?;
        let build = &cached.build;
        let display = build.live_display()?;
        let sample = if display.is_empty() {
            let (w, h) = cached.size;
            let target = tze_hud_compositor::FrameTarget::primary(w, h);
            let sig = (!secondaries.is_empty()).then(|| compositor.frame_signature(build, &target));
            let outcome = compositor.present_windowed_frame_to(build, &target, primary);
            if outcome.surface_acquired {
                self.wake.counters().record_surface_acquisition();
            }
            if outcome.gpu_submitted {
                self.wake.counters().record_gpu_submission();
            }
            let submitted = outcome.telemetry.stage7_gpu_submit_us > 0;
            if let Some(sig) = sig {
                self.primary_ledger.record_current(
                    sig,
                    submitted,
                    outcome.signature_current,
                    Instant::now(),
                );
            }
            if !submitted {
                return None;
            }
            outcome.telemetry
        } else {
            let secondary = secondaries.iter_mut().find(|s| s.name == display)?;
            super::displays::present_to_secondaries(
                compositor,
                build,
                std::slice::from_mut(secondary),
                self.wake.counters(),
                targets,
            )?
        };
        let _ = self.frame_ready.send(true);
        self.wake
            .notify_main(crate::idle_efficiency::RuntimeWakeupSource::FrameReady);
        Some(sample)
    }

    pub(super) fn invalidate_cache(&mut self) {
        self.cached_build = None;
    }
    pub(super) fn invalidate_primary_ledger(&mut self) {
        self.primary_ledger.invalidate();
        self.cached_build = None;
    }
    pub(super) fn store_cached_build(
        &mut self,
        build: WindowedFrameBuild,
        versions: (u64, u64),
        size: (u32, u32),
    ) {
        self.cached_build = Some(CachedWindowedBuild {
            build,
            versions,
            size,
        });
    }
    pub(super) fn cached_build(&self) -> Option<&WindowedFrameBuild> {
        self.cached_build.as_ref().map(|c| &c.build)
    }
    fn cache_matches(&self, size: (u32, u32), versions: (u64, u64)) -> bool {
        self.cached_build
            .as_ref()
            .is_some_and(|c| c.size == size && c.versions == versions)
    }
    pub(super) fn primary_needs_present(&mut self, signature: u64, hover_current: bool) -> bool {
        if self.primary_ledger.needs_present(signature) || !hover_current {
            return true;
        }
        self.primary_ledger.settle();
        false
    }
}

#[derive(Default)]
pub(super) struct RenderTriggers {
    pub surface: bool,
    pub degradation: Option<tze_hud_compositor::CompositorDegradationPolicy>,
}

pub(super) struct PreparedFrameWork {
    pub plan: FramePlan,
    pub render: Option<WindowedFrameBuild>,
    pub replay_cached: bool,
    pub capture: Option<PreparedCapture>,
    pub markdown_prime_us: u64,
    pub next_wall_us: Option<u64>,
    pub next_animation_at: Option<std::time::Instant>,
}

pub(super) struct PreparedCapture {
    request: CaptureRequest,
    build: WindowedFrameBuild,
}

impl WindowedFrameWork {
    pub(super) fn prepare(
        &mut self,
        compositor: &mut Compositor,
        scene: &mut SceneGraph,
        size: (u32, u32),
        inbox: &CaptureInbox,
        triggers: RenderTriggers,
        plan: impl FnOnce(bool) -> FramePlan,
    ) -> PreparedFrameWork {
        let cached_matches = self.cache_matches(size, (scene.version, scene.geometry_epoch));
        let turn = self.turn.run_frame_turn(
            scene,
            Some(compositor),
            FrameTurnRequest {
                repaint: triggers.surface,
                windowed_dock: true,
                degradation: triggers.degradation,
                ..Default::default()
            },
            |_| (),
            |compositor, scene, needs_render| {
                // Decide before capture builds: captures cannot acknowledge the
                // ordinary frame's animation/deadline repaint.
                let plan = plan(needs_render);
                let capture = inbox.next_live().map(|request| {
                    tracing::debug!(target: "tze_hud_delay_diagnostic", event = "capture_build_begin", scene_version = scene.version);
                    let build = compositor.build_windowed_frame(scene, size.0, size.1);
                    tracing::debug!(target: "tze_hud_delay_diagnostic", event = "capture_build_end", scene_version = scene.version);
                    PreparedCapture { request, build }
                });
                let replay_cached = !plan.full && plan.retry_only && cached_matches;
                let render = (plan.full || (plan.retry_only && !replay_cached))
                    .then(|| compositor.build_windowed_frame(scene, size.0, size.1));
                FrameTurnBuild {
                    work: (plan, render, replay_cached, capture),
                    submitted: false,
                }
            },
        );
        let (plan, render, replay_cached, capture) =
            turn.work.expect("windowed renderer is attached");
        PreparedFrameWork {
            plan,
            render,
            replay_cached,
            capture,
            markdown_prime_us: turn.markdown_prime_us,
            next_wall_us: turn.next_wall_us,
            next_animation_at: turn.next_animation_at,
        }
    }

    /// Only ordinary primary submissions may advance the idle gate or signal
    /// main-thread presentation. Acquisitions/submits count even if a later
    /// operation failed and cleared the aggregate stage-success sentinel.
    pub(super) fn record_primary_submission(
        &mut self,
        outcome: &WindowedPresentOutcome,
        built_versions: (u64, u64),
    ) -> bool {
        if outcome.surface_acquired {
            self.wake.counters().record_surface_acquisition();
        }
        if outcome.gpu_submitted {
            self.wake.counters().record_gpu_submission();
        }
        let submitted = outcome.telemetry.stage7_gpu_submit_us > 0;
        tracing::debug!(
            target: "tze_hud_delay_diagnostic",
            event = "ordinary_primary_submission",
            scene_version = built_versions.0,
            geometry_epoch = built_versions.1,
            acquired = outcome.surface_acquired,
            gpu_submitted = outcome.gpu_submitted,
            ready = outcome.telemetry.stage7_gpu_submit_us > 0,
        );
        if submitted {
            self.turn.record_submission(true, built_versions);
            let _ = self.frame_ready.send(true);
            self.wake
                .notify_main(crate::idle_efficiency::RuntimeWakeupSource::FrameReady);
        }
        submitted
    }

    /// Record a primary present attempt in both `primary_ledger` and the idle gate.
    pub(super) fn record_primary_present(
        &mut self,
        signature: Option<u64>,
        outcome: &WindowedPresentOutcome,
        built_versions: (u64, u64),
    ) -> bool {
        let submitted = self.record_primary_submission(outcome, built_versions);
        if let Some(signature) = signature {
            self.primary_ledger.record_current(
                signature,
                submitted,
                outcome.signature_current,
                Instant::now(),
            );
        }
        submitted
    }

    /// Advance the idle gate when primary pixels were already current on screen
    /// (for example, an update affected only a secondary monitor).
    pub(super) fn record_primary_skipped(&mut self, built_versions: (u64, u64)) {
        self.turn.record_submission(true, built_versions);
    }

    #[cfg(test)]
    pub(super) fn last_rendered(&self) -> (u64, u64) {
        self.turn.last_rendered()
    }
}

/// Sample a full turn once, including when only a secondary submitted.
pub(super) fn turn_telemetry(
    primary: Option<WindowedPresentOutcome>,
    secondary: Option<FrameTelemetry>,
) -> Option<FrameTelemetry> {
    match primary {
        Some(outcome) if outcome.telemetry.stage7_gpu_submit_us > 0 || secondary.is_none() => {
            Some(outcome.telemetry)
        }
        _ => secondary,
    }
}

impl PreparedCapture {
    /// Complete the real inbox drain after releasing the scene lock. The
    /// callback owns only offscreen rendering, never swapchain presentation.
    pub(super) fn finish_with(
        self,
        render: impl FnOnce(&WindowedFrameBuild, Option<&str>) -> Result<CapturedFrame, CaptureError>,
    ) {
        let result = render(&self.build, self.request.display.as_deref());
        tracing::debug!(
            target: "tze_hud_delay_diagnostic",
            event = "capture_render_end",
            success = result.is_ok(),
        );
        let _ = self.request.reply.send(result);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tze_hud_compositor::{
        Compositor, DisplayLayout, DisplayRect, FrameTarget, HeadlessSurface,
    };
    use tze_hud_scene::graph::SceneGraph;
    use tze_hud_scene::types::{NotificationPayload, Rect, ZoneContent, ZoneRegistry};

    use super::*;
    use crate::channels::frame_ready_channel;
    use crate::operator::screenshot::capture_channel;

    fn test_frame_work() -> (WindowedFrameWork, CaptureInbox) {
        let (tx, _rx) = frame_ready_channel();
        let (_ep, inbox) = capture_channel(|| {});
        (
            WindowedFrameWork::new(WindowedWake::disconnected(), tx),
            inbox,
        )
    }

    fn prepare_full(
        fw: &mut WindowedFrameWork,
        compositor: &mut Compositor,
        scene: &mut SceneGraph,
        inbox: &CaptureInbox,
    ) -> PreparedFrameWork {
        fw.prepare(
            compositor,
            scene,
            (320, 200),
            inbox,
            RenderTriggers::default(),
            full_plan,
        )
    }

    fn full_plan(needs: bool) -> FramePlan {
        FramePlan {
            full: needs,
            retry_only: false,
            cadence: needs,
        }
    }

    #[tokio::test]
    async fn live_jpeg_submission_replays_without_a_scene_or_glyph_prepare() {
        use tze_hud_scene::{
            graph::{Publication, Publisher},
            live::{LiveConfig, LiveEncoding},
            render_wake::RenderWakeNotifier,
        };
        let _gpu = crate::test_support::lock_headless_runtime().await;
        let mut compositor = Compositor::new_headless(320, 200).await.unwrap();
        compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
        let surface = HeadlessSurface::new(&compositor.device, 320, 200);
        let (mut fw, inbox) = test_frame_work();
        let mut scene = SceneGraph::new(320., 200.);
        scene.zone_registry = ZoneRegistry::with_defaults();
        let live = scene.live.clone();
        let auth = tze_hud_scene::config::agents::PairingAuthorization::default();
        let id = live
            .open(
                "producer",
                auth.clone(),
                LiveConfig {
                    width: 8,
                    height: 8,
                    fps: 15,
                    encoding: LiveEncoding::Jpeg,
                },
                None,
                Default::default(),
            )
            .unwrap();
        let jpeg = |color: [u8; 3]| {
            let mut bytes = vec![];
            image::codecs::jpeg::JpegEncoder::new(&mut bytes)
                .encode(&color.repeat(64), 8, 8, image::ExtendedColorType::Rgb8)
                .unwrap();
            bytes
        };
        live.push("producer", &id, 1, jpeg([255, 0, 0]));
        let limit = Instant::now() + std::time::Duration::from_secs(3);
        while live.query("producer", &id) != Some((true, 1)) {
            assert!(Instant::now() < limit, "initial JPEG never decoded");
            std::thread::yield_now();
        }
        let publisher = Publisher {
            resident_authorization: Some(auth),
            ..Publisher::namespace("worker")
        };
        scene
            .publish(
                &publisher,
                &Publication::Zone {
                    zone_name: "pip".into(),
                    content: ZoneContent::LiveSurface(id.clone()),
                    merge_key: None,
                    expires_at_wall_us: Some(scene.now_wall_us() + 30_000_000),
                    content_classification: None,
                    breakpoints: vec![],
                    held: false,
                    answer_window: false,
                },
            )
            .unwrap();
        let build = prepare_full(&mut fw, &mut compositor, &mut scene, &inbox)
            .render
            .unwrap();
        let versions = (scene.version, scene.geometry_epoch);
        let out =
            compositor.present_windowed_frame_to(&build, &FrameTarget::primary(320, 200), &surface);
        assert!(fw.record_primary_present(None, &out, versions));
        fw.store_cached_build(build, versions, (320, 200));
        let prepares = compositor.glyphon_prepare_count();
        let (tx, rx) = std::sync::mpsc::channel();
        live.set_pixel_wake(RenderWakeNotifier::new(move || {
            let _ = tx.send(());
        }));
        live.push("producer", &id, 2, jpeg([0, 255, 0]));
        rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert!(live.frame(&id).unwrap().pixels[1] > 240);
        let sample = fw
            .replay_pixels(&mut compositor, &surface, &mut [], &Default::default())
            .unwrap();
        assert!(sample.stage7_gpu_submit_us > 0);
        assert!(live.record_submit(&id, 2).is_none());
        assert_eq!(compositor.glyphon_prepare_count(), prepares);
        assert_eq!((scene.version, scene.geometry_epoch), versions);
        live.disconnect("producer");
        assert!(
            prepare_full(&mut fw, &mut compositor, &mut scene, &inbox)
                .render
                .unwrap()
                .live_display()
                .is_none()
        );
    }

    #[tokio::test]
    async fn primary_ledger_skips_primary_present_when_only_secondary_display_changed() {
        let _gpu = crate::test_support::lock_headless_runtime().await;
        let mut compositor = Compositor::new_headless(320, 200)
            .await
            .expect("headless compositor");
        compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
        let surface = HeadlessSurface::new(&compositor.device, 320, 200);
        let displays = vec![
            DisplayRect {
                name: "DISPLAY1".into(),
                rect: Rect::new(0.0, 0.0, 320.0, 200.0),
                primary: true,
            },
            DisplayRect {
                name: "DISPLAY2".into(),
                rect: Rect::new(320.0, 0.0, 320.0, 200.0),
                primary: false,
            },
        ];
        let zones = HashMap::from([("subtitle".to_string(), "DISPLAY2".to_string())]);
        compositor.set_display_layout(DisplayLayout::new(displays, &zones));

        let (mut fw, inbox) = test_frame_work();
        let mut scene = SceneGraph::new(320.0, 200.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        let primary_target = FrameTarget::primary(320, 200);
        let secondary_target = FrameTarget {
            x: 320.0,
            y: 0.0,
            width: 320,
            height: 200,
            primary: false,
        };

        // Frame 1: startup presents primary once.
        let p1 = prepare_full(&mut fw, &mut compositor, &mut scene, &inbox);
        let b1 = p1.render.expect("startup builds");
        let sig1 = compositor.display_frame_signature(&b1, &primary_target, None);
        let sec_sig1 = compositor.display_frame_signature(&b1, &secondary_target, Some("DISPLAY2"));
        assert!(fw.primary_needs_present(sig1, true));
        let out1 = compositor.present_windowed_frame_to(&b1, &primary_target, &surface);
        assert!(fw.record_primary_present(
            Some(sig1),
            &out1,
            (scene.version, scene.geometry_epoch)
        ));
        fw.store_cached_build(b1, (scene.version, scene.geometry_epoch), (320, 200));
        let acq_after_first = fw.wake.counters().snapshot().surface_acquisitions;
        assert_eq!(acq_after_first, 1);

        // Frame 2: publish exclusively to DISPLAY2 (`subtitle`). Primary signature stays identical.
        scene
            .publish_to_zone(
                "subtitle",
                ZoneContent::StreamText("On secondary".into()),
                "agent-a",
                None,
                None,
                None,
            )
            .unwrap();
        let p2 = prepare_full(&mut fw, &mut compositor, &mut scene, &inbox);
        let b2 = p2.render.expect("secondary change builds");
        let sig2 = compositor.display_frame_signature(&b2, &primary_target, None);
        let sec_sig2 = compositor.display_frame_signature(&b2, &secondary_target, Some("DISPLAY2"));
        assert_eq!(
            sig2, sig1,
            "primary pixels unchanged by secondary-only publish"
        );
        assert_ne!(sec_sig2, sec_sig1, "secondary pixels must change");
        assert!(
            !fw.primary_needs_present(sig2, true),
            "primary present skipped"
        );
        let secondary =
            compositor.present_windowed_display(&b2, &secondary_target, Some("DISPLAY2"), &surface);
        let frame_number = secondary.telemetry.frame_number;
        let sample = turn_telemetry(None, Some(secondary.telemetry)).unwrap();
        assert_eq!(sample.frame_number, frame_number);
        assert!(sample.stage7_gpu_submit_us > 0);
        assert!(turn_telemetry(None, None).is_none());
        fw.record_primary_skipped((scene.version, scene.geometry_epoch));
        assert_eq!(fw.last_rendered(), (scene.version, scene.geometry_epoch));
        assert_eq!(
            fw.wake.counters().snapshot().surface_acquisitions,
            acq_after_first
        );

        // Frame 3: publish to primary (`notification-area`). Primary must present again.
        scene
            .publish_to_zone(
                "notification-area",
                ZoneContent::Notification(NotificationPayload {
                    title: "Primary card".into(),
                    text: "Visible on DISPLAY1".into(),
                    icon: String::new(),
                    urgency: 1,
                    ttl_ms: None,
                    actions: vec![],
                    progress: None,
                }),
                "agent-a",
                None,
                None,
                None,
            )
            .unwrap();
        let p3 = prepare_full(&mut fw, &mut compositor, &mut scene, &inbox);
        let b3 = p3.render.expect("primary change builds");
        let sig3 = compositor.display_frame_signature(&b3, &primary_target, None);
        assert_ne!(sig3, sig1);
        assert!(fw.primary_needs_present(sig3, true));
    }

    #[tokio::test]
    async fn primary_ledger_invalidates_on_reconfigure_and_cached_build_replays_on_retry() {
        let _gpu = crate::test_support::lock_headless_runtime().await;
        let mut compositor = Compositor::new_headless(320, 200)
            .await
            .expect("headless compositor");
        let surface = HeadlessSurface::new(&compositor.device, 320, 200);
        let (mut fw, inbox) = test_frame_work();
        let mut scene = SceneGraph::new(320.0, 200.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        let target = FrameTarget::primary(320, 200);

        let p1 = prepare_full(&mut fw, &mut compositor, &mut scene, &inbox);
        let b1 = p1.render.expect("startup builds");
        let sig1 = compositor.display_frame_signature(&b1, &target, None);
        let out1 = compositor.present_windowed_frame_to(&b1, &target, &surface);
        fw.record_primary_present(Some(sig1), &out1, (scene.version, scene.geometry_epoch));
        fw.store_cached_build(b1, (scene.version, scene.geometry_epoch), (320, 200));

        let versions = (scene.version, scene.geometry_epoch);
        assert!(fw.cache_matches((320, 200), versions));
        assert!(!fw.cache_matches((640, 480), versions));
        assert!(!fw.cache_matches((320, 200), (scene.version + 1, scene.geometry_epoch)));

        // Retry-only turn reuses cached build without rebuilding `WindowedFrameBuild`.
        let retry = fw.prepare(
            &mut compositor,
            &mut scene,
            (320, 200),
            &inbox,
            RenderTriggers::default(),
            |needs| FramePlan {
                full: needs,
                retry_only: true,
                cadence: false,
            },
        );
        assert!(retry.replay_cached);
        assert!(retry.render.is_none());

        // Stale hover attachment and reconfigure each re-arm primary present.
        assert!(!fw.primary_needs_present(sig1, true));
        assert!(fw.primary_needs_present(sig1, false));
        fw.invalidate_primary_ledger();
        assert!(fw.cached_build().is_none());
        assert!(fw.primary_needs_present(sig1, true));
    }
}
