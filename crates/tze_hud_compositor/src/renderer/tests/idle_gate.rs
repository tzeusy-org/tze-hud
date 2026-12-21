use super::*;

/// Fade observation remains pure and diagnostic subscribers do not alter it.
/// The runtime event-loop harness executes the production idle gate with a real
/// offscreen backend; these private animation/trace assertions stay here.
#[tokio::test]
async fn zone_animation_observation_is_pure_with_and_without_diagnostics() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(720, 480).await);
    #[derive(Clone, Default)]
    struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let writer = sink.clone();
    let _trace = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .json()
            .with_max_level(tracing::Level::DEBUG)
            .finish(),
    );
    let mut subtitle_scene = SceneGraph::new(720.0, 480.0);
    subtitle_scene.zone_registry = ZoneRegistry::with_defaults();
    subtitle_scene
        .zone_registry
        .zones
        .get_mut("subtitle")
        .unwrap()
        .rendering_policy
        .transition_in_ms = Some(180);
    subtitle_scene
        .publish_to_zone(
            "subtitle",
            ZoneContent::StreamText("readiness".into()),
            "gate",
            None,
            Some(subtitle_scene.now_wall_us() + 20_000_000),
            None,
        )
        .unwrap();
    let start = std::time::Instant::now();
    compositor.update_zone_animations_at(&subtitle_scene, start);
    let state = &compositor.zone_animation_states["subtitle"];
    let (duration_ms, transition_start) = (state.duration_ms, state.transition_start);
    let records = subtitle_scene.zone_registry.active_publishes.clone();
    let version = subtitle_scene.version;
    let frame = compositor.frame_number;
    let duration = std::time::Duration::from_millis(u64::from(duration_ms));
    assert!(duration_ms > 0);
    for (elapsed, expected) in [
        (duration / 2, true),
        (duration, false),
        (duration * 2, false),
    ] {
        let now = start + elapsed;
        let disabled =
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
                compositor.has_inflight_animation_at(&subtitle_scene, now)
            });
        assert_eq!(disabled, expected);
        assert_eq!(
            compositor.has_inflight_animation_at(&subtitle_scene, now),
            expected
        );
    }
    assert_eq!(subtitle_scene.version, version);
    assert_eq!(subtitle_scene.zone_registry.active_publishes, records);
    assert_eq!(compositor.frame_number, frame);
    assert_eq!(
        compositor.zone_animation_states["subtitle"].transition_start,
        transition_start
    );
    assert!(compositor.take_work_counts().is_none());
    let observations: Vec<serde_json::Value> = String::from_utf8(sink.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|e| e["fields"]["event"] == "zone_fade_observed")
        .collect();
    assert_eq!(observations.len(), 3);
    let completed = &observations[1]["fields"];
    assert_eq!(completed["transition_complete"], true);
    assert_eq!(completed["opacity"], 1.0);
    assert_eq!(completed["active_publications"], 1);
    assert_eq!(completed["scene_version"], version);
    assert_eq!(
        completed["published_at_wall_us"],
        records["subtitle"][0].published_at_wall_us
    );
    // No final build: the completed entry is still retained, yet idle is false.
    assert!(compositor.zone_animation_states.contains_key("subtitle"));

    for condition in ["hidden", "multiple", "fade_out"] {
        sink.0.lock().unwrap().clear();
        let mut observed_scene = subtitle_scene.clone();
        if condition == "hidden" {
            observed_scene.set_owner_hidden(tze_hud_scene::graph::SurfaceClasses::ALL);
        } else if condition == "multiple" {
            let record = observed_scene.zone_registry.active_publishes["subtitle"][0].clone();
            observed_scene
                .zone_registry
                .active_publishes
                .get_mut("subtitle")
                .unwrap()
                .push(record);
        } else {
            compositor.zone_animation_states.insert(
                "subtitle".into(),
                ZoneAnimationState::fade_out_at(duration_ms, start),
            );
        }
        assert!(!compositor.has_inflight_animation_at(&observed_scene, start + duration));
        let event: serde_json::Value = String::from_utf8(sink.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|e| e["fields"]["event"] == "zone_fade_observed")
            .unwrap();
        let fields = &event["fields"];
        if condition == "hidden" {
            assert_eq!(fields["zones_shown"], false);
        } else if condition == "multiple" {
            assert_eq!(fields["active_publications"], 2);
            assert!(fields.get("published_at_wall_us").is_none());
        } else {
            assert_eq!(fields["target_opacity"], 0.0);
            assert_eq!(fields["opacity"], 0.0);
        }
    }
}

fn caret_test_draft() -> LocalComposerState {
    LocalComposerState {
        text: "hi".to_owned(),
        cursor_byte: 2,
        selection_anchor: 2,
        at_capacity: false,
        node_id: tze_hud_scene::types::SceneId::new(),
        placeholder: None,
        preedit: None,
        preedit_range: None,
    }
}

/// An idle focused composer schedules its next wake at the caret toggle
/// boundary, not at the next frame.
#[tokio::test]
async fn caret_blink_wakes_at_toggle_not_every_frame() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = animation_clock(&mut compositor);
    assert_eq!(
        compositor.next_animation_deadline(),
        None,
        "no composer, no deadline"
    );
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());

    let start = compositor.composer_caret_blink_start;
    assert_eq!(
        compositor.next_animation_deadline(),
        Some(start + CARET_BLINK_HALF_PERIOD),
        "first wake is the solid -> hidden toggle"
    );
    // Many frames inside the solid phase: none dirty, deadline unmoved.
    for _ in 0..100 {
        assert!(!compositor.drain_local_composer_and_needs_render());
    }
    assert_eq!(
        compositor.next_animation_deadline(),
        Some(start + CARET_BLINK_HALF_PERIOD)
    );
    // Past the toggle the following boundary is one half-period later.
    clock.advance_us(CARET_BLINK_HALF_PERIOD.as_micros() as u64);
    assert_eq!(
        compositor.next_animation_deadline(),
        Some(compositor.composer_caret_blink_start + CARET_BLINK_HALF_PERIOD * 2)
    );
}

/// With Windows caret blinking off
/// (`runtime.caret_blink_ms = 0`) a focused composer draws a steady caret and
/// schedules no caret wake; a token change applies to a composer that already
/// has focus and keeps its draft.
#[tokio::test]
async fn steady_caret_draws_with_no_caret_wake() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = animation_clock(&mut compositor);
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(compositor.next_animation_deadline().is_some(), "blinking");

    compositor.set_token_map(HashMap::from([(
        tze_hud_config::tokens::CARET_BLINK_MS_KEY.to_owned(),
        "0".to_owned(),
    )]));
    assert!(
        compositor.local_composer.is_some(),
        "focus and draft survive the token change"
    );
    // Whatever phase the blinking caret was in, the steady caret is shown:
    // at most one frame to draw it, then nothing.
    clock.advance_us(CARET_BLINK_HALF_PERIOD.as_micros() as u64);
    compositor.drain_local_composer_and_needs_render();
    assert_eq!(
        compositor.composer_caret_rendered_phase,
        Some(true),
        "drawn"
    );
    for _ in 0..100 {
        assert!(!compositor.drain_local_composer_and_needs_render());
    }
    assert_eq!(compositor.next_animation_deadline(), None, "no caret wake");
}

/// A 250 ms Windows blink time wakes at the 250 ms
/// toggle; typing restarts the caret solid.
#[tokio::test]
async fn windows_blink_time_sets_the_caret_wake() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = animation_clock(&mut compositor);
    compositor.set_token_map(HashMap::from([(
        tze_hud_config::tokens::CARET_BLINK_MS_KEY.to_owned(),
        "250".to_owned(),
    )]));
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());
    let start = compositor.composer_caret_blink_start;
    let half = std::time::Duration::from_millis(250);
    assert_eq!(compositor.next_animation_deadline(), Some(start + half));
    assert_eq!(compositor.composer_caret_rendered_phase, Some(true));
    clock.advance_us(249_999);
    assert!(!compositor.drain_local_composer_and_needs_render());
    clock.advance_us(1);
    assert!(compositor.drain_local_composer_and_needs_render(), "toggle");
    assert_eq!(compositor.composer_caret_rendered_phase, Some(false));
    // A keystroke resets the phase: solid again.
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.composer_caret_rendered_phase, Some(true));
}

/// After the OS caret timeout (`runtime.caret_timeout_ms`, default 5 s), a
/// focused quiet portal settles to a steady solid caret and schedules zero
/// further wakes or presents until new input resets the blink timer.
#[tokio::test]
async fn caret_stops_blinking_and_waking_after_os_timeout() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = animation_clock(&mut compositor);
    // 530 ms half-period, 5000 ms timeout: phase 9 [4770, 5300) is hidden when
    // timeout hits at 5000 ms, so the loop wakes once at 5000 ms to restore
    // solid-visible and never wakes again.
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());
    let start = compositor.composer_caret_blink_start;
    let timeout = std::time::Duration::from_millis(5_000);

    // Advance into the final hidden phase before timeout (4800 ms).
    clock.advance_us(4_800_000);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.composer_caret_rendered_phase, Some(false));
    assert_eq!(
        compositor.next_animation_deadline(),
        Some(start + timeout),
        "hidden phase must schedule one final wake at exact timeout to restore solid caret"
    );

    // At timeout (5000 ms): caret turns solid-visible once, then deadline is None forever.
    clock.advance_us(200_000);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.composer_caret_rendered_phase, Some(true));
    assert_eq!(
        compositor.next_animation_deadline(),
        None,
        "after timeout, focused portal must schedule zero caret wakes"
    );

    // Over 60 more seconds of silence: zero toggles, zero wakes.
    for _ in 0..120 {
        clock.advance_us(500_000);
        assert!(!compositor.drain_local_composer_and_needs_render());
        assert_eq!(compositor.next_animation_deadline(), None);
    }

    // Typing resets the blink timer and resumes blinking for a fresh timeout window.
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.composer_caret_rendered_phase, Some(true));
    assert_eq!(
        compositor.next_animation_deadline(),
        Some(compositor.composer_caret_blink_start + CARET_BLINK_HALF_PERIOD)
    );

    // When timeout lands during a visible phase (e.g. 500 ms half, 1200 ms timeout),
    // entering the final visible phase [1000, 1200) schedules None immediately.
    compositor.set_token_map(HashMap::from([
        (
            tze_hud_config::tokens::CARET_BLINK_MS_KEY.to_owned(),
            "500".to_owned(),
        ),
        (
            tze_hud_config::tokens::CARET_TIMEOUT_MS_KEY.to_owned(),
            "1200".to_owned(),
        ),
    ]));
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(compositor.drain_local_composer_and_needs_render());
    clock.advance_us(500_000);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.composer_caret_rendered_phase, Some(false));
    clock.advance_us(500_000);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.composer_caret_rendered_phase, Some(true));
    assert_eq!(
        compositor.next_animation_deadline(),
        None,
        "already visible in final phase before timeout needs no wake at timeout"
    );

    // Explicit `runtime.caret_timeout_ms = 0` keeps blinking indefinitely.
    compositor.set_token_map(HashMap::from([(
        tze_hud_config::tokens::CARET_TIMEOUT_MS_KEY.to_owned(),
        "0".to_owned(),
    )]));
    clock.advance_us(60_000_000);
    assert!(compositor.next_animation_deadline().is_some());
}

fn countdown_notification_scene() -> SceneGraph {
    countdown_notification_scene_on(SceneGraph::new(1280.0, 720.0))
}

/// The countdown scene on a caller-supplied graph (e.g. one with a `TestClock`).
fn countdown_notification_scene_on(mut scene: SceneGraph) -> SceneGraph {
    scene.register_zone(ZoneDefinition {
        id: SceneId::new(),
        name: "notification-area".to_owned(),
        description: "countdown".to_owned(),
        geometry_policy: GeometryPolicy::Relative {
            x_pct: 0.0,
            y_pct: 0.0,
            width_pct: 1.0,
            height_pct: 1.0,
        },
        accepted_media_types: vec![ZoneMediaType::ShortTextWithIcon],
        rendering_policy: RenderingPolicy::default(),
        contention_policy: ContentionPolicy::Stack { max_depth: 5 },
        max_publishers: 8,
        auto_clear_ms: Some(8_000),
        ephemeral: false,
        layer_attachment: LayerAttachment::Chrome,
    });
    scene
        .publish_to_zone(
            "notification-area",
            ZoneContent::Notification(NotificationPayload {
                progress: None,
                text: "hello".to_owned(),
                icon: String::new(),
                urgency: 1,
                ttl_ms: None,
                title: String::new(),
                actions: Vec::new(),
                blocks: Vec::new(),
            }),
            "agent-a",
            None,
            None,
            None,
        )
        .unwrap();
    scene
}

/// A visible notification counting down to its fade is not in flight: the
/// gate stays idle until the fade starts, and the loop wakes exactly then.
#[tokio::test]
async fn notification_countdown_is_not_inflight_animation() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let scene = countdown_notification_scene();
    compositor.update_publication_animations(&scene);

    assert!(
        !compositor.has_inflight_animation(&scene),
        "a notification still counting down must not hold the loop at 60 fps"
    );
    let state = compositor.pub_animation_states["notification-area"]
        .values()
        .next()
        .unwrap();
    assert_eq!(
        compositor.next_animation_deadline(),
        Some(state.first_seen + std::time::Duration::from_millis(state.ttl_ms.unwrap())),
        "the wake is the fade start"
    );

    // Past the TTL the next tick starts the fade, which is in flight.
    for zone in compositor.pub_animation_states.values_mut() {
        for s in zone.values_mut() {
            s.first_seen = std::time::Instant::now() - std::time::Duration::from_secs(9);
        }
    }
    compositor.update_publication_animations(&scene);
    assert!(compositor.has_inflight_animation(&scene));
    assert_eq!(
        compositor.next_animation_deadline(),
        None,
        "once fading, frames (not a deadline) drive the animation"
    );
}

/// Count of frames the idle gate would present across a notification
/// lifetime, driven by the deadline the runtime would sleep on: one render
/// when the notification appears, then only the fade (no 60 fps countdown).
#[tokio::test]
async fn idle_with_notification_renders_only_at_fade() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    compositor.set_token_map(HashMap::from([
        ("motion.exit.ms".into(), "240".into()),
        ("motion.exit.easing".into(), "accelerate".into()),
    ]));
    let clock = std::sync::Arc::new(tze_hud_scene::clock::TestClock::new(1_000));
    let mut scene =
        countdown_notification_scene_on(SceneGraph::new_with_clock(1280.0, 720.0, clock));
    if let ZoneContent::Notification(payload) = &mut scene
        .zone_registry
        .active_publishes
        .get_mut("notification-area")
        .unwrap()[0]
        .content
    {
        payload.actions = ["A", "B", "C", "D"]
            .into_iter()
            .map(|label| NotificationAction {
                copy: None,
                reply: None,
                label: label.into(),
                callback_id: Some(label.into()),
                url: None,
                role: None,
            })
            .collect();
    }
    compositor.populate_zone_hit_regions(&mut scene, 1280.0, 720.0);
    let shapes = compositor.notification_layouts.borrow().shapes;
    for _ in 0..8 {
        compositor.populate_zone_hit_regions(&mut scene, 1280.0, 720.0);
    }
    assert_eq!(
        compositor.notification_layouts.borrow().shapes,
        shapes,
        "waiting never reshapes labels"
    );
    compositor.update_publication_animations(&scene);
    let (origin, ttl) = {
        let s = compositor.pub_animation_states["notification-area"]
            .values()
            .next()
            .unwrap();
        (
            s.first_seen,
            std::time::Duration::from_millis(s.ttl_ms.unwrap()),
        )
    };
    assert_eq!(ttl, std::time::Duration::from_millis(7_760));

    // Virtual clock: step to each wake the loop would take. Rewinding
    // `first_seen` by the virtual elapsed time stands in for waiting.
    let mut renders_before_fade = 0;
    let mut wakes = 0;
    while let Some(deadline) = compositor.next_animation_deadline() {
        wakes += 1;
        let virtual_now = deadline - origin;
        assert_eq!(virtual_now, ttl, "the only wake before the fade is the TTL");
        for zone in compositor.pub_animation_states.values_mut() {
            for s in zone.values_mut() {
                s.first_seen = origin - virtual_now;
            }
        }
        compositor.update_publication_animations(&scene);
        if compositor.has_inflight_animation(&scene) {
            break;
        }
        renders_before_fade += 1;
        assert!(wakes < 3, "must not keep waking without a fade");
    }
    assert_eq!(wakes, 1, "one wake for the whole countdown");
    assert_eq!(
        renders_before_fade, 0,
        "no frames rendered during countdown"
    );
    assert!(compositor.has_inflight_animation(&scene), "fade renders");
    for zone in compositor.pub_animation_states.values_mut() {
        for state in zone.values_mut() {
            assert_eq!(state.fade_duration_ms, 240);
            assert_eq!(state.easing, super::easing::Easing::EaseInQuad);
            state.fade_start =
                Some(std::time::Instant::now() - std::time::Duration::from_millis(120));
            assert!((state.current_opacity() - 0.75).abs() < 0.03);
            state.fade_start =
                Some(std::time::Instant::now() - std::time::Duration::from_millis(241));
        }
    }
    compositor.prune_faded_publications(&mut scene);
    compositor.update_publication_animations(&scene);
    assert!(!compositor.has_inflight_animation(&scene));
    assert_eq!(
        compositor.next_animation_deadline(),
        None,
        "landed fade leaves no deadline"
    );
    // The same finite scheduler owns accepted chosen exits; only its existing
    // transition work renders and completion drops all ephemeral feedback.
    let mut scene = countdown_notification_scene_on(SceneGraph::new(1280.0, 720.0));
    if let ZoneContent::Notification(payload) = &mut scene
        .zone_registry
        .active_publishes
        .get_mut("notification-area")
        .unwrap()[0]
        .content
    {
        payload.actions = ["A", "B", "C", "D"]
            .into_iter()
            .map(|label| NotificationAction {
                copy: None,
                reply: None,
                label: label.into(),
                callback_id: Some(label.into()),
                url: None,
                role: None,
            })
            .collect();
    }
    compositor.populate_zone_hit_regions(&mut scene, 1280.0, 720.0);
    let link = scene
        .overlay
        .zone_hit_regions
        .iter()
        .find(|r| matches!(r.kind, ZoneInteractionKind::Action { index: 0 }))
        .unwrap()
        .clone();
    if let ZoneContent::Notification(n) = &mut scene
        .zone_registry
        .active_publishes
        .get_mut("notification-area")
        .unwrap()[0]
        .content
    {
        n.actions[0].callback_id = None;
        n.actions[0].url = Some("https://example.com/idle".into());
    }
    let timed = scene.next_timed_content_wall_us();
    let version = scene.version;
    assert!(matches!(
        scene.activate_notification(&link, 240),
        Some(tze_hud_scene::graph::NotificationActivation::OpenUrl { .. })
    ));
    assert!(scene.pending_actions.is_empty());
    assert!(scene.overlay.notification_choices.is_empty());
    assert_eq!(scene.version, version);
    assert_eq!(scene.next_timed_content_wall_us(), timed);
    assert!(!compositor.has_inflight_animation(&scene));
    let action = scene
        .overlay
        .zone_hit_regions
        .iter()
        .find(|region| matches!(&region.kind, ZoneInteractionKind::Action { index: 2 }))
        .unwrap()
        .clone();
    let wake = scene.activate_notification(&action, 240).unwrap();
    let tze_hud_scene::graph::NotificationActivation::Callback(wake) = wake else {
        panic!("callback outcome")
    };
    wake.notify();
    compositor.update_publication_animations(&scene);
    assert!(scene.overlay.zone_hit_regions.is_empty());
    assert!(scene.overlay.chrome_states[&action.interaction_id].pressed);
    assert_eq!(
        scene
            .take_pending_actions(&action.publisher_namespace)
            .len(),
        1
    );
    let commands = compositor
        .collect_all_rounded_rect_cmds(&scene, 1280.0, 720.0)
        .chrome;
    // The card's pressed state layer over the (transparent) third action.
    let zone_policy = &scene.zone_registry.zones["notification-area"].rendering_policy;
    let pressed = crate::renderer::notification_style::NotificationStyle::resolve(
        compositor.zone_tokens("notification-area"),
        zone_policy,
    )
    .control_fill(
        tze_hud_scene::types::ChromeLocalState {
            pressed: true,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let control = commands
        .iter()
        .find(|cmd| {
            cmd.x == action.bounds.x
                && cmd.y == action.bounds.y
                && cmd.width == action.bounds.width
                && cmd.height == action.bounds.height
        })
        .unwrap();
    let expected = compositor.gpu_color(pressed);
    assert!(
        control
            .color
            .iter()
            .zip(expected)
            .all(|(actual, expected)| (*actual - expected).abs() < 0.01)
    );
    for state in compositor
        .pub_animation_states
        .values_mut()
        .flat_map(|zone| zone.values_mut())
    {
        state.fade_start = Some(std::time::Instant::now() - std::time::Duration::from_millis(120));
        assert!((state.current_opacity() - 0.75).abs() < 0.03);
    }
    assert!(
        scene.overlay.chrome_states[&action.interaction_id].pressed,
        "chosen fill remains through exit"
    );
    for state in compositor
        .pub_animation_states
        .values_mut()
        .flat_map(|zone| zone.values_mut())
    {
        assert_eq!(state.fade_duration_ms, 240);
        state.fade_start = Some(std::time::Instant::now() - std::time::Duration::from_millis(241));
    }
    compositor.prune_faded_publications(&mut scene);
    compositor.update_publication_animations(&scene);
    assert!(scene.overlay.notification_choices.is_empty());
    assert!(scene.overlay.chrome_states.is_empty());
    assert!(
        scene
            .take_pending_actions(&action.publisher_namespace)
            .is_empty()
    );
    assert!(!compositor.has_inflight_animation(&scene));
    assert_eq!(compositor.next_animation_deadline(), None);
}

/// Idle render gate — composer carve-out.
///
/// The local draft echo and the caret blink are driven off out-of-band state
/// that never bumps `scene.version`. Before the idle gate the compositor thread
/// ran `render_frame` unconditionally, so both worked; with the gate they would
/// freeze unless `drain_local_composer_and_needs_render` (called before the
/// gate) (a) applies a pending keystroke and (b) keeps a focused composer dirty.
///
/// This pins the gate's composer input across the full lifecycle:
///   1. no composer                       → needs_render = false  (idle skips)
///   2. pending echo (slot Some(Some))    → needs_render = true   (renders)
///   3. focused, no new keystroke         → needs_render only at caret toggles
///   4. deactivation (slot Some(None))    → needs_render = true   (clears overlay)
///   5. gone                              → needs_render = false  (idle skips)
#[tokio::test]
async fn idle_render_gate_renders_for_composer_echo_and_caret_blink() {
    use tze_hud_scene::types::SceneId;

    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = animation_clock(&mut compositor);

    // ── 1. No composer focused, nothing pending → gate must skip. ──
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "with no composer focused and no pending echo the gate MUST be able to skip"
    );

    // ── 2. A keystroke writes the slot → pending echo MUST render. ──
    *compositor.local_composer_state.lock().unwrap() = Some(Some(caret_test_draft()));
    assert!(
        compositor.drain_local_composer_and_needs_render(),
        "a pending local-composer echo MUST mark the frame dirty so it renders promptly"
    );
    assert!(
        compositor.local_composer.is_some(),
        "draining before the gate must have applied the pending draft"
    );

    // ── 3. Focused, no keystroke: the gate wakes only at caret toggles. ──
    assert!(
        compositor.local_composer_state.lock().unwrap().is_none(),
        "slot must have been drained to None by the previous call"
    );
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "between blink toggles an idle focused composer MUST NOT render"
    );
    // Advance one half-period: the phase flips solid -> hidden exactly once.
    clock.advance_us(CARET_BLINK_HALF_PERIOD.as_micros() as u64);
    assert!(
        compositor.drain_local_composer_and_needs_render(),
        "a caret phase toggle MUST render one frame"
    );
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "the toggled phase is rendered once, then idle again"
    );

    // Explicit card focus suspends the saved editor's caret/ring without
    // throwing away its draft or adding a wake source.
    let mut scene = countdown_notification_scene_on(SceneGraph::new(320.0, 200.0));
    compositor.populate_zone_hit_regions(&mut scene, 320.0, 200.0);
    let dismiss = scene
        .overlay
        .zone_hit_regions
        .iter()
        .find(|region| matches!(region.kind, ZoneInteractionKind::Dismiss))
        .unwrap()
        .interaction_id
        .clone();
    scene.focus_notification(Some(dismiss));
    compositor.build_frame_vertices(
        &scene,
        320.0,
        200.0,
        &mut tze_hud_telemetry::FrameTelemetry::new(0),
    );
    assert_eq!(
        compositor.next_animation_deadline(),
        None,
        "card focus adds no caret deadline"
    );
    let _ = compositor.drain_local_composer_and_needs_render();
    assert!(!compositor.drain_local_composer_and_needs_render());
    assert_eq!(compositor.local_composer.as_ref().unwrap().text, "hi");
    let mut caret = Vec::new();
    compositor.append_composer_caret_vertices(&scene, &mut caret, 320.0, 200.0);
    assert!(caret.is_empty());
    scene.focus_notification(None);
    compositor.build_frame_vertices(
        &scene,
        320.0,
        200.0,
        &mut tze_hud_telemetry::FrameTelemetry::new(1),
    );
    assert!(
        compositor.next_animation_deadline().is_some(),
        "saved editor caret resumes"
    );
    let _ = compositor.drain_local_composer_and_needs_render();

    // ── 4. Deactivation: slot delivers Some(None) → render once to clear. ──
    {
        let mut guard = compositor.local_composer_state.lock().unwrap();
        *guard = Some(None);
    }
    assert!(
        compositor.drain_local_composer_and_needs_render(),
        "the deactivation transition MUST render one frame to clear the composer overlay"
    );
    assert!(
        compositor.local_composer.is_none(),
        "deactivation must have cleared the drained composer state"
    );

    // ── 5. Composer gone → gate must skip again (no 60Hz idle burn). ──
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "once the composer is gone the gate MUST be able to skip the static idle frame"
    );

    // ── 6. Real out-of-band focus/grip handles dirty transition frames. ──
    // These are the same shared slots written by the windowed runtime. They do
    // not bump scene.version, so the idle gate itself must observe each change.
    let tab_id = SceneId::new();
    let tile_id = SceneId::new();
    let focused = FocusRingOwner {
        tab_id,
        tile_id,
        node_id: None,
    };
    *compositor.focus_ring_owner_state.lock().unwrap() = Some(focused);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "an unchanged focus-ring owner must not keep the idle gate dirty"
    );
    *compositor.focus_ring_owner_state.lock().unwrap() = None;
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(!compositor.drain_local_composer_and_needs_render());

    *compositor.resize_grip_hover_state.lock().unwrap() = Some(tile_id);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "an unchanged resize-grip target must not keep the idle gate dirty"
    );
    *compositor.resize_grip_hover_state.lock().unwrap() = None;
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(!compositor.drain_local_composer_and_needs_render());

    // The viewer close-button hover target dirties the gate once per change and
    // not while it stays put (no per-frame redraw while idle).
    *compositor.tile_close_hover_state.lock().unwrap() = Some(tile_id);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "an unchanged close-hover target must not keep the idle gate dirty"
    );
    *compositor.tile_close_hover_state.lock().unwrap() = None;
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(!compositor.drain_local_composer_and_needs_render());

    *compositor.drag_handle_hover_state.lock().unwrap() = Some(tile_id);
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(
        !compositor.drain_local_composer_and_needs_render(),
        "same element remains idle"
    );
    *compositor.drag_handle_hover_state.lock().unwrap() = None;
    assert!(compositor.drain_local_composer_and_needs_render());
    assert!(!compositor.drain_local_composer_and_needs_render());
}

#[test]
fn static_focus_and_resize_grip_transitions_each_dirty_exactly_once() {
    let tab_id = SceneId::new();
    let tile_id = SceneId::new();
    let focused = Some(FocusRingOwner {
        tab_id,
        tile_id,
        node_id: None,
    });

    assert!(focus_or_grip_changed(None, focused, None, None));
    assert!(!focus_or_grip_changed(focused, focused, None, None));
    assert!(focus_or_grip_changed(focused, None, None, None));
    assert!(!focus_or_grip_changed(None, None, None, None));

    assert!(focus_or_grip_changed(None, None, None, Some(tile_id)));
    assert!(!focus_or_grip_changed(
        None,
        None,
        Some(tile_id),
        Some(tile_id),
    ));
}

/// `hud_hold` on a visible notification moves exactly its one fade deadline
/// (counted from the hold, not the original publish), and `ttl_ms:0` removes
/// it: no deadline, no in-flight animation, and the scene sweep keeps it past
/// the zone's `auto_clear_ms`. `hud_clear` still removes it. All on the
/// injected scene clock; the only wake is the fade start.
#[tokio::test]
async fn hold_moves_the_fade_deadline_and_ttl_zero_never_fades() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let mut now = Instant::now();
    use tze_hud_scene::clock::TestClock;

    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    compositor.set_token_map(HashMap::from([
        ("motion.exit.ms".into(), "240".into()),
        ("motion.exit.easing".into(), "accelerate".into()),
    ]));
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene =
        countdown_notification_scene_on(SceneGraph::new_with_clock(1280.0, 720.0, clock.clone()));
    let delay = |c: &Compositor| {
        let states: Vec<_> = c.pub_animation_states["notification-area"]
            .values()
            .collect();
        assert_eq!(states.len(), 1);
        states[0].ttl_ms
    };
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(
        delay(&compositor),
        Some(7_760),
        "urgency default, 8 s - fade"
    );

    // 5 s in, hold 20 s: the captured 240ms fade is due 19.76 s from now.
    clock.advance(5_000);
    now += Duration::from_millis(5_000);
    let first_deadline = compositor.next_animation_deadline_at(now).unwrap();
    assert!(scene.hold_zone_publications("notification-area", "agent-a", Some(20_000_000)));
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(delay(&compositor), Some(19_760));
    let moved = compositor.next_animation_deadline_at(now).unwrap();
    assert!(
        moved > first_deadline + Duration::from_secs(10),
        "deadline moved out"
    );
    assert!(
        !compositor.has_inflight_animation_at(&scene, now),
        "still just counting down"
    );
    compositor.set_token_map(HashMap::from([("motion.exit.ms".into(), "500".into())]));
    for state in compositor.pub_animation_states["notification-area"].values() {
        assert_eq!(
            state.fade_duration_ms, 240,
            "existing publication retains its profile"
        );
    }

    // The same explicit phase time and scene clock reach the moved deadline.
    // Counting down remains idle, then the captured accelerated fade advances.
    clock.advance(19_759);
    now += Duration::from_millis(19_759);
    compositor.update_publication_animations_at(&scene, now);
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    assert_eq!(
        compositor.next_animation_deadline_at(now),
        Some(now + Duration::from_millis(1))
    );
    clock.advance(1);
    now += Duration::from_millis(1);
    compositor.update_publication_animations_at(&scene, now);
    assert!(compositor.has_inflight_animation_at(&scene, now));
    clock.advance(120);
    now += Duration::from_millis(120);
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(
        compositor.pub_opacity_at(
            "notification-area",
            &scene.zone_registry.active_publishes["notification-area"][0],
            now,
        ),
        0.75,
        "halfway through the originally captured 240ms accelerated exit"
    );

    // ttl_ms:0 holds: no deadline, no animation, past auto_clear_ms and the sweep.
    assert!(scene.hold_zone_publications("notification-area", "agent-a", None));
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(delay(&compositor), None);
    assert_eq!(
        compositor.next_animation_deadline_at(now),
        None,
        "held schedules no wake"
    );
    clock.advance(60_000);
    now += Duration::from_millis(60_000);
    assert_eq!(
        scene.drain_expired_zone_publications(),
        0,
        "scene sweep keeps it"
    );
    compositor.update_publication_animations_at(&scene, now);
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    assert_eq!(
        compositor.pub_opacity(
            "notification-area",
            &scene.zone_registry.active_publishes["notification-area"][0]
        ),
        1.0
    );

    // hud_clear removes it.
    let content = scene.zone_registry.active_publishes["notification-area"][0]
        .content
        .clone();
    scene
        .clear_zone_for_publisher("notification-area", "agent-a")
        .unwrap();
    compositor.update_publication_animations_at(&scene, now);
    assert!(
        compositor
            .pub_animation_states
            .values()
            .all(|zone| zone.is_empty())
    );
    assert_eq!(compositor.next_animation_deadline_at(now), None);
    // Explicit zero schedules only authoritative expiry, with no fading frames.
    scene
        .zone_registry
        .zones
        .get_mut("notification-area")
        .unwrap()
        .rendering_policy
        .transition_out_ms = Some(0);
    scene
        .publish_to_zone(
            "notification-area",
            content.clone(),
            "agent-a",
            None,
            None,
            None,
        )
        .unwrap();
    let expiry = scene.now_wall_us() + 50_000;
    assert!(scene.hold_zone_publications("notification-area", "agent-a", Some(50_000)));
    assert_eq!(
        scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
        Some(expiry)
    );
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(delay(&compositor), Some(50));
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    assert!(compositor.next_animation_deadline_at(now).is_some());
    clock.advance(50);
    now += Duration::from_millis(50);
    assert_eq!(scene.drain_expired_zone_publications(), 1);
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(compositor.next_animation_deadline_at(now), None);
    // A shorter TTL clips a nonzero fade at the same scene expiry boundary.
    scene
        .zone_registry
        .zones
        .get_mut("notification-area")
        .unwrap()
        .rendering_policy
        .transition_out_ms = Some(240);
    scene
        .publish_to_zone(
            "notification-area",
            content.clone(),
            "agent-a",
            None,
            None,
            None,
        )
        .unwrap();
    let expiry = scene.now_wall_us() + 50_000;
    assert!(scene.hold_zone_publications("notification-area", "agent-a", Some(50_000)));
    assert_eq!(
        scene.zone_registry.active_publishes["notification-area"][0].expires_at_wall_us,
        Some(expiry)
    );
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(delay(&compositor), Some(0));
    assert!(compositor.has_inflight_animation_at(&scene, now));
    clock.advance(50);
    now += Duration::from_millis(50);
    assert_eq!(scene.drain_expired_zone_publications(), 1);
    compositor.update_publication_animations_at(&scene, now);
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    assert_eq!(compositor.next_animation_deadline_at(now), None);

    // A full positive fade reaches completion without another agent publication
    // being pruned. The scene sweep still owns expiry, including clipped fades.
    scene
        .publish_to_zone(
            "notification-area",
            content.clone(),
            "agent-a",
            None,
            None,
            None,
        )
        .unwrap();
    assert!(scene.hold_zone_publications("notification-area", "agent-a", Some(3_000_000)));
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(delay(&compositor), Some(2_760));
    clock.advance(2_759);
    now += Duration::from_millis(2_759);
    compositor.update_publication_animations_at(&scene, now);
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    clock.advance(1);
    now += Duration::from_millis(1);
    compositor.update_publication_animations_at(&scene, now);
    assert!(compositor.has_inflight_animation_at(&scene, now));
    clock.advance(120);
    now += Duration::from_millis(120);
    compositor.update_publication_animations_at(&scene, now);
    let opacity = compositor.pub_opacity_at(
        "notification-area",
        &scene.zone_registry.active_publishes["notification-area"][0],
        now,
    );
    assert!(opacity > 0.0 && opacity < 1.0);
    scene
        .publish_to_zone("notification-area", content, "agent-b", None, None, None)
        .unwrap();
    compositor.update_publication_animations_at(&scene, now);
    clock.advance(120);
    now += Duration::from_millis(120);
    compositor.prune_faded_publications_at(&mut scene, now);
    let survivors = &scene.zone_registry.active_publishes["notification-area"];
    assert_eq!(survivors.len(), 1);
    assert_eq!(survivors[0].publisher_namespace, "agent-b");
    assert_eq!(scene.drain_expired_zone_publications(), 0);
    compositor.update_publication_animations_at(&scene, now);
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    scene
        .clear_zone_for_publisher("notification-area", "agent-b")
        .unwrap();
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(compositor.next_animation_deadline_at(now), None);
}

/// Owner hiding (CP-6): an animation on hidden content (a portal's scroll
/// catch-up, a zone's fade-in) keeps its state but schedules no frames;
/// showing the content again resumes it.
#[tokio::test]
async fn hidden_content_animations_schedule_no_frames() {
    use tze_hud_scene::graph::SurfaceClasses;

    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(720, 480).await);
    compositor.scroll_smoothing_enabled = true;
    let mut scene = SceneGraph::new(720.0, 480.0);
    let tab_id = scene.create_tab("gate", 0).unwrap();
    let lease_id = scene.grant_lease("gate", 120_000);
    let tile_id = scene
        .create_tile(
            tab_id,
            "gate",
            lease_id,
            Rect::new(0.0, 0.0, 400.0, 300.0),
            1,
        )
        .unwrap();
    scene
        .register_tile_scroll_config(
            tile_id,
            tze_hud_scene::types::TileScrollConfig {
                scrollable_x: false,
                scrollable_y: true,
                content_width: None,
                content_height: Some(2000.0),
            },
        )
        .unwrap();
    compositor.update_scroll_smoothing(&scene);
    scene
        .set_tile_scroll_offset_local(tile_id, 0.0, 1500.0)
        .unwrap();
    compositor.update_scroll_smoothing(&scene);
    assert!(
        compositor.has_inflight_animation(&scene),
        "portal catching up"
    );

    let portals = SurfaceClasses {
        portals: true,
        ..SurfaceClasses::NONE
    };
    scene.set_owner_hidden(portals);
    assert!(
        !compositor.has_inflight_animation(&scene),
        "a hidden portal's catch-up schedules no frames"
    );
    scene.set_owner_hidden(SurfaceClasses::NONE);
    assert!(
        compositor.has_inflight_animation(&scene),
        "shown: it resumes"
    );
    compositor.scroll_smoothers.clear();

    // A zone fading in on its first publish.
    scene.register_zone(ZoneDefinition {
        id: SceneId::new(),
        name: "status".to_owned(),
        description: "zone".to_owned(),
        geometry_policy: GeometryPolicy::Relative {
            x_pct: 0.0,
            y_pct: 0.0,
            width_pct: 0.25,
            height_pct: 0.25,
        },
        accepted_media_types: vec![ZoneMediaType::StreamText],
        rendering_policy: RenderingPolicy {
            transition_in_ms: Some(500),
            ..Default::default()
        },
        contention_policy: ContentionPolicy::Replace,
        max_publishers: 1,
        auto_clear_ms: None,
        ephemeral: false,
        layer_attachment: LayerAttachment::Content,
    });
    scene
        .publish_to_zone(
            "status",
            ZoneContent::StreamText("hello".into()),
            "gate",
            None,
            None,
            None,
        )
        .unwrap();
    let now = std::time::Instant::now();
    compositor.update_zone_animations_at(&scene, now);
    assert!(
        compositor.has_inflight_animation_at(&scene, now),
        "zone fading in"
    );
    scene.set_owner_hidden(SurfaceClasses {
        zones: true,
        ..SurfaceClasses::NONE
    });
    assert!(
        !compositor.has_inflight_animation_at(&scene, now),
        "a hidden zone's fade schedules no frames"
    );
}

/// Owner hiding (CP-6): a notification counting down to its fade in a hidden
/// zone sets no wake deadline once a frame has been built with zones hidden;
/// the deadline returns with the first frame built after they are shown.
#[tokio::test]
async fn hidden_notification_sets_no_fade_deadline() {
    use std::sync::Arc;
    use tze_hud_scene::clock::TestClock;
    use tze_hud_scene::graph::SurfaceClasses;

    let now = std::time::Instant::now();
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene =
        countdown_notification_scene_on(SceneGraph::new_with_clock(1280.0, 720.0, clock));
    let build = |c: &mut Compositor, scene: &mut SceneGraph| {
        c.prime_markdown_cache(scene);
        c.prime_truncation_cache(scene);
        c.build_windowed_frame(scene, 320, 200);
    };
    build(&mut compositor, &mut scene);
    compositor.update_publication_animations_at(&scene, now);
    assert!(compositor.next_animation_deadline_at(now).is_some());

    scene.set_owner_hidden(SurfaceClasses {
        zones: true,
        ..SurfaceClasses::NONE
    });
    build(&mut compositor, &mut scene);
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(
        compositor.next_animation_deadline_at(now),
        None,
        "a hidden notification's fade wakes nothing"
    );

    scene.set_owner_hidden(SurfaceClasses::NONE);
    build(&mut compositor, &mut scene);
    assert!(compositor.next_animation_deadline_at(now).is_some());
}

/// A destructive card waiting for an answer costs what any card does: its
/// only wake is the fade start. Frames run only while a hold sweeps or an
/// early release drains, and stop the moment either lands.
#[tokio::test]
async fn idle_destructive_card_renders_only_during_hold_or_drain() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    let clock = std::sync::Arc::new(tze_hud_scene::clock::TestClock::new(1_000));
    let mut scene =
        countdown_notification_scene_on(SceneGraph::new_with_clock(1280.0, 720.0, clock.clone()));
    if let ZoneContent::Notification(payload) = &mut scene
        .zone_registry
        .active_publishes
        .get_mut("notification-area")
        .unwrap()[0]
        .content
    {
        payload.actions = vec![NotificationAction {
            copy: None,
            reply: None,
            label: "Delete".into(),
            callback_id: Some("delete".into()),
            url: None,
            role: Some(tze_hud_scene::types::ActionRole::Destructive),
        }];
    }
    compositor.populate_zone_hit_regions(&mut scene, 1280.0, 720.0);
    compositor.update_publication_animations(&scene);
    let fade_start = {
        let s = compositor.pub_animation_states["notification-area"]
            .values()
            .next()
            .unwrap();
        s.first_seen + std::time::Duration::from_millis(s.ttl_ms.unwrap())
    };
    let idle = |compositor: &Compositor, scene: &SceneGraph| {
        !compositor.has_inflight_animation(scene)
            && compositor.next_animation_deadline() == Some(fade_start)
    };
    assert!(
        idle(&compositor, &scene),
        "waiting adds no frames or timers"
    );
    clock.advance(5_000);
    assert!(idle(&compositor, &scene));

    let region = scene
        .overlay
        .zone_hit_regions
        .iter()
        .find(|r| matches!(r.kind, ZoneInteractionKind::Action { index: 0 }))
        .unwrap()
        .clone();
    let epoch = scene.geometry_epoch;
    scene.begin_notification_hold(region.clone(), None);
    assert_ne!(scene.geometry_epoch, epoch, "the press renders");
    for _ in 0..5 {
        assert!(
            compositor.has_inflight_animation(&scene),
            "the sweep frames"
        );
        clock.advance(100);
    }
    clock.advance(100);
    assert!(
        idle(&compositor, &scene),
        "a full sweep waits for completion"
    );
    assert!(scene.take_completed_notification_hold(600).is_some());
    assert!(idle(&compositor, &scene));

    scene.begin_notification_hold(region, None);
    clock.advance(300);
    assert!(scene.cancel_notification_hold(600, 100));
    assert!(
        compositor.has_inflight_animation(&scene),
        "the drain frames"
    );
    clock.advance(100);
    assert!(idle(&compositor, &scene), "a landed drain idles");
}

/// A card held past its answer-window deadline by a press in progress is
/// drawn fully shown: a press that begins mid-fade restores full opacity,
/// and the hold schedules no fade wake. When the press ends the card leaves.
#[tokio::test]
async fn a_press_held_card_does_not_fade() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tze_hud_scene::clock::TestClock;
    use tze_hud_scene::types::{Rect, ZoneHitRegion, ZoneInteractionKind};

    let mut now = Instant::now();
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    compositor.set_token_map(HashMap::from([("motion.exit.ms".into(), "240".into())]));
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene =
        countdown_notification_scene_on(SceneGraph::new_with_clock(1280.0, 720.0, clock.clone()));
    let region = {
        let deadline = scene.now_wall_us() + 1_000_000;
        let record = &mut scene
            .zone_registry
            .active_publishes
            .get_mut("notification-area")
            .unwrap()[0];
        // The owner's answer window, as admission marks it.
        record.expires_at_wall_us = Some(deadline);
        record.answer_window = true;
        ZoneHitRegion {
            publication_id: record.publication_id,
            zone_name: record.zone_name.clone(),
            published_at_wall_us: record.published_at_wall_us,
            publisher_namespace: record.publisher_namespace.clone(),
            bounds: Rect::new(0.0, 0.0, 10.0, 10.0),
            kind: ZoneInteractionKind::Dismiss,
            interaction_id: "zone:notification-area:dismiss".into(),
            tab_order: 0,
        }
    };
    let opacity = |c: &Compositor, scene: &SceneGraph, now| {
        c.pub_opacity_at(
            "notification-area",
            &scene.zone_registry.active_publishes["notification-area"][0],
            now,
        )
    };
    compositor.update_publication_animations_at(&scene, now);
    // The 240 ms fade starts at 760 ms; 120 ms later it is under way.
    for step in [760, 120] {
        clock.advance(step);
        now += Duration::from_millis(step);
        compositor.update_publication_animations_at(&scene, now);
    }
    assert!(opacity(&compositor, &scene, now) < 1.0, "fading");

    scene.begin_notification_press(&region);
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(opacity(&compositor, &scene, now), 1.0, "restored");
    assert!(!compositor.has_inflight_animation_at(&scene, now));
    assert_eq!(compositor.next_animation_deadline_at(now), None);

    // Past the deadline it stays fully shown.
    clock.advance(1_000);
    now += Duration::from_millis(1_000);
    assert_eq!(scene.drain_expired_zone_publications(), 0);
    compositor.update_publication_animations_at(&scene, now);
    assert_eq!(opacity(&compositor, &scene, now), 1.0);
    assert!(!compositor.has_inflight_animation_at(&scene, now));

    // Released elsewhere: it expires at once.
    assert!(scene.end_notification_press());
    assert!(
        scene
            .zone_registry
            .active_publishes
            .get("notification-area")
            .is_none_or(Vec::is_empty)
    );
}
