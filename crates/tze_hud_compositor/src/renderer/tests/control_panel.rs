use super::*;
use crate::{
    ControlPanelModel, PanelBody, PanelChip, PanelControl, PanelFocus, PanelItem, PanelSection,
    PanelTone,
};

fn item(id: &str, label: &str, control: PanelControl) -> PanelItem {
    PanelItem {
        id: id.into(),
        label: label.into(),
        detail: Some("Applies now".into()),
        detail_tone: PanelTone::Normal,
        context: None,
        control,
        badge: None,
        shortcut: None,
        emphasis: PanelTone::Normal,
        status: None,
        reset: false,
        indent: false,
        placeholder: None,
    }
}

fn panel() -> ControlPanelModel {
    ControlPanelModel {
        query: String::new(),
        search_caret: Some(crate::PanelCaret {
            cursor: 0,
            anchor: 0,
        }),
        placeholder: "Search every HUD setting".into(),
        notice: None,
        tiles: vec![item(
            "agents.pause",
            "Pause agents",
            PanelControl::Toggle(false),
        )],
        chips: vec![PanelChip {
            title: "Agents".into(),
            key: "1".into(),
        }],
        state_line: "Agents running".into(),
        body: PanelBody::Sections(vec![PanelSection {
            id: "agents".into(),
            title: "Agents".into(),
            key: Some("Alt+1".into()),
            items: vec![item(
                "agents.pause",
                "Pause agents",
                PanelControl::Toggle(false),
            )],
        }]),
        hints: vec!["↑↓ move".into()],
        hint_end: "Esc close".into(),
        focus: PanelFocus::Search,
        hover: None,
        scroll_px: 0.0,
    }
}

/// A full-screen opaque red tile, so any panel pixel shows as non-red.
fn red_scene(w: f32, h: f32) -> SceneGraph {
    let mut scene = SceneGraph::new(w, h);
    let tab = scene.create_tab("panel", 0).unwrap();
    let lease = scene.grant_lease("agent", 60_000);
    let tile = scene
        .create_tile(tab, "agent", lease, Rect::new(0.0, 0.0, w, h), 1)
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
                    bounds: Rect::new(0.0, 0.0, w, h),
                    radius: None,
                }),
            },
        )
        .unwrap();
    scene
}

fn is_red(p: [u8; 4]) -> bool {
    p[0] > 200 && p[1] < 40 && p[2] < 40
}

/// The open panel draws over the frame (a scrim over the whole surface and
/// an opaque surface inside the inset), closing it restores the frame, and
/// the admin capture never contains it (CP-2).
#[tokio::test]
async fn panel_draws_over_the_frame_and_capture_leaves_it_out() {
    let (w, h) = (640_u32, 400_u32);
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    compositor.init_text_renderer(format);
    let mut scene = red_scene(w as f32, h as f32);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    // Settle the tile fade-in so the red fill is opaque.
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.portal_tile_anim_states.clear();

    let center = |px: &[u8]| crate::test_pixels::pixel_at(px, w, w / 2, h / 2);
    let corner = |px: &[u8]| crate::test_pixels::pixel_at(px, w, 4, 4);

    compositor.render_frame_headless(&mut scene, &surface);
    let before = surface.read_pixels(&compositor.device);
    assert!(is_red(center(&before)) && is_red(corner(&before)));

    assert!(compositor.set_control_panel(Some(panel())));
    assert!(
        !compositor.set_control_panel(Some(panel())),
        "same model: no repaint"
    );
    compositor.render_frame_headless(&mut scene, &surface);
    let open = surface.read_pixels(&compositor.device);
    assert!(
        !is_red(center(&open)),
        "panel surface covers the center: {:?}",
        center(&open)
    );
    let dim = corner(&open);
    assert!(
        !is_red(dim) && dim[0] > dim[1],
        "the scrim dims, not hides, the frame outside the panel: {dim:?}"
    );

    let build = compositor.build_windowed_frame(&mut scene, w, h);
    let target = crate::FrameTarget::primary(w, h);
    let shot = compositor
        .capture_windowed_frame(&build, &target, format)
        .expect("capture");
    let at = |x: u32, y: u32| {
        let i = ((y * shot.width + x) * 4) as usize;
        [
            shot.rgba[i],
            shot.rgba[i + 1],
            shot.rgba[i + 2],
            shot.rgba[i + 3],
        ]
    };
    assert!(
        is_red(at(w / 2, h / 2)) && is_red(at(4, 4)),
        "the admin capture leaves the panel and its scrim out"
    );

    assert!(compositor.set_control_panel(None));
    assert!(
        compositor
            .control_panel_geometry(w as f32, h as f32)
            .is_none()
    );
    compositor.render_frame_headless(&mut scene, &surface);
    let closed = surface.read_pixels(&compositor.device);
    assert_eq!(
        center(&closed),
        center(&before),
        "closing restores the frame"
    );
}

#[tokio::test]
async fn secondary_panel_draws_at_its_scale_and_leaves_pairing_on_primary() {
    let (w, h) = (640, 400);
    let (mut compositor, primary_surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    compositor.init_text_renderer(format);
    let side = crate::FrameTarget {
        x: -760.0,
        y: 80.0,
        width: 760,
        height: 480,
        primary: false,
    };
    let primary = crate::FrameTarget::primary(w, h);
    let side_surface = HeadlessSurface::new(&compositor.device, side.width, side.height);
    compositor.set_display_layout(crate::DisplayLayout::new(
        vec![
            crate::DisplayRect {
                name: "DISPLAY1".into(),
                primary: true,
                rect: Rect::new(0.0, 0.0, w as f32, h as f32),
            },
            crate::DisplayRect {
                name: "DISPLAY3".into(),
                primary: false,
                rect: Rect::new(side.x, side.y, side.width as f32, side.height as f32),
            },
        ],
        &Default::default(),
    ));
    let mut tokens = HashMap::from([("control_panel.inset".into(), "32".into())]);
    tze_hud_config::tokens::set_zone_px_scale(&mut tokens, "control-panel@DISPLAY3", 1.5);
    compositor.set_token_map(tokens);
    let mut scene = red_scene(w as f32, h as f32);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    compositor.render_frame_headless(&mut scene, &primary_surface);
    compositor.portal_tile_anim_states.clear();
    compositor.set_system_card(Some(crate::SystemCardModel {
        kind: crate::SystemCardKind::Pairing,
        title: "Pair an agent".into(),
        lines: vec!["482913".into()],
        host: None,
        ..Default::default()
    }));

    let render = |compositor: &mut Compositor,
                  build: &super::super::frame::WindowedFrameBuild,
                  target,
                  surface: &HeadlessSurface| {
        assert!(
            compositor
                .present_windowed_frame_to(build, target, surface)
                .gpu_submitted
        );
        let mut encoder = compositor
            .device
            .create_command_encoder(&Default::default());
        surface.copy_to_buffer(&mut encoder);
        compositor.queue.submit([encoder.finish()]);
        surface.read_pixels(&compositor.device)
    };
    let closed = compositor.build_windowed_frame(&mut scene, w, h);
    let primary_pairing = render(&mut compositor, &closed, &primary, &primary_surface);
    let side_clear = render(&mut compositor, &closed, &side, &side_surface);
    let closed_signature = compositor.frame_signature(&closed, &side);
    compositor.set_control_panel_on_display(Some(panel()), Some("DISPLAY3".into()));
    let open = compositor.build_windowed_frame(&mut scene, w, h);
    let (_, geometry) = compositor
        .control_panel_geometry(w as f32, h as f32)
        .unwrap();
    assert_eq!(
        (geometry.panel.x, geometry.panel.w),
        (48.0, side.width as f32 - 96.0)
    );
    assert_ne!(compositor.frame_signature(&open, &side), closed_signature);
    assert_eq!(
        render(&mut compositor, &open, &primary, &primary_surface),
        primary_pairing
    );
    // The card still hits on the primary; under a primary panel it is not
    // drawn, so it captures nothing (hit geometry = drawn geometry).
    assert!(
        compositor
            .system_card_geometry(w as f32, h as f32)
            .is_some()
    );
    compositor.set_control_panel(Some(panel()));
    assert_eq!(compositor.system_card_geometry(w as f32, h as f32), None);
    compositor.set_control_panel_on_display(Some(panel()), Some("DISPLAY3".into()));
    assert_ne!(
        render(&mut compositor, &open, &side, &side_surface),
        side_clear
    );
    assert_eq!(
        compositor
            .capture_windowed_frame(&open, &side, format)
            .unwrap()
            .rgba,
        side_clear
    );

    // A changed text layout reaches the secondary present ledger too.
    let mut typed = panel();
    typed.query = "pause".into();
    compositor.set_control_panel_on_display(Some(typed), Some("DISPLAY3".into()));
    let typed = compositor.build_windowed_frame(&mut scene, w, h);
    assert_ne!(
        compositor.frame_signature(&open, &side),
        compositor.frame_signature(&typed, &side)
    );

    compositor.set_control_panel(None);
    compositor.set_closed_notice(Some(crate::PanelNotice {
        text: "Everything hidden".into(),
        key: "Ctrl+Shift+F11".into(),
    }));
    let notice = compositor.build_windowed_frame(&mut scene, w, h);
    assert_ne!(
        render(&mut compositor, &notice, &primary, &primary_surface),
        primary_pairing
    );
    assert_eq!(
        render(&mut compositor, &notice, &side, &side_surface),
        side_clear
    );
    assert_eq!(compositor.frame_signature(&notice, &side), closed_signature);
}

/// The panel's layout (and so the geometry the runtime hit-tests against) is
/// cached: an unchanged model and size reuse it, and only a model change or
/// a resize recomputes it (CP-11: idle costs nothing).
#[tokio::test]
async fn panel_layout_is_reused_until_the_model_or_size_changes() {
    let (mut compositor, _surface) = require_gpu!(make_compositor_and_surface(640, 400).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    compositor.set_control_panel(Some(panel()));
    let first = compositor.control_panel_geometry(640.0, 400.0).unwrap().0;
    assert_eq!(
        compositor.control_panel_geometry(640.0, 400.0).unwrap().0,
        first
    );

    let mut typed = panel();
    typed.query = "pa".into();
    compositor.set_control_panel(Some(typed));
    let second = compositor.control_panel_geometry(640.0, 400.0).unwrap().0;
    assert_ne!(second, first, "model change relays out");
    let (third, geometry) = compositor.control_panel_geometry(800.0, 400.0).unwrap();
    assert_ne!(third, second, "resize relays out");
    assert_eq!(
        geometry.panel.w,
        800.0 - 64.0,
        "the panel spans the new width"
    );
}

/// Owner hiding (CP-6): a hidden tile and a hidden zone draw nothing, showing
/// them again draws the current content, and while anything is hidden the
/// closed panel's notice card sits at the bottom right, lifted clear of the taskbar.
#[tokio::test]
async fn hidden_content_is_not_drawn_and_the_closed_notice_is() {
    use tze_hud_scene::graph::SurfaceClasses;

    let (w, h) = (640_u32, 400_u32);
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = red_scene(w as f32, h as f32);
    scene.register_zone(ZoneDefinition {
        id: SceneId::new(),
        name: "pip".to_owned(),
        description: "zone".to_owned(),
        geometry_policy: GeometryPolicy::Relative {
            x_pct: 0.0,
            y_pct: 0.0,
            width_pct: 0.25,
            height_pct: 0.25,
        },
        accepted_media_types: vec![ZoneMediaType::StaticImage],
        rendering_policy: RenderingPolicy::default(),
        contention_policy: ContentionPolicy::Replace,
        max_publishers: 1,
        auto_clear_ms: None,
        ephemeral: false,
        layer_attachment: LayerAttachment::Content,
    });
    let image = ResourceId::of(b"image");
    compositor.register_image_bytes(image, std::sync::Arc::from(vec![255u8; 16]), 2, 2);
    scene
        .publish_to_zone(
            "pip",
            ZoneContent::StaticImage(image),
            "agent",
            None,
            None,
            None,
        )
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.portal_tile_anim_states.clear();

    let zone_vertices = |compositor: &Compositor, scene: &SceneGraph| {
        let (mut vertices, mut textured) = (Vec::new(), Vec::new());
        compositor.render_zone_content(
            scene,
            &mut vertices,
            &mut textured,
            w as f32,
            h as f32,
            None,
        );
        vertices.len() + textured.len()
    };
    let center = |px: &[u8]| crate::test_pixels::pixel_at(px, w, w / 2, h / 2);
    // The card sits at the bottom right, lifted 5% clear of the taskbar:
    // sample its lower padding.
    let notice_at = |px: &[u8]| crate::test_pixels::pixel_at(px, w, w - 40, h * 95 / 100 - 34);
    assert!(zone_vertices(&compositor, &scene) > 0);

    scene.set_owner_hidden(SurfaceClasses::ALL);
    // A visibility change bumps the scene version; production primes at
    // commit each frame, so the test does too.
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    assert_eq!(
        zone_vertices(&compositor, &scene),
        0,
        "a hidden zone emits nothing"
    );
    compositor.render_frame_headless(&mut scene, &surface);
    let hidden = surface.read_pixels(&compositor.device);
    assert!(
        !is_red(center(&hidden)),
        "a hidden tile is not drawn: {:?}",
        center(&hidden)
    );
    let bare = notice_at(&hidden);
    assert!(
        compositor.image_bytes.contains_key(&image),
        "a hidden zone's image survives eviction, to draw when shown"
    );

    let notice = crate::PanelNotice {
        text: "Everything hidden".into(),
        key: "Ctrl+Shift+F11".into(),
    };
    assert!(compositor.set_closed_notice(Some(notice.clone())));
    assert!(
        !compositor.set_closed_notice(Some(notice)),
        "same notice: no repaint"
    );
    compositor.render_frame_headless(&mut scene, &surface);
    let noticed = surface.read_pixels(&compositor.device);
    assert_ne!(notice_at(&noticed), bare, "the notice pill is drawn");
    assert_eq!(
        crate::test_pixels::pixel_at(&noticed, w, w / 2, h / 2),
        crate::test_pixels::pixel_at(&hidden, w, w / 2, h / 2),
        "the notice is a pill, not a full-screen layer"
    );

    // Showing again draws the content as it is now.
    scene.set_owner_hidden(SurfaceClasses::NONE);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    assert!(compositor.set_closed_notice(None));
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.portal_tile_anim_states.clear();
    compositor.render_frame_headless(&mut scene, &surface);
    let shown = surface.read_pixels(&compositor.device);
    assert!(is_red(center(&shown)), "{:?}", center(&shown));
    assert!(
        compositor.image_texture_cache.contains_key(&image),
        "uploaded again"
    );
    assert!(zone_vertices(&compositor, &scene) > 0);
}

/// The closed panel's notice pill shows on screen but never in the admin
/// capture: a capture with the notice is byte-identical to one without
/// (docs/invariants.md §3).
#[tokio::test]
async fn capture_leaves_the_closed_notice_out() {
    let (w, h) = (640_u32, 400_u32);
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    compositor.init_text_renderer(format);
    let mut scene = red_scene(w as f32, h as f32);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.portal_tile_anim_states.clear();

    let target = crate::FrameTarget::primary(w, h);
    let capture = |compositor: &mut Compositor, scene: &mut SceneGraph| {
        let build = compositor.build_windowed_frame(scene, w, h);
        compositor
            .capture_windowed_frame(&build, &target, format)
            .expect("capture")
            .rgba
    };
    let notice_at = |px: &[u8]| crate::test_pixels::pixel_at(px, w, w - 40, h * 95 / 100 - 34);

    compositor.render_frame_headless(&mut scene, &surface);
    let bare_screen = surface.read_pixels(&compositor.device);
    let bare_shot = capture(&mut compositor, &mut scene);

    assert!(compositor.set_closed_notice(Some(crate::PanelNotice {
        text: "Everything hidden".into(),
        key: "Ctrl+Shift+F11".into(),
    })));
    compositor.render_frame_headless(&mut scene, &surface);
    let screen = surface.read_pixels(&compositor.device);
    assert_ne!(
        notice_at(&screen),
        notice_at(&bare_screen),
        "the pill is drawn on screen"
    );
    let shot = capture(&mut compositor, &mut scene);
    assert!(
        shot == bare_shot,
        "the capture leaves the pill and its text out"
    );

    // With a system card up too, the capture keeps the card (its backdrop
    // and its text) and still leaves only the pill out.
    let card = crate::renderer::SystemCardModel {
        kind: crate::renderer::SystemCardKind::Pairing,
        title: "Pair an agent".into(),
        lines: vec!["482913".into()],
        host: None,
        ..Default::default()
    };
    assert!(compositor.set_closed_notice(None));
    compositor.set_system_card(Some(card));
    let card_only = capture(&mut compositor, &mut scene);
    assert!(card_only != bare_shot, "the card is in the capture");
    assert!(compositor.set_closed_notice(Some(crate::PanelNotice {
        text: "Everything hidden".into(),
        key: "Ctrl+Shift+F11".into(),
    })));
    compositor.render_frame_headless(&mut scene, &surface);
    let both = surface.read_pixels(&compositor.device);
    assert_ne!(notice_at(&both), notice_at(&bare_screen), "pill on screen");
    assert!(
        capture(&mut compositor, &mut scene) == card_only,
        "card text and backdrop stay; only the pill goes"
    );
}

/// A row's status dot (CP-8: an agent's connection) draws before its label:
/// a filled dot for a live agent and an outline for an idle one, each unlike
/// the row without one.
#[tokio::test]
async fn status_dots_draw_filled_or_outlined_before_the_label() {
    let (w, h) = (640_u32, 400_u32);
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = SceneGraph::new(w as f32, h as f32);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let id = "agents.manage:claude";
    let mut render = |status: Option<PanelTone>| {
        let mut m = panel();
        let mut row = item(id, "claude", PanelControl::Action);
        row.status = status;
        m.body = PanelBody::Sections(vec![PanelSection {
            id: "agents".into(),
            title: "Agents".into(),
            key: None,
            items: vec![row],
        }]);
        compositor.set_control_panel(Some(m));
        let rect = compositor
            .control_panel_geometry(w as f32, h as f32)
            .unwrap()
            .1
            .hits
            .iter()
            .find(|hit| matches!(&hit.target, crate::PanelHitTarget::Row(row, _) if row == id))
            .expect("the row is hit-testable")
            .rect;
        compositor.render_frame_headless(&mut scene, &surface);
        let px = surface.read_pixels(&compositor.device);
        // The row's leading strip, where the dot sits.
        let strip: Vec<[u8; 4]> = (rect.y as u32..(rect.y + rect.h) as u32)
            .flat_map(|y| (rect.x as u32..rect.x as u32 + 32).map(move |x| (x, y)))
            .map(|(x, y)| crate::test_pixels::pixel_at(&px, w, x, y))
            .collect();
        strip
    };
    let none = render(None);
    let live = render(Some(PanelTone::Success));
    let idle = render(Some(PanelTone::Muted));
    let differs = |a: &[[u8; 4]], b: &[[u8; 4]]| a.iter().zip(b).filter(|(p, q)| p != q).count();
    assert!(differs(&none, &live) > 0, "a live dot draws");
    assert!(differs(&none, &idle) > 0, "an idle dot draws");
    assert!(
        differs(&live, &idle) > 0,
        "filled and outlined dots look different"
    );
}

/// Connect an agent (CP-13) draws its prompt block (a field-coloured well
/// unlike the card around it) and its rows, and a set status line.
#[tokio::test]
async fn connect_card_draws_the_prompt_well_and_its_rows() {
    let (w, h) = (1600_u32, 900_u32);
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = SceneGraph::new(w as f32, h as f32);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let ro = |text: &str, mono: bool| PanelControl::ReadOnly {
        text: text.into(),
        mono,
    };
    let mut items = vec![
        item(
            "connect.name",
            "Agent name",
            PanelControl::Field {
                text: "claude-laptop".into(),
                caret: Some(crate::PanelCaret {
                    cursor: 13,
                    anchor: 0,
                }),
            },
        ),
        item("connect.code", "One-time code", ro("564 016", true)),
        item(
            "connect.reach",
            "Reachable at",
            ro("100.100.1.2:9290", true),
        ),
        item("connect.network", "Network", ro("", false)),
        item("connect.grants", "Grants", ro("", false)),
        item("connect.copy", "Copy prompt · Enter", PanelControl::Action),
        item("connect.new_code", "New code", PanelControl::Action),
    ];
    items[1].detail = Some("expires in 4:52 · works once".into());
    items[3].detail = Some("Tailnet only · firewall allows it".into());
    items[3].status = Some(PanelTone::Success);
    items[4].detail = Some("Zones, widgets, portal, tiles. Not admin.".into());
    let mut m = panel();
    m.tiles.clear();
    m.chips.clear();
    m.focus = PanelFocus::Row("connect.name".into());
    m.body = PanelBody::Connect(crate::PanelConnect {
        title: "Connect an agent".into(),
        subtitle: "Paste this into any agent session. It pairs once, then uses the HUD.".into(),
        block: [
            "Connect to my tze_hud HUD, a screen overlay on my Windows PC (windows-pc).",
            "It is reachable ONLY inside my Tailscale tailnet at 100.100.1.2:9290.",
            "",
            "1. Pair once. The code works one time and expires within 5 minutes:",
            "   curl -s http://100.100.1.2:9290/pair \\",
            r#"     -d '{"agent":"claude-laptop","code":"564016"}'"#,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        items,
        status: Some((
            "Copied. Waiting for claude-laptop to pair…".into(),
            PanelTone::Success,
        )),
        banners: vec!["Tailscale isn't up: agents can only connect from this PC.".into()],
    });
    compositor.set_control_panel(Some(m));
    let geometry = compositor
        .control_panel_geometry(w as f32, h as f32)
        .unwrap()
        .1
        .clone();
    compositor.render_frame_headless(&mut scene, &surface);
    let px = surface.read_pixels(&compositor.device);
    if let Ok(path) = std::env::var("TZE_HUD_PANEL_DUMP") {
        // Manual look: write a binary PPM of the frame.
        let mut out = format!("P6 {w} {h} 255\n").into_bytes();
        for p in px.chunks(4) {
            out.extend_from_slice(&p[..3]);
        }
        std::fs::write(path, out).unwrap();
    }
    let rows: Vec<&str> = geometry.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(rows.len(), 7, "{rows:?}");
    let name = geometry
        .hits
        .iter()
        .find(|h| h.target == PanelHitTarget::Row("connect.name".into(), crate::PanelPart::Body))
        .unwrap()
        .rect;
    // The prompt well, left of the rows, is a different colour from the card
    // beside it (just right of the well, left of the rows).
    let well = crate::test_pixels::pixel_at(&px, w, (name.x / 2.0) as u32, (name.y + 4.0) as u32);
    let card = crate::test_pixels::pixel_at(&px, w, (name.x - 8.0) as u32, (name.y + 4.0) as u32);
    assert_ne!(well, card, "the prompt sits in its own well");
}

/// Each built-in theme restyles the panel (CP-5), and an override that makes
/// text invisible draws the panel exactly as the canonical text color would:
/// the panel keeps itself legible so "Reset all overrides" stays usable.
#[tokio::test]
async fn panel_follows_each_theme_and_survives_invisible_text() {
    use tze_hud_config::themes::{builtin_theme_names, resolve_config_tokens};
    let (w, h) = (640_u32, 400_u32);
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(w, h).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let mut scene = red_scene(w as f32, h as f32);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.portal_tile_anim_states.clear();
    let mut draw = |tokens: std::collections::HashMap<String, String>| {
        compositor.set_token_map(tokens);
        // As the frame loop does: new tokens re-prime at commit.
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        compositor.set_control_panel(Some(panel()));
        compositor.render_frame_headless(&mut scene, &surface);
        surface.read_pixels(&compositor.device)
    };
    let table = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };

    let frames: Vec<(&str, Vec<u8>)> = builtin_theme_names()
        .map(|theme| {
            (
                theme,
                draw(resolve_config_tokens(&table(&[("theme", theme)]))),
            )
        })
        .collect();
    for (i, (a, pa)) in frames.iter().enumerate() {
        let center = crate::test_pixels::pixel_at(pa, w, w / 2, h / 2);
        assert!(!is_red(center), "{a}: the panel covers the frame");
        for (b, pb) in &frames[i + 1..] {
            assert_ne!(pa, pb, "{a} and {b} draw the panel alike");
        }
    }

    // Panel text is `color.on_surface[.variant]` over the container surfaces.
    // Text an override makes unreadable sends that whole set back to the
    // canonical pairs; a readable override is used as given.
    let neutral = [
        "color.surface.container.high",
        "color.surface.container",
        "color.surface.container.low",
        "color.on_surface",
        "color.on_surface.variant",
    ];
    let canonical = |key: &str| {
        tze_hud_config::tokens::CANONICAL_TOKENS
            .iter()
            .find(|t| t.key == key)
            .unwrap()
            .default_value
    };
    let classic = draw(resolve_config_tokens(&table(&[("theme", "classic")])));
    let invisible = draw(resolve_config_tokens(&table(&[
        ("theme", "classic"),
        ("color.on_surface", "#00000000"),
    ])));
    let mut canonical_pairs = vec![("theme", "classic")];
    canonical_pairs.extend(neutral.iter().map(|k| (*k, canonical(k))));
    let readable = draw(resolve_config_tokens(&table(&canonical_pairs)));
    assert!(
        invisible == readable,
        "invisible text falls back to readable"
    );
    assert!(invisible != classic, "the fallback is visible");
    let yellow = draw(resolve_config_tokens(&table(&[
        ("theme", "classic"),
        ("color.on_surface", "#FFFF00"),
    ])));
    assert!(yellow != classic, "a readable override is drawn as given");
}

/// REQ-safe-mode-single-002/003: safe mode dims only the open panel's display
/// across three monitors (live scrim + admin screenshot overlay) and dims none
/// when no panel is open.
#[tokio::test]
async fn safe_mode_dims_only_open_panel_display_across_three_monitors() {
    let (w, h) = (320, 200);
    let (mut c, p_surf) = require_gpu!(make_compositor_and_surface(w, h).await);
    let fmt = wgpu::TextureFormat::Rgba8UnormSrgb;
    c.init_text_renderer(fmt);
    let ft = |x, primary| crate::FrameTarget {
        x,
        y: 0.0,
        width: w,
        height: h,
        primary,
    };
    let (p, a, b) = (
        ft(0.0, true),
        ft(w as f32, false),
        ft((w * 2) as f32, false),
    );
    let (a_surf, b_surf) = (
        HeadlessSurface::new(&c.device, w, h),
        HeadlessSurface::new(&c.device, w, h),
    );
    let dr = |name: &str, primary, x| crate::DisplayRect {
        name: name.into(),
        primary,
        rect: Rect::new(x, 0.0, w as f32, h as f32),
    };
    c.set_display_layout(crate::DisplayLayout::new(
        vec![
            dr("DISPLAY1", true, 0.0),
            dr("DISPLAY2", false, a.x),
            dr("DISPLAY3", false, b.x),
        ],
        &Default::default(),
    ));
    let mut scene = red_scene((w * 3) as f32, h as f32);
    c.prime_markdown_cache(&scene);
    c.prime_truncation_cache(&scene);
    c.render_frame_headless(&mut scene, &p_surf);
    c.portal_tile_anim_states.clear();

    let draw = |c: &mut Compositor,
                bld: &super::super::frame::WindowedFrameBuild,
                t,
                s: &HeadlessSurface| {
        assert!(c.present_windowed_frame_to(bld, t, s).gpu_submitted);
        let mut enc = c.device.create_command_encoder(&Default::default());
        s.copy_to_buffer(&mut enc);
        c.queue.submit([enc.finish()]);
        s.read_pixels(&c.device)
    };
    let base = c.build_windowed_frame(&mut scene, w, h);
    let (bp, ba, bb) = (
        draw(&mut c, &base, &p, &p_surf),
        draw(&mut c, &base, &a, &a_surf),
        draw(&mut c, &base, &b, &b_surf),
    );
    let sig_b = c.frame_signature(&base, &b);

    c.set_safe_mode_overlay(true);
    c.set_control_panel_on_display(Some(panel()), Some("DISPLAY2".into()));
    let paused = c.build_windowed_frame(&mut scene, w, h);
    assert_eq!(draw(&mut c, &paused, &p, &p_surf), bp);
    assert_ne!(draw(&mut c, &paused, &a, &a_surf), ba);
    assert_eq!(draw(&mut c, &paused, &b, &b_surf), bb);
    assert_eq!(c.frame_signature(&paused, &b), sig_b);

    assert_eq!(c.capture_windowed_frame(&paused, &p, fmt).unwrap().rgba, bp);
    assert_eq!(c.capture_windowed_frame(&paused, &b, fmt).unwrap().rgba, bb);
    let cap_a = c.capture_windowed_frame(&paused, &a, fmt).unwrap();
    let top = crate::test_pixels::pixel_at(&cap_a.rgba, w, w / 2, 1);
    let mid = crate::test_pixels::pixel_at(&cap_a.rgba, w, w / 2, h / 2);
    assert!(top[0] > 150 && top[1] > 80 && !is_red(mid) && mid[0] < 160);

    c.set_control_panel(None);
    let none = c.build_windowed_frame(&mut scene, w, h);
    assert_eq!(draw(&mut c, &none, &p, &p_surf), bp);
    assert_eq!(draw(&mut c, &none, &a, &a_surf), ba);
    assert_eq!(draw(&mut c, &none, &b, &b_surf), bb);
}
