//! Widget updates are proportional to change: publishing a parameter to one
//! widget re-rasterizes only that widget's SVG, not its neighbours.
//!
//! The proof counts rasterizations (per-instance counter on `WidgetRenderer`,
//! per-frame list on `FrameTelemetry::widget_rasterized`). The shipped status
//! indicator also checks independent badge/tooltip pixel regions. The frame
//! itself is still re-presented in full (no damage tracking).
//!
//! Set `TZE_HUD_SKIP_GPU_TESTS=1` to skip; run with `HEADLESS_FORCE_SOFTWARE=1`.

use crate::common::{
    Gpu, pixel_at, publish_params, register_bundle, register_instance, register_loaded, relative,
    tokens, unwrap_bundle,
};
use std::collections::HashMap;

use tze_hud_compositor::Compositor;
use tze_hud_scene::dock::{
    DockLayout, DockMetrics, DockPointer, DockPresentation, DockProjection, DockPublishError,
    WidgetBundleOrigin,
};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::{
    GeometryPolicy, SceneId, WidgetInstance, WidgetParameterValue as Value,
};

fn builtin_dock_presentation(bundle: &tze_hud_widget::LoadedBundle) -> Option<DockPresentation> {
    let dock = bundle.dock.as_ref()?;
    let presentation = DockPresentation::new(
        dock.layers.clone(),
        dock.width,
        dock.height,
        dock.hover_behavior.clone(),
        &bundle.svg_contents,
    );
    if bundle.definition.id == "countdown" {
        Some(presentation.with_builtin_countdown_layout())
    } else {
        Some(presentation)
    }
}

fn register_builtin_countdown_dock(compositor: &mut Compositor, scene: &mut SceneGraph) -> String {
    let bundle = unwrap_bundle(bundle!("countdown", ["card.svg", "dock.svg"]));
    let presentation = builtin_dock_presentation(&bundle);
    let kind = register_loaded(compositor, scene, bundle);
    scene.widget_registry.set_dock_presentation(
        &kind,
        WidgetBundleOrigin::embedded("builtin:countdown"),
        presentation,
    );
    kind
}

fn dock_metrics(row_height: f32, caption_width: f32, gap: f32) -> DockMetrics {
    DockMetrics {
        row_height,
        caption_width,
        gap,
    }
}

fn dock_projection(
    target: &str,
    layout: DockLayout,
    pixels_per_dp: f32,
    aspect_ratios: Vec<(String, f64)>,
) -> Option<DockProjection> {
    Some(DockProjection {
        target: Some(target.into()),
        layout,
        pixels_per_dp,
        aspect_ratios,
    })
}

fn token_rgb(key: &str) -> [u8; 3] {
    let value = &tokens()[key];
    let hex = value.strip_prefix('#').expect("hex color token");
    std::array::from_fn(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
}

fn token_number(key: &str) -> f64 {
    tokens()[key].parse().expect("numeric token")
}

/// Use the real config builder for owner overrides rather than agent publishes.
fn configured_instance(
    definition: &tze_hud_scene::WidgetDefinition,
    tab: SceneId,
    name: &str,
    initial_params: serde_json::Value,
) -> WidgetInstance {
    let types = HashMap::from([(
        definition.id.clone(),
        tze_hud_config::widgets::LoadedWidgetType {
            name: definition.id.clone(),
            parameter_schema: definition.parameter_schema.clone(),
            default_geometry_policy: definition.default_geometry_policy,
            default_contention_policy: definition.default_contention_policy,
        },
    )]);
    let raw = serde_json::from_value(serde_json::json!({
        "widget_type": definition.id, "instance_id": name, "initial_params": initial_params,
    }))
    .unwrap();
    tze_hud_config::widgets::build_widget_instance(&raw, tab, &types).unwrap()
}

fn raster_count(c: &Compositor, instance: &str) -> u64 {
    c.widget_renderer().unwrap().raster_count(instance)
}

#[track_caller]
fn assert_color(
    actual: [u8; 4],
    expected: [u8; 3],
    tolerance: u8,
    context: impl std::fmt::Display,
) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= tolerance),
        "{context}: {actual:?} vs {expected:?}"
    );
}

fn publish(scene: &mut SceneGraph, instance: &str, param: &'static str, value: f32) {
    publish_params(scene, instance, "agent-a", 0, [(param, Value::F32(value))]);
}

fn string(value: impl Into<String>) -> Value {
    Value::String(value.into())
}

fn enumeration(value: &str) -> Value {
    Value::Enum(value.into())
}

fn widget_region(
    pixels: &[u8],
    canvas_width: u32,
    origin: (u32, u32),
    local: (u32, u32, u32, u32),
) -> Vec<[u8; 4]> {
    let (x, y, width, height) = local;
    (y..y + height)
        .flat_map(|y| {
            (x..x + width).map(move |x| pixel_at(pixels, canvas_width, origin.0 + x, origin.1 + y))
        })
        .collect()
}

/// Independent color arithmetic: each shipped layer (fill, opacity), lowest
/// first, is composited source-over into a premultiplied RGBA8 sRGB raster,
/// which is then blended over the clean frame in linear light. No widget
/// renderer or SVG rasterizer is an oracle.
fn expected_badge_pixel(layers: &[([u8; 3], f64)], background: [u8; 4]) -> [u8; 4] {
    let decode = |v: f64| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let encode = |v: f64| {
        if v <= 0.0031308 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    };
    let mut premultiplied = [0.0f64; 3];
    let mut alpha = 0.0f64;
    for (fill, opacity) in layers {
        let a = (opacity * 255.0).round() / 255.0;
        for channel in 0..3 {
            premultiplied[channel] =
                (f64::from(fill[channel]) * a + premultiplied[channel] * (1.0 - a)).round();
        }
        alpha = a + alpha * (1.0 - a);
    }
    let mut expected = [0, 0, 0, 255];
    for channel in 0..3 {
        let source = premultiplied[channel] / 255.0;
        let base = f64::from(background[channel]) / 255.0;
        expected[channel] =
            (encode(decode(source) + decode(base) * (1.0 - alpha)) * 255.0).round() as u8;
    }
    expected
}

fn gauge_scene(compositor: &mut Compositor) -> (SceneGraph, SceneId, String) {
    let mut scene = SceneGraph::new(512.0, 256.0);
    let tab = scene.create_tab("Main", 0).unwrap();
    let name = register_bundle(
        compositor,
        &mut scene,
        bundle!("gauge", ["background.svg", "fill.svg"]),
    );
    (scene, tab, name)
}

fn widget_ledger(bytes: u64) -> tze_hud_resource::ResidentLedger {
    use tze_hud_resource::{ResidentLedger, ResidentLedgerLimits};
    ResidentLedger::new(ResidentLedgerLimits {
        aggregate_bytes: 2 * bytes,
        widget_source_bytes: bytes,
        widget_raster_bytes: bytes,
        resource_bytes: 0,
        font_bytes: 0,
    })
}

const FULL_FRAME: GeometryPolicy = relative(0.0, 0.0, 1.0, 1.0);

#[cfg(feature = "dev-mode")]
#[track_caller]
fn assert_widget_work(c: &mut Compositor, raster: u64, upload: u64) {
    let work = c.take_work_counts().expect("completed widget frame");
    assert_eq!((work.layout, work.raster, work.upload), (0, raster, upload));
    assert!(c.take_work_counts().is_none(), "single-frame drain");
}

#[tokio::test]
async fn dock_presentation_selects_and_retires_its_own_raster() {
    use std::num::NonZeroU64;
    use tze_hud_scene::types::{Rect, WidgetSvgLayer};

    let Some(mut gpu) = Gpu::with_widgets(512, 256).await else {
        return;
    };
    let ledger = widget_ledger(1024 * 1024);
    gpu.compositor.set_resident_ledger(ledger.clone());
    let mut scene = SceneGraph::new_with_clock(512.0, 256.0, Arc::new(TestClock::new(1_000)));
    let tab = scene.create_tab("Main", 0).unwrap();
    let solid = |color| {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 64"><rect width="128" height="64" fill="{color}"/></svg>"#)
            .into_bytes()
    };
    let layer = |file: &str| WidgetSvgLayer {
        svg_file: file.into(),
        bindings: Vec::new(),
    };
    let mut bundle = unwrap_bundle(bundle!("gauge", ["background.svg", "fill.svg"]));
    bundle.definition.layers = vec![layer("default.svg")];
    bundle.svg_contents = HashMap::from([
        ("default.svg".into(), solid("#ff0000")),
        ("dock.svg".into(), solid("#0000ff")),
    ]);
    let origin = WidgetBundleOrigin::embedded("gauge-test");
    let alternate = DockPresentation::new(
        vec![layer("dock.svg")],
        128.0,
        64.0,
        None,
        &bundle.svg_contents,
    );
    let kind = register_loaded(&mut gpu.compositor, &mut scene, bundle);
    scene
        .widget_registry
        .set_dock_presentation(&kind, origin.clone(), Some(alternate));
    register_instance(
        &mut scene,
        tab,
        &kind,
        "standalone",
        Some(relative(0.125, 0.25, 0.25, 0.25)),
        true,
    );
    publish(&mut scene, "standalone", "level", 0.25);
    let layout = DockLayout::new(
        Rect::new(0.0, 0.0, 512.0, 256.0),
        1,
        dock_metrics(64.0, 32.0, 8.0),
        [2.0],
    );
    scene.configure_dock(vec![kind.clone()], layout, NonZeroU64::new(10_000).unwrap());
    let scope = "agent-b";
    let params = |level| HashMap::from([("level".into(), Value::F32(level))]);
    scene
        .publish_to_dock(&kind, params(0.25), scope, None, 0, 0)
        .unwrap();
    let dock = scene
        .dock_instance(scope, &kind)
        .unwrap()
        .instance_name
        .clone();
    // Equal pixel dimensions expose variant selection independently of dock layout.
    assert!(scene.set_widget_geometry(&dock, relative(0.625, 0.25, 0.25, 0.25)));
    let (standalone_x, dock_x, y) = (128, 384, 96);
    let initial = gpu.render(&mut scene);
    initial.expect(standalone_x, y, [255, 0, 0, 255], 2, "default gauge");
    initial.expect(dock_x, y, [0, 0, 255, 255], 2, "dock gauge");
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 2, 2);
    let raster_bytes = 128 * 64 * 4;
    assert_eq!(ledger.snapshot().widget_raster_bytes, 2 * raster_bytes);

    // Change only the descriptor and leave the registered bytes stale. Failed
    // admission must not draw the old dock pixels or the ordinary gauge plan.
    let green = solid("#00ff00");
    let alternate = DockPresentation::new(
        vec![layer("dock.svg")],
        128.0,
        64.0,
        None,
        &HashMap::from([("dock.svg".into(), green.clone())]),
    );
    scene
        .widget_registry
        .set_dock_presentation(&kind, origin, Some(alternate));
    assert_eq!(gpu.draw(&mut scene).widget_rasterized, [dock.as_str()]);
    assert!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .texture_entry(&dock)
            .is_none()
    );
    assert_eq!(ledger.snapshot().widget_raster_bytes, raster_bytes);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 1, 0);

    gpu.compositor
        .widget_renderer_mut()
        .unwrap()
        .register_svg(&kind, "dock.svg", green);
    let current = gpu.render(&mut scene);
    current.expect(
        standalone_x,
        y,
        [255, 0, 0, 255],
        2,
        "default plan after restyle",
    );
    current.expect(
        dock_x,
        y,
        [0, 255, 0, 255],
        2,
        "current dock plan at the same size",
    );
    assert_eq!(raster_count(&gpu.compositor, "standalone"), 1);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 1, 1);
    assert!(gpu.draw(&mut scene).widget_rasterized.is_empty());
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
    assert_eq!(ledger.snapshot().widget_raster_bytes, 2 * raster_bytes);

    scene
        .publish_to_dock(&kind, params(0.75), scope, None, 2_000, 0)
        .unwrap();
    gpu.draw(&mut scene);
    assert!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .has_active_transition()
    );
    scene.set_owner_hidden(SurfaceClasses {
        widgets: true,
        ..SurfaceClasses::NONE
    });
    scene.release_scope(scope);
    assert!(gpu.draw(&mut scene).widget_rasterized.is_empty());
    let renderer = gpu.compositor.widget_renderer().unwrap();
    assert!(renderer.texture_entry(&dock).is_none());
    assert_eq!(renderer.raster_count(&dock), 0);
    assert!(!renderer.has_active_transition());
    assert_eq!(renderer.raster_count("standalone"), 1);
    assert_eq!(ledger.snapshot().widget_raster_bytes, raster_bytes);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
}

/// The actual embedded compact source shares the standalone timer and keeps
/// steady frames and neighbouring instances free of raster/upload work.
#[tokio::test]
async fn builtin_compact_countdown_keeps_standalone_pixels_and_timer_cadence() {
    use std::num::NonZeroU64;
    use tze_hud_scene::types::Rect;

    let Some(mut gpu) = Gpu::with_widgets(640, 248).await else {
        return;
    };
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene = SceneGraph::new_with_clock(640.0, 248.0, clock.clone());
    let tab = scene.create_tab("Main", 0).unwrap();
    let kind = register_builtin_countdown_dock(&mut gpu.compositor, &mut scene);
    // `configure_dock` below is the target-less, layout-only projection, so
    // its rows draw from registry geometry. Production dock slots are placed
    // and never fit to the standalone 360x76 card aspect; neither do these.
    scene.widget_registry.natural_aspect_ratios.remove(&kind);
    register_instance(
        &mut scene,
        tab,
        &kind,
        "standalone",
        Some(relative(0.0, 0.0, 360.0 / 640.0, 76.0 / 248.0)),
        true,
    );
    let values = |label: &str, ms| {
        [
            ("label", string(label)),
            ("severity", enumeration("error")),
            ("ends_in_ms", Value::Deadline(WidgetDeadline::relative(ms))),
        ]
    };
    let dock_values = |label: &str, ms| -> HashMap<String, Value> {
        values(label, ms)
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect()
    };
    publish_params(
        &mut scene,
        "standalone",
        "configured",
        0,
        HashMap::from(values("Cutover", 120_000)),
    );
    let standalone = gpu.render_pixels(&mut scene);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 1, 1);
    scene.configure_dock(
        vec![kind.clone()],
        DockLayout::new(
            Rect::new(0.0, 0.0, 640.0, 248.0),
            2,
            dock_metrics(52.0, 96.0, 8.0),
            [160.0 / 52.0],
        ),
        NonZeroU64::new(10_000).unwrap(),
    );
    for (scope, label, ms, y) in [
        ("agent-a", "Cutover", 120_000, 24.0),
        ("agent-b", "Peer", 300_000, 120.0),
    ] {
        scene
            .publish_to_dock(&kind, dock_values(label, ms), scope, None, 0, 0)
            .unwrap();
        let name = scene
            .dock_instance(scope, &kind)
            .unwrap()
            .instance_name
            .clone();
        assert!(scene.set_widget_geometry(
            &name,
            relative(400.0 / 640.0, y / 248.0, 160.0 / 640.0, 52.0 / 248.0)
        ));
    }
    let a = scene
        .dock_instance("agent-a", &kind)
        .unwrap()
        .instance_name
        .clone();
    let b = scene
        .dock_instance("agent-b", &kind)
        .unwrap()
        .instance_name
        .clone();
    let combined = gpu.render_pixels(&mut scene);
    assert_eq!(
        widget_region(&standalone, 640, (0, 0), (0, 0, 360, 124)),
        widget_region(&combined, 640, (0, 0), (0, 0, 360, 124)),
        "adding dock artwork must preserve every standalone pixel"
    );
    assert_color(
        pixel_at(&combined, 640, 542, 60),
        token_rgb("color.error"),
        4,
        "compact filled error diamond",
    );
    assert_eq!(
        rendered_timer_value(&gpu.compositor, "standalone", "ends_in_ms"),
        string("2 min")
    );
    assert_eq!(
        rendered_timer_value(&gpu.compositor, &a, "ends_in_ms"),
        string("2 min")
    );
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 2, 2);
    assert_eq!(
        [
            raster_count(&gpu.compositor, "standalone"),
            raster_count(&gpu.compositor, &a),
            raster_count(&gpu.compositor, &b)
        ],
        [1, 1, 1]
    );
    assert!(
        !gpu.compositor.widget_deadline_needs_render(&scene),
        "identical projected timer values have no frame debt"
    );
    assert!(
        gpu.draw(&mut scene).widget_rasterized.is_empty(),
        "identical steady frame"
    );
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
    clock.advance(1_000);
    assert!(gpu.compositor.widget_deadline_needs_render(&scene));
    gpu.draw(&mut scene);
    for name in ["standalone", a.as_str()] {
        assert_eq!(
            rendered_timer_value(&gpu.compositor, name, "ends_in_ms"),
            string("1:59")
        );
        assert_eq!(raster_count(&gpu.compositor, name), 2);
    }
    assert_eq!(raster_count(&gpu.compositor, &b), 1);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 2, 2);
    scene
        .publish_to_dock(
            &kind,
            dock_values("Release", 119_000),
            "agent-a",
            None,
            0,
            0,
        )
        .unwrap();
    gpu.draw(&mut scene);
    assert_eq!(raster_count(&gpu.compositor, &a), 3);
    assert_eq!(raster_count(&gpu.compositor, &b), 1);
    assert_eq!(raster_count(&gpu.compositor, "standalone"), 2);
    assert_eq!(
        scene.widget_registry.instances[&a].current_params["label"],
        string("Release")
    );
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 1, 1);
    scene.release_scope("agent-a");
    gpu.draw(&mut scene);
    assert!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .texture_entry(&a)
            .is_none()
    );
    assert!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .texture_entry(&b)
            .is_some()
    );
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
    scene.set_owner_hidden(SurfaceClasses {
        widgets: true,
        ..SurfaceClasses::NONE
    });
    clock.advance(5_000);
    assert!(!gpu.compositor.widget_deadline_needs_render(&scene));
    assert_eq!(gpu.compositor.next_widget_deadline_wall_us(&scene), None);
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    assert!(gpu.draw(&mut scene).widget_rasterized.is_empty());
    assert_eq!(raster_count(&gpu.compositor, "standalone"), 2);
    assert_eq!(raster_count(&gpu.compositor, &b), 1);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
}

#[tokio::test]
async fn dock_draws_only_on_its_accepted_display_and_parks_overflow() {
    use std::num::NonZeroU64;
    use tze_hud_compositor::renderer::frame::WindowedFrameBuild;
    use tze_hud_compositor::{DisplayLayout, DisplayRect, FrameTarget};
    use tze_hud_scene::Rect;

    let Some(mut gpu) = Gpu::with_widgets(512, 256).await else {
        return;
    };
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene = SceneGraph::new_with_clock(512.0, 256.0, clock.clone());
    let tab = scene.create_tab("Main", 0).unwrap();
    let gauge = register_bundle(
        &mut gpu.compositor,
        &mut scene,
        bundle!("gauge", ["background.svg", "fill.svg"]),
    );
    let card_svg = |color: &str| {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="52" viewBox="0 0 160 52">
                <rect width="160" height="52" fill="{color}"/>
                <text id="value" x="22" y="34" font-family="sans-serif" font-size="24">0:00</text>
                <g id="tooltip" opacity="0"><rect x="140" y="10" width="10" height="10"/></g>
            </svg>"#,
        )
        .into_bytes()
    };
    let mut bundle = unwrap_bundle(bundle!("countdown", ["card.svg", "dock.svg"]));
    // Exercise same-size default-layer updates while hidden, independent of
    // alternate descriptor changes. The adjacent fixture covers compact art.
    bundle.svg_contents = HashMap::from([("card.svg".into(), card_svg("#ff0000"))]);
    let countdown = register_loaded(&mut gpu.compositor, &mut scene, bundle);
    register_instance(
        &mut scene,
        tab,
        &gauge,
        "standalone",
        Some(relative(0.125, 0.125, 0.25, 0.25)),
        true,
    );
    publish(&mut scene, "standalone", "level", 0.25);
    let primary = DisplayRect {
        name: "PRIMARY".into(),
        rect: Rect::new(0.0, 0.0, 512.0, 256.0),
        primary: true,
    };
    let secondary = DisplayRect {
        name: "DOCK DISPLAY".into(),
        rect: Rect::new(-960.0, 83.0, 960.0, 600.0),
        primary: false,
    };
    let apply_displays = |compositor: &mut Compositor, display: DisplayRect| {
        compositor.set_display_layout(DisplayLayout::new(
            vec![
                primary.clone(),
                DisplayRect {
                    name: "MIRROR".into(),
                    ..display.clone()
                },
                display,
            ],
            &Default::default(),
        ));
    };
    apply_displays(&mut gpu.compositor, secondary.clone());
    let primary_target = FrameTarget::primary(512, 256);
    let secondary_target = FrameTarget {
        x: secondary.rect.x,
        y: secondary.rect.y,
        width: 960,
        height: 600,
        primary: false,
    };
    let accepts = [gauge.clone(), countdown.clone()];
    let project = |scene: &mut SceneGraph, display: &DisplayRect, rows| {
        let aspect_ratios = vec![(gauge.clone(), 2.0), (countdown.clone(), 160.0 / 52.0)];
        let layout = DockLayout::new(
            display.rect,
            rows,
            dock_metrics(52.0, 32.0, 8.0),
            aspect_ratios.iter().map(|(_, ratio)| *ratio),
        );
        assert!(scene.set_dock_projection(
            &accepts,
            dock_projection(&display.name, layout, 1.0, aspect_ratios),
            NonZeroU64::new(10_000).unwrap(),
        ));
    };
    let build = |c: &mut Compositor, scene: &mut SceneGraph| {
        c.prime_markdown_cache(scene);
        c.build_windowed_frame(scene, 512, 256)
    };
    let capture = |c: &mut Compositor,
                   frame: &WindowedFrameBuild,
                   target: &FrameTarget,
                   display: Option<&str>| {
        c.capture_windowed_display(frame, target, display, wgpu::TextureFormat::Rgba8UnormSrgb)
            .unwrap()
            .rgba
    };
    let signature = |c: &Compositor, frame: &WindowedFrameBuild| {
        c.display_frame_signature(frame, &secondary_target, Some(&secondary.name))
    };
    let first = build(&mut gpu.compositor, &mut scene);
    let primary_before = capture(&mut gpu.compositor, &first, &primary_target, None);

    project(&mut scene, &secondary, 2);
    scene
        .publish_to_dock(&gauge, HashMap::new(), "first", None, 0, 0)
        .unwrap();
    scene
        .publish_to_dock(
            &countdown,
            HashMap::from([(
                "ends_in_ms".into(),
                Value::Deadline(WidgetDeadline::relative(120_000)),
            )]),
            "overflow",
            None,
            2_000,
            0,
        )
        .unwrap();
    let bottom = scene
        .dock_instance("overflow", &countdown)
        .unwrap()
        .instance_name
        .clone();
    let bounds = |scene: &SceneGraph| {
        scene
            .overlay
            .widget_geometry
            .iter()
            .find(|item| item.instance_name == bottom)
            .map(|item| item.bounds)
    };
    let original_expiry = scene.widget_registry.active_publishes[&bottom][0].expires_at_wall_us;
    let initial = build(&mut gpu.compositor, &mut scene);
    assert_eq!(bounds(&scene), Some(Rect::new(-872.0, 215.0, 160.0, 52.0)));
    let entry = gpu
        .compositor
        .widget_renderer()
        .unwrap()
        .texture_entry(&bottom)
        .unwrap();
    assert_eq!((entry.width, entry.height), (160, 52));
    assert_eq!(
        capture(&mut gpu.compositor, &initial, &primary_target, None),
        primary_before
    );
    let mirrored = capture(
        &mut gpu.compositor,
        &initial,
        &secondary_target,
        Some("MIRROR"),
    );
    assert_eq!(
        mirrored,
        capture(&mut gpu.compositor, &initial, &secondary_target, None)
    );
    let selected = |c: &mut Compositor, frame: &WindowedFrameBuild| {
        capture(c, frame, &secondary_target, Some(&secondary.name))
    };
    let initial_pixels = selected(&mut gpu.compositor, &initial);
    assert_color(
        pixel_at(&initial_pixels, 960, 90, 134),
        [255, 0, 0],
        2,
        "dock card",
    );
    assert_ne!(initial_pixels, mirrored);
    let smaller = FrameTarget {
        width: 950,
        ..secondary_target
    };
    assert_eq!(
        gpu.compositor
            .display_frame_signature(&initial, &smaller, Some(&secondary.name)),
        gpu.compositor.frame_signature(&initial, &smaller),
    );
    let initial_signature = signature(&gpu.compositor, &initial);
    let surface = tze_hud_compositor::HeadlessSurface::new(&gpu.compositor.device, 960, 600);
    let present = gpu.compositor.present_windowed_display(
        &initial,
        &secondary_target,
        Some(&secondary.name),
        &surface,
    );
    assert!(present.gpu_submitted && present.signature_current);

    publish(&mut scene, "standalone", "level", 0.75);
    let ordinary_change = build(&mut gpu.compositor, &mut scene);
    assert_ne!(
        capture(&mut gpu.compositor, &ordinary_change, &primary_target, None),
        primary_before
    );
    assert_eq!(
        signature(&gpu.compositor, &ordinary_change),
        initial_signature
    );
    let mut equivalent_svg = card_svg("#ff0000");
    equivalent_svg.extend_from_slice(b"<!-- equivalent raster -->");
    gpu.compositor.widget_renderer_mut().unwrap().register_svg(
        &countdown,
        "card.svg",
        equivalent_svg,
    );
    let same_pixels = build(&mut gpu.compositor, &mut scene);
    assert_eq!(raster_count(&gpu.compositor, &bottom), 2);
    assert_eq!(signature(&gpu.compositor, &same_pixels), initial_signature);
    assert_eq!(selected(&mut gpu.compositor, &same_pixels), initial_pixels);

    clock.advance(1_000);
    assert!(gpu.compositor.widget_deadline_needs_render(&scene));
    let due = build(&mut gpu.compositor, &mut scene);
    let due_pixels = selected(&mut gpu.compositor, &due);
    assert_eq!(
        rendered_timer_value(&gpu.compositor, &bottom, "ends_in_ms"),
        string("1:59")
    );
    assert_ne!(signature(&gpu.compositor, &due), initial_signature);
    assert_ne!(
        widget_region(&due_pixels, 960, (88, 132), (20, 8, 112, 35)),
        widget_region(&initial_pixels, 960, (88, 132), (20, 8, 112, 35)),
    );
    let due_signature = signature(&gpu.compositor, &due);
    let steady = build(&mut gpu.compositor, &mut scene);
    assert_eq!(raster_count(&gpu.compositor, &bottom), 3);
    assert_eq!(signature(&gpu.compositor, &steady), due_signature);

    scene
        .set_widget_param_local(&bottom, "tooltip_visible", Value::F32(1.0))
        .unwrap();
    build(&mut gpu.compositor, &mut scene);
    assert!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .has_active_transition()
    );
    let before_overflow = raster_count(&gpu.compositor, &bottom);

    project(&mut scene, &secondary, 1);
    let overflow = build(&mut gpu.compositor, &mut scene);
    let renderer = gpu.compositor.widget_renderer().unwrap();
    assert!(renderer.texture_entry(&bottom).is_none());
    assert!(!renderer.has_active_transition());
    assert_eq!(bounds(&scene), None);
    assert_eq!(scene.next_widget_deadline_wall_us(), None);
    assert!(!gpu.compositor.widget_deadline_needs_render(&scene));
    assert_eq!(
        scene.widget_registry.active_publishes[&bottom][0].expires_at_wall_us,
        original_expiry
    );
    let parked_pixels = selected(&mut gpu.compositor, &overflow);
    assert_eq!(
        pixel_at(&parked_pixels, 960, 90, 134),
        pixel_at(&mirrored, 960, 90, 134)
    );

    clock.advance(1_000);
    gpu.compositor.widget_renderer_mut().unwrap().register_svg(
        &countdown,
        "card.svg",
        card_svg("#0000ff"),
    );
    let restyled_hidden = build(&mut gpu.compositor, &mut scene);
    assert_eq!(raster_count(&gpu.compositor, &bottom), before_overflow);
    assert_eq!(
        selected(&mut gpu.compositor, &restyled_hidden),
        parked_pixels
    );

    project(&mut scene, &secondary, 2);
    let returned = build(&mut gpu.compositor, &mut scene);
    assert_eq!(raster_count(&gpu.compositor, &bottom), before_overflow + 1);
    assert_eq!(bounds(&scene), Some(Rect::new(-872.0, 215.0, 160.0, 52.0)));
    assert_color(
        pixel_at(&selected(&mut gpu.compositor, &returned), 960, 90, 134),
        [0, 0, 255],
        2,
        "restored card reflects current art",
    );
    assert_eq!(
        rendered_timer_value(&gpu.compositor, &bottom, "ends_in_ms"),
        string("1:58")
    );

    let mut moved = secondary.clone();
    moved.rect.y += 40.0;
    apply_displays(&mut gpu.compositor, moved.clone());
    let stale = build(&mut gpu.compositor, &mut scene);
    assert_eq!(bounds(&scene), None);
    assert!(!gpu.compositor.widget_deadline_needs_render(&scene));
    assert_eq!(gpu.compositor.next_widget_deadline_wall_us(&scene), None);
    assert_eq!(raster_count(&gpu.compositor, &bottom), before_overflow + 1);
    let moved_target = FrameTarget {
        y: moved.rect.y,
        ..secondary_target
    };
    assert_eq!(
        gpu.compositor
            .display_frame_signature(&stale, &moved_target, Some(&moved.name)),
        gpu.compositor.frame_signature(&stale, &moved_target),
    );

    project(&mut scene, &primary, 2);
    let direct = gpu.render(&mut scene);
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 2, 2);
    let bounds = bounds(&scene).unwrap();
    assert!(bounds.x >= 0.0 && bounds.y > 0.0);
    direct.expect(
        bounds.x as u32 + 3,
        bounds.y as u32 + 3,
        [0, 0, 255, 255],
        2,
        "direct primary dock",
    );
    assert!(gpu.draw(&mut scene).widget_rasterized.is_empty());
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);

    clock.advance(8_000);
    assert_eq!(scene.drain_expired_widget_publications(), 2);
    assert!(scene.dock_instance("overflow", &countdown).is_none());
    assert!(gpu.draw(&mut scene).widget_rasterized.is_empty());
}

#[tokio::test]
async fn shipped_dock_fills_both_signed_display_capacities() {
    use std::num::NonZeroU64;
    use tze_hud_compositor::{DisplayLayout, DisplayRect, FrameTarget};
    use tze_hud_config::dock::{CAPTION_WIDTH_TOKEN, DEFAULT_AUTO_CLEAR_MS, ROW_HEIGHT_TOKEN};
    use tze_hud_config::raw::RawDesignTokens;
    use tze_hud_config::themes::resolve_config_tokens;
    use tze_hud_config::tokens::{effective_scale, parse_numeric};
    use tze_hud_scene::Rect;
    use tze_hud_scene::scope::scoped_namespace;
    use tze_hud_widget::loader::load_bundle_from_files;

    let Some(mut gpu) = Gpu::with_widgets(512, 256).await else {
        return;
    };
    let c = &mut gpu.compositor;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let overrides = RawDesignTokens(HashMap::from([
        ("progress.width".into(), "360".into()),
        ("progress.height".into(), "52".into()),
    ]));
    let resolved = resolve_config_tokens(&overrides.0);
    c.set_token_map(resolved.clone());
    c.init_text_renderer(format);
    let mut scene = SceneGraph::new_with_clock(512.0, 256.0, Arc::new(TestClock::new(1_000)));
    scene.create_tab("Main", 0).unwrap();

    let aspects = [
        (
            load_bundle_from_files(
                "progress-bar",
                &[
                    (
                        "widget.toml",
                        include_bytes!("../../../assets/widget_bundles/progress-bar/widget.toml"),
                    ),
                    (
                        "track.svg",
                        include_bytes!("../../../assets/widget_bundles/progress-bar/track.svg"),
                    ),
                    (
                        "fill.svg",
                        include_bytes!("../../../assets/widget_bundles/progress-bar/fill.svg"),
                    ),
                    (
                        "dock_track.svg",
                        include_bytes!(
                            "../../../assets/widget_bundles/progress-bar/dock_track.svg"
                        ),
                    ),
                    (
                        "dock_fill.svg",
                        include_bytes!("../../../assets/widget_bundles/progress-bar/dock_fill.svg"),
                    ),
                ],
                &resolved,
            ),
            (360.0, 52.0),
        ),
        (
            load_bundle_from_files(
                "countdown",
                &[
                    (
                        "widget.toml",
                        include_bytes!("../../../assets/widget_bundles/countdown/widget.toml"),
                    ),
                    (
                        "card.svg",
                        include_bytes!("../../../assets/widget_bundles/countdown/card.svg"),
                    ),
                    (
                        "dock.svg",
                        include_bytes!("../../../assets/widget_bundles/countdown/dock.svg"),
                    ),
                ],
                &resolved,
            ),
            (160.0, 52.0),
        ),
    ]
    .map(|(bundle, extent)| {
        let bundle = unwrap_bundle(bundle);
        assert_eq!(bundle.dock_authored_extent(), Some(extent));
        let alternate = builtin_dock_presentation(&bundle);
        let origin = bundle.origin.clone();
        let name = register_loaded(c, &mut scene, bundle);
        assert_eq!(
            alternate.is_some(),
            matches!(name.as_str(), "countdown" | "progress-bar")
        );
        if let Some(alternate) = alternate {
            scene
                .widget_registry
                .set_dock_presentation(&name, origin, Some(alternate));
        }
        (name, f64::from(extent.0) / f64::from(extent.1))
    });
    let accepts = aspects.clone().map(|(name, _)| name);
    let params = [
        HashMap::from([("progress".into(), Value::F32(0.5))]),
        HashMap::from([(
            "ends_in_ms".into(),
            Value::Deadline(WidgetDeadline::relative(120_000)),
        )]),
    ];
    let namespaces: Vec<_> = (0..18)
        .map(|row| scoped_namespace("dock-fixture", &format!("session-{row}")))
        .collect();
    let size = |key| parse_numeric(&resolved[key]).unwrap();
    assert_eq!(effective_scale(&resolved), 1.0);
    let registry = |scene: &SceneGraph| {
        (
            scene.widget_registry.instances.clone(),
            scene.widget_registry.active_publishes.clone(),
        )
    };

    let primary = DisplayRect {
        name: "PRIMARY".into(),
        rect: Rect::new(0.0, 0.0, 512.0, 256.0),
        primary: true,
    };
    let mut instance_names: Vec<[String; 2]> = Vec::new();
    for (name, width, height, scale, capacity, admit) in [
        ("FHD", 1920, 1080, 1.0, 13, true),
        ("UHD", 3840, 2160, 1.5, 17, true),
        ("FHD", 1920, 1080, 1.0, 13, false),
        ("UHD", 3840, 2160, 1.5, 17, false),
    ] {
        let display = Rect::new(-4000.0, 60.0, width as f32, height as f32);
        let layout = DockLayout::new(
            display,
            32,
            dock_metrics(
                size(ROW_HEIGHT_TOKEN) * scale,
                size(CAPTION_WIDTH_TOKEN) * scale,
                size("space.s") * scale,
            ),
            aspects.iter().map(|(_, aspect)| *aspect),
        );
        assert_eq!(layout.capacity, capacity, "{name} at scale {scale}");
        assert_eq!(layout.column.width, 672.0 * scale);
        assert_eq!(
            layout.scale, 1.0,
            "default dock fits without width compression"
        );
        c.set_display_layout(DisplayLayout::new(
            vec![
                primary.clone(),
                DisplayRect {
                    name: "MIRROR".into(),
                    rect: display,
                    primary: false,
                },
                DisplayRect {
                    name: name.into(),
                    rect: display,
                    primary: false,
                },
            ],
            &Default::default(),
        ));

        let before_projection = registry(&scene);
        assert!(scene.set_dock_projection(
            &accepts,
            dock_projection(name, layout, scale, aspects.to_vec()),
            NonZeroU64::new(DEFAULT_AUTO_CLEAR_MS).unwrap(),
        ));
        assert_eq!(registry(&scene), before_projection);

        if admit {
            for owner in &namespaces[instance_names.len()..capacity] {
                instance_names.push(std::array::from_fn(|index| {
                    let kind = &accepts[index];
                    scene
                        .publish_to_dock(kind, params[index].clone(), owner, None, 0, 0)
                        .unwrap();
                    scene
                        .dock_instance(owner, kind)
                        .unwrap()
                        .instance_name
                        .clone()
                }));
            }
            let accepted = registry(&scene);
            let version = (scene.version, scene.geometry_epoch);
            let refused = scene.publish_to_dock(
                &accepts[0],
                params[0].clone(),
                &namespaces[capacity],
                None,
                0,
                0,
            );
            assert_eq!(
                refused,
                Err(DockPublishError::Full),
                "{name} row {} must be refused",
                capacity + 1
            );
            assert_eq!((scene.version, scene.geometry_epoch), version);
            assert_eq!(registry(&scene), accepted);
        }
        assert_eq!(scene.dock_rows().len(), instance_names.len());
        for ((row, namespace), instances) in scene
            .dock_rows()
            .iter()
            .zip(&namespaces)
            .zip(&instance_names)
        {
            assert_eq!(&row.namespace, namespace);
            assert_eq!(row.widgets.len(), instances.len());
            for (widget, (kind, instance)) in row.widgets.iter().zip(accepts.iter().zip(instances))
            {
                assert_eq!(
                    (&widget.widget_type, &widget.instance_name),
                    (kind, instance)
                );
            }
        }

        c.prime_markdown_cache(&scene);
        let frame = c.build_windowed_frame(&mut scene, 512, 256);
        let drawn = &scene.overlay.widget_geometry;
        assert_eq!(
            drawn.len(),
            2 * capacity,
            "{name} two drawable cards per row"
        );
        // The draw list snaps to physical pixels. The column's percentage
        // anchor can place its top and bottom between two pixels.
        let column = layout.column;
        let top = column.y.floor();
        let pixel_column = Rect::new(
            column.x,
            top,
            column.width,
            (column.y + column.height).ceil() - top,
        );
        let mut bottom = top;
        for instances in &instance_names[..capacity] {
            let [progress, countdown] = instances.each_ref().map(|instance| {
                let bounds = drawn
                    .iter()
                    .find(|card| &card.instance_name == instance)
                    .unwrap()
                    .bounds;
                assert!(bounds.is_within(&pixel_column) && bounds.is_within(&display));
                assert_eq!(bounds.height, 52.0 * scale);
                bounds
            });
            assert_eq!(progress.x, layout.column.x + (136.0 + 8.0) * scale);
            assert_eq!(progress.width, 360.0 * scale);
            assert_eq!(countdown.x, progress.x + progress.width + 8.0 * scale);
            assert_eq!(countdown.width, 160.0 * scale);
            assert_eq!(countdown.y, progress.y);
            assert!(progress.y >= bottom, "{name} rows overlap or reordered");
            bottom = progress.y + progress.height;
        }

        if admit {
            let target = FrameTarget {
                x: display.x,
                y: display.y,
                width,
                height,
                primary: false,
            };
            let [pixels, blank] = [name, "MIRROR"].map(|output| {
                let capture = c
                    .capture_windowed_display(&frame, &target, Some(output), format)
                    .unwrap();
                assert_eq!((capture.width, capture.height), (width, height));
                capture.rgba
            });
            for card in drawn {
                let origin = (
                    (card.bounds.x - display.x + card.bounds.width * 0.75) as u32,
                    (card.bounds.y - display.y + card.bounds.height * 0.5) as u32,
                );
                let patch = (0, 0, 12, 12);
                let visible = widget_region(&pixels, width, origin, patch);
                let background = widget_region(&blank, width, origin, patch);
                let changed = visible
                    .iter()
                    .zip(&background)
                    .filter(|(a, b)| a != b)
                    .count();
                assert!(
                    changed > 72,
                    "{name} {} changed only {changed}/144 card pixels",
                    card.instance_name
                );
            }
            eprintln!("dock capacity proof {width}x{height} at {scale}x: {capacity} visible rows");
        }
    }
}

#[tokio::test]
async fn widget_param_update_rasterizes_only_that_instance() {
    let Some(mut gpu) = Gpu::with_widgets(512, 256).await else {
        return;
    };

    let mut scene = SceneGraph::new(512.0, 256.0);
    let tab = scene.create_tab("Main", 0).unwrap();
    for (bundle, instance) in [
        (
            bundle!("gauge", ["background.svg", "fill.svg"]),
            "main-gauge",
        ),
        (
            bundle!(
                "progress-bar",
                ["track.svg", "fill.svg", "dock_track.svg", "dock_fill.svg"]
            ),
            "main-progress",
        ),
    ] {
        let name = register_bundle(&mut gpu.compositor, &mut scene, bundle);
        register_instance(&mut scene, tab, &name, instance, None, false);
    }

    let counts = |c: &Compositor| {
        (
            raster_count(c, "main-gauge"),
            raster_count(c, "main-progress"),
        )
    };
    publish(&mut scene, "main-gauge", "level", 0.25);
    publish(&mut scene, "main-progress", "progress", 0.25);
    for (level_update, expected, rasterized) in [
        (None, (1, 1), &["main-gauge", "main-progress"][..]),
        (Some(0.75), (2, 1), &["main-gauge"][..]),
        (None, (2, 1), &[][..]),
    ] {
        if let Some(level) = level_update {
            publish(&mut scene, "main-gauge", "level", level);
        }
        let mut frame = gpu.draw(&mut scene);
        frame.widget_rasterized.sort_unstable();
        assert_eq!(counts(&gpu.compositor), expected);
        assert_eq!(frame.widget_rasterized, rasterized);
        #[cfg(feature = "dev-mode")]
        assert_widget_work(
            &mut gpu.compositor,
            rasterized.len() as u64,
            rasterized.len() as u64,
        );
    }
    #[cfg(feature = "dev-mode")]
    {
        // A real raster admission failure must count the entered invocation,
        // while recording no RGBA submission. Keep the live per-instance and
        // FrameTelemetry attempt observations independent of upload success.
        let ledger = widget_ledger(0);
        gpu.compositor.set_resident_ledger(ledger.clone());
        publish(&mut scene, "main-gauge", "level", 0.5);
        let denied = gpu.draw(&mut scene);
        assert_widget_work(&mut gpu.compositor, 1, 0);
        assert_eq!(counts(&gpu.compositor), (3, 1));
        assert_eq!(denied.widget_rasterized, ["main-gauge"]);
        assert_eq!(ledger.snapshot().class_denial_count, 1);
        assert!(gpu.compositor.take_work_counts().is_none());
    }

    // The original observations, including zero-quota denial, are complete.
    // Reset only this fixture's ledger/renderer; the status section has its own
    // bounded admission and fresh texture/raster-count baseline on the same GPU.
    gpu.compositor
        .set_resident_ledger(widget_ledger(1024 * 1024));
    gpu.compositor
        .init_widget_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut status_scene = SceneGraph::new(512.0, 256.0);
    let tab = status_scene.create_tab("Status", 0).unwrap();
    let name = register_bundle(
        &mut gpu.compositor,
        &mut status_scene,
        bundle!("status-indicator", ["indicator.svg"]),
    );
    register_instance(
        &mut status_scene,
        tab,
        &name,
        "status-matrix",
        Some(relative(
            32.0 / 512.0,
            32.0 / 256.0,
            320.0 / 512.0,
            124.0 / 256.0,
        )),
        false,
    );
    let region = |pixels: &[u8], local| widget_region(pixels, 512, (32, 32), local);
    let clean = gpu.draw(&mut status_scene);
    assert!(clean.widget_rasterized.is_empty());
    let baseline = gpu.pixels();
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
    let draw_status =
        |gpu: &mut Gpu,
         scene: &mut SceneGraph,
         (status, label, reason, tooltip): (&str, &str, &str, f32)| {
            scene
                .set_widget_param_local("status-matrix", "tooltip_visible", Value::F32(tooltip))
                .unwrap();
            publish_params(
                scene,
                "status-matrix",
                "agent-a",
                0,
                [
                    ("status", enumeration(status)),
                    ("label", string(label)),
                    ("reason", string(reason)),
                ],
            );
            let before = raster_count(&gpu.compositor, "status-matrix");
            assert_eq!(gpu.draw(scene).widget_rasterized, ["status-matrix"]);
            #[cfg(feature = "dev-mode")]
            assert_widget_work(&mut gpu.compositor, 1, 1);
            assert_eq!(raster_count(&gpu.compositor, "status-matrix"), before + 1);
            gpu.pixels()
        };
    let tile = (
        token_rgb("color.surface.container.low"),
        token_number("opacity.surface"),
    );
    let tooltip_roi = (0, 48, 320, 76);
    let badge_roi = (0, 0, 100, 40);
    let pill_reason = (106, 8, 200, 24);
    let glyph_roi = (7, 10, 20, 20);
    let [panel, label, reason] = [(24, 52, 260, 3), (32, 63, 200, 18), (16, 92, 280, 16)];
    let badge_rgb = |at, layers: &[([u8; 3], f64)]| {
        expected_badge_pixel(layers, region(&baseline, at)[0])[..3]
            .try_into()
            .unwrap()
    };

    // The bundle tests check every discrete mapping. Give each actual theme
    // one independent authored pixel oracle and compare the same status glyph
    // across two themes. The gesture suite owns pointer dwell and leave.
    let [_minimal, system, friendly, mut previous] = [
        ("minimal", "away", "color.caution", (17, 20, 1, 1), 1.0),
        ("system", "online", "color.success", (17, 12, 1, 1), 0.22),
        ("friendly", "online", "color.success", (17, 12, 1, 1), 0.22),
        (
            "friendly",
            "offline",
            "color.on_surface.variant",
            (17, 12, 1, 1),
            0.22,
        ),
    ]
    .map(|(theme, status, color, marker, opacity)| {
        let instance = configured_instance(
            &status_scene.widget_registry.definitions["status-indicator"],
            tab,
            "status-matrix",
            serde_json::json!({"theme": theme}),
        );
        status_scene
            .widget_registry
            .instances
            .get_mut("status-matrix")
            .unwrap()
            .current_params
            .insert("theme".into(), instance.current_params["theme"].clone());
        let frame = draw_status(
            &mut gpu,
            &mut status_scene,
            (status, "READY", "ALL SYSTEMS GO", 0.0),
        );
        for sample in [(35, 5, 1, 1), (285, 5, 1, 1)] {
            assert_color(
                region(&frame, sample)[0],
                badge_rgb(sample, &[tile]),
                2,
                theme,
            );
        }
        let actual = region(&frame, marker)[0];
        assert_eq!(actual[3], 255);
        assert_color(
            actual,
            badge_rgb(marker, &[tile, (token_rgb(color), opacity)]),
            4,
            status,
        );
        assert_eq!(region(&frame, tooltip_roi), region(&baseline, tooltip_roi));
        frame
    });
    assert_ne!(
        region(&system, glyph_roi),
        region(&friendly, glyph_roi),
        "owner theme produces a distinct glyph"
    );
    let idle_rasters = raster_count(&gpu.compositor, "status-matrix");
    assert!(gpu.draw(&mut status_scene).widget_rasterized.is_empty());
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);
    assert_eq!(raster_count(&gpu.compositor, "status-matrix"), idle_rasters);
    assert_eq!(gpu.pixels(), previous);

    let badge = region(&previous, badge_roi);
    let panel_color = (token_rgb("color.surface.container.highest"), 1.0);
    for (caption, message, visible, changes) in [
        ("READY", "ALL SYSTEMS GO", 1.0, [true, true]),
        ("PAUSED", "ALL SYSTEMS GO", 1.0, [true, false]),
        ("PAUSED", "AWAITING OPERATOR", 1.0, [false, true]),
        ("PAUSED", "AWAITING OPERATOR", 0.0, [true, true]),
    ] {
        let frame = draw_status(
            &mut gpu,
            &mut status_scene,
            ("offline", caption, message, visible),
        );
        assert_eq!(region(&frame, badge_roi), badge, "tooltip preserves badge");
        assert_eq!(
            [label, reason].map(|roi| region(&frame, roi) != region(&previous, roi)),
            changes
        );
        if visible == 0.0 {
            assert_eq!(region(&frame, tooltip_roi), region(&baseline, tooltip_roi));
            assert_eq!(region(&frame, pill_reason), region(&previous, pill_reason));
        } else {
            assert_ne!(region(&frame, panel), region(&baseline, panel));
            for roi in [label, reason] {
                let background = badge_rgb(roi, &[panel_color]);
                assert!(
                    region(&frame, roi).iter().any(|pixel| {
                        pixel[..3]
                            .iter()
                            .zip(background)
                            .all(|(got, base)| i16::from(*got) - i16::from(base) >= 64)
                    }),
                    "missing readable glyphs in {roi:?}"
                );
            }
        }
        previous = frame;
    }
    let long = draw_status(
        &mut gpu,
        &mut status_scene,
        ("offline", "PAUSED", &"W".repeat(160), 0.0),
    );
    assert_ne!(region(&long, pill_reason), region(&previous, pill_reason));
    let inset = (307, 8, 12, 24);
    assert_eq!(
        region(&long, inset),
        region(&previous, inset),
        "reason stays inside its clip"
    );
    status_scene
        .clear_widget_for_publisher("status-matrix", "agent-a")
        .unwrap();
    assert!(gpu.draw(&mut status_scene).widget_rasterized.is_empty());
    assert_eq!(gpu.pixels(), baseline, "clear removes the status texture");
    #[cfg(feature = "dev-mode")]
    assert_widget_work(&mut gpu.compositor, 0, 0);

    assert_shipped_severity_pixels(&mut gpu);
}

fn assert_shipped_severity_pixels(gpu: &mut Gpu) {
    for (bundle, level, width, height, sample) in [
        (
            bundle!("gauge", ["background.svg", "fill.svg"]),
            "level",
            128.0,
            132.0,
            (98, 56),
        ),
        (
            bundle!(
                "progress-bar",
                ["track.svg", "fill.svg", "dock_track.svg", "dock_fill.svg"]
            ),
            "progress",
            320.0,
            50.0,
            (100, 37),
        ),
    ] {
        let mut scene = SceneGraph::new(512.0, 256.0);
        let name = register_bundle(&mut gpu.compositor, &mut scene, bundle);
        let tab = scene.create_tab("Severity", 0).unwrap();
        let definition = scene.widget_registry.definitions[&name].clone();
        let mut paint = |scene: &mut SceneGraph, params: &[(&'static str, Value)]| {
            publish_params(scene, &name, "model", 0, params.iter().cloned());
            gpu.render_pixels(scene)
        };
        let mut default_severity_frames = HashMap::new();
        for owner in [false, true] {
            let (initial, fill) = if owner {
                (
                    serde_json::json!({ "fill_color": [12, 210, 123, 255] }),
                    [12, 210, 123],
                )
            } else {
                (serde_json::json!({}), token_rgb("color.primary"))
            };
            let mut scene = scene.clone();
            let mut instance = configured_instance(&definition, tab, &name, initial);
            instance.geometry_override = Some(relative(0.0, 0.0, width / 512.0, height / 256.0));
            scene.widget_registry.register_instance(instance);
            if level == "progress" {
                let at = |pixels: &[u8], roi| widget_region(pixels, 512, (0, 0), roi);
                let track = token_rgb("color.surface.container.low");
                let mut last_readout = Vec::new();
                for (progress, fill_to) in [(0.0, 15), (0.5, 160), (1.0, 305)] {
                    let pixels = paint(
                        &mut scene,
                        &[(level, Value::F32(progress)), ("label", string(""))],
                    );
                    for x in [18, 155, 165, 301] {
                        let expected = if x < fill_to { fill } else { track };
                        assert_color(
                            pixel_at(&pixels, 512, x, 37),
                            expected,
                            4,
                            format_args!("progress={progress}, x={x}"),
                        );
                    }
                    let text = at(&pixels, (270, 10, 35, 16));
                    assert!(
                        text.iter()
                            .any(|p| p[..3].iter().all(|&channel| channel > 128))
                    );
                    assert_ne!(text, last_readout, "readout updates when progress changes");
                    last_readout = text;
                    let long = paint(&mut scene, &[("label", string("W".repeat(32)))]);
                    for (roi, stable) in [
                        ((270, 10, 50, 16), true),  // Includes the percentage and right inset.
                        ((320, 0, 192, 50), true),  // Outside the progress card.
                        ((15, 10, 220, 16), false), // Visible label text.
                    ] {
                        assert_eq!(
                            at(&long, roi) == at(&pixels, roi),
                            stable,
                            "long label at {roi:?}, progress={progress}, owner={owner}"
                        );
                    }
                }
            }
            let mut info_frame = None;
            for (severity, expected) in [
                ("info", fill),
                ("warning", token_rgb("color.caution")),
                ("error", token_rgb("color.error")),
                ("info", fill),
            ] {
                let pixels = paint(
                    &mut scene,
                    &[
                        (level, Value::F32(0.75)),
                        ("severity", enumeration(severity)),
                        ("label", string("")),
                    ],
                );
                assert_color(
                    pixel_at(&pixels, 512, sample.0, sample.1),
                    expected,
                    2,
                    format_args!("owner={owner} severity={severity}"),
                );
                if severity == "info" {
                    if let Some(first) = &info_frame {
                        assert!(pixels == *first, "{name}: info frame must return unchanged");
                    } else {
                        info_frame = Some(pixels);
                    }
                } else if owner {
                    assert!(
                        pixels == default_severity_frames[severity],
                        "{name}/{severity}: owner info fill changed non-info pixels, including rounded edges"
                    );
                } else {
                    default_severity_frames.insert(severity, pixels);
                }
            }
        }
    }
}

/// Owner hiding (control panel, CP-6): while widgets are hidden a publish
/// costs no raster or upload and nothing is drawn; showing them again
/// rasterizes the newest parameters once and draws them directly, even when
/// they were published with a transition.
#[tokio::test]
async fn hidden_widgets_do_no_raster_work_and_draw_nothing() {
    use tze_hud_scene::graph::SurfaceClasses;

    let Some(mut gpu) = Gpu::with_widgets(512, 256).await else {
        return;
    };
    let (mut scene, tab, name) = gauge_scene(&mut gpu.compositor);
    register_instance(&mut scene, tab, &name, "main-gauge", None, false);
    let count = |c: &Compositor| raster_count(c, "main-gauge");
    // The frame with no published widget: what "nothing drawn" looks like.
    let empty = gpu.render_pixels(&mut scene);

    // What the newest value (0.75) looks like when published directly.
    publish(&mut scene, "main-gauge", "level", 0.75);
    let at_075 = gpu.render_pixels(&mut scene);
    assert!(at_075 != empty, "the gauge draws");

    publish(&mut scene, "main-gauge", "level", 0.25);
    gpu.draw(&mut scene);
    assert_eq!(count(&gpu.compositor), 2);

    scene.set_owner_hidden(SurfaceClasses {
        widgets: true,
        ..SurfaceClasses::NONE
    });
    // Published with a transition while hidden.
    publish_params(
        &mut scene,
        "main-gauge",
        "agent-a",
        500,
        [("level", Value::F32(0.75))],
    );
    let hidden = gpu.draw(&mut scene);
    assert_eq!(count(&gpu.compositor), 2, "no raster while hidden");
    assert!(hidden.widget_rasterized.is_empty());
    assert!(gpu.pixels() == empty, "nothing drawn while hidden");

    scene.set_owner_hidden(SurfaceClasses::NONE);
    let shown = gpu.draw(&mut scene);
    assert_eq!(count(&gpu.compositor), 3, "one raster of the newest params");
    assert_eq!(shown.widget_rasterized, ["main-gauge"]);
    assert!(
        !gpu.compositor
            .widget_renderer()
            .unwrap()
            .has_active_transition(),
        "showing snaps: no transition from the value drawn before hiding"
    );
    // Raster rounding varies by one step; a transition starting from the
    // pre-hide 0.25 would differ by whole fill colors.
    let again = gpu.pixels();
    let max_step = again
        .iter()
        .zip(&at_075)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(
        max_step <= 2,
        "drawn again at the newest value (max channel step {max_step})"
    );
}

#[tokio::test]
async fn widget_raster_is_invalidated_by_size_and_source_changes() {
    let Some(mut gpu) = Gpu::with_widgets(512, 264).await else {
        return;
    };
    let bundle = unwrap_bundle(bundle!("gauge", ["background.svg", "fill.svg"]));
    let mut scene = SceneGraph::new(512.0, 264.0);
    let tab = scene.create_tab("Main", 0).unwrap();
    let mut source = bundle.svg_contents["fill.svg"].clone();
    let name = register_loaded(&mut gpu.compositor, &mut scene, bundle);
    let at = |x_pct, s: f32| relative(x_pct, 0.0, 0.25 * s, 0.5 * s);
    register_instance(&mut scene, tab, &name, "g", Some(at(0.1, 1.0)), false);
    publish(&mut scene, "g", "level", 0.5);
    let check = |gpu: &mut Gpu, scene: &mut SceneGraph, (rastered, count, w, h)| {
        let frame = gpu.draw(scene);
        let c = &gpu.compositor;
        let expected: &[&str] = if rastered { &["g"] } else { &[] };
        assert_eq!(frame.widget_rasterized, expected);
        let t = c.widget_renderer().unwrap().texture_entry("g").unwrap();
        assert_eq!((raster_count(c, "g"), t.width, t.height), (count, w, h));
    };

    check(&mut gpu, &mut scene, (true, 1, 128, 132));
    assert!(scene.set_widget_geometry("g", at(0.5, 1.0)));
    check(&mut gpu, &mut scene, (false, 1, 128, 132));
    assert!(scene.set_widget_geometry("g", at(0.5, 2.0)));
    check(&mut gpu, &mut scene, (true, 2, 256, 264));
    // A tall stale config box (108x264) fits its raster to the 128:132 viewBox.
    assert!(scene.set_widget_geometry("g", relative(0.0, 0.0, 108.0 / 512.0, 1.0)));
    check(&mut gpu, &mut scene, (true, 3, 108, 111));
    assert!(!scene.set_widget_geometry("missing", at(0.0, 0.5)));

    let register = |c: &mut Compositor, bytes| {
        c.widget_renderer_mut()
            .unwrap()
            .register_svg(&name, "fill.svg", bytes);
    };
    register(&mut gpu.compositor, source.clone());
    check(&mut gpu, &mut scene, (false, 3, 108, 111));
    source.extend_from_slice(b"<!-- restyled -->");
    register(&mut gpu.compositor, source);
    check(&mut gpu, &mut scene, (true, 4, 108, 111));
    check(&mut gpu, &mut scene, (false, 4, 108, 111));
}

/// Render gauges sharing one box (each `(instance, level)`) in a fresh scene
/// and read the frame back.
fn overlapping_gauges_frame(gpu: &mut Gpu, gauges: &[(&str, f32)]) -> Vec<u8> {
    let (mut scene, tab, name) = gauge_scene(&mut gpu.compositor);
    let at = relative(0.1, 0.1, 0.25, 0.5);
    for &(instance, level) in gauges {
        register_instance(&mut scene, tab, &name, instance, Some(at), false);
        publish(&mut scene, instance, "level", level);
    }
    gpu.render_pixels(&mut scene)
}

/// Every widget shares one z-order, so overlapping widgets stack by instance
/// name on every frame and every run, independent of the instance map's
/// iteration order (a `HashMap`, reseeded per scene).
#[tokio::test]
async fn overlapping_widgets_stack_by_instance_name() {
    let Some(mut gpu) = Gpu::with_widgets(512, 256).await else {
        return;
    };
    let mut frame = |gauges: &[(&str, f32)]| overlapping_gauges_frame(&mut gpu, gauges);
    let full = frame(&[("b", 1.0)]);
    let empty = frame(&[("b", 0.0)]);
    // Probe the ring's solid foreground/track interiors, with a clear
    // reference contrast through all four neighbours. Tiny differences from
    // antialiased percent glyphs cannot decide which widget is on top.
    let (w, h) = (512usize, 256usize);
    let differs = |x: usize, y: usize| {
        let i = (y * w + x) * 4;
        full[i..i + 3]
            .iter()
            .zip(&empty[i..i + 3])
            .any(|(a, b)| a.abs_diff(*b) >= 64)
    };
    let probe: Vec<usize> = (1..h - 1)
        .flat_map(|y| (1..w - 1).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            differs(x, y)
                && differs(x - 1, y)
                && differs(x + 1, y)
                && differs(x, y - 1)
                && differs(x, y + 1)
        })
        .map(|(x, y)| (y * w + x) * 4)
        .collect();
    assert!(!probe.is_empty(), "a full and an empty gauge must differ");
    // Each probe pixel must be nearer the expected gauge's colour than the
    // other's: a rounded track corner blends slightly differently over one
    // card than over two, but full and empty differ by ~80 per channel.
    let distance = |a: &[u8], b: &[u8]| -> u32 {
        a.iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(*y)))
            .sum()
    };
    let shows = |frame: &[u8], expected: &[u8], other: &[u8]| {
        probe.iter().all(|&i| {
            let px = &frame[i..i + 4];
            distance(px, &expected[i..i + 4]) < distance(px, &other[i..i + 4])
        })
    };
    for (b_level, expected, other) in [(1.0, &full, &empty), (0.0, &empty, &full)] {
        let mut gauges = [("a", 1.0 - b_level), ("b", b_level)];
        for _ in 0..2 {
            assert!(
                shows(&frame(&gauges), expected, other),
                "b draws over a: {gauges:?}"
            );
            gauges.reverse();
        }
    }
}

use std::sync::Arc;
use tze_hud_scene::{TestClock, WidgetDeadline, graph::SurfaceClasses};
use tze_hud_telemetry::FrameTelemetry;

fn timer_scene() -> (SceneGraph, Arc<TestClock>, SceneId) {
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene = SceneGraph::new_with_clock(360.0, 124.0, clock.clone());
    let tab = scene.create_tab("Bundles", 0).unwrap();
    (scene, clock, tab)
}

fn rendered_timer_value(c: &Compositor, widget: &str, parameter: &str) -> Value {
    let renderer = c.widget_renderer().unwrap();
    let entry = renderer.texture_entry(widget).unwrap();
    entry.last_rendered_params[parameter].clone()
}

#[track_caller]
fn draw_deadline_frame(gpu: &mut Gpu, scene: &mut SceneGraph, due: bool) -> FrameTelemetry {
    assert_eq!(gpu.compositor.widget_deadline_needs_render(scene), due);
    gpu.draw(scene)
}

/// Real shipped bundle pixels, semantic color tokens and countdown raster work.
/// TestClock advances wall time; no host timer or synthetic SVG is the oracle.
fn assert_countdown_kpi_and_stepper_contracts(gpu: &mut Gpu) {
    let (mut scene, clock, tab) = timer_scene();
    for loaded in [
        bundle!("countdown", ["card.svg", "dock.svg"]),
        bundle!("kpi", ["card.svg"]),
        bundle!("stepper", ["card.svg"]),
    ] {
        let name = register_bundle(&mut gpu.compositor, &mut scene, loaded);
        register_instance(&mut scene, tab, &name, &name, Some(FULL_FRAME), true);
    }
    let publish = |scene: &mut SceneGraph, name, params: &[(&'static str, Value)]| {
        publish_params(scene, name, "agent", 200, params.iter().cloned());
    };
    let dot_at = |pixels: &[u8], dot: u32, dy: i32, token| {
        assert_color(
            pixel_at(pixels, 360, 20 + dot * 29, (54 + dy) as u32),
            token_rgb(token),
            8,
            format_args!("{token} at step {dot} dy={dy}"),
        );
    };
    publish(
        &mut scene,
        "stepper",
        &[
            ("step", Value::F32(2.0)),
            ("total", Value::F32(5.0)),
            ("state", enumeration("blocked")),
        ],
    );
    let blocked = gpu.render_pixels(&mut scene);
    let mut step_readouts = Vec::new();
    for (step, active) in [(2.0, 1), (7.0, 4)] {
        publish(&mut scene, "stepper", &[("step", Value::F32(step))]);
        gpu.draw(&mut scene);
        clock.advance(201);
        let pixels = gpu.render_pixels(&mut scene);
        if active == 1 {
            assert!(
                pixels == blocked,
                "republishing the same whole step changes no pixel"
            );
        }
        step_readouts.push(widget_region(&pixels, 360, (0, 0), (295, 10, 52, 22)));
        for dot in 0..5 {
            match dot.cmp(&active) {
                std::cmp::Ordering::Less => dot_at(&pixels, dot, -4, "color.primary"),
                std::cmp::Ordering::Equal => dot_at(&pixels, dot, 0, "color.caution"),
                std::cmp::Ordering::Greater => {
                    // Empty step is a hollow high-contrast ring (on_surface.variant rim).
                    let rim = widget_region(&pixels, 360, (0, 0), (14 + dot * 29, 47, 12, 3));
                    let v = token_rgb("color.on_surface.variant");
                    assert!(
                        rim.iter().any(|p| p[0] + 20 >= v[0] && p[2] + 20 >= v[2]),
                        "remaining step {dot} must draw high-contrast hollow ring"
                    );
                }
            }
        }
    }
    assert_ne!(
        step_readouts[0], step_readouts[1],
        "stepper must render numeric step/total readout"
    );
    let mut state_patches = Vec::new();
    for (state, dy, token) in [
        ("active", 0, "color.primary"),
        ("blocked", 0, "color.caution"),
        ("done", -4, "color.success"),
    ] {
        publish(&mut scene, "stepper", &[("state", enumeration(state))]);
        let pixels = gpu.render_pixels(&mut scene);
        dot_at(&pixels, 4, dy, token);
        if state == "blocked" {
            assert_color(
                pixel_at(&pixels, 360, 20 + 4 * 29 - 5, 49),
                token_rgb("color.surface.container.high"),
                12,
                format_args!("blocked triangle corner"),
            );
        }
        state_patches.push(widget_region(&pixels, 360, (0, 0), (126, 44, 20, 20)));
    }
    assert_ne!(state_patches[0], state_patches[1]);
    assert_ne!(state_patches[1], state_patches[2]);
    assert_ne!(state_patches[0], state_patches[2]);
    scene
        .clear_widget_for_publisher("stepper", "agent")
        .unwrap();
    publish(
        &mut scene,
        "kpi",
        &[
            ("value", string("3 fail")),
            ("label", string("Tests")),
            ("trend", enumeration("down")),
            ("severity", enumeration("error")),
        ],
    );
    let failure = gpu.render_pixels(&mut scene);
    let glyph = widget_region(&failure, 360, (0, 0), (310, 40, 20, 22));
    let error = token_rgb("color.error");
    assert!(
        glyph
            .iter()
            .any(|pixel| (0..3).all(|c| pixel[c].abs_diff(error[c]) <= 5)),
        "down path must use error token"
    );
    publish(
        &mut scene,
        "kpi",
        &[("value", string("")), ("trend", enumeration("up"))],
    );
    let changed = gpu.render_pixels(&mut scene);
    assert_ne!(
        widget_region(&failure, 360, (0, 0), (16, 40, 160, 24)),
        widget_region(&changed, 360, (0, 0), (16, 40, 160, 24)),
        "3 fail must produce text pixels"
    );
    assert_ne!(
        glyph,
        widget_region(&changed, 360, (0, 0), (310, 40, 20, 22)),
        "down differs from up"
    );
    scene.clear_widget_for_publisher("kpi", "agent").unwrap();
    let clean = gpu.render_pixels(&mut scene);
    let clear_pixel = pixel_at(&clean, 360, 0, 0);
    let remaining = |ms| ("ends_in_ms", Value::Deadline(WidgetDeadline::relative(ms)));
    publish(
        &mut scene,
        "countdown",
        &[remaining(300_000), ("severity", enumeration("error"))],
    );
    assert!(gpu.compositor.widget_deadline_needs_render(&scene));
    let five = gpu.render_pixels(&mut scene);
    let rendered_text = |c: &Compositor| rendered_timer_value(c, "countdown", "ends_in_ms");
    let count = |c: &Compositor| raster_count(c, "countdown");
    assert_eq!(rendered_text(&gpu.compositor), string("5 min"));
    let initial_rasters = count(&gpu.compositor);
    assert!(!gpu.compositor.has_inflight_animation(&scene));
    clock.advance(59_999);
    let early = draw_deadline_frame(gpu, &mut scene, false);
    assert!(early.widget_rasterized.is_empty());
    assert_eq!(count(&gpu.compositor), initial_rasters);
    clock.advance(1);
    let due = draw_deadline_frame(gpu, &mut scene, true);
    assert_eq!(due.widget_rasterized, ["countdown"]);
    assert_eq!(rendered_text(&gpu.compositor), string("4 min"));
    assert_eq!(count(&gpu.compositor), initial_rasters + 1);

    // The windowed idle-gate harness separately covers pause and resume.
    scene.set_owner_hidden(SurfaceClasses {
        widgets: true,
        ..SurfaceClasses::NONE
    });
    clock.advance(60_000);
    assert_eq!(gpu.compositor.next_widget_deadline_wall_us(&scene), None);
    let hidden = draw_deadline_frame(gpu, &mut scene, false);
    assert!(hidden.widget_rasterized.is_empty());
    assert_eq!(count(&gpu.compositor), initial_rasters + 1);

    scene.set_owner_hidden(SurfaceClasses::NONE);
    let shown = draw_deadline_frame(gpu, &mut scene, true);
    assert_eq!(shown.widget_rasterized, ["countdown"]);
    assert_eq!(rendered_text(&gpu.compositor), string("3 min"));
    assert_eq!(count(&gpu.compositor), initial_rasters + 2);
    assert!(!gpu.compositor.has_inflight_animation(&scene));

    clock.advance(180_000);
    let zero = gpu.render_pixels(&mut scene);
    assert_eq!(rendered_text(&gpu.compositor), string("0:00"));
    assert_eq!(gpu.compositor.next_widget_deadline_wall_us(&scene), None);
    assert_ne!(five, zero);
    // Small text may have no fully opaque glyph pixel. Its brightest red
    // pixel must still match the error token at nontrivial mask coverage,
    // independently composited over the shipped card and clean frame.
    let readout = widget_region(&zero, 360, (0, 0), (16, 40, 160, 24));
    let actual = readout.iter().max_by_key(|pixel| pixel[0]).unwrap();
    let tile = (
        token_rgb("color.surface.container.high"),
        token_number("opacity.surface"),
    );
    assert!(
        (32..=255).any(|coverage| {
            let expected =
                expected_badge_pixel(&[tile, (error, f64::from(coverage) / 255.0)], clear_pixel);
            (0..3).all(|c| actual[c].abs_diff(expected[c]) <= 4)
        }),
        "zero retains its severity at antialiased coverage: {actual:?}"
    );
    publish(&mut scene, "countdown", &[remaining(90_000)]);
    let next_deadline = gpu.compositor.next_widget_deadline_wall_us(&scene);
    assert!(next_deadline.is_some());
    let instances = &mut scene.widget_registry.instances;
    let countdown = instances.get_mut("countdown").unwrap();
    countdown.geometry_override = Some(relative(0.0, 0.0, 0.0, 1.0));
    assert_eq!(gpu.compositor.next_widget_deadline_wall_us(&scene), None);
    assert!(!gpu.compositor.widget_deadline_needs_render(&scene));
    gpu.draw(&mut scene);
    let renderer = gpu.compositor.widget_renderer().unwrap();
    assert!(renderer.texture_entry("countdown").is_none());
}

/// The elapsed timer rasterizes once per display change and never between
/// (per second, then per minute), and its longest strings fit the card.
#[tokio::test]
async fn elapsed_rasterizes_once_per_display_change_and_fits_its_longest_strings() {
    let Some(mut gpu) = Gpu::with_widgets(360, 124).await else {
        return;
    };
    assert_countdown_kpi_and_stepper_contracts(&mut gpu);
    gpu.compositor
        .init_widget_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let (mut scene, clock, tab) = timer_scene();
    let elapsed = bundle!("elapsed", ["card.svg"]);
    let name = register_bundle(&mut gpu.compositor, &mut scene, elapsed);
    register_instance(&mut scene, tab, &name, &name, Some(FULL_FRAME), true);
    let start = |scene: &mut SceneGraph, ago_ms| {
        publish_params(
            scene,
            "elapsed",
            "agent",
            0,
            [
                (
                    "started_ms_ago",
                    Value::Deadline(WidgetDeadline::relative(ago_ms)),
                ),
                ("label", string("Tests")),
            ],
        );
    };
    let count = |c: &Compositor| raster_count(c, "elapsed");
    let shown = |c: &Compositor| rendered_timer_value(c, "elapsed", "started_ms_ago");
    for (start_ms, before, after, boundary) in [
        (0, "0:00", "0:01", 1_000),
        (180_000, "3 min", "4 min", 60_000),
    ] {
        start(&mut scene, start_ms);
        gpu.draw(&mut scene);
        assert_eq!(shown(&gpu.compositor), string(before));
        assert!(!gpu.compositor.has_inflight_animation(&scene));
        let before_count = count(&gpu.compositor);
        clock.advance(boundary - 1);
        draw_deadline_frame(&mut gpu, &mut scene, false);
        assert_eq!(count(&gpu.compositor), before_count);
        clock.advance(1);
        draw_deadline_frame(&mut gpu, &mut scene, true);
        assert_eq!(
            (count(&gpu.compositor), shown(&gpu.compositor)),
            (before_count + 1, string(after))
        );
    }
    // The longest strings stay inside the card with its 16 px inset.
    for (ago_ms, expected) in [(86_340_000, "23 h 59"), (86_400_000, "1 d 00 h")] {
        start(&mut scene, ago_ms);
        gpu.draw(&mut scene);
        assert_eq!(shown(&gpu.compositor), string(expected));
    }
    clock.advance(99 * 24 * 3_600_000);
    gpu.draw(&mut scene);
    assert_eq!(shown(&gpu.compositor), string("99 d 23 h"));
    assert_eq!(
        gpu.compositor.next_widget_deadline_wall_us(&scene),
        None,
        "held"
    );
    let pixels = gpu.pixels();
    let primary = token_rgb("color.primary");
    let ink = |x: u32| {
        widget_region(&pixels, 360, (0, 0), (x, 40, 1, 24))
            .iter()
            .any(|p| (0..3).all(|c| p[c].abs_diff(primary[c]) <= 40))
    };
    let columns: Vec<u32> = (0..360).filter(|x| ink(*x)).collect();
    let (left, right) = (columns[0], *columns.last().unwrap());
    assert!(
        left >= 16 && right < 360 - 16,
        "value ink spans {left}..={right}"
    );
    assert!(
        right - left > 40,
        "the whole string is drawn: {left}..={right}"
    );
}

#[tokio::test]
async fn dock_session_caption_follows_only_its_accepted_display() {
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use tze_hud_compositor::renderer::frame::WindowedFrameBuild;
    use tze_hud_compositor::{DisplayLayout, DisplayRect, FrameTarget, HeadlessSurface};
    use tze_hud_scene::scope::scoped_namespace;
    use tze_hud_scene::{Rect, TestClock};

    let Some(mut gpu) = Gpu::with_widgets(480, 256).await else {
        return;
    };
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut caption_tokens = tokens();
    caption_tokens.insert("type.label.m.family".into(), "monospace".into());
    caption_tokens.insert("font.mono".into(), "IBM Plex Mono".into());
    caption_tokens.insert("color.on_surface.variant".into(), "#00FF00".into());
    caption_tokens.insert("motion.exit.easing".into(), "linear".into());
    caption_tokens.insert("motion.exit.ms".into(), "120".into());
    gpu.compositor.set_token_map(caption_tokens.clone());
    gpu.compositor.init_text_renderer(format);
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene = SceneGraph::new_with_clock(480.0, 256.0, clock.clone());
    scene.create_tab("Main", 0).unwrap();
    let gauge = register_bundle(
        &mut gpu.compositor,
        &mut scene,
        bundle!("gauge", ["background.svg", "fill.svg"]),
    );
    let primary_target = FrameTarget::primary(480, 256);
    let primary = DisplayRect {
        name: "PRIMARY".into(),
        rect: Rect::new(0.0, 0.0, 480.0, 256.0),
        primary: true,
    };
    let selected = DisplayRect {
        name: "DOCK DISPLAY".into(),
        rect: Rect::new(-480.0, 83.0, 480.0, 256.0),
        primary: false,
    };
    let selected_target = FrameTarget {
        x: -480.0,
        y: 83.0,
        primary: false,
        ..primary_target
    };
    gpu.compositor.set_display_layout(DisplayLayout::new(
        vec![
            primary.clone(),
            DisplayRect {
                name: "MIRROR".into(),
                ..selected.clone()
            },
            selected.clone(),
        ],
        &Default::default(),
    ));
    let project = |scene: &mut SceneGraph, display: &DisplayRect| {
        let layout = DockLayout::new(display.rect, 2, dock_metrics(52.0, 112.0, 8.0), [2.0]);
        assert_eq!(layout.scale, 0.75);
        assert_eq!(layout.caption(0).width, 84.0);
        assert!(scene.set_dock_projection(
            std::slice::from_ref(&gauge),
            dock_projection(&display.name, layout, 1.5, vec![(gauge.clone(), 2.0)]),
            NonZeroU64::new(10_000).unwrap(),
        ));
    };
    project(&mut scene, &selected);
    let scoped = scoped_namespace("agent", "session");
    let lease = scene.grant_lease(&scoped, 10_000);
    for namespace in [scoped.as_str(), "agent"] {
        scene
            .publish_to_dock(&gauge, HashMap::new(), namespace, None, 0, 0)
            .unwrap();
    }
    scene.set_session_label("agent", Some("Unscoped".into()));
    assert_eq!(scene.dock_caption("agent"), None);
    let instance = scene
        .dock_instance(&scoped, &gauge)
        .unwrap()
        .instance_name
        .clone();
    let build = |compositor: &mut Compositor, scene: &mut SceneGraph| {
        compositor.prime_markdown_cache(scene);
        compositor.prime_truncation_cache(scene);
        compositor.build_windowed_frame(scene, 480, 256)
    };
    let capture = |compositor: &mut Compositor,
                   frame: &WindowedFrameBuild,
                   target: &FrameTarget,
                   display: Option<&str>| {
        compositor
            .capture_windowed_display(frame, target, display, format)
            .unwrap()
            .rgba
    };
    let named = |compositor: &mut Compositor, frame: &WindowedFrameBuild| {
        capture(compositor, frame, &selected_target, Some(&selected.name))
    };
    // Use the same Scene commit as MCP notification relabel before the frame.
    let caption = |scene: &mut SceneGraph, label: String| {
        scene.renew_lease(lease, 10_000).unwrap();
        scene.set_session_label(&scoped, Some(label));
    };
    let blank = build(&mut gpu.compositor, &mut scene);
    let blank_pixels = named(&mut gpu.compositor, &blank);
    let mirror_pixels = capture(
        &mut gpu.compositor,
        &blank,
        &selected_target,
        Some("MIRROR"),
    );
    let headless_without_caption = gpu.render_pixels(&mut scene);

    caption(&mut scene, "ab".into());
    let short = build(&mut gpu.compositor, &mut scene);
    let short_pixels = named(&mut gpu.compositor, &short);
    caption(&mut scene, "ab (2)".into());
    let suffixed = build(&mut gpu.compositor, &mut scene);
    let suffixed_pixels = named(&mut gpu.compositor, &suffixed);
    assert_eq!(scene.dock_caption(&scoped), Some("ab (2)"));
    assert_ne!(short_pixels, suffixed_pixels, "the suffix draws");
    let diff: Vec<_> = suffixed_pixels
        .chunks_exact(4)
        .zip(blank_pixels.chunks_exact(4))
        .enumerate()
        .filter(|(_, (label, blank))| label != blank)
        .collect();
    assert!(diff.len() >= 20);
    let mut green_cores = 0;
    let mut backdrop_pixels = 0;
    for (index, (pixel, blank)) in diff {
        let (x, y) = (index % 480, index / 480);
        assert!(
            (24..108).contains(&x) && (30..70).contains(&y),
            "caption outside its reserved box at ({x}, {y}): {pixel:?} over {blank:?}"
        );
        if pixel[1] >= 120 && pixel[1] > pixel[0].max(pixel[2]) {
            green_cores += 1;
        } else if pixel[0] < blank[0] && pixel[1] < blank[1] {
            backdrop_pixels += 1;
        }
    }
    assert!(
        backdrop_pixels >= 100,
        "dock caption must draw a themed pill backdrop ({backdrop_pixels} px)"
    );
    assert!(
        green_cores >= 8,
        "secondary foreground has only {green_cores} strong green pixels"
    );
    assert_ne!(
        gpu.compositor
            .display_frame_signature(&blank, &selected_target, Some(&selected.name)),
        gpu.compositor
            .display_frame_signature(&suffixed, &selected_target, Some(&selected.name)),
        "caption-only frame identity"
    );
    assert_eq!(
        gpu.compositor
            .display_frame_signature(&blank, &selected_target, Some("MIRROR")),
        gpu.compositor
            .display_frame_signature(&suffixed, &selected_target, Some("MIRROR"))
    );
    assert_eq!(
        capture(
            &mut gpu.compositor,
            &suffixed,
            &selected_target,
            Some("MIRROR")
        ),
        mirror_pixels
    );
    assert_eq!(
        capture(
            &mut gpu.compositor,
            &suffixed,
            &primary_target,
            Some("PRIMARY")
        ),
        capture(
            &mut gpu.compositor,
            &blank,
            &primary_target,
            Some("PRIMARY")
        )
    );
    assert_eq!(gpu.render_pixels(&mut scene), headless_without_caption);

    let long = format!("{}B", "A\u{0301}".repeat(10));
    caption(&mut scene, long.clone());
    let overflow = build(&mut gpu.compositor, &mut scene);
    let overflow_pixels = named(&mut gpu.compositor, &overflow);
    assert_eq!(scene.dock_caption(&scoped), Some(long.as_str()));
    let surface = HeadlessSurface::new(&gpu.compositor.device, 480, 256);
    let present = gpu.compositor.present_windowed_display(
        &overflow,
        &selected_target,
        Some(&selected.name),
        &surface,
    );
    assert!(present.gpu_submitted && present.signature_current);
    assert!(present.telemetry.widget_rasterized.is_empty());
    assert_eq!(raster_count(&gpu.compositor, &instance), 1);

    // The bundled monospace face advances 0.6 em per accented grapheme or
    // ellipsis. At 18 dp * 1.5 * 0.75, six cells fit 84 px and seven do not.
    caption(&mut scene, format!("{}…", "A\u{0301}".repeat(5)));
    let explicit = build(&mut gpu.compositor, &mut scene);
    assert_eq!(named(&mut gpu.compositor, &explicit), overflow_pixels);
    assert_ne!(overflow_pixels, suffixed_pixels);
    caption(&mut scene, format!("{}…", "A\u{0301}".repeat(4)));
    let shorter = build(&mut gpu.compositor, &mut scene);
    assert_ne!(named(&mut gpu.compositor, &shorter), overflow_pixels);
    caption(&mut scene, long);

    project(&mut scene, &primary);
    assert_eq!(
        widget_region(
            &gpu.render_pixels(&mut scene),
            480,
            (0, 0),
            (24, 30, 84, 40)
        ),
        widget_region(&overflow_pixels, 480, (0, 0), (24, 30, 84, 40)),
        "the direct headless path draws the same local caption when it owns the dock"
    );

    // Reuse the verified named refit and an isolated pair of live rows. The
    // formerly unscoped top row has no caption to contaminate the glyph oracle.
    scene.clear_dock_widget(&scoped, &gauge);
    project(&mut scene, &selected);
    caption(&mut scene, "ab (2)".into());
    scene
        .publish_to_dock(&gauge, HashMap::new(), &scoped, None, 0, 0)
        .unwrap();
    let survivor = scene
        .dock_instance(&scoped, &gauge)
        .unwrap()
        .instance_name
        .clone();
    let departed = scene
        .dock_instance("agent", &gauge)
        .unwrap()
        .instance_name
        .clone();
    let placed = build(&mut gpu.compositor, &mut scene);
    let pointer = scene.dock_passive_column().unwrap().clone();
    assert!(pointer.observe(DockPointer::Inside));
    let before_clear = named(&mut gpu.compositor, &placed);
    scene.clear_dock_widget("agent", &gauge);
    assert!(!gpu.compositor.advance_dock_compaction(&mut scene, true));
    let held = build(&mut gpu.compositor, &mut scene);
    let held_pixels = named(&mut gpu.compositor, &held);
    let crop = |pixels: &[u8], y| widget_region(pixels, 480, (0, 0), (24, y, 168, 39));
    let row = crop(&held_pixels, 76);
    assert_eq!(row, crop(&before_clear, 76));
    assert_ne!(row, crop(&mirror_pixels, 76), "the survivor really draws");
    assert_eq!(
        crop(&held_pixels, 31),
        crop(&mirror_pixels, 31),
        "no departure ghost"
    );
    assert!(
        gpu.compositor
            .widget_renderer()
            .unwrap()
            .texture_entry(&departed)
            .is_none()
    );
    let frame_signature = |compositor: &Compositor, frame, target| {
        compositor.display_frame_signature(frame, &selected_target, Some(target))
    };
    let held_signature = frame_signature(&gpu.compositor, &held, &selected.name);
    assert!(pointer.observe(DockPointer::Outside));
    assert!(gpu.compositor.advance_dock_compaction(&mut scene, true));
    clock.advance(40);
    assert!(gpu.compositor.advance_dock_compaction(&mut scene, true));
    let middle = build(&mut gpu.compositor, &mut scene);
    let middle_pixels = named(&mut gpu.compositor, &middle);
    assert_eq!(
        crop(&middle_pixels, 61),
        row,
        "caption and widget translate together"
    );
    assert_ne!(
        frame_signature(&gpu.compositor, &middle, &selected.name),
        held_signature
    );
    assert_eq!(
        frame_signature(&gpu.compositor, &middle, "MIRROR"),
        frame_signature(&gpu.compositor, &held, "MIRROR")
    );
    assert_eq!(
        capture(
            &mut gpu.compositor,
            &middle,
            &selected_target,
            Some("MIRROR")
        ),
        mirror_pixels
    );

    assert!(pointer.observe(DockPointer::Inside));
    clock.advance(80);
    assert!(!gpu.compositor.advance_dock_compaction(&mut scene, true));
    let paused = build(&mut gpu.compositor, &mut scene);
    assert_eq!(named(&mut gpu.compositor, &paused), middle_pixels);
    tze_hud_config::tokens::apply_os_motion_layer(&mut caption_tokens, &Default::default(), false);
    gpu.compositor.set_token_map(caption_tokens);
    assert!(!gpu.compositor.advance_dock_compaction(&mut scene, true));
    assert!(pointer.observe(DockPointer::Outside));
    assert!(!gpu.compositor.advance_dock_compaction(&mut scene, true));
    let terminal = build(&mut gpu.compositor, &mut scene);
    let terminal_pixels = named(&mut gpu.compositor, &terminal);
    assert_eq!(
        crop(&terminal_pixels, 31),
        row,
        "reduced motion snaps out of the gap"
    );
    assert_eq!(crop(&terminal_pixels, 76), crop(&mirror_pixels, 76));
    assert_eq!(
        raster_count(&gpu.compositor, &survivor),
        1,
        "motion only repositions"
    );

    // R10.2 S4: hiding the widgets class hides captions and rows together,
    // leaving the dock display as empty as the mirror that never had a dock.
    assert!(
        scene.set_owner_hidden(tze_hud_scene::graph::SurfaceClasses {
            widgets: true,
            ..Default::default()
        })
    );
    let hidden = build(&mut gpu.compositor, &mut scene);
    assert_eq!(
        named(&mut gpu.compositor, &hidden),
        mirror_pixels,
        "no caption or row draws while widgets are hidden"
    );
    assert!(scene.set_owner_hidden(Default::default()));
    let shown = build(&mut gpu.compositor, &mut scene);
    assert_eq!(
        crop(&named(&mut gpu.compositor, &shown), 31),
        row,
        "showing widgets restores the caption and row"
    );
}

#[tokio::test]
async fn progress_dock_hover_targets_follow_only_successful_placed_rasters() {
    use std::num::NonZeroU64;
    use tze_hud_compositor::renderer::{DockRuntimeHoverTarget, frame::WindowedFrameBuild};
    use tze_hud_compositor::{DisplayLayout, DisplayRect, FrameTarget};
    use tze_hud_scene::Rect;

    let Some(mut gpu) = Gpu::with_widgets(640, 300).await else {
        return;
    };
    let mut scene = SceneGraph::new_with_clock(640.0, 300.0, Arc::new(TestClock::new(1_000)));
    scene.create_tab("Main", 0).unwrap();
    let kind = register_bundle(
        &mut gpu.compositor,
        &mut scene,
        bundle!(
            "progress-bar",
            ["track.svg", "fill.svg", "dock_track.svg", "dock_fill.svg"]
        ),
    );
    let authored_hover = scene
        .widget_registry
        .get_definition(&kind)
        .unwrap()
        .hover_behavior
        .clone()
        .unwrap();
    assert_eq!(authored_hover.visibility_param, "tooltip_visible");
    assert_eq!(
        (
            authored_hover.delay_ms,
            authored_hover.hidden_value,
            authored_hover.visible_value
        ),
        (180, 0.0, 1.0)
    );

    let arrangement = |display, include_selected| {
        let mut displays = vec![
            DisplayRect {
                name: "PRIMARY".into(),
                rect: Rect::new(0.0, 0.0, 640.0, 300.0),
                primary: true,
            },
            DisplayRect {
                name: "MIRROR".into(),
                rect: display,
                primary: false,
            },
        ];
        if include_selected {
            displays.push(DisplayRect {
                name: "SELECTED".into(),
                rect: display,
                primary: false,
            });
        }
        DisplayLayout::new(displays, &Default::default())
    };
    let projection = |scene: &mut SceneGraph, display| {
        let aspect = 320.0 / 50.0;
        let layout = DockLayout::new(display, 2, dock_metrics(52.0, 96.0, 8.0), [aspect]);
        scene.set_dock_projection(
            std::slice::from_ref(&kind),
            dock_projection("SELECTED", layout, 1.0, vec![(kind.clone(), aspect)]),
            NonZeroU64::new(30_000).unwrap(),
        );
    };
    let display = Rect::new(-1280.0, 60.0, 1280.0, 300.0);
    gpu.compositor
        .set_display_layout(arrangement(display, true));
    projection(&mut scene, display);
    let publish = |scene: &mut SceneGraph, owner, progress| {
        scene
            .publish_to_dock(
                &kind,
                HashMap::from([("progress".into(), Value::F32(progress))]),
                owner,
                None,
                0,
                0,
            )
            .unwrap()
    };
    let a = publish(&mut scene, "agent-a", 0.2);
    let b = publish(&mut scene, "agent-b", 0.8);
    let a_name = scene
        .dock_instance("agent-a", &kind)
        .unwrap()
        .instance_name
        .clone();
    let b_name = scene
        .dock_instance("agent-b", &kind)
        .unwrap()
        .instance_name
        .clone();

    let build = |c: &mut Compositor, scene: &mut SceneGraph| {
        c.prime_markdown_cache(scene);
        c.prime_truncation_cache(scene);
        c.build_windowed_frame(scene, 640, 300)
    };
    fn target(frame: &WindowedFrameBuild, instance: SceneId) -> Option<&DockRuntimeHoverTarget> {
        frame
            .dock_hover()?
            .runtime_targets
            .iter()
            .find(|entry| entry.instance == instance)
    }
    let frame_target = |display: Rect| FrameTarget {
        x: display.x,
        y: display.y,
        width: display.width as u32,
        height: display.height as u32,
        primary: false,
    };
    let capture = |c: &mut Compositor, frame: &WindowedFrameBuild, display, name: &str| {
        c.capture_windowed_display(
            frame,
            &frame_target(display),
            Some(name),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        )
        .unwrap()
        .rgba
    };

    let before = build(&mut gpu.compositor, &mut scene);
    let hover = before.dock_hover().expect("progress-only dock hover frame");
    assert_eq!(hover.column.target, "SELECTED");
    assert_eq!(hover.column.display, display);
    assert!(hover.cards.is_empty());
    assert_eq!(hover.runtime_targets.len(), 2);
    let a_target = target(&before, a).unwrap();
    let b_target = target(&before, b).unwrap();
    for (entry, name) in [(a_target, &a_name), (b_target, &b_name)] {
        assert_eq!(&entry.instance_name, name);
        assert!(
            matches!(scene.dock_widget_slot(name), tze_hud_scene::dock::DockWidgetSlot::Placed(raw) if raw == entry.scene_bounds)
        );
        assert_eq!(entry.behavior, authored_hover);
        assert_eq!(
            entry.trigger, entry.bounds,
            "shipped trigger covers the whole card"
        );
        assert!(entry.trigger.is_within(&display));
        assert_eq!(
            scene
                .overlay
                .widget_geometry
                .iter()
                .find(|quad| &quad.instance_name == name)
                .unwrap()
                .bounds,
            entry.bounds
        );
    }
    assert!(!a_target.trigger.intersects(&b_target.trigger));
    assert_ne!(a_target.pixels, b_target.pixels);
    let selected = capture(&mut gpu.compositor, &before, display, "SELECTED");
    let mirror = capture(&mut gpu.compositor, &before, display, "MIRROR");
    let mut inside = [0; 2];
    for (i, (painted, blank)) in selected
        .chunks_exact(4)
        .zip(mirror.chunks_exact(4))
        .enumerate()
    {
        if painted != blank {
            let x = display.x + (i % 1280) as f32;
            let y = display.y + (i / 1280) as f32;
            if a_target.bounds.contains_point(x, y) {
                inside[0] += 1;
            } else if b_target.bounds.contains_point(x, y) {
                inside[1] += 1;
            } else {
                panic!("unexpected progress dock pixels outside both cards at {x},{y}");
            }
        }
    }
    assert!(inside.iter().all(|&count| count > 100));
    assert!(gpu.compositor.dock_tooltip.load().is_none());

    let initial_signature =
        gpu.compositor
            .display_frame_signature(&before, &frame_target(display), Some("SELECTED"));
    let mirror_signature =
        gpu.compositor
            .display_frame_signature(&before, &frame_target(display), Some("MIRROR"));
    let attempts = raster_count(&gpu.compositor, &a_name);
    let peer_attempts = raster_count(&gpu.compositor, &b_name);
    let steady = build(&mut gpu.compositor, &mut scene);
    assert_eq!(
        gpu.compositor
            .display_frame_signature(&steady, &frame_target(display), Some("SELECTED")),
        initial_signature
    );
    assert_eq!(raster_count(&gpu.compositor, &a_name), attempts);
    assert_eq!(raster_count(&gpu.compositor, &b_name), peer_attempts);
    let no_quota = widget_ledger(0);
    gpu.compositor.set_resident_ledger(no_quota.clone());
    assert_eq!(publish(&mut scene, "agent-a", 0.4), a);
    for _ in 0..2 {
        let frame = build(&mut gpu.compositor, &mut scene);
        assert!(
            target(&frame, a).is_none(),
            "fallback pixels confer no current hover authority"
        );
        assert_eq!(target(&frame, b).unwrap().pixels, b_target.pixels);
        assert_ne!(
            gpu.compositor.display_frame_signature(
                &frame,
                &frame_target(display),
                Some("SELECTED")
            ),
            initial_signature,
            "denied pixels remain drawn but the old hover metadata must not stay acknowledged"
        );
        assert_eq!(
            gpu.compositor
                .display_frame_signature(&frame, &frame_target(display), Some("MIRROR")),
            mirror_signature
        );
        assert_eq!(
            capture(&mut gpu.compositor, &frame, display, "SELECTED"),
            selected
        );
    }
    assert_eq!(raster_count(&gpu.compositor, &a_name), attempts + 1);
    assert_eq!(no_quota.snapshot().class_denial_count, 1);
    assert_eq!(no_quota.snapshot().widget_raster_bytes, 0);

    gpu.compositor
        .set_resident_ledger(widget_ledger(1024 * 1024));
    assert_eq!(publish(&mut scene, "agent-a", 0.6), a);
    let repaired = build(&mut gpu.compositor, &mut scene);
    assert_ne!(target(&repaired, a).unwrap().pixels, a_target.pixels);
    assert_eq!(target(&repaired, b).unwrap().pixels, b_target.pixels);
    assert_ne!(
        capture(&mut gpu.compositor, &repaired, display, "SELECTED"),
        selected
    );
    assert_eq!(
        capture(&mut gpu.compositor, &repaired, display, "MIRROR"),
        mirror
    );

    let narrower = Rect::new(-800.0, 100.0, 800.0, 300.0);
    gpu.compositor
        .set_display_layout(arrangement(narrower, true));
    projection(&mut scene, narrower);
    let refit = build(&mut gpu.compositor, &mut scene);
    let refit_hover = refit.dock_hover().unwrap();
    assert_eq!(refit_hover.column.display, narrower);
    assert!(!refit_hover.column.shares_attachment(&hover.column));
    for (id, old) in [(a, a_target), (b, b_target)] {
        let changed = target(&refit, id).unwrap();
        assert!(changed.bounds.width < old.bounds.width);
        assert!(changed.trigger.is_within(&narrower));
        assert_eq!(changed.trigger, changed.bounds);
        assert_ne!(changed.pixels, old.pixels);
    }

    // A real tail departure/recreation has the same paint and pose, but a new
    // instance must receive its own selected-secondary native receipt.
    let old_signature =
        gpu.compositor
            .display_frame_signature(&refit, &frame_target(narrower), Some("SELECTED"));
    let old_mirror_signature =
        gpu.compositor
            .display_frame_signature(&refit, &frame_target(narrower), Some("MIRROR"));
    let old_pixels = capture(&mut gpu.compositor, &refit, narrower, "SELECTED");
    scene.clear_dock_widget("agent-b", &kind);
    let replacement = publish(&mut scene, "agent-b", 0.8);
    assert_ne!(replacement, b);
    let recreated = build(&mut gpu.compositor, &mut scene);
    assert_eq!(
        target(&recreated, replacement).unwrap().bounds,
        target(&refit, b).unwrap().bounds
    );
    assert_eq!(
        target(&recreated, replacement).unwrap().pixels,
        target(&refit, b).unwrap().pixels
    );
    assert_eq!(
        capture(&mut gpu.compositor, &recreated, narrower, "SELECTED"),
        old_pixels
    );
    assert_ne!(
        gpu.compositor.display_frame_signature(
            &recreated,
            &frame_target(narrower),
            Some("SELECTED")
        ),
        old_signature
    );
    assert_eq!(
        gpu.compositor
            .display_frame_signature(&recreated, &frame_target(narrower), Some("MIRROR")),
        old_mirror_signature
    );

    // An equal-bounds mirror cannot replace the named target that certified
    // these quads. Offscreen captures above neither present nor arm a visit.
    gpu.compositor
        .set_display_layout(arrangement(narrower, false));
    let unavailable = build(&mut gpu.compositor, &mut scene);
    assert!(unavailable.dock_hover().is_none());
    assert!(scene.overlay.widget_geometry.is_empty());
    assert_eq!(scene.dock_rows().len(), 2);
}

#[tokio::test]
async fn compact_clipped_label_tooltip_uses_actual_draw_and_named_target() {
    use std::num::NonZeroU64;
    use tze_hud_compositor::renderer::DockTooltipRequest;
    use tze_hud_compositor::{DisplayLayout, DisplayRect, FrameTarget};
    use tze_hud_scene::Rect;

    let Some(mut gpu) = Gpu::with_widgets(960, 360).await else {
        return;
    };
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    gpu.compositor.init_text_renderer(format);
    let clock = Arc::new(TestClock::new(1_000));
    let mut scene = SceneGraph::new_with_clock(960.0, 360.0, clock.clone());
    scene.create_tab("Main", 0).unwrap();
    let kind = register_builtin_countdown_dock(&mut gpu.compositor, &mut scene);

    let display = Rect::new(-960.0, 60.0, 960.0, 360.0);
    let target = FrameTarget {
        x: display.x,
        y: display.y,
        width: 960,
        height: 360,
        primary: false,
    };
    let layout = DockLayout::new(display, 4, dock_metrics(52.0, 80.0, 8.0), [160.0 / 52.0]);
    gpu.compositor.set_display_layout(DisplayLayout::new(
        vec![
            DisplayRect {
                name: "PRIMARY".into(),
                rect: Rect::new(0.0, 0.0, 960.0, 360.0),
                primary: true,
            },
            DisplayRect {
                name: "SELECTED".into(),
                rect: display,
                primary: false,
            },
            DisplayRect {
                name: "MIRROR".into(),
                rect: display,
                primary: false,
            },
        ],
        &Default::default(),
    ));
    scene.set_dock_projection(
        std::slice::from_ref(&kind),
        dock_projection("SELECTED", layout, 1.0, vec![(kind.clone(), 160.0 / 52.0)]),
        NonZeroU64::new(30_000).unwrap(),
    );
    let publish = |scene: &mut SceneGraph, scope, label| {
        scene
            .publish_to_dock(
                &kind,
                HashMap::from([
                    ("label".into(), string(label)),
                    (
                        "ends_in_ms".into(),
                        Value::Deadline(WidgetDeadline::relative(30_000)),
                    ),
                ]),
                scope,
                None,
                0,
                0,
            )
            .unwrap();
    };
    let full = "WWWWWWWWWWWWWWWWWWWWWWWA";
    publish(&mut scene, "agent-a", full);
    publish(&mut scene, "agent-b", "WWWWWWWWWWWWWWWWWWWWe\u{301}");
    let build = |c: &mut Compositor, scene: &mut SceneGraph| {
        c.prime_markdown_cache(scene);
        c.build_windowed_frame(scene, 960, 360)
    };
    let before = build(&mut gpu.compositor, &mut scene);
    let hover = before.dock_hover().unwrap();
    assert_eq!(hover.column.target, "SELECTED");
    assert_eq!(hover.cards.len(), 2);
    let card = hover
        .cards
        .iter()
        .find(|card| card.label.as_ref() == full)
        .unwrap();
    assert_eq!(card.delay.as_millis(), 180);
    assert!(card.bounds.is_within(&display));
    assert_eq!(
        scene
            .dock_instance("agent-a", &kind)
            .unwrap()
            .current_params["label"],
        string(full)
    );
    let area = Rect::new(
        display.x,
        display.y + 12.0,
        display.width,
        display.height - 24.0,
    );
    let epoch = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let request = |card| {
        Arc::new(DockTooltipRequest::new(
            hover.column.clone(),
            card,
            epoch.clone(),
            area,
        ))
    };
    let initial_request = request(card.clone());
    gpu.compositor
        .dock_tooltip
        .store(Some(initial_request.clone()));
    assert!(gpu.compositor.poll_dock_tooltip());
    let drawn = build(&mut gpu.compositor, &mut scene);
    let capture = |c: &mut Compositor,
                   frame: &tze_hud_compositor::renderer::frame::WindowedFrameBuild,
                   name| {
        c.capture_windowed_display(frame, &target, Some(name), format)
            .unwrap()
            .rgba
    };
    let blank = capture(&mut gpu.compositor, &before, "SELECTED");
    let shown = capture(&mut gpu.compositor, &drawn, "SELECTED");
    let difference = shown
        .chunks_exact(4)
        .zip(blank.chunks_exact(4))
        .enumerate()
        .filter_map(|(i, (a, b))| (a != b).then_some((i % 960, i / 960)))
        .collect::<Vec<_>>();
    assert!(difference.len() > 100, "tooltip pixels must be present");
    assert!(
        difference.iter().all(|&(x, y)| {
            let x = x as f32 + display.x;
            let y = y as f32 + display.y;
            area.contains_point(x, y) && x >= layout.column.x + layout.column.width
        }),
        "expected inside-edge placement outside the row in the available area"
    );
    assert_eq!(
        capture(&mut gpu.compositor, &before, "MIRROR"),
        capture(&mut gpu.compositor, &drawn, "MIRROR"),
    );
    assert!(!gpu.compositor.poll_dock_tooltip());
    assert!(
        !initial_request.is_presented(),
        "offscreen capture cannot acknowledge native visibility"
    );

    publish(&mut scene, "agent-a", "WWWWWWWWWWWWWWWWWWWWWWWB");
    let changed = build(&mut gpu.compositor, &mut scene);
    let updated = changed.dock_hover().unwrap();
    let relabelled = updated
        .cards
        .iter()
        .find(|entry| entry.instance == card.instance)
        .unwrap();
    assert!(!card.same_visit(relabelled));
    assert_eq!(card.pixels, relabelled.pixels);
    assert!(hover.presented_equivalent(&updated.column, relabelled));
    assert_eq!(capture(&mut gpu.compositor, &changed, "SELECTED"), blank);

    // Restore the first semantic label, then advance the real timer before
    // the initial request has a native acknowledgement.
    publish(&mut scene, "agent-a", full);
    clock.advance(1_000);
    let next_tick = build(&mut gpu.compositor, &mut scene);
    let next_hover = next_tick.dock_hover().unwrap();
    let next_card = next_hover
        .cards
        .iter()
        .find(|entry| entry.instance == card.instance)
        .unwrap();
    assert!(card.same_visit(next_card));
    assert!(!hover.presented_equivalent(&next_hover.column, next_card));
    let no_popup = capture(&mut gpu.compositor, &next_tick, "SELECTED");
    let tooltip_region = |pixels: &[u8]| {
        let x = (layout.column.x + layout.column.width - display.x).ceil() as u32;
        widget_region(pixels, 960, (0, 0), (x, 0, 960 - x, 360))
    };
    assert_eq!(
        tooltip_region(&no_popup),
        tooltip_region(&blank),
        "pending first output waits for exact card pixels"
    );
    let rearmed = request(next_card.clone());
    gpu.compositor.dock_tooltip.store(Some(rearmed.clone()));
    assert!(gpu.compositor.poll_dock_tooltip());
    let new_paint = build(&mut gpu.compositor, &mut scene);
    assert_eq!(
        tooltip_region(&capture(&mut gpu.compositor, &new_paint, "SELECTED")),
        tooltip_region(&shown),
    );
    assert!(!rearmed.is_presented());

    #[cfg(feature = "dev-mode")]
    {
        // Simulate the real native receipt explicitly. A second capture
        // cannot perform this transition itself.
        rearmed.acknowledge_for_testing();
        clock.advance(1_000);
        let steady = build(&mut gpu.compositor, &mut scene);
        let steady_hover = steady.dock_hover().unwrap();
        assert!(
            !next_hover.presented_equivalent(
                &steady_hover.column,
                steady_hover
                    .cards
                    .iter()
                    .find(|entry| entry.instance == card.instance)
                    .unwrap(),
            )
        );
        assert_eq!(
            tooltip_region(&capture(&mut gpu.compositor, &steady, "SELECTED")),
            tooltip_region(&shown),
            "an acknowledged output persists through healthy timer updates",
        );
    }

    // A real upload denial with a same-size, still-drawable fallback must
    // revoke the current hover candidate even though the label did not change.
    gpu.compositor.dock_tooltip.store(None);
    assert!(gpu.compositor.poll_dock_tooltip());
    let before_denial = build(&mut gpu.compositor, &mut scene);
    let old_pixels = capture(&mut gpu.compositor, &before_denial, "SELECTED");
    let name = scene
        .dock_instance("agent-a", &kind)
        .unwrap()
        .instance_name
        .clone();
    let before_attempts = raster_count(&gpu.compositor, &name);
    let no_quota = widget_ledger(0);
    gpu.compositor.set_resident_ledger(no_quota.clone());
    scene
        .publish_to_dock(
            &kind,
            HashMap::from([
                ("label".into(), string(full)),
                ("severity".into(), enumeration("error")),
                (
                    "ends_in_ms".into(),
                    Value::Deadline(WidgetDeadline::relative(30_000)),
                ),
            ]),
            "agent-a",
            None,
            0,
            0,
        )
        .unwrap();
    let denied = build(&mut gpu.compositor, &mut scene);
    assert_eq!(raster_count(&gpu.compositor, &name), before_attempts + 1);
    assert_eq!(no_quota.snapshot().class_denial_count, 1);
    assert_eq!(no_quota.snapshot().widget_raster_bytes, 0);
    assert_eq!(
        capture(&mut gpu.compositor, &denied, "SELECTED"),
        old_pixels
    );
    let survivors = &denied.dock_hover().unwrap().cards;
    assert_eq!(survivors.len(), 1);
    assert_ne!(survivors[0].instance, card.instance);
    gpu.compositor
        .set_resident_ledger(widget_ledger(1024 * 1024));

    publish(&mut scene, "agent-a", "Fits");
    let fit = build(&mut gpu.compositor, &mut scene);
    let fit_cards = &fit.dock_hover().unwrap().cards;
    assert_eq!(fit_cards.len(), 1);
    assert_ne!(fit_cards[0].instance, card.instance);

    // Dock reply editor selection highlight must paint selection_bg pixels onto GPU output.
    scene.set_dock_roster_enabled(true);
    let reply_ns = tze_hud_scene::scope::scoped_namespace("claude", "reply-sel");
    let lbl = tze_hud_scene::scope::SessionLabel {
        caption: "reply-sel".into(),
        window_token: None,
    };
    scene.register_scope(&reply_ns, None, Some(lbl), None);
    scene.set_scope_presence(
        &reply_ns,
        tze_hud_scene::dock::DockReportedState::Working,
        1_000,
    );
    scene.set_reply_turn(&reply_ns, Some((1, false)));
    let turn_id = scene.dock_reply_target(&reply_ns).unwrap();
    let mut cap_reply = |anchor| {
        scene.overlay.dock_reply = Some(tze_hud_scene::graph::overlay::NotificationReplyView {
            publication_id: turn_id,
            text: "ship it".into(),
            cursor_byte: 7,
            selection_anchor: anchor,
            action_index: 0,
            at_capacity: false,
        });
        let f = build(&mut gpu.compositor, &mut scene);
        capture(&mut gpu.compositor, &f, "SELECTED")
    };
    let (no_sel, with_sel) = (cap_reply(7), cap_reply(0));
    let sel_diff = with_sel
        .chunks_exact(4)
        .zip(no_sel.chunks_exact(4))
        .filter(|(a, b)| a != b && a[2] > b[2])
        .count();
    assert!(sel_diff > 40, "selection highlight pixels: {sel_diff}");
}

/// R10.6 S5/S6, R10.7 S4/S5/S7, R10.8 S2/S3: two sections (widget + compact 28 dp
/// roster rows), caption block inside 96 dp with reserved mark slot, waiting dot
/// in `color.caution` following token changes live without restart, bright unread
/// caption (`color.on_surface` vs `color.on_surface.variant`), waiting + unread
/// together without moving rows or re-rasterizing widgets, overflow summary slot,
/// unscoped widget row without caption/mark, and widgets-class hide drawing nothing.
#[tokio::test]
async fn dock_roster_renders_sections_marks_unread_overflow_and_hides_with_widgets() {
    use tze_hud_compositor::{DisplayLayout, DisplayRect};
    use tze_hud_scene::Rect;
    use tze_hud_scene::graph::SurfaceClasses;
    use tze_hud_scene::scope::{SessionLabel, scoped_namespace};
    use tze_hud_scene::types::{
        ContentionPolicy, GeometryPolicy, LayerAttachment, NotificationAction, NotificationPayload,
        PortalDisplayState, PortalIdentity, PortalLifecycleState, PortalPeerClass, PortalSurface,
        RenderingPolicy, ZoneContent, ZoneDefinition, ZoneMediaType,
    };

    let Some(mut gpu) = Gpu::with_widgets(640, 360).await else {
        return;
    };
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let display = Rect::new(0.0, 0.0, 640.0, 360.0);
    gpu.compositor.set_display_layout(DisplayLayout::new(
        vec![DisplayRect {
            name: "PRIMARY".into(),
            rect: display,
            primary: true,
        }],
        &HashMap::new(),
    ));
    let mut token_map = tokens();
    token_map.insert("color.caution".into(), "#FFAA00".into());
    token_map.insert("color.on_surface".into(), "#FFFFFF".into());
    token_map.insert("color.on_surface.variant".into(), "#667080".into());
    gpu.compositor.set_token_map(token_map.clone());
    gpu.compositor.init_text_renderer(format);

    let mut scene = SceneGraph::new(640.0, 360.0);
    let tab = scene.create_tab("Main", 0).unwrap();
    scene.register_zone(ZoneDefinition {
        id: SceneId::new(),
        name: "notification-area".into(),
        description: String::new(),
        geometry_policy: GeometryPolicy::Relative {
            x_pct: 0.6,
            y_pct: 0.0,
            width_pct: 0.35,
            height_pct: 0.3,
        },
        accepted_media_types: vec![ZoneMediaType::ShortTextWithIcon],
        rendering_policy: RenderingPolicy::default(),
        contention_policy: ContentionPolicy::Stack { max_depth: 5 },
        max_publishers: 8,
        auto_clear_ms: None,
        layer_attachment: LayerAttachment::Chrome,
        ephemeral: false,
    });
    let bar = register_bundle(
        &mut gpu.compositor,
        &mut scene,
        bundle!(
            "progress-bar",
            ["track.svg", "fill.svg", "dock_track.svg", "dock_fill.svg"]
        ),
    );
    let layout = DockLayout::new(display, 16, dock_metrics(52.0, 96.0, 8.0), [100.0 / 52.0])
        .with_roster_metrics(28.0, 10.0);
    scene.set_dock_projection(
        std::slice::from_ref(&bar),
        dock_projection("PRIMARY", layout, 1.0, vec![(bar.clone(), 100.0 / 52.0)]),
        std::num::NonZeroU64::new(60_000).unwrap(),
    );
    scene.set_dock_roster_enabled(true);

    let a = scoped_namespace("claude", "a");
    let b = scoped_namespace("claude", "b");
    let reg = |scene: &mut SceneGraph, ns: &str, name: &str| {
        scene.register_scope(
            ns,
            None,
            Some(SessionLabel {
                caption: name.into(),
                window_token: None,
            }),
            None,
        );
    };
    reg(&mut scene, &a, "alpha");
    reg(&mut scene, &b, "beta");
    // Unscoped widget row (top of widget section): no caption and no mark (R10.6 S5).
    scene
        .publish_to_dock(&bar, HashMap::new(), "unscoped", None, 0, 0)
        .unwrap();
    // Publish a callback card from unscoped to prove it never gets a mark.
    let cb_card = ZoneContent::Notification(NotificationPayload {
        text: "Confirm?".into(),
        actions: vec![NotificationAction {
            label: "Yes".into(),
            callback_id: Some("ok".into()),
            url: None,
            copy: None,
            reply: None,
            role: None,
        }],
        ..Default::default()
    });
    scene
        .publish_to_zone(
            "notification-area",
            cb_card.clone(),
            "unscoped",
            Some("u".into()),
            None,
            None,
        )
        .unwrap();

    let render = |gpu: &mut Gpu, s: &mut SceneGraph| {
        gpu.compositor.prime_truncation_cache(s);
        let tel = gpu.draw(s);
        (tel, gpu.pixels())
    };

    // Render baseline: unscoped widget row + caption-only A and B (28 dp tall).
    let (tel0, base_pixels) = render(&mut gpu, &mut scene);
    assert_eq!(tel0.widget_rasterized.len(), 1);

    let view = scene.dock_roster_view().unwrap();
    assert_eq!(view.rows.len(), 2);
    let rect_a = view.rows[0].caption_rect.unwrap();
    let rect_b = view.rows[1].caption_rect.unwrap();
    assert_eq!(rect_a.height, 28.0);
    assert_eq!(rect_a.width, 96.0);
    assert!(rect_b.y > rect_a.y);

    let patch = |pixels: &[u8], r: Rect| {
        widget_region(
            pixels,
            640,
            (0, 0),
            (
                r.x.floor() as u32,
                r.y.floor() as u32,
                r.width.ceil() as u32,
                r.height.ceil() as u32,
            ),
        )
    };
    let dot_rect = |r: Rect| Rect::new(r.x + 4.0, r.y + (r.height - 10.0) * 0.5, 10.0, 10.0);
    let text_rect = |r: Rect| Rect::new(r.x + 18.0, r.y, r.width - 22.0, r.height);
    let max_rgb = |pixels: &[[u8; 4]]| -> [u8; 3] {
        pixels.iter().fold([0u8; 3], |acc, px| {
            [acc[0].max(px[0]), acc[1].max(px[1]), acc[2].max(px[2])]
        })
    };

    let bg = pixel_at(&base_pixels, 640, 0, 0);
    let is_blank = |px: &[u8; 4]| *px == bg;
    let pill_bg = pixel_at(
        &base_pixels,
        640,
        (rect_a.x + 9.0) as u32,
        (rect_a.y + rect_a.height * 0.5) as u32,
    );
    assert_ne!(pill_bg, bg, "roster row must paint a themed pill backdrop");
    let is_pill_bg = |px: &[u8; 4]| (0..4).all(|c| px[c].abs_diff(pill_bg[c]) <= 2);

    // Unscoped row's caption box (96 dp wide at widget row 0) must stay blank.
    let unscoped_caption = scene.dock_caption_rect(0).unwrap();
    assert!(
        patch(&base_pixels, unscoped_caption).iter().all(is_blank),
        "unscoped widget row must draw no caption or mark"
    );
    // A's mark slot shows only the pill backdrop; A and B's captions draw in secondary color.
    assert!(patch(&base_pixels, dot_rect(rect_a)).iter().all(is_pill_bg));
    let b_text_before = patch(&base_pixels, text_rect(rect_b));
    let a_secondary_max = max_rgb(&patch(&base_pixels, text_rect(rect_a)));
    assert!(
        a_secondary_max[0] > 40 && a_secondary_max[0] < 160,
        "secondary caption max rgb {a_secondary_max:?}"
    );

    // R10.7 S1/S4/S5: A gets waiting card AND 3 unread portal lines -> both show,
    // no row moves, zero widgets re-rasterized, B's caption pixels unchanged.
    scene
        .publish_to_zone(
            "notification-area",
            cb_card.clone(),
            &a,
            Some("qa".into()),
            None,
            None,
        )
        .unwrap();
    let lease = scene.grant_lease(&a, 60_000);
    let tile = scene
        .create_tile(tab, &a, lease, Rect::new(400.0, 200.0, 200.0, 120.0), 1)
        .unwrap();
    scene
        .set_portal_surface(
            tile,
            PortalSurface {
                identity: PortalIdentity {
                    session_id: format!("text-stream://portal/{a}/p"),
                    display_name: "alpha".into(),
                    peer_class: PortalPeerClass::ResidentLlm,
                },
                lifecycle: PortalLifecycleState::Active,
                display_state: PortalDisplayState::Expanded,
                parts: Vec::new(),
            },
            &a,
        )
        .unwrap();
    scene.set_tile_unread_count(tile, 3);

    let (tel1, marked_pixels) = render(&mut gpu, &mut scene);
    assert!(
        tel1.widget_rasterized.is_empty(),
        "mark change must not re-raster widgets"
    );
    let view_after = scene.dock_roster_view().unwrap();
    assert_eq!(view_after.rows[0].caption_rect, Some(rect_a));
    assert_eq!(view_after.rows[1].caption_rect, Some(rect_b));
    assert_eq!(
        patch(&marked_pixels, text_rect(rect_b)),
        b_text_before,
        "B's caption pixels must not change when only A's marks change"
    );
    // Center of A's waiting dot matches color.caution (#FFAA00).
    let dot_center = (
        (rect_a.x + 9.0) as usize,
        (rect_a.y + rect_a.height * 0.5) as usize,
    );
    let px = &marked_pixels[(dot_center.1 * 640 + dot_center.0) * 4..][..4];
    assert!(
        px[0] > 230 && px[1] > 140 && px[1] < 200 && px[2] < 30 && px[3] > 230,
        "amber dot {px:?}"
    );
    // A's unread caption is brighter than secondary (#FFFFFF vs #667080).
    let a_primary_max = max_rgb(&patch(&marked_pixels, text_rect(rect_a)));
    assert!(
        a_primary_max[0] > 220,
        "unread caption must use primary color {a_primary_max:?}"
    );

    // R10.7 S7: live change of color.caution updates waiting dot without restart.
    token_map.insert("color.caution".into(), "#00FF66".into());
    token_map.insert("color.session.1".into(), "#0088FF".into());
    gpu.compositor.set_token_map(token_map.clone());
    let (_, retokened) = render(&mut gpu, &mut scene);
    let px2 = &retokened[(dot_center.1 * 640 + dot_center.0) * 4..][..4];
    assert!(
        px2[0] < 30 && px2[1] > 230 && px2[2] > 70 && px2[3] > 230,
        "updated caution dot {px2:?}"
    );
    // Restore canonical amber #FFAA00 for the hook-fed mark glyph checks below.
    token_map.insert("color.caution".into(), "#FFAA00".into());
    gpu.compositor.set_token_map(token_map.clone());

    // R10.9 S1 & R10.10 S6: hovering A paints trailing × at close_rect, and session_hue = true
    // paints a 3 dp color.session.1 swatch inside A's caption (absent when false).
    let close_a = scene.dock_roster_view().unwrap().rows[0]
        .close_rect
        .expect("drawn row has close_rect");
    assert!(
        patch(&retokened, close_a).iter().all(is_blank),
        "× must not paint while unhovered"
    );
    assert!(scene.set_dock_hovered_row(Some(a.clone())));
    assert!(scene.set_dock_session_hue(true));
    let (_, hovered_hue) = render(&mut gpu, &mut scene);
    assert!(
        patch(&hovered_hue, close_a).iter().any(|p| !is_blank(p)),
        "hovering A must paint trailing × at close_rect"
    );
    let swatch_px = &hovered_hue
        [((rect_a.y + rect_a.height * 0.5) as usize * 640 + (rect_a.x + 5.0) as usize) * 4..][..4];
    assert!(
        swatch_px[2] > 220 && swatch_px[0] < 40,
        "session_hue swatch must paint color.session.1 (#0088FF), got {swatch_px:?}"
    );
    // Hovering preserves the session label pixels (never overwritten by Reply/No hook).
    let a_hovered_text = max_rgb(&patch(&hovered_hue, text_rect(rect_a)));
    assert!(
        a_hovered_text[0] > 200,
        "hovering a roster row must keep the session label visible: {a_hovered_text:?}"
    );
    // A hovered close chip's state layer is exactly `state.hover.opacity` of
    // `color.on_surface`, blended in linear light, with no floor (0.02 is
    // below any floor a renderer might add).
    let prev_hover = token_map.insert("state.hover.opacity".into(), "0.02".into());
    gpu.compositor.set_token_map(token_map.clone());
    let probe = (
        (close_a.x + 3.0) as u32,
        (close_a.y + close_a.height * 0.5) as u32,
    );
    let (_, chip_rest) = render(&mut gpu, &mut scene);
    scene.overlay.chrome_states.insert(
        format!("dock-close:{a}"),
        tze_hud_scene::ChromeLocalState {
            hovered: true,
            ..Default::default()
        },
    );
    let (_, chip_hover) = render(&mut gpu, &mut scene);
    scene
        .overlay
        .chrome_states
        .remove(&format!("dock-close:{a}"));
    let to_lin = |v: u8| {
        let c = f32::from(v) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let to_srgb = |l: f32| {
        let c = if l <= 0.003_130_8 {
            l * 12.92
        } else {
            1.055 * l.powf(1.0 / 2.4) - 0.055
        };
        (c * 255.0).round() as i32
    };
    let rest_px = pixel_at(&chip_rest, 640, probe.0, probe.1);
    let hover_px = pixel_at(&chip_hover, 640, probe.0, probe.1);
    for c in 0..3 {
        // `color.on_surface` is #FFFFFF here: linear 1.0.
        let want = to_srgb(to_lin(rest_px[c]) * 0.98 + 0.02);
        assert!(
            (i32::from(hover_px[c]) - want).abs() <= 2,
            "close chip hover must be the 0.02 token layer: rest {rest_px:?}, hovered {hover_px:?}, channel {c} want {want}"
        );
    }
    match prev_hover {
        Some(v) => token_map.insert("state.hover.opacity".into(), v),
        None => token_map.remove("state.hover.opacity"),
    };
    gpu.compositor.set_token_map(token_map);
    assert!(scene.set_dock_hovered_row(None));
    assert!(scene.set_dock_session_hue(false));

    // R10.11 S1–S2: render ring-caution (blocked), ring-secondary (working), and
    // check-secondary (done, never caution-coloured) in the mark slot.
    let c = scoped_namespace("claude", "c");
    reg(&mut scene, &c, "gamma");
    scene
        .clear_zone_for_publisher("notification-area", &a)
        .unwrap();
    assert!(scene.set_scope_presence(
        &a,
        tze_hud_scene::dock::DockReportedState::Blocked(
            tze_hud_scene::dock::DockBlockedReason::Permission,
        ),
        1_000,
    ));
    assert!(scene.set_scope_presence(&b, tze_hud_scene::dock::DockReportedState::Working, 1_000,));
    assert!(scene.set_scope_presence(&c, tze_hud_scene::dock::DockReportedState::Done, 1_000,));
    let rect_c = scene.dock_roster_view().unwrap().rows[2]
        .caption_rect
        .unwrap();
    let (_, hook_pixels) = render(&mut gpu, &mut scene);
    let mark_box = |r: Rect| Rect::new(r.x + 4.0, r.y + (r.height - 10.0) * 0.5, 10.0, 10.0);
    let pixel_at = |buf: &[u8], x: f32, y: f32| -> [u8; 4] {
        let idx = (y as usize * 640 + x as usize) * 4;
        [buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]]
    };
    let is_caution = |p: &[u8; 4]| p[0] > 180 && p[1] > 100 && p[2] < 60;
    let is_secondary =
        |p: &[u8; 4]| !is_pill_bg(p) && !is_blank(p) && !is_caution(p) && p[2] >= p[0];
    // Blocked: hollow caution ring (pill backdrop at center, caution perimeter).
    let blocked_center = pixel_at(&hook_pixels, rect_a.x + 9.0, rect_a.y + rect_a.height * 0.5);
    assert!(
        is_pill_bg(&blocked_center),
        "blocked ring must be hollow at center, got {blocked_center:?}"
    );
    assert!(
        patch(&hook_pixels, mark_box(rect_a)).iter().any(is_caution),
        "blocked ring must draw caution perimeter pixels"
    );
    // Working: hollow secondary ring (pill backdrop at center, secondary perimeter, zero caution).
    let working_center = pixel_at(&hook_pixels, rect_b.x + 9.0, rect_b.y + rect_b.height * 0.5);
    assert!(
        is_pill_bg(&working_center),
        "working ring must be hollow at center, got {working_center:?}"
    );
    let working_patch = patch(&hook_pixels, mark_box(rect_b));
    assert!(
        working_patch.iter().any(is_secondary),
        "working ring must draw secondary perimeter pixels"
    );
    assert!(
        !working_patch.iter().any(is_caution),
        "working ring must never be caution-coloured"
    );
    // Done: secondary check glyph (not ellipsized into "…"), never caution-coloured.
    let done_box = mark_box(rect_c);
    let done_patch = patch(&hook_pixels, done_box);
    assert!(
        done_patch.iter().any(is_secondary),
        "done check glyph must paint secondary pixels"
    );
    let done_upper_half = patch(
        &hook_pixels,
        Rect::new(
            done_box.x,
            done_box.y,
            done_box.width,
            done_box.height * 0.5,
        ),
    );
    assert!(
        done_upper_half.iter().any(is_secondary),
        "done check glyph must paint in upper half of mark slot (not ellipsized to '…')"
    );
    assert!(
        !done_patch.iter().any(is_caution),
        "done check glyph must never be caution-coloured"
    );
    scene.release_scope(&c);
    assert!(scene.set_scope_presence(&a, tze_hud_scene::dock::DockReportedState::Working, 2_000,));

    // Working session without hook never prints 'No hook' and hover preserves label.
    assert_eq!(scene.dock_reply_target(&a), Err("Reply unavailable"));
    assert!(scene.set_dock_roster_mode(tze_hud_scene::dock::DockRosterMode::Collapsed));
    let collapsed = scene.dock_roster_view().unwrap();
    assert!(!collapsed.expanded);
    let collapsed_summary = collapsed.summary.expect("collapsed summary");
    assert_eq!(collapsed_summary.text, "2 sessions · 1 unread");
    let (_, collapsed_pixels) = render(&mut gpu, &mut scene);
    assert!(
        patch(&collapsed_pixels, collapsed_summary.rect)
            .iter()
            .any(|p| !is_blank(p)),
        "collapsed summary must paint pill and chevron"
    );
    scene.overlay.chrome_states.insert(
        "dock-roster-expand".into(),
        tze_hud_scene::ChromeLocalState {
            hovered: true,
            ..Default::default()
        },
    );
    let (_, collapsed_hovered) = render(&mut gpu, &mut scene);
    assert_ne!(
        patch(&collapsed_pixels, collapsed_summary.rect),
        patch(&collapsed_hovered, collapsed_summary.rect),
        "hovering collapsed summary must change visual state"
    );
    scene.overlay.chrome_states.remove("dock-roster-expand");
    assert!(scene.set_dock_roster_mode(tze_hud_scene::dock::DockRosterMode::Expanded));

    // R10.8 S3: add enough sessions to overflow the 360 px display -> overflow summary draws.
    for i in 0..8 {
        reg(
            &mut scene,
            &scoped_namespace("claude", &format!("extra-{i}")),
            &format!("s-{i}"),
        );
    }
    let overflow_view = scene.dock_roster_view().unwrap();
    let summary = overflow_view
        .summary
        .expect("overflow summary must exist on 360px display");
    assert!(summary.text.starts_with('+'));
    let (_, overflow_pixels) = render(&mut gpu, &mut scene);
    assert!(
        patch(&overflow_pixels, summary.rect)
            .iter()
            .any(|p| !is_blank(p)),
        "overflow summary slot must paint pixels"
    );

    // R10.6 S6: hiding widgets class draws no row, mark or summary while marks keep updating.
    scene.set_owner_hidden(SurfaceClasses {
        widgets: true,
        ..SurfaceClasses::NONE
    });
    scene.set_tile_unread_count(tile, 0);
    assert_eq!(scene.scope_unread_count(&a), 0);
    let (_, hidden_pixels) = render(&mut gpu, &mut scene);
    assert!(patch(&hidden_pixels, rect_a).iter().all(is_blank));
    assert!(patch(&hidden_pixels, summary.rect).iter().all(is_blank));
}
