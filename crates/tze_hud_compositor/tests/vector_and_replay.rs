//! GPU pixel-readback tests for SDF vector primitives, cached `WindowedFrameBuild`
//! glyphon-prepare replay, and standalone widget signature fingerprinting.

use std::f32::consts::{FRAC_PI_2, TAU};

use tze_hud_compositor::{
    AreaFillDrawCmd, Compositor, CompositorDegradationPolicy, FrameTarget, RoundedRectClip,
    SdfArcDrawCmd, VectorPrimitiveBatches, polyline_to_segments,
};
use tze_hud_scene::DegradationLevel;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::{WidgetParameterValue, ZoneContent, ZoneRegistry};

use crate::common::{
    new_gpu, pixel_at, publish_notification, publish_params, register_bundle, register_instance,
    relative, tokens,
};

fn cap(
    c: &mut Compositor,
    b: &tze_hud_compositor::renderer::frame::WindowedFrameBuild,
    t: &FrameTarget,
) -> Vec<u8> {
    c.capture_windowed_display(b, t, None, wgpu::TextureFormat::Rgba8UnormSrgb)
        .expect("capture")
        .rgba
}

fn arc(
    center: [f32; 2],
    radius: f32,
    thickness: f32,
    sweep_angle_rad: f32,
    round_caps: bool,
    color: [f32; 4],
) -> SdfArcDrawCmd {
    SdfArcDrawCmd {
        center,
        radius,
        thickness,
        start_angle_rad: 0.0,
        sweep_angle_rad,
        round_caps,
        color,
        clip: None,
    }
}

fn test_batches() -> VectorPrimitiveBatches {
    let green = [0.0, 1.0, 0.0, 1.0];
    let pts = vec![[20.0, 120.0], [60.0, 80.0], [100.0, 110.0]];
    VectorPrimitiveBatches {
        areas: vec![AreaFillDrawCmd {
            points: pts.clone(),
            baseline_y: 140.0,
            top_color: [0.0, 0.8, 1.0, 0.5],
            bottom_color: [0.0, 0.8, 1.0, 0.15],
            clip: Some(RoundedRectClip {
                x: 20.0,
                y: 70.0,
                width: 65.0,
                height: 70.0,
            }),
        }],
        arcs: vec![
            arc([160.0, 50.0], 30.0, 8.0, FRAC_PI_2, true, green),
            arc([220.0, 50.0], 16.0, 16.0, TAU, false, [0.0, 0.0, 1.0, 1.0]),
        ],
        segments: polyline_to_segments(&pts, 4.0, [1.0, 0.0, 0.0, 1.0], None),
    }
}

#[tokio::test]
async fn vector_primitives_arc_circle_and_polyline_render_crisp_overlay_and_fullscreen() {
    let Some((mut compositor, _surface)) = new_gpu(256, 160).await else {
        return;
    };
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = SceneGraph::new(256.0, 160.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    compositor.prime_markdown_cache(&scene);
    let target = FrameTarget::primary(256, 160);

    let mut build = compositor.build_windowed_frame(&mut scene, 256, 160);
    let blank = compositor.frame_signature(&build, &target);
    let offscreen = arc([600.0, 600.0], 10.0, 4.0, TAU, false, [1.0; 4]);
    build.vector_primitives_mut().arcs.push(offscreen);
    assert_eq!(blank, compositor.frame_signature(&build, &target));
    let build = build.with_vector_primitives(test_batches());
    assert_ne!(blank, compositor.frame_signature(&build, &target));
    // 1. Fullscreen straight-alpha mode.
    let px = cap(&mut compositor, &build, &target);
    let bg = pixel_at(&px, 256, 5, 5);
    let area_in = pixel_at(&px, 256, 55, 125);
    assert!(area_in[2] > bg[2] + 40, "area tint: {area_in:?} vs {bg:?}");
    assert_eq!(pixel_at(&px, 256, 92, 125), bg, "area clip x=85");
    let poly = pixel_at(&px, 256, 60, 80);
    assert!(poly[0] > 220 && poly[1] < 30, "red polyline: {poly:?}");
    let arc_on = pixel_at(&px, 256, 178, 68);
    assert!(arc_on[1] > 220 && arc_on[0] < 30, "green arc: {arc_on:?}");
    assert_eq!(pixel_at(&px, 256, 160, 50), bg, "hollow ring center");
    assert_eq!(pixel_at(&px, 256, 142, 32), bg, "empty quadrant");
    let disc = pixel_at(&px, 256, 220, 50);
    assert!(
        disc[2] > 220 && disc[0] < 30,
        "filled circle center must be blue: {disc:?}"
    );

    // 2. Overlay premultiplied-alpha mode.
    compositor.overlay_mode = true;
    let build = compositor
        .build_windowed_frame(&mut scene, 256, 160)
        .with_vector_primitives(test_batches());
    let opx = cap(&mut compositor, &build, &target);
    assert_eq!(pixel_at(&opx, 256, 5, 5), [0, 0, 0, 0], "overlay clear");
    let o_area = pixel_at(&opx, 256, 55, 125);
    assert!(
        o_area[3] > 20 && o_area[3] < 200 && o_area[2] <= o_area[3] + 2,
        "overlay area premul: {o_area:?}"
    );
    assert_eq!(pixel_at(&opx, 256, 178, 68)[3], 255, "overlay arc opaque");

    // 3. Simplified degradation omits area fills while keeping crisp segments & arcs.
    compositor.set_degradation_policy(CompositorDegradationPolicy {
        level: DegradationLevel::Simplified,
        ..Default::default()
    });
    let dpx = cap(&mut compositor, &build, &target);
    assert_eq!(
        pixel_at(&dpx, 256, 55, 125),
        [0, 0, 0, 0],
        "Simplified skips area"
    );
    assert!(pixel_at(&dpx, 256, 60, 80)[0] > 220 && pixel_at(&dpx, 256, 178, 68)[1] > 220);
}

#[tokio::test]
async fn cached_frame_replay_skips_glyphon_prepare_and_matches_pixels_bit_for_bit() {
    let Some((mut compositor, surface)) = new_gpu(320, 160).await else {
        return;
    };
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.set_token_map(tokens());
    let mut scene = SceneGraph::new(320.0, 160.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    publish_notification(&mut scene, "notification-area", 1, String::new(), "agent-a");
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let target = FrameTarget::primary(320, 160);

    let build = compositor.build_windowed_frame(&mut scene, 320, 160);
    assert_eq!(compositor.glyphon_prepare_count(), 0);
    let first_px = cap(&mut compositor, &build, &target);
    assert_eq!(compositor.glyphon_prepare_count(), 1);
    assert!(
        first_px.chunks_exact(4).any(|p| p[0] > 180 && p[1] > 180),
        "rendered text pixels"
    );

    // Three consecutive replays must skip glyphon::prepare and match bit-for-bit.
    for replay in 1..=3 {
        let replay_px = cap(&mut compositor, &build, &target);
        assert_eq!(
            compositor.glyphon_prepare_count(),
            1,
            "replay {replay} skipped prepare"
        );
        assert_eq!(replay_px, first_px, "replay {replay} bit-exact");
    }

    // Windowed presents have their own key. Only the first prepares.
    for _ in 0..2 {
        let outcome = compositor.present_windowed_frame_to(&build, &target, &surface);
        assert!(outcome.gpu_submitted);
        assert_eq!(compositor.glyphon_prepare_count(), 2);
    }

    // Mutating scene and building a new generation invalidates the cache.
    let sub = ZoneContent::StreamText("Fresh line".into());
    scene
        .publish_to_zone("subtitle", sub, "agent-a", None, None, None)
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let build2 = compositor.build_windowed_frame(&mut scene, 320, 160);
    assert_ne!(build.build_generation(), build2.build_generation());
    let px2 = cap(&mut compositor, &build2, &target);
    assert_eq!(compositor.glyphon_prepare_count(), 3);
    assert_ne!(px2, first_px);
    let signature = compositor.frame_signature(&build2, &target);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    assert_ne!(signature, compositor.frame_signature(&build2, &target));
}

#[tokio::test]
async fn standalone_widget_update_changes_primary_display_frame_signature() {
    let Some((mut compositor, _surface)) = new_gpu(320, 160).await else {
        return;
    };
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.init_widget_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.set_token_map(tokens());
    let mut scene = SceneGraph::new(320.0, 160.0);
    let tab = scene.create_tab("Main", 0).unwrap();
    let kind = register_bundle(
        &mut compositor,
        &mut scene,
        bundle!("progress-bar", ["track.svg", "fill.svg"]),
    );
    register_instance(
        &mut scene,
        tab,
        &kind,
        "main-progress",
        Some(relative(0.1, 0.2, 0.8, 0.3)),
        true,
    );
    let mut signature = |value| {
        let params = [("progress", WidgetParameterValue::F32(value))];
        publish_params(&mut scene, "main-progress", "agent-a", 0, params);
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        let build = compositor.build_windowed_frame(&mut scene, 320, 160);
        compositor.frame_signature(&build, &FrameTarget::primary(320, 160))
    };
    assert_ne!(signature(0.25), signature(0.85));
}

#[tokio::test]
async fn swapping_identical_backdrops_changes_text_occlusion_and_signature() {
    use tze_hud_scene::types::*;
    let Some((mut c, _surface)) = new_gpu(320, 160).await else {
        return;
    };
    c.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = SceneGraph::new(320.0, 160.0);
    let tab = scene.create_tab("Main", 0).unwrap();
    let lease = scene.grant_lease("a", 60_000);
    let bounds = Rect::new(0.0, 0.0, 320.0, 160.0);
    let text = NodeData::TextMarkdown(TextMarkdownNode {
        content: "Visible".into(),
        bounds,
        font_size_px: 24.0,
        font_family: FontFamily::SystemSansSerif,
        color: Rgba::WHITE,
        background: Some(Rgba::BLACK),
        alignment: TextAlign::Start,
        overflow: TextOverflow::Clip,
        color_runs: Box::default(),
    });
    let cover = NodeData::SolidColor(SolidColorNode {
        bounds,
        color: Rgba::BLACK,
        radius: None,
    });
    let mut add = |data, z| {
        let tile = scene.create_tile(tab, "a", lease, bounds, z).unwrap();
        let node = Node {
            id: SceneId::new(),
            layout: Default::default(),
            children: vec![],
            data,
        };
        scene.set_tile_root(tile, node).unwrap();
        tile
    };
    let label = add(text, 1);
    add(cover, 2);
    c.prime_markdown_cache(&scene);
    let target = FrameTarget::primary(320, 160);
    let hidden = c.build_windowed_frame(&mut scene, 320, 160);
    let before = cap(&mut c, &hidden, &target);
    scene.tiles.get_mut(&label).unwrap().z_order = 3;
    let visible = c.build_windowed_frame(&mut scene, 320, 160);
    assert!(before != cap(&mut c, &visible, &target));
    assert_ne!(
        c.frame_signature(&hidden, &target),
        c.frame_signature(&visible, &target)
    );
}

#[tokio::test]
async fn cached_replay_reduces_cpu_prep_time_over_fresh_build_and_prepare() {
    let Some((mut compositor, surface)) = new_gpu(1280, 720).await else {
        return;
    };
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.set_token_map(tokens());
    let mut scene = SceneGraph::new(1280.0, 720.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    for i in 0..4 {
        publish_notification(
            &mut scene,
            "notification-area",
            i,
            String::new(),
            &format!("a{i}"),
        );
    }
    let sub = ZoneContent::StreamText("Benchmark subtitle line for replay prep timing".into());
    scene
        .publish_to_zone("subtitle", sub, "a0", None, None, None)
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let target = FrameTarget::primary(1280, 720);
    let mut fresh_cpu_us = 0u64;
    let mut last = None;
    for _ in 0..10 {
        let t0 = std::time::Instant::now();
        let b = compositor.build_windowed_frame(&mut scene, 1280, 720);
        let out = compositor.present_windowed_frame_to(&b, &target, &surface);
        assert!(out.gpu_submitted);
        fresh_cpu_us += t0.elapsed().as_micros() as u64 - out.telemetry.stage7_gpu_submit_us;
        last = Some(b);
    }
    let cached = last.unwrap();
    let preps = compositor.glyphon_prepare_count();
    assert_eq!(preps, 10);
    let mut replay_cpu_us = 0u64;
    for _ in 0..10 {
        let t0 = std::time::Instant::now();
        let out = compositor.present_windowed_frame_to(&cached, &target, &surface);
        assert!(out.gpu_submitted);
        replay_cpu_us += t0.elapsed().as_micros() as u64 - out.telemetry.stage7_gpu_submit_us;
    }
    assert_eq!(compositor.glyphon_prepare_count(), preps);
    if std::env::var("TZE_HUD_PERF_ASSERT").as_deref() == Ok("1") {
        assert!(replay_cpu_us < fresh_cpu_us);
    }
    eprintln!(
        "720p cpu_prep_us: fresh={} replay={}",
        fresh_cpu_us / 10,
        replay_cpu_us / 10
    );
}
