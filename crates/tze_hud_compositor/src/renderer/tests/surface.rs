use super::*;

fn primary_of(build: &super::frame::WindowedFrameBuild) -> crate::FrameTarget {
    let (w, h) = build.size();
    crate::FrameTarget::primary(w, h)
}

#[test]
fn adapter_identity_preserves_actual_wgpu_fields_without_a_gpu() {
    let identity = CompositorAdapterInfo::from(wgpu::AdapterInfo {
        name: "llvmpipe (LLVM 19.1.7, 256 bits)".to_string(),
        vendor: 0x10005,
        device: 0,
        device_type: wgpu::DeviceType::Cpu,
        driver: "llvmpipe".to_string(),
        driver_info: "Mesa 24.2".to_string(),
        backend: wgpu::Backend::Vulkan,
    });

    assert_eq!(identity.name, "llvmpipe (LLVM 19.1.7, 256 bits)");
    assert_eq!(identity.backend, "Vulkan");
    assert_eq!(identity.device_type, "Cpu");
    assert_eq!(identity.driver, "llvmpipe");
    assert_eq!(identity.driver_info, "Mesa 24.2");
    assert_eq!(identity.vendor, 0x10005);
    assert_eq!(identity.device, 0);
}

// ── Chrome layer pixel tests ──────────────────────────────────────────────

/// Invariant 3 pixel test: the safe-mode overlay is drawn by the windowed frame
/// above even the highest-z agent tile, so no agent content can occlude it.
///
/// Builds the same scene twice through `build_windowed_frame` and captures the
/// pixels: without the overlay the max-z red tile shows through; with it the
/// tile is dimmed.
#[tokio::test]
async fn test_chrome_always_above_max_zorder_tile() {
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(256, 256).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);

    // Agent tiles must use z_order < ZONE_TILE_Z_MIN (0x8000_0000); u32::MAX is
    // reserved for runtime zone tiles.
    use tze_hud_scene::types::ZONE_TILE_Z_MIN;
    let max_agent_z = ZONE_TILE_Z_MIN - 1; // 0x7FFF_FFFF
    let mut scene = SceneGraph::new(256.0, 256.0);
    let tab_id = scene.create_tab("test", 0).unwrap();
    let lease_id = scene.grant_lease("agent", 60_000);
    let tile_id = scene
        .create_tile(
            tab_id,
            "agent",
            lease_id,
            Rect::new(0.0, 0.0, 256.0, 256.0),
            max_agent_z,
        )
        .unwrap();
    scene
        .set_tile_root(
            tile_id,
            Node {
                layout: Default::default(),
                id: SceneId::new(),
                children: vec![],
                data: NodeData::SolidColor(SolidColorNode {
                    color: Rgba::new(1.0, 0.0, 0.0, 1.0), // bright red
                    bounds: Rect::new(0.0, 0.0, 256.0, 256.0),
                    radius: None,
                }),
            },
        )
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);

    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let build = compositor.build_windowed_frame(&mut scene, 256, 256);
    let plain = compositor
        .capture_windowed_frame(&build, &primary_of(&build), format)
        .expect("capture");
    let center = (128 * 256 + 128) * 4;
    assert!(
        plain.rgba[center] > 200,
        "without the overlay the max-z tile is plain red: {:?}",
        &plain.rgba[center..center + 4]
    );

    compositor.set_safe_mode_overlay(true);
    let no_panel = compositor.build_windowed_frame(&mut scene, 256, 256);
    let undimmed = compositor
        .capture_windowed_frame(&no_panel, &primary_of(&no_panel), format)
        .expect("capture");
    assert_eq!(
        undimmed.rgba[center..center + 4],
        plain.rgba[center..center + 4]
    );
    compositor.set_control_panel(Some(empty_test_panel()));
    let build = compositor.build_windowed_frame(&mut scene, 256, 256);
    let dimmed = compositor
        .capture_windowed_frame(&build, &primary_of(&build), format)
        .expect("capture");
    assert!(
        dimmed.rgba[center] < plain.rgba[center] - 40,
        "safe-mode overlay covers the max-z tile on panel display: {:?}",
        &dimmed.rgba[center..center + 4]
    );
    compositor.set_control_panel(None);
    compositor.set_safe_mode_overlay(false);
    for (scale, anchor, light) in [
        (1.0, 80.0, false),
        (1.5, 250.0, false),
        (1.875, 250.0, true),
    ] {
        compositor.set_token_map(HashMap::from([
            ("runtime.px_scale".into(), scale.to_string()),
            (
                "font.sans".into(),
                if light {
                    "IBM Plex Sans"
                } else {
                    "DejaVu Sans"
                }
                .into(),
            ),
            (
                "color.surface.container.highest".into(),
                if light { "#F8F8F8" } else { "#2A313D" }.into(),
            ),
            (
                "color.on_surface".into(),
                if light { "#101010" } else { "#E8EBF0" }.into(),
            ),
        ]));
        scene.overlay.drag_handle_context_menu = Some(
            serde_json::from_value(serde_json::json!({
                "element_id": tile_id, "anchor_x": anchor, "anchor_y": anchor, "shown_at_ns": 1
            }))
            .unwrap(),
        );
        scene
            .overlay
            .drag_handle_context_menu
            .as_mut()
            .unwrap()
            .reset_button_rect = Some(Rect::new(anchor + 4.0, anchor + 4.0, 152.0, 24.0));
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        let build = compositor.build_windowed_frame(&mut scene, 256, 256);
        let menu = scene.overlay.drag_handle_context_menu.as_ref().unwrap();
        let button = menu
            .reset_button_rect
            .expect("the painted menu publishes its action bounds");
        assert!(
            button.x >= 0.0
                && button.y >= 0.0
                && button.x + button.width <= 256.01
                && button.y + button.height <= 256.01,
            "the complete scaled menu must fit its display"
        );
        let captured = compositor
            .capture_windowed_frame(&build, &primary_of(&build), format)
            .unwrap();
        let bright = captured
            .rgba
            .chunks_exact(4)
            .enumerate()
            .filter(|(i, p)| {
                button.contains_point((i % 256) as f32, (i / 256) as f32)
                    && p[0] > 150
                    && p[1] > 150
                    && p[2] > 150
            })
            .count();
        assert!(
            bright > 20,
            "Reset to default must contain visible glyphs above its plate"
        );
        compositor.render_frame_headless(&mut scene, &surface);
        let headless = surface.read_pixels(&compositor.device);
        assert!(
            headless
                .chunks_exact(4)
                .enumerate()
                .filter(
                    |(i, p)| button.contains_point((i % 256) as f32, (i / 256) as f32)
                        && if light {
                            p[0] < 100 && p[1] < 100 && p[2] < 100
                        } else {
                            p[0] > 150 && p[1] > 150 && p[2] > 150
                        }
                )
                .count()
                > 20,
            "headless and windowed menu paths both paint the label"
        );
        if light {
            compositor.set_token_map(HashMap::from([
                ("type.body.m.weight".into(), "700".into()),
                ("type.body.m.line_height".into(), "30".into()),
                ("space.s".into(), "12".into()),
                ("space.xxl".into(), "48".into()),
            ]));
            let (menu_cmds, menu_txt) = compositor.collect_context_menu(&mut scene, 256.0, 256.0);
            assert_eq!(menu_cmds.len(), 1);
            assert!(
                menu_cmds[0].radius > 0.0 && menu_cmds[0].border.is_some(),
                "SDF shape.s + outline border"
            );
            let idle_color = menu_cmds[0].color;
            scene.overlay.chrome_states.insert(
                crate::CONTEXT_MENU_RESET_INTERACTION_ID.into(),
                tze_hud_scene::ChromeLocalState {
                    hovered: true,
                    pressed: false,
                    focused: false,
                },
            );
            let (hover_cmds, _) = compositor.collect_context_menu(&mut scene, 256.0, 256.0);
            assert_ne!(
                hover_cmds[0].color, idle_color,
                "hover state layer shifts fill"
            );
            scene
                .overlay
                .chrome_states
                .remove(crate::CONTEXT_MENU_RESET_INTERACTION_ID);
            let raw_w = compositor
                .text_rasterizer
                .as_mut()
                .unwrap()
                .measure_single_line(
                    "Reset to default",
                    menu_txt[0].font_size_px,
                    menu_txt[0].font_family,
                    menu_txt[0].font_weight,
                );
            let rect = scene
                .overlay
                .drag_handle_context_menu
                .as_ref()
                .unwrap()
                .reset_button_rect
                .unwrap();
            assert!(
                (rect.height - 48.0).abs() < 1e-2
                    && menu_txt[0].font_weight == 700
                    && (menu_txt[0].line_height_multiplier - 30.0 / 14.0).abs() < 1e-2
                    && menu_txt[0].bounds_width >= raw_w + 1.0
            );
            compositor.prime_markdown_cache(&scene);
        }
        scene.overlay.drag_handle_context_menu = None;
        let closed = compositor.build_windowed_frame(&mut scene, 256, 256);
        let captured = compositor
            .capture_windowed_frame(&closed, &primary_of(&closed), format)
            .unwrap();
        assert_eq!(
            captured
                .rgba
                .chunks_exact(4)
                .enumerate()
                .filter(
                    |(i, p)| button.contains_point((i % 256) as f32, (i / 256) as f32)
                        && p[0] > 150
                        && p[1] > 150
                        && p[2] > 150
                )
                .count(),
            0,
            "closing the menu must not replay prepared glyphs"
        );
    }
}

/// the system card (backdrop AND text) is the last pass, above a
/// max-z tile and the safe-mode overlay, so the pairing code stays readable.
/// Pixel readback via the admin-capture seam (no swapchain, no deadlock).
#[tokio::test]
async fn test_system_card_drawn_above_safe_mode_overlay_and_content() {
    use crate::renderer::{SystemCardKind, SystemCardModel};
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(800, 600).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);

    let mut scene = SceneGraph::new(800.0, 600.0);
    let tab_id = scene.create_tab("test", 0).unwrap();
    let lease_id = scene.grant_lease("agent", 60_000);
    let tile_id = scene
        .create_tile(
            tab_id,
            "agent",
            lease_id,
            Rect::new(0.0, 0.0, 800.0, 600.0),
            tze_hud_scene::types::ZONE_TILE_Z_MIN - 1,
        )
        .unwrap();
    scene
        .set_tile_root(
            tile_id,
            Node {
                layout: Default::default(),
                id: SceneId::new(),
                children: vec![],
                data: NodeData::SolidColor(SolidColorNode {
                    color: Rgba::new(1.0, 0.0, 0.0, 1.0),
                    bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                    radius: None,
                }),
            },
        )
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    compositor.set_display_layout(crate::DisplayLayout::new(
        vec![
            display_rect("DISPLAY1", true, 0.0, 800.0, 600.0),
            display_rect("DISPLAY3", false, 800.0, 800.0, 600.0),
        ],
        &HashMap::new(),
    ));
    let panel = empty_test_panel();
    compositor.set_safe_mode_overlay(true);
    compositor.set_control_panel(Some(panel.clone()));
    let bare_build = compositor.build_windowed_frame(&mut scene, 800, 600);
    let bare = compositor
        .capture_windowed_frame(
            &bare_build,
            &primary_of(&bare_build),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        )
        .expect("bare overlay capture");
    compositor.set_system_card(Some(SystemCardModel {
        kind: SystemCardKind::Pairing,
        title: "Pair an agent".into(),
        lines: vec!["482913".into()],
        host: None,
        ..Default::default()
    }));

    let build = compositor.build_windowed_frame(&mut scene, 800, 600);
    let frame = compositor
        .capture_windowed_frame(
            &build,
            &primary_of(&build),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        )
        .expect("capture");

    // Use the actual token/font-resolved geometry of the final SDF card.
    let card_rect = compositor
        .ensure_system_card_layout(800.0, 600.0)
        .unwrap()
        .shapes[0]
        .rect;
    let (x0, x1) = (
        card_rect.x.ceil() as usize,
        (card_rect.x + card_rect.w).floor() as usize,
    );
    let (y0, y1) = (
        card_rect.y.ceil() as usize,
        (card_rect.y + card_rect.h).floor() as usize,
    );
    let px = |x: usize, y: usize| &frame.rgba[(y * 800 + x) * 4..(y * 800 + x) * 4 + 4];
    let bare_px = |x: usize, y: usize| &bare.rgba[(y * 800 + x) * 4..(y * 800 + x) * 4 + 4];
    assert_eq!(
        px(x0 + 1, y0 + 1),
        bare_px(x0 + 1, y0 + 1),
        "rounded corner exposes the underlying dimmed tile"
    );
    let center = (x0 + x1) / 2;
    assert_ne!(
        px(center, y0),
        px(center, y0 + 4),
        "SDF hairline is distinct from the inner fill"
    );
    let backdrop = px(x1 - 28, y0 + 12);
    assert!(
        backdrop[0] < 60 && backdrop[2] > 15,
        "card backdrop must be drawn above tile and dim, got {backdrop:?}"
    );
    let bright = (y0..y1)
        .flat_map(|y| (x0..x1).map(move |x| (x, y)))
        .filter(|&(x, y)| px(x, y)[..3].iter().all(|&c| c > 200))
        .count();
    assert!(
        bright > 20,
        "card text must stay bright above the safe-mode dim ({bright} bright px)"
    );
    // (b) Panel on DISPLAY3 leaves primary undimmed with pairing card uncovered.
    compositor.set_control_panel_on_display(Some(panel), Some("DISPLAY3".into()));
    let side_build = compositor.build_windowed_frame(&mut scene, 800, 600);
    let cap = compositor
        .capture_windowed_frame(
            &side_build,
            &primary_of(&side_build),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        )
        .expect("primary capture with secondary panel");
    let px_u = |x: usize, y: usize| &cap.rgba[(y * 800 + x) * 4..(y * 800 + x) * 4 + 4];
    assert!(
        px_u(4, 4)[0] > 200 && px_u(4, 4)[1] < 40,
        "primary stays undimmed"
    );
    let card_u = px_u(x1 - 28, y0 + 12);
    assert!(
        card_u[0] < 140 && card_u[2] > 15,
        "pairing card over undimmed red: {card_u:?}"
    );
}

// ── Headless parity tests ─────────────────────────────────────────────────

/// Verify that `render_frame` (surface-agnostic) works with a `HeadlessSurface`
/// as a `&dyn CompositorSurface`.  This is the core headless parity assertion:
/// the same method that would be used with a windowed surface works headlessly.
#[tokio::test]
async fn test_render_frame_via_compositor_surface_trait() {
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(256, 256).await);
    let mut scene = SceneGraph::new(256.0, 256.0);

    // Prime before render per the Stage-4 commit-time prime contract.
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    // render_frame takes &dyn CompositorSurface — no special headless branch.
    let telemetry = compositor.render_frame(
        &mut scene,
        &surface as &dyn crate::surface::CompositorSurface,
    );
    assert!(telemetry.frame_time_us > 0, "frame time must be non-zero");
    assert_eq!(telemetry.tile_count, 0, "empty scene has no tiles");
}

/// lock-scope split: `build_windowed_frame` must produce the frame's
/// scene geometry WITHOUT touching the surface, and `present_windowed_frame`
/// must then consume that build to yield equivalent telemetry.
///
/// This pins the structural property the drag-input fix depends on: the scene
/// reads (vertex/geometry build) happen in a phase that takes NO surface, so the
/// windowed frame loop can drop the scene lock before the vsync-blocking
/// `acquire_frame()` + submit + poll runs inside `present_windowed_frame`. The
/// build method's signature — `(&mut scene, surf_w, surf_h)` with no surface —
/// is itself the compile-time guarantee; this test additionally confirms real
/// geometry flows out of the lock-held build phase and that a subsequent present
/// reports the same tile count.
#[tokio::test]
async fn build_windowed_frame_decoupled_from_surface_then_presents() {
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(1280, 720).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);

    // A zone publish with an opaque backdrop guarantees non-empty flat-rect
    // geometry so the assertion is meaningful (not a vacuously-empty scene).
    let mut scene = SceneGraph::new(1280.0, 720.0);
    scene.register_zone(ZoneDefinition {
        id: SceneId::new(),
        name: "notification-area".to_owned(),
        description: "notification area zone".to_owned(),
        geometry_policy: GeometryPolicy::EdgeAnchored {
            edge: DisplayEdge::Top,
            height_pct: 0.08,
            width_pct: 0.70,
            margin_px: 12.0,
        },
        accepted_media_types: vec![ZoneMediaType::ShortTextWithIcon],
        rendering_policy: RenderingPolicy {
            font_size_px: Some(18.0),
            backdrop: Some(Rgba::new(0.0, 0.0, 0.0, 1.0)),
            backdrop_opacity: Some(0.9),
            text_color: Some(Rgba::new(1.0, 1.0, 1.0, 1.0)),
            ..Default::default()
        },
        contention_policy: ContentionPolicy::Stack { max_depth: 8 },
        max_publishers: 4,
        auto_clear_ms: Some(5_000),
        ephemeral: false,
        layer_attachment: LayerAttachment::Background,
    });
    scene
        .publish_to_zone(
            "notification-area",
            ZoneContent::Notification(NotificationPayload {
                progress: None,
                text: "Backdrop for build/present split test".to_owned(),
                icon: String::new(),
                urgency: 1,
                ttl_ms: None,
                title: String::new(),
                actions: Vec::new(),
                blocks: Vec::new(),
            }),
            "test",
            None,
            None,
            None,
        )
        .unwrap();

    // Prime per the Stage-4 commit-time prime contract.
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);

    // ── Build phase: scene reads only, NO surface argument ─────────────────
    let build = compositor.build_windowed_frame(&mut scene, 1280, 720);
    assert!(
        build.vertex_count() > 0,
        "build_windowed_frame must produce flat-rect geometry from the scene \
         alone, with no surface acquired (this is what lets the frame loop drop \
         the scene lock before acquire_frame)"
    );
    let built_tiles = build.tile_count();
    // Drag-handle geometry is precomputed in the build phase too (scene-free at
    // present time); with no portal tiles here it is simply empty, but the field
    // must be populated by the build, not the present.
    let _ = build.drag_handle_vertex_count();

    // ── Present phase: consumes the build against the surface ──────────────
    let outcome = compositor.present_windowed_frame_with_outcome(
        build,
        &surface as &dyn crate::surface::CompositorSurface,
    );
    assert!(outcome.surface_acquired);
    assert!(outcome.gpu_submitted);
    let telemetry = outcome.telemetry;
    assert!(
        telemetry.frame_time_us > 0,
        "present must record a frame time"
    );
    assert_eq!(
        telemetry.tile_count, built_tiles,
        "present must carry through the tile count recorded during build"
    );
}

/// An admin capture renders a built frame offscreen without acquiring or
/// presenting anything, and returns the frame's pixels.
#[tokio::test]
async fn capture_windowed_frame_reads_back_the_built_frame() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(320, 200).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = SceneGraph::new(320.0, 200.0);
    let tab = scene.create_tab("capture", 0).unwrap();
    let lease = scene.grant_lease("capture", 60_000);
    let tile = scene
        .create_tile(tab, "capture", lease, Rect::new(16.0, 16.0, 128.0, 64.0), 1)
        .unwrap();
    scene
        .set_tile_root(
            tile,
            Node {
                layout: Default::default(),
                id: SceneId::new(),
                children: vec![],
                data: NodeData::SolidColor(SolidColorNode {
                    color: Rgba::new(1.0, 0.0, 0.0, 1.0),
                    bounds: Rect::new(0.0, 0.0, 128.0, 64.0),
                    radius: None,
                }),
            },
        )
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);

    let build = compositor.build_windowed_frame(&mut scene, 320, 200);
    let frame = compositor
        .capture_windowed_frame(
            &build,
            &primary_of(&build),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        )
        .expect("capture");
    assert_eq!((frame.width, frame.height), (320, 200));
    assert_eq!(frame.rgba.len(), 320 * 200 * 4);
    let inside = (40 * frame.width as usize + 40) * 4;
    let red = &frame.rgba[inside..inside + 4];
    assert!(
        red[0] > 200 && red[1] < 40 && red[2] < 40 && red[3] == 255,
        "captured tile must contain actual red pixels: {red:?}"
    );
    let outside = (180 * frame.width as usize + 290) * 4;
    assert_ne!(
        red,
        &frame.rgba[outside..outside + 4],
        "capture must distinguish the rendered tile from its background"
    );

    let build = compositor.build_windowed_frame(&mut scene, 320, 200);
    let unsupported = compositor.capture_windowed_frame(
        &build,
        &primary_of(&build),
        wgpu::TextureFormat::Rgba16Float,
    );
    assert!(matches!(
        unsupported,
        Err(crate::CaptureError::UnsupportedFormat(_))
    ));
}

/// Verify that forced software adapter selection uses a CPU and downlevel limits.
#[tokio::test]
async fn test_new_headless_with_force_software_env_var() {
    if gpu::should_skip_gpu_tests() {
        return;
    }
    const SOFTWARE: &str = "HEADLESS_FORCE_SOFTWARE";
    const PROOF: &str = "headless-software-proof: ";
    let _gpu = GPU_INIT_MUTEX.lock().await;
    if !std::env::var(SOFTWARE).is_ok_and(|value| value.trim() == "1") {
        use tokio::io::AsyncReadExt;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("renderer::tests::surface::test_new_headless_with_force_software_env_var")
            .env(SOFTWARE, "1")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn software adapter test child");
        let mut stdout = String::new();
        let wait = async {
            let mut pipe = child.stdout.take().unwrap();
            pipe.read_to_string(&mut stdout).await?;
            child.wait().await
        };
        let finished = tokio::time::timeout(std::time::Duration::from_secs(60), wait).await;
        let Ok(Ok(status)) = finished else {
            let killed = child.start_kill();
            let reaped = child.wait().await;
            panic!("software test child incomplete: {finished:?}, {killed:?}, {reaped:?}");
        };
        let mut proofs = stdout.lines().filter_map(|line| line.strip_prefix(PROOF));
        match (status.success(), proofs.next(), proofs.next()) {
            (true, Some("direct Cpu"), None) => println!("\n{PROOF}child Cpu"),
            (true, Some("direct NoAdapter"), None) => println!("\n{PROOF}child NoAdapter"),
            evidence => panic!("invalid child adapter proof ({status}): {evidence:?}"),
        }
        return;
    }
    let outcome = match Compositor::new_headless(64, 64).await {
        Ok(compositor) => {
            let limits = compositor.device.limits();
            let max_dimension = limits.max_texture_dimension_2d;
            let mut expected = wgpu::Limits::downlevel_defaults();
            expected.max_texture_dimension_2d = max_dimension;
            assert_eq!(limits, expected);
            for (width, height) in [(max_dimension + 1, 1), (1, max_dimension + 1)] {
                let rejected = Compositor::new_headless(width, height).await;
                let Err(CompositorError::DeviceCreation(message)) = rejected else {
                    panic!("dimensions beyond the actual texture limit must be rejected");
                };
                assert!(message.contains(&format!("{width}x{height}")));
                assert!(message.contains(&format!("<= {max_dimension}")));
            }
            assert_eq!(compositor.adapter_info().device_type, "Cpu");
            "Cpu"
        }
        Err(CompositorError::NoAdapter) if !gpu_required() => "NoAdapter",
        Err(e) => panic!("unexpected error with HEADLESS_FORCE_SOFTWARE=1: {e}"),
    };
    println!("\n{PROOF}direct {outcome}");
}

// ── Multi-display targets (hud-1pt5h) ──────────────────────────────────────

/// A 128x128 tile of `color` at the scene origin.
fn corner_tile_scene(color: Rgba) -> SceneGraph {
    let mut scene = SceneGraph::new(256.0, 256.0);
    let tab_id = scene.create_tab("test", 0).unwrap();
    let lease_id = scene.grant_lease("agent", 60_000);
    let tile_id = scene
        .create_tile(
            tab_id,
            "agent",
            lease_id,
            Rect::new(0.0, 0.0, 128.0, 128.0),
            1,
        )
        .unwrap();
    scene
        .set_tile_root(
            tile_id,
            Node {
                layout: Default::default(),
                id: SceneId::new(),
                children: vec![],
                data: NodeData::SolidColor(SolidColorNode {
                    color,
                    bounds: Rect::new(0.0, 0.0, 128.0, 128.0),
                    radius: None,
                }),
            },
        )
        .unwrap();
    scene
}

/// A display window up and to the left of the primary sees the scene origin
/// at its own (128, 128): the shared frame is translated, not stretched.
#[tokio::test]
async fn offset_display_target_shows_scene_translated() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(256, 256).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = corner_tile_scene(Rgba::new(1.0, 0.0, 0.0, 1.0));
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);

    let build = compositor.build_windowed_frame(&mut scene, 256, 256);
    let target = crate::FrameTarget {
        x: -128.0,
        y: -128.0,
        width: 256,
        height: 256,
        primary: false,
    };
    let frame = compositor
        .capture_windowed_frame(&build, &target, wgpu::TextureFormat::Rgba8UnormSrgb)
        .expect("capture");
    let px = |x: usize, y: usize| &frame.rgba[(y * 256 + x) * 4..(y * 256 + x) * 4 + 4];
    assert!(
        px(200, 200)[0] > 200,
        "tile lands at the target's lower right: {:?}",
        px(200, 200)
    );
    assert!(
        px(50, 50)[0] < 100,
        "nothing at the target's upper left: {:?}",
        px(50, 50)
    );

    frame_signature_ignores_content_outside_the_target(&mut compositor);
    zone_assigned_to_secondary_display_renders_there(&mut compositor);
}

/// A window's signature only reflects content inside it: changing a tile on
/// the primary leaves a window that does not overlap it unchanged.
fn frame_signature_ignores_content_outside_the_target(compositor: &mut Compositor) {
    let away = crate::FrameTarget {
        x: 1000.0,
        y: 0.0,
        width: 256,
        height: 256,
        primary: false,
    };
    let overlapping = crate::FrameTarget {
        x: -64.0,
        y: -64.0,
        width: 256,
        height: 256,
        primary: false,
    };
    let mut signatures = Vec::new();
    for color in [Rgba::new(1.0, 0.0, 0.0, 1.0), Rgba::new(0.0, 1.0, 0.0, 1.0)] {
        let mut scene = corner_tile_scene(color);
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        let build = compositor.build_windowed_frame(&mut scene, 256, 256);
        signatures.push((
            compositor.frame_signature(&build, &away),
            compositor.frame_signature(&build, &overlapping),
        ));
    }
    assert_eq!(
        signatures[0].0, signatures[1].0,
        "off-window change is invisible"
    );
    assert_ne!(
        signatures[0].1, signatures[1].1,
        "on-window change is visible"
    );
    let mut scene = corner_tile_scene(Rgba::new(1.0, 0.0, 0.0, 1.0));
    let tile_id = scene.visible_tiles()[0].id;
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let idle = compositor.build_windowed_frame(&mut scene, 256, 256);
    let idle_away = compositor.frame_signature(&idle, &away);
    let idle_overlap = compositor.frame_signature(&idle, &overlapping);
    let version = scene.version;
    let epoch = scene.geometry_epoch;
    scene.set_drag_active(tile_id);
    assert_eq!(scene.version, version);
    assert_eq!(
        scene.geometry_epoch,
        epoch + 1,
        "border admission bypasses content-cache churn"
    );
    let active = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(compositor.frame_signature(&active, &away), idle_away);
    assert_ne!(
        compositor.frame_signature(&active, &overlapping),
        idle_overlap
    );
    scene.set_drag_active(tile_id);
    assert_eq!(scene.geometry_epoch, epoch + 1);
    let unchanged = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(
        compositor.frame_signature(&unchanged, &overlapping),
        compositor.frame_signature(&active, &overlapping)
    );
    scene.clear_drag_active(tile_id);
    let cleared = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(
        compositor.frame_signature(&cleared, &overlapping),
        idle_overlap
    );

    // Adding and removing a second off-target tile (with rounded rect + text)
    // must leave `away`'s signature strictly unchanged.
    let tab_id = scene.active_tab.unwrap();
    let lease_id = scene.tiles[&tile_id].lease_id;
    let ns = scene.tiles[&tile_id].namespace.clone();
    let extra_tile = scene
        .create_tile(tab_id, &ns, lease_id, Rect::new(10.0, 10.0, 80.0, 60.0), 2)
        .unwrap();
    let extra_text = leaf(NodeData::TextMarkdown(TextMarkdownNode {
        content: "off-target".into(),
        bounds: Rect::new(4.0, 4.0, 72.0, 52.0),
        font_size_px: 14.0,
        font_family: FontFamily::SystemSansSerif,
        alignment: TextAlign::Start,
        color: Rgba::WHITE,
        background: None,
        color_runs: Box::default(),
        overflow: TextOverflow::Clip,
    }));
    let mut extra_root = solid_node(
        Rect::new(0.0, 0.0, 80.0, 60.0),
        Rgba::new(0.0, 0.0, 1.0, 1.0),
        Some(8.0),
    );
    extra_root.children.push(extra_text.id);
    scene
        .set_tile_root_tree_checked(extra_tile, extra_root, vec![extra_text], &ns)
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let with_extra = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(
        compositor.frame_signature(&with_extra, &away),
        idle_away,
        "adding an off-target tile must not perturb another display's signature"
    );
    assert_ne!(
        compositor.frame_signature(&with_extra, &overlapping),
        idle_overlap
    );
    scene.delete_tile(extra_tile, &ns).unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let without_extra = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(
        compositor.frame_signature(&without_extra, &away),
        idle_away,
        "removing an off-target tile must restore/keep another display's signature"
    );

    scene.overlay.drag_handle_context_menu = Some(
        serde_json::from_value(serde_json::json!({
            "element_id": tile_id, "anchor_x": 80.0, "anchor_y": 80.0, "shown_at_ns": 1
        }))
        .unwrap(),
    );
    let menu = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(compositor.frame_signature(&menu, &away), idle_away);
    assert_ne!(
        compositor.frame_signature(&menu, &overlapping),
        idle_overlap
    );
    let mapped = compositor
        .capture_windowed_frame(&menu, &overlapping, wgpu::TextureFormat::Rgba8UnormSrgb)
        .unwrap();
    assert!(
        mapped
            .rgba
            .chunks_exact(4)
            .enumerate()
            .any(|(i, p)| (144..256).contains(&(i % 256))
                && (144..176).contains(&(i / 256))
                && p[0] > 150
                && p[1] > 150
                && p[2] > 150),
        "menu text must translate into overlapping display targets"
    );
    scene.overlay.drag_handle_context_menu = None;
    let closed = compositor.build_windowed_frame(&mut scene, 256, 256);
    assert_eq!(
        compositor.frame_signature(&closed, &overlapping),
        idle_overlap
    );
    // An actual collected jump pill can change without any body geometry/text
    // changing. Secondary display submission must see each foreground delta.
    let mut scene = corner_tile_scene(Rgba::new(0.0, 0.0, 0.0, 1.0));
    let tile = *scene.tiles.keys().next().unwrap();
    scene
        .register_tile_scroll_config(
            tile,
            TileScrollConfig {
                content_height: Some(800.0),
                ..TileScrollConfig::vertical()
            },
        )
        .unwrap();
    scene.set_tile_follow_tail_at_tail(tile, false);
    scene.set_tile_unread_count(tile, 3);
    let (rects, labels) = compositor.collect_scroll_affordances(&scene);
    assert_eq!(labels.len(), 1);
    assert_eq!(rects.len(), 1);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let _appearing = compositor.build_windowed_frame(&mut scene, 256, 256);
    compositor.portal_tile_anim_states.clear();
    let build = compositor.build_windowed_frame(&mut scene, 256, 256);
    let outside = compositor.frame_signature(&build, &away);
    let mut inside = compositor.frame_signature(&build, &overlapping);
    for change in 0..3 {
        match change {
            0 => scene.set_tile_unread_count(tile, 4),
            1 => {
                compositor
                    .token_map
                    .insert("portal.jump_to_latest.color".into(), "#0000FF".into());
            }
            _ => scene.set_tile_follow_tail_at_tail(tile, true),
        }
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        let build = compositor.build_windowed_frame(&mut scene, 256, 256);
        assert_eq!(
            compositor.frame_signature(&build, &away),
            outside,
            "off-target foreground changes stay idle"
        );
        let changed = compositor.frame_signature(&build, &overlapping);
        assert_ne!(
            changed, inside,
            "visible foreground change {change} must present"
        );
        inside = changed;
    }
}

/// A zone assigned to a secondary display renders in that display's window
/// and its hit regions move with it; the primary no longer shows it.
fn zone_assigned_to_secondary_display_renders_there(compositor: &mut Compositor) {
    compositor.set_display_layout(crate::DisplayLayout::new(
        vec![
            crate::DisplayRect {
                name: "MAIN".into(),
                rect: Rect::new(0.0, 0.0, 256.0, 256.0),
                primary: true,
            },
            crate::DisplayRect {
                name: "SIDE".into(),
                rect: Rect::new(256.0, -128.0, 256.0, 256.0),
                primary: false,
            },
        ],
        &HashMap::from([("notif".to_string(), "side".to_string())]),
    ));
    let side = crate::FrameTarget {
        x: 256.0,
        y: -128.0,
        width: 256,
        height: 256,
        primary: false,
    };

    let mut frames = Vec::new();
    for publish in [false, true] {
        let mut scene = SceneGraph::new(256.0, 256.0);
        let _tab = scene.create_tab("Main", 0).unwrap();
        scene.register_zone(tze_hud_scene::types::ZoneDefinition {
            id: SceneId::new(),
            name: "notif".to_string(),
            description: "Stack zone".to_string(),
            geometry_policy: tze_hud_scene::types::GeometryPolicy::Relative {
                x_pct: 0.1,
                y_pct: 0.1,
                width_pct: 0.8,
                height_pct: 0.5,
            },
            accepted_media_types: vec![tze_hud_scene::types::ZoneMediaType::ShortTextWithIcon],
            rendering_policy: tze_hud_scene::types::RenderingPolicy {
                font_size_px: Some(16.0),
                ..Default::default()
            },
            contention_policy: ContentionPolicy::Stack { max_depth: 5 },
            max_publishers: 8,
            auto_clear_ms: None,
            layer_attachment: tze_hud_scene::types::LayerAttachment::Chrome,
            ephemeral: false,
        });
        if publish {
            scene
                .publish_to_zone(
                    "notif",
                    ZoneContent::Notification(NotificationPayload {
                        progress: None,
                        text: "Hello".to_string(),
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
        }
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        let build = compositor.build_windowed_frame(&mut scene, 256, 256);
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let primary = compositor
            .capture_windowed_frame(&build, &primary_of(&build), format)
            .expect("capture primary");
        let secondary = compositor
            .capture_windowed_frame(&build, &side, format)
            .expect("capture secondary");
        if publish {
            compositor.populate_zone_hit_regions(&mut scene, 256.0, 256.0);
            let dismiss = scene.overlay.zone_hit_regions[0].bounds;
            assert!(
                dismiss.x >= 256.0 && dismiss.y >= -128.0 && dismiss.y < 128.0,
                "hit regions are in scene space on the secondary: {dismiss:?}"
            );
        }
        frames.push((primary.rgba, secondary.rgba));
    }
    assert_eq!(
        frames[0].0, frames[1].0,
        "the primary does not show the zone"
    );
    assert_ne!(frames[0].1, frames[1].1, "the secondary shows the zone");
}

/// Places each question on the display it is handed.
#[derive(Debug, Default)]
struct QueuedPlacer(std::sync::Mutex<Option<String>>);

impl tze_hud_scene::QuestionPlacer for QueuedPlacer {
    fn place(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

/// R12.1: a question placed on another display draws in its own stack on
/// that display's rect, with hit regions there; it stays put when another
/// display is focused and on a same-key replacement (S4), and falls back to
/// the notification display when its display disconnects (S7).
#[tokio::test]
async fn placed_questions_draw_in_a_stack_on_their_display() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(256, 256).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let display = |name: &str, x: f32, primary| crate::DisplayRect {
        name: name.into(),
        rect: Rect::new(x, 0.0, 256.0, 256.0),
        primary,
    };
    let three = vec![
        display("MAIN", 0.0, true),
        display("SIDE", 256.0, false),
        display("THIRD", 512.0, false),
    ];
    compositor.set_display_layout(crate::DisplayLayout::new(three.clone(), &HashMap::new()));
    let side = crate::FrameTarget {
        x: 256.0,
        y: 0.0,
        width: 256,
        height: 256,
        primary: false,
    };
    let mut scene = SceneGraph::new(256.0, 256.0);
    let _tab = scene.create_tab("Main", 0).unwrap();
    scene.register_zone(tze_hud_scene::types::ZoneDefinition {
        id: SceneId::new(),
        name: "notification-area".to_string(),
        description: "Stack zone".to_string(),
        geometry_policy: tze_hud_scene::types::GeometryPolicy::Relative {
            x_pct: 0.5,
            y_pct: 0.0,
            width_pct: 0.5,
            height_pct: 0.8,
        },
        accepted_media_types: vec![tze_hud_scene::types::ZoneMediaType::ShortTextWithIcon],
        rendering_policy: tze_hud_scene::types::RenderingPolicy {
            font_size_px: Some(16.0),
            ..Default::default()
        },
        contention_policy: ContentionPolicy::Stack { max_depth: 5 },
        max_publishers: 8,
        auto_clear_ms: None,
        layer_attachment: tze_hud_scene::types::LayerAttachment::Chrome,
        ephemeral: false,
    });
    let placer = Arc::new(QueuedPlacer::default());
    scene.overlay.question_placer = Some(placer.clone());
    let card = |text: &str, question: bool| {
        ZoneContent::Notification(NotificationPayload {
            progress: None,
            text: text.to_string(),
            icon: String::new(),
            urgency: 1,
            ttl_ms: None,
            title: String::new(),
            actions: question
                .then(|| tze_hud_scene::types::NotificationAction {
                    copy: None,
                    reply: None,
                    label: "Yes".into(),
                    callback_id: Some("yes".into()),
                    url: None,
                    role: None,
                })
                .into_iter()
                .collect(),
            blocks: Vec::new(),
        })
    };
    let publish = |scene: &mut SceneGraph, text: &str, question: bool| {
        scene
            .publish_to_zone(
                "notification-area",
                card(text, question),
                "agent-a",
                Some("k".into()).filter(|_| question),
                None,
                None,
            )
            .unwrap();
    };
    *placer.0.lock().unwrap() = Some("SIDE".into());
    publish(&mut scene, "Status", false);
    publish(&mut scene, "Deploy?", true);

    let draw = |compositor: &mut Compositor, scene: &mut SceneGraph| {
        compositor.prime_markdown_cache(scene);
        compositor.prime_truncation_cache(scene);
        let build = compositor.build_windowed_frame(scene, 256, 256);
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let primary = compositor
            .capture_windowed_frame(&build, &primary_of(&build), format)
            .expect("capture primary")
            .rgba;
        let secondary = compositor
            .capture_windowed_frame(&build, &side, format)
            .expect("capture secondary")
            .rgba;
        compositor.populate_zone_hit_regions(scene, 256.0, 256.0);
        let on = |rect: Rect| if rect.x >= 256.0 { "SIDE" } else { "MAIN" };
        let cards: Vec<_> = scene
            .overlay
            .notification_geometry
            .iter()
            .map(|card| on(card.bounds))
            .collect();
        let regions: Vec<_> = scene
            .overlay
            .zone_hit_regions
            .iter()
            .map(|region| on(region.bounds))
            .collect();
        (primary, secondary, cards, regions)
    };

    let base_tokens = tze_hud_config::themes::resolve_config_tokens(&HashMap::from([(
        "motion.enter.ms".into(),
        "0".into(),
    )]));
    scene
        .zone_registry
        .zones
        .get_mut("notification-area")
        .unwrap()
        .rendering_policy = tze_hud_config::build_effective_policy(
        "notification-area",
        &RenderingPolicy::default(),
        &base_tokens,
    );
    compositor.set_token_map(base_tokens);
    let (primary, secondary, cards, regions) = draw(&mut compositor, &mut scene);
    // Each display stacks from the zone's top: the question tops SIDE's
    // stack, the status card MAIN's.
    let mut sorted = cards.clone();
    sorted.sort();
    assert_eq!(sorted, ["MAIN", "SIDE"]);
    assert!(regions.contains(&"SIDE") && regions.contains(&"MAIN"));
    let side_card = scene
        .overlay
        .notification_geometry
        .iter()
        .find(|card| card.bounds.x >= 256.0)
        .unwrap()
        .bounds;
    let main_card = scene
        .overlay
        .notification_geometry
        .iter()
        .find(|card| card.bounds.x < 256.0)
        .unwrap()
        .bounds;
    assert_eq!(side_card.x - 256.0, main_card.x, "same zone position");
    assert_eq!(
        side_card.y, main_card.y,
        "each display's stack starts at its top"
    );
    assert_eq!(side_card.width, main_card.width, "same rect and scale");

    // SIDE at twice the scale with a pre-scaled primary RenderingPolicy:
    // text, buttons, padding and radius all scale 2x on SIDE.
    let side_1x = scene
        .overlay
        .notification_geometry
        .iter()
        .find(|card| card.bounds.x >= 256.0)
        .unwrap()
        .clone();
    let mut tokens = compositor.token_map.clone();
    tze_hud_config::tokens::set_zone_px_scale(
        &mut tokens,
        &crate::placed_zone_key("notification-area", "SIDE"),
        2.0,
    );
    compositor.set_token_map(tokens);
    draw(&mut compositor, &mut scene);
    let card_on = |side: bool| {
        scene
            .overlay
            .notification_geometry
            .iter()
            .find(|card| (card.bounds.x >= 256.0) == side)
            .unwrap()
            .clone()
    };
    let (main_2x, side_2x) = (card_on(false), card_on(true));
    assert!((side_2x.actions[0].height / side_1x.actions[0].height - 2.0).abs() < 0.05);
    assert!(
        ((side_2x.actions[0].x - side_2x.bounds.x) / (side_1x.actions[0].x - side_1x.bounds.x)
            - 2.0)
            .abs()
            < 0.05
    );
    let items = compositor.collect_text_items(&scene, 256.0, 256.0);
    let main_txt = items.iter().find(|i| &*i.text == "Status").unwrap();
    let side_txt = items.iter().find(|i| &*i.text == "Deploy?").unwrap();
    assert!((side_txt.font_size_px / main_txt.font_size_px - 2.0).abs() < 0.05);
    let cmds = compositor.collect_all_rounded_rect_cmds(&scene, 256.0, 256.0);
    let radius_for = |b: Rect| {
        cmds.content
            .iter()
            .chain(&cmds.chrome)
            .find(|c| (c.x - b.x).abs() < 0.1 && (c.width - b.width).abs() < 0.1)
            .unwrap()
            .radius
    };
    assert!((radius_for(side_2x.bounds) / radius_for(main_2x.bounds) - 2.0).abs() < 0.05);

    // S4: focusing THIRD moves nothing; a same-key replacement stays.
    *placer.0.lock().unwrap() = Some("THIRD".into());
    publish(&mut scene, "Deploy now?", true);
    let (primary_after, secondary_after, cards_after, _) = draw(&mut compositor, &mut scene);
    assert_eq!(cards_after, cards);
    assert_eq!(primary_after, primary, "the primary is unchanged");
    assert_ne!(
        secondary_after, secondary,
        "the replacement redraws on SIDE"
    );

    // S7: SIDE disconnects; its card shows on the notification display.
    let mut two = three;
    two.remove(1);
    compositor.set_display_layout(crate::DisplayLayout::new(two, &HashMap::new()));
    let (_, _, cards_gone, regions_gone) = draw(&mut compositor, &mut scene);
    assert_eq!(cards_gone, ["MAIN", "MAIN"]);
    assert!(regions_gone.iter().all(|display| *display == "MAIN"));
}

fn display_rect(name: &str, primary: bool, x: f32, w: f32, h: f32) -> crate::DisplayRect {
    crate::DisplayRect {
        name: name.into(),
        primary,
        rect: Rect::new(x, 0.0, w, h),
    }
}

fn empty_test_panel() -> crate::ControlPanelModel {
    crate::ControlPanelModel {
        query: String::new(),
        search_caret: Some(crate::PanelCaret {
            cursor: 0,
            anchor: 0,
        }),
        placeholder: String::new(),
        notice: None,
        tiles: vec![],
        chips: vec![],
        state_line: "Paused".into(),
        body: crate::PanelBody::Sections(vec![]),
        hints: vec![],
        hint_end: String::new(),
        focus: crate::PanelFocus::Search,
        hover: None,
        scroll_px: 0.0,
    }
}

/// REQ-safe-mode-single-002/003: flipping safe mode preserves a secondary's
/// signature when the panel is closed or on primary, changing only when open there.
#[tokio::test]
async fn safe_mode_flip_preserves_non_panel_secondary_signature() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(256, 256).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let side = crate::FrameTarget {
        x: 256.0,
        y: 0.0,
        width: 256,
        height: 256,
        primary: false,
    };
    compositor.set_display_layout(crate::DisplayLayout::new(
        vec![
            display_rect("DISPLAY1", true, 0.0, 256.0, 256.0),
            display_rect("DISPLAY2", false, 256.0, 256.0, 256.0),
        ],
        &HashMap::new(),
    ));
    let mut scene = SceneGraph::new(256.0, 256.0);
    let panel = empty_test_panel();
    let sig = |compositor: &mut Compositor, scene: &mut SceneGraph| {
        compositor.prime_markdown_cache(scene);
        compositor.prime_truncation_cache(scene);
        let build = compositor.build_windowed_frame(scene, 256, 256);
        compositor.frame_signature(&build, &side)
    };
    let baseline = sig(&mut compositor, &mut scene);
    compositor.set_safe_mode_overlay(true);
    assert_eq!(
        sig(&mut compositor, &mut scene),
        baseline,
        "no-panel safe mode"
    );
    compositor.set_control_panel(Some(panel.clone()));
    assert_eq!(
        sig(&mut compositor, &mut scene),
        baseline,
        "panel on primary"
    );
    compositor.set_control_panel_on_display(Some(panel), Some("DISPLAY2".into()));
    assert_ne!(
        sig(&mut compositor, &mut scene),
        baseline,
        "panel on DISPLAY2"
    );
    compositor.set_control_panel(None);
    compositor.set_safe_mode_overlay(false);
    assert_eq!(sig(&mut compositor, &mut scene), baseline, "restored");
}
