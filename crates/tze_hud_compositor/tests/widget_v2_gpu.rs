//! GPU pixel-readback, zero-`resvg`, `PreparedEncodeCache`, `DegradationLevel::Simplified`,
//! primary/dock isolation, `TextFit` `clipped`, and release perf proof for Widget Bundles v2.
//!
//! Run pinned to Mesa `llvmpipe` via `just test-gpu` (or with `VK_ICD_FILENAMES` +
//! `HEADLESS_FORCE_SOFTWARE=1`).

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Instant;

use tze_hud_compositor::{
    Compositor, CompositorDegradationPolicy, DisplayLayout, DisplayRect, FrameTarget,
    TextFitMeasurer,
};
use tze_hud_scene::dock::{
    DockLayout, DockMetrics, DockPresentation, DockProjection, WidgetBundleOrigin,
};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::{Rect, WidgetParameterValue as Value, ZoneRegistry};
use tze_hud_scene::{DegradationLevel, TextFit, WidgetItem};

use crate::common::{
    Gpu, new_gpu, pixel_at, publish_params, register_instance, register_loaded, relative, tokens,
    unwrap_bundle,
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

fn count_diff_pixels(px: &[u8], w: u32, r: Rect, bg: [u8; 4]) -> usize {
    let x0 = r.x.max(0.0) as u32;
    let y0 = r.y.max(0.0) as u32;
    let x1 = (r.x + r.width).ceil() as u32;
    let y1 = (r.y + r.height).ceil() as u32;
    let mut n = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if pixel_at(px, w, x, y) != bg {
                n += 1;
            }
        }
    }
    n
}

fn register_gpu_showcase(
    compositor: &mut Compositor,
    scene: &mut SceneGraph,
    name: &'static str,
    toml_bytes: &'static [u8],
) -> String {
    let bundle = unwrap_bundle(tze_hud_widget::loader::load_bundle_from_files(
        name,
        &[("widget.toml", toml_bytes)],
        &tokens(),
    ));
    let dock = bundle.dock.as_ref().map(|d| {
        DockPresentation::new(
            d.layers.clone(),
            d.width,
            d.height,
            d.hover_behavior.clone(),
            &bundle.svg_contents,
        )
        .with_gpu_layers(d.gpu_layers.clone())
    });
    let id = register_loaded(compositor, scene, bundle);
    let origin_label = format!("builtin:{name}");
    scene.widget_registry.set_dock_presentation(
        &id,
        WidgetBundleOrigin::embedded(&origin_label),
        dock,
    );
    id
}

#[tokio::test]
async fn gpu_layers_all_five_kinds_render_windowed_headless_fullscreen_and_overlay() {
    let Some(mut gpu) = Gpu::with_widgets(320, 240).await else {
        return;
    };
    gpu.compositor
        .init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    gpu.compositor.set_token_map(tokens());

    let mut scene = SceneGraph::new(320.0, 240.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    let tab = scene.create_tab("Main", 0).unwrap();

    let spark_ty = register_gpu_showcase(
        &mut gpu.compositor,
        &mut scene,
        "sparkline",
        include_bytes!("../../../assets/widget_bundles/sparkline/widget.toml"),
    );
    let seg_ty = register_gpu_showcase(
        &mut gpu.compositor,
        &mut scene,
        "segmented-bar",
        include_bytes!("../../../assets/widget_bundles/segmented-bar/widget.toml"),
    );
    let grid_ty = register_gpu_showcase(
        &mut gpu.compositor,
        &mut scene,
        "status-grid",
        include_bytes!("../../../assets/widget_bundles/status-grid/widget.toml"),
    );
    let arc_bar_ty = register_gpu_showcase(
        &mut gpu.compositor,
        &mut scene,
        "arc-bars",
        br##"
name = "arc-bars"
version = "1.0.0"
view_box = [160.0, 80.0]
[[parameter_schema]]
name = "level"
type = "f32"
default = 0.75
[parameter_schema.constraints]
f32_min = 0.0
f32_max = 1.0
[[parameter_schema]]
name = "bars"
type = "f32_series"
default = [0.2, 0.6, 0.9]
[[parameter_schema]]
name = "hbars"
type = "items"
default = []
[[gpu_layers]]
kind = "arc"
param = "level"
start_angle_deg = -90.0
sweep_angle_deg = 270.0
thickness_pct = 0.16
color = "{{color.primary}}"
track_color = "{{color.surface.container.low}}"
[gpu_layers.bounds]
x_pct = 0.02
y_pct = 0.05
width_pct = 0.28
height_pct = 0.45
[[gpu_layers]]
kind = "arc"
param = "level"
start_angle_deg = -90.0
sweep_angle_deg = -240.0
thickness_pct = 0.16
color = "{{color.success}}"
[gpu_layers.bounds]
x_pct = 0.32
y_pct = 0.05
width_pct = 0.28
height_pct = 0.45
[[gpu_layers]]
kind = "bar_group"
orientation = "vertical"
param = "bars"
color = "#4080C0"
track_color = "{{color.surface.container.low}}"
[gpu_layers.bounds]
x_pct = 0.64
y_pct = 0.05
width_pct = 0.34
height_pct = 0.45
[[gpu_layers]]
kind = "bar_group"
orientation = "horizontal"
param = "hbars"
color = "#4080C0"
track_color = "{{color.surface.container.low}}"
show_labels = true
[gpu_layers.bounds]
x_pct = 0.02
y_pct = 0.54
width_pct = 0.96
height_pct = 0.42
"##,
    );

    register_instance(
        &mut scene,
        tab,
        &spark_ty,
        "w-spark",
        Some(relative(0.02, 0.02, 0.46, 0.44)),
        true,
    );
    register_instance(
        &mut scene,
        tab,
        &seg_ty,
        "w-seg",
        Some(relative(0.52, 0.02, 0.46, 0.44)),
        true,
    );
    register_instance(
        &mut scene,
        tab,
        &grid_ty,
        "w-grid",
        Some(relative(0.02, 0.52, 0.46, 0.44)),
        true,
    );
    register_instance(
        &mut scene,
        tab,
        &arc_bar_ty,
        "w-arc",
        Some(relative(0.52, 0.52, 0.46, 0.44)),
        true,
    );

    publish_params(
        &mut scene,
        "w-spark",
        "agent",
        0,
        [
            (
                "series",
                Value::F32Series(vec![10.0, 40.0, 25.0, 80.0, 65.0]),
            ),
            ("label", Value::String("CPU".into())),
            ("unit", Value::String("%".into())),
        ],
    );
    publish_params(
        &mut scene,
        "w-seg",
        "agent",
        0,
        [
            ("label", Value::String("Build".into())),
            (
                "items",
                Value::Items(vec![
                    WidgetItem {
                        label: "ok".into(),
                        value: Some(6.0),
                        state: Some("ok".into()),
                    },
                    WidgetItem {
                        label: "warn".into(),
                        value: Some(2.0),
                        state: Some("warn".into()),
                    },
                    WidgetItem {
                        label: "err".into(),
                        value: Some(1.0),
                        state: Some("error".into()),
                    },
                ]),
            ),
        ],
    );
    publish_params(
        &mut scene,
        "w-grid",
        "agent",
        0,
        [(
            "items",
            Value::Items(vec![
                WidgetItem {
                    label: "api".into(),
                    value: None,
                    state: Some("ok".into()),
                },
                WidgetItem {
                    label: "db".into(),
                    value: None,
                    state: Some("warn".into()),
                },
                WidgetItem {
                    label: "cache".into(),
                    value: None,
                    state: Some("active".into()),
                },
                WidgetItem {
                    label: "queue".into(),
                    value: None,
                    state: Some("error".into()),
                },
            ]),
        )],
    );
    publish_params(
        &mut scene,
        "w-arc",
        "agent",
        0,
        [
            ("level", Value::F32(0.75)),
            ("bars", Value::F32Series(vec![1.0, 1.0, 1.0])),
            (
                "hbars",
                Value::Items(vec![WidgetItem {
                    label: "VeryLongHorizontalBarLabelClip00".into(),
                    value: Some(1.0),
                    state: None,
                }]),
            ),
        ],
    );

    // 1. Headless fullscreen readback + exact sRGB color fidelity (#4080C0 -> [64, 128, 192]).
    let frame = gpu.render(&mut scene);
    let bg = frame.at(160, 120);
    for (name, rect) in [
        ("w-spark", Rect::new(6.0, 4.0, 148.0, 106.0)),
        ("w-seg", Rect::new(166.0, 4.0, 148.0, 106.0)),
        ("w-grid", Rect::new(6.0, 124.0, 148.0, 106.0)),
        ("w-arc", Rect::new(166.0, 124.0, 148.0, 106.0)),
    ] {
        let lit = count_diff_pixels(&gpu.pixels(), 320, rect, bg);
        assert!(
            lit > 40,
            "headless {name} expected >40 lit pixels, got {lit}"
        );
    }
    let has_exact_4080c0 = |px: &[u8]| {
        (166..314u32).any(|x| {
            (124..230u32).any(|y| {
                let p = pixel_at(px, 320, x, y);
                (i16::from(p[0]) - 0x40).abs() <= 4
                    && (i16::from(p[1]) - 0x80).abs() <= 4
                    && (i16::from(p[2]) - 0xC0).abs() <= 4
                    && p[3] >= 250
            })
        })
    };
    assert!(
        has_exact_4080c0(&gpu.pixels()),
        "fullscreen #4080C0 bar must not be double-gamma-encoded"
    );

    // 2. Windowed fullscreen + widget_geometry publication + overlay premultiplied parity.
    let target = FrameTarget::primary(320, 240);
    let build = gpu.compositor.build_windowed_frame(&mut scene, 320, 240);
    let w_px = cap(&mut gpu.compositor, &build, &target);
    let w_bg = pixel_at(&w_px, 320, 160, 120);
    for name in ["w-spark", "w-seg", "w-grid", "w-arc"] {
        let geom = scene
            .overlay
            .widget_geometry
            .iter()
            .find(|g| g.instance_name == name)
            .unwrap_or_else(|| panic!("GPU-only widget {name} missing from widget_geometry"));
        let lit = count_diff_pixels(&w_px, 320, geom.bounds, w_bg);
        assert!(
            lit > 40,
            "windowed {name} expected >40 lit pixels, got {lit}"
        );
    }

    gpu.compositor.overlay_mode = true;
    let obuild = gpu.compositor.build_windowed_frame(&mut scene, 320, 240);
    let o_px = cap(&mut gpu.compositor, &obuild, &target);
    assert_eq!(
        pixel_at(&o_px, 320, 160, 120),
        [0, 0, 0, 0],
        "overlay clear"
    );
    assert!(
        has_exact_4080c0(&o_px),
        "overlay #4080C0 bar must match exact sRGB without double-gamma"
    );
    gpu.compositor
        .set_control_panel(Some(tze_hud_compositor::ControlPanelModel {
            query: String::new(),
            search_caret: None,
            placeholder: String::new(),
            notice: None,
            tiles: vec![],
            chips: vec![],
            state_line: "Paused".into(),
            body: tze_hud_compositor::PanelBody::Sections(vec![]),
            hints: vec![],
            hint_end: String::new(),
            focus: tze_hud_compositor::PanelFocus::Search,
            hover: None,
            scroll_px: 0.0,
        }));
    gpu.compositor.set_safe_mode_overlay(true);
    let sm_build = gpu.compositor.build_windowed_frame(&mut scene, 320, 240);
    let sm_px = cap(&mut gpu.compositor, &sm_build, &target);
    assert_ne!(
        sm_px, o_px,
        "safe-mode overlay must composite over GPU widgets"
    );
    assert!(
        !has_exact_4080c0(&sm_px),
        "safe-mode overlay scrim must dim GPU widget #4080C0 pixels underneath"
    );
    gpu.compositor.set_safe_mode_overlay(false);
    gpu.compositor.set_control_panel(None);
    let fit_h = Arc::new(TextFitMeasurer::new());
    gpu.compositor.attach_text_fit(Arc::clone(&fit_h));
    let hbar_clipped = fit_h.widget(
        &scene,
        "w-arc",
        &HashMap::from([(
            "hbars".into(),
            Value::Items(vec![WidgetItem {
                label: "VeryLongHorizontalBarLabelClip00".into(),
                value: Some(1.0),
                state: None,
            }]),
        )]),
    );
    assert!(
        hbar_clipped
            .iter()
            .any(|(k, d)| k == "hbars" && *d > 0 && *d < 32),
        "horizontal bar_group with show_labels=true must report clipped: {hbar_clipped:?}"
    );
    let mut premul_checked = 0usize;
    let srgb_to_lin = |u: u8| {
        let s = f32::from(u) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    for chunk in o_px.chunks_exact(4) {
        if chunk[3] > 0 {
            let a = f32::from(chunk[3]) / 255.0;
            for &ch in &chunk[..3] {
                assert!(
                    srgb_to_lin(ch) <= a + 0.02,
                    "non-premultiplied overlay pixel (linear > alpha): {chunk:?}"
                );
            }
            premul_checked += 1;
        }
    }
    assert!(
        premul_checked > 200,
        "overlay expected lit pixels, got {premul_checked}"
    );

    // 3. Degenerate data (empty series, 1-point, all-equal, empty/zero segmented items) must not panic or NaN.
    for series in [vec![], vec![42.0], vec![5.0, 5.0, 5.0]] {
        publish_params(
            &mut scene,
            "w-spark",
            "agent",
            0,
            [("series", Value::F32Series(series))],
        );
        publish_params(
            &mut scene,
            "w-seg",
            "agent",
            0,
            [(
                "items",
                Value::Items(vec![
                    WidgetItem {
                        label: "z".into(),
                        value: Some(0.0),
                        state: Some("muted".into()),
                    },
                    WidgetItem {
                        label: "z2".into(),
                        value: Some(0.0),
                        state: Some("muted".into()),
                    },
                    WidgetItem {
                        label: "none".into(),
                        value: None,
                        state: Some("muted".into()),
                    },
                ]),
            )],
        );
        let _ = gpu.render(&mut scene);
    }
}

#[tokio::test]
async fn zero_resvg_fast_path_for_30_sparkline_frames_and_hybrid_bundle() {
    let Some(mut gpu) = Gpu::with_widgets(256, 160).await else {
        return;
    };
    gpu.compositor
        .init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    gpu.compositor.set_token_map(tokens());

    let mut scene = SceneGraph::new(256.0, 160.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    let tab = scene.create_tab("Main", 0).unwrap();

    let spark_ty = register_gpu_showcase(
        &mut gpu.compositor,
        &mut scene,
        "sparkline",
        include_bytes!("../../../assets/widget_bundles/sparkline/widget.toml"),
    );
    register_instance(
        &mut scene,
        tab,
        &spark_ty,
        "spark",
        Some(relative(0.05, 0.05, 0.90, 0.42)),
        true,
    );

    // Hybrid bundle: SVG background (no binding on `series`) + GPU sparkline layer on `series`.
    let hybrid_bundle = unwrap_bundle(tze_hud_widget::loader::load_bundle_from_files(
        "hybrid-spark",
        &[
            (
                "widget.toml",
                br#"
name = "hybrid-spark"
version = "1.0.0"
view_box = [200.0, 60.0]
[[parameter_schema]]
name = "series"
type = "f32_series"
default = []
[[layers]]
svg_file = "bg.svg"
[[gpu_layers]]
kind = "sparkline"
param = "series"
color = "{{color.primary}}"
[gpu_layers.bounds]
x_pct = 0.05
y_pct = 0.15
width_pct = 0.90
height_pct = 0.70
"#,
            ),
            (
                "bg.svg",
                br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 60"><rect id="bg" width="200" height="60" rx="6" fill="{{color.surface.container.low}}"/></svg>"#,
            ),
        ],
        &tokens(),
    ));
    let hybrid_ty = register_loaded(&mut gpu.compositor, &mut scene, hybrid_bundle);
    register_instance(
        &mut scene,
        tab,
        &hybrid_ty,
        "hybrid",
        Some(relative(0.05, 0.52, 0.90, 0.42)),
        true,
    );

    publish_params(
        &mut scene,
        "spark",
        "agent",
        0,
        [
            ("series", Value::F32Series(vec![1.0, 2.0, 3.0])),
            ("label", Value::String("FPS".into())),
        ],
    );
    publish_params(
        &mut scene,
        "hybrid",
        "agent",
        0,
        [("series", Value::F32Series(vec![1.0, 2.0, 3.0]))],
    );
    let t0 = gpu.draw(&mut scene);
    assert!(!t0.widget_rasterized.contains(&"spark".to_string()));
    assert_eq!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .raster_count("spark"),
        0
    );
    assert_eq!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .raster_count("hybrid"),
        1
    );

    // 30 consecutive streaming updates: ZERO SVG rasterizations for BOTH spark and hybrid!
    let mut prev_px = gpu.pixels();
    let mut changed_frames = 0usize;
    for i in 1..=30u32 {
        let s: Vec<f32> = (0..12).map(|k| ((i + k) % 10) as f32 * 10.0).collect();
        publish_params(
            &mut scene,
            "spark",
            "agent",
            0,
            [("series", Value::F32Series(s.clone()))],
        );
        publish_params(
            &mut scene,
            "hybrid",
            "agent",
            0,
            [("series", Value::F32Series(s))],
        );
        let tel = gpu.draw(&mut scene);
        assert!(
            tel.widget_rasterized.is_empty(),
            "frame {i}: expected zero SVG rasterizations, got {:?}",
            tel.widget_rasterized
        );
        let px = gpu.pixels();
        if px != prev_px {
            changed_frames += 1;
        }
        prev_px = px;
    }
    assert_eq!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .raster_count("spark"),
        0
    );
    assert_eq!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .raster_count("hybrid"),
        1
    );
    assert!(
        changed_frames >= 25,
        "GPU sparkline should repaint on updates ({changed_frames}/30)"
    );
}

#[tokio::test]
async fn gpu_widget_cache_replay_trim_atlas_degradation_hiding_display_isolation_and_clipped() {
    let Some((mut compositor, _surface)) = new_gpu(320, 180).await else {
        return;
    };
    compositor.init_widget_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.set_token_map(tokens());
    let fit = Arc::new(TextFitMeasurer::new());
    compositor.attach_text_fit(Arc::clone(&fit));

    let primary = DisplayRect {
        name: "DISPLAY1".into(),
        rect: Rect::new(0.0, 0.0, 320.0, 180.0),
        primary: true,
    };
    let secondary = DisplayRect {
        name: "DISPLAY2".into(),
        rect: Rect::new(320.0, 0.0, 240.0, 180.0),
        primary: false,
    };
    compositor.set_display_layout(DisplayLayout::new(
        vec![primary.clone(), secondary.clone()],
        &Default::default(),
    ));

    let mut scene = SceneGraph::new(320.0, 180.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    let tab = scene.create_tab("Main", 0).unwrap();

    let spark_ty = register_gpu_showcase(
        &mut compositor,
        &mut scene,
        "sparkline",
        include_bytes!("../../../assets/widget_bundles/sparkline/widget.toml"),
    );
    let grid_ty = register_gpu_showcase(
        &mut compositor,
        &mut scene,
        "status-grid",
        include_bytes!("../../../assets/widget_bundles/status-grid/widget.toml"),
    );
    register_instance(
        &mut scene,
        tab,
        &spark_ty,
        "spark",
        Some(relative(0.05, 0.10, 0.60, 0.45)),
        true,
    );
    register_instance(
        &mut scene,
        tab,
        &grid_ty,
        "grid-full",
        Some(relative(0.05, 0.58, 0.45, 0.36)),
        true,
    );

    scene.set_dock_projection(
        &[grid_ty.clone()],
        Some(DockProjection {
            target: Some(secondary.name.clone()),
            layout: DockLayout::new(
                secondary.rect,
                1,
                DockMetrics {
                    row_height: 52.0,
                    caption_width: 40.0,
                    gap: 4.0,
                },
                [160.0 / 52.0],
            ),
            pixels_per_dp: 1.0,
            aspect_ratios: vec![(grid_ty.clone(), 160.0 / 52.0)],
        }),
        NonZeroU64::new(60_000).unwrap(),
    );
    let twelve_items: Vec<WidgetItem> = (0..12)
        .map(|i| WidgetItem {
            label: format!("long-service-name-000-{i:02}"),
            value: None,
            state: Some(if i % 3 == 0 { "ok" } else { "active" }.into()),
        })
        .collect();
    scene
        .publish_to_dock(
            &grid_ty,
            HashMap::from([("items".into(), Value::Items(twelve_items.clone()))]),
            "agent-dock",
            None,
            0,
            0,
        )
        .unwrap();
    publish_params(
        &mut scene,
        "spark",
        "agent",
        0,
        [
            ("series", Value::F32Series(vec![10.0, 30.0, 90.0])),
            ("label", Value::String("Latency".into())),
            ("unit", Value::String("ms".into())),
        ],
    );
    publish_params(
        &mut scene,
        "grid-full",
        "agent",
        0,
        [("items", Value::Items(twelve_items.clone()))],
    );

    // 1. PreparedEncodeCache + trim_atlas() replay produces bit-identical frames.
    let t1 = FrameTarget::primary(320, 180);
    let t2 = FrameTarget {
        x: secondary.rect.x,
        y: secondary.rect.y,
        width: 240,
        height: 180,
        primary: false,
    };
    compositor.prime_markdown_cache(&scene);
    let build = compositor.build_windowed_frame(&mut scene, 320, 180);
    let p_sig_1 = compositor.frame_signature(&build, &t1);
    let s_sig_1 = compositor.frame_signature(&build, &t2);
    let px1 = cap(&mut compositor, &build, &t1);
    let px2 = cap(&mut compositor, &build, &t1);
    let px3 = cap(&mut compositor, &build, &t1);
    assert_eq!(
        px1, px2,
        "replay 2 must preserve widget_text across trim_atlas"
    );
    assert_eq!(px2, px3, "replay 3 must stay bit-identical");

    // 2. Display isolation: updating primary sparkline changes ONLY t1 signature, not t2.
    publish_params(
        &mut scene,
        "spark",
        "agent",
        0,
        [("series", Value::F32Series(vec![90.0, 20.0, 5.0]))],
    );
    compositor.prime_markdown_cache(&scene);
    let build2 = compositor.build_windowed_frame(&mut scene, 320, 180);
    assert_ne!(compositor.frame_signature(&build2, &t1), p_sig_1);
    assert_eq!(compositor.frame_signature(&build2, &t2), s_sig_1);

    // 3. DegradationLevel::Simplified omits sparkline area fill without mutating current_params.
    let px_full = cap(&mut compositor, &build2, &t1);
    compositor.set_degradation_policy(CompositorDegradationPolicy {
        level: DegradationLevel::Simplified,
        ..Default::default()
    });
    compositor.prime_markdown_cache(&scene);
    let build_simp = compositor.build_windowed_frame(&mut scene, 320, 180);
    let px_simp = cap(&mut compositor, &build_simp, &t1);
    assert_ne!(px_simp, px_full);
    assert_eq!(
        scene.widget_registry.instances["spark"].current_params["series"],
        Value::F32Series(vec![90.0, 20.0, 5.0])
    );

    // 4. Hidden widgets emit zero pixels.
    compositor.set_degradation_policy(CompositorDegradationPolicy::default());
    scene.overlay.owner_hidden.widgets = true;
    compositor.prime_markdown_cache(&scene);
    let build_hidden = compositor.build_windowed_frame(&mut scene, 320, 180);
    let px_hidden = cap(&mut compositor, &build_hidden, &t1);
    let bg = pixel_at(&px_hidden, 320, 5, 5);
    assert_eq!(
        count_diff_pixels(&px_hidden, 320, Rect::new(0.0, 0.0, 320.0, 180.0), bg),
        0,
        "hidden widgets must emit zero pixels"
    );
    scene.overlay.owner_hidden.widgets = false;

    // 5. TextFitMeasurer reports clipped for long sparkline.label and standalone grid items,
    //    and omits clipped when labels fit or dock has show_labels = false.
    let short_spark = fit.widget(
        &scene,
        "spark",
        &HashMap::from([("label".into(), Value::String("CPU".into()))]),
    );
    assert!(
        short_spark.is_empty(),
        "short sparkline label should fit: {short_spark:?}"
    );
    let long_spark = fit.widget(
        &scene,
        "spark",
        &HashMap::from([(
            "label".into(),
            Value::String("ExtremelyLongTelemetrySeriesHeader".into()),
        )]),
    );
    assert!(
        long_spark
            .iter()
            .any(|(k, drawn)| k == "label" && *drawn > 0 && *drawn < 34),
        "long sparkline label must report clipped: {long_spark:?}"
    );
    let clipped_grid = fit.widget(
        &scene,
        "grid-full",
        &HashMap::from([("items".into(), Value::Items(twelve_items.clone()))]),
    );
    assert!(
        clipped_grid
            .iter()
            .any(|(k, drawn)| k == "items" && *drawn > 0 && *drawn < 25),
        "long standalone status-grid items must report clipped: {clipped_grid:?}"
    );
    let dock_inst = scene
        .dock_rows()
        .iter()
        .flat_map(|r| &r.widgets)
        .find(|w| w.widget_type == grid_ty)
        .unwrap()
        .instance_name
        .clone();
    let dock_grid_fit = fit.widget(
        &scene,
        &dock_inst,
        &HashMap::from([("items".into(), Value::Items(twelve_items))]),
    );
    assert!(
        dock_grid_fit.is_empty(),
        "dock status-grid has show_labels=false so clipped must be empty: {dock_grid_fit:?}"
    );
}

/// Empirical 30-frame comparison of GPU-native `sparkline` vs CPU SVG `resvg` gauge updates.
#[tokio::test]
async fn gpu_sparkline_30_frame_perf_vs_svg_resvg() {
    let Some((mut compositor, _surface)) = new_gpu(256, 128).await else {
        return;
    };
    compositor.init_widget_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.set_token_map(tokens());

    let mut scene_gpu = SceneGraph::new(256.0, 128.0);
    scene_gpu.zone_registry = ZoneRegistry::with_defaults();
    let tab_g = scene_gpu.create_tab("Main", 0).unwrap();
    let spark_ty = register_gpu_showcase(
        &mut compositor,
        &mut scene_gpu,
        "sparkline",
        include_bytes!("../../../assets/widget_bundles/sparkline/widget.toml"),
    );
    register_instance(
        &mut scene_gpu,
        tab_g,
        &spark_ty,
        "spark",
        Some(relative(0.05, 0.05, 0.90, 0.80)),
        true,
    );
    publish_params(
        &mut scene_gpu,
        "spark",
        "agent",
        0,
        [
            ("label", Value::String("CPU".into())),
            ("unit", Value::String("%".into())),
            ("series", Value::F32Series(vec![10.0; 32])),
        ],
    );
    // Warmup frame.
    compositor.prime_markdown_cache(&scene_gpu);
    let _ = compositor.build_windowed_frame(&mut scene_gpu, 256, 128);
    let mut gpu_us = Vec::with_capacity(30);
    for i in 1..=30u32 {
        let s: Vec<f32> = (0..32).map(|k| ((i + k) % 20) as f32 * 5.0).collect();
        publish_params(
            &mut scene_gpu,
            "spark",
            "agent",
            0,
            [("series", Value::F32Series(s))],
        );
        compositor.prime_markdown_cache(&scene_gpu);
        let t0 = Instant::now();
        let _ = compositor.build_windowed_frame(&mut scene_gpu, 256, 128);
        gpu_us.push(t0.elapsed().as_micros());
    }

    // Compare against CPU SVG `resvg` gauge updates (same 30 frames).
    let mut scene_svg = SceneGraph::new(256.0, 128.0);
    scene_svg.zone_registry = ZoneRegistry::with_defaults();
    let tab_s = scene_svg.create_tab("Main", 0).unwrap();
    let gauge_bundle = unwrap_bundle(bundle!("gauge", ["background.svg", "fill.svg"]));
    let gauge_ty = register_loaded(&mut compositor, &mut scene_svg, gauge_bundle);
    register_instance(
        &mut scene_svg,
        tab_s,
        &gauge_ty,
        "gauge",
        Some(relative(0.05, 0.05, 0.90, 0.80)),
        true,
    );
    publish_params(
        &mut scene_svg,
        "gauge",
        "agent",
        0,
        [("level", Value::F32(0.1))],
    );
    compositor.prime_markdown_cache(&scene_svg);
    let _ = compositor.build_windowed_frame(&mut scene_svg, 256, 128);
    let mut svg_us = Vec::with_capacity(30);
    for i in 1..=30u32 {
        let lv = (i as f32) / 31.0;
        publish_params(
            &mut scene_svg,
            "gauge",
            "agent",
            0,
            [("level", Value::F32(lv))],
        );
        compositor.prime_markdown_cache(&scene_svg);
        let t0 = Instant::now();
        let _ = compositor.build_windowed_frame(&mut scene_svg, 256, 128);
        svg_us.push(t0.elapsed().as_micros());
    }
    gpu_us.sort_unstable();
    svg_us.sort_unstable();
    let gpu_med = gpu_us[15];
    let gpu_p99 = gpu_us[29];
    let svg_med = svg_us[15];
    let svg_p99 = svg_us[29];
    eprintln!(
        "widget_v2_perf: GPU sparkline median={gpu_med}us p99={gpu_p99}us (rasters=0) vs CPU SVG resvg median={svg_med}us p99={svg_p99}us"
    );
    assert_eq!(
        compositor.widget_renderer().unwrap().raster_count("spark"),
        0
    );
    assert!(compositor.widget_renderer().unwrap().raster_count("gauge") >= 30);
}
