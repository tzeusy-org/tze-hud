use super::*;
use tze_hud_scene::graph::overlay::{NotificationRevealField, NotificationRevealRequest};
use tze_hud_scene::types::{
    GeometryPolicy, NotificationAction, NotificationPayload, ZoneContent, ZoneRegistry,
};

#[tokio::test]
async fn notification_reveal_flips_within_the_display_and_keeps_the_button_clear() {
    const SIZE: u32 = 640;
    const ZONE: &str = "notification-area";
    let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(SIZE, SIZE).await);
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    let label = format!("{} last visible words", "a long choice label ".repeat(70));
    for near_bottom in [false, true] {
        if near_bottom {
            compositor.set_token_map(HashMap::from([
                ("type.notification.body.weight".into(), "600".into()),
                ("type.notification.body.line_height".into(), "28".into()),
            ]));
        }
        let mut scene = SceneGraph::new(SIZE as f32, SIZE as f32);
        let mut zone = ZoneRegistry::with_defaults().zones.remove(ZONE).unwrap();
        zone.geometry_policy = GeometryPolicy::Relative {
            x_pct: 0.65,
            y_pct: if near_bottom { 0.80 } else { 0.03 },
            width_pct: 0.35,
            height_pct: 0.19,
        };
        scene.register_zone(zone);
        scene
            .publish_to_zone(
                ZONE,
                ZoneContent::Notification(NotificationPayload {
                    text: "Choose one".into(),
                    actions: vec![NotificationAction {
                        label: label.clone(),
                        callback_id: Some("choice".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                "example",
                None,
                None,
                None,
            )
            .unwrap();
        compositor.prime_markdown_cache(&scene);
        compositor.render_frame_headless(&mut scene, &surface);
        let [source] = scene.overlay.notification_reveal_regions.as_slice() else {
            panic!("only the cut label can reveal");
        };
        assert_eq!(source.target.field, NotificationRevealField::Action(0));
        let card = scene.overlay.notification_geometry[0].clone();
        let target = source.target;
        scene.overlay.notification_reveal = Some(NotificationRevealRequest {
            target,
            scroll: 0.0,
        });
        compositor.render_frame_headless(&mut scene, &surface);
        let panel = scene
            .overlay
            .notification_reveal_panel
            .expect("the label reveals");
        let initial = surface.read_pixels(&compositor.device);
        let bounds = panel.bounds;
        assert!(bounds.x >= 0.0 && bounds.y >= 0.0);
        assert!(bounds.x + bounds.width <= SIZE as f32 && bounds.y + bounds.height <= SIZE as f32);
        assert!(!bounds.intersects(&card.actions[0]));
        assert_eq!(bounds.y < card.bounds.y, near_bottom);
        assert_eq!(scene.overlay.notification_geometry[0].actions, card.actions);
        assert!(panel.max_scroll > 0.0);

        scene.overlay.notification_reveal.as_mut().unwrap().scroll = panel.max_scroll;
        compositor.render_frame_headless(&mut scene, &surface);
        let scrolled = surface.read_pixels(&compositor.device);
        assert!(
            initial != scrolled,
            "the viewport draws a different part of the complete label"
        );
        let sources = compositor.collect_encode_sources(&scene, SIZE, SIZE, true);
        assert!(
            sources.affordance_rects.len() >= 2,
            "scrollable reveal panel emits backdrop + scroll thumb"
        );
        let item = sources
            .affordance_items
            .iter()
            .find(|item| item.text.as_ref() == label)
            .expect("reveal text item present");
        if near_bottom {
            assert_eq!(item.font_weight, 600);
            assert!((item.line_height_multiplier - 28.0 / item.font_size_px).abs() < 1e-3);
        }
    }
    // Alert reveal caps width to readable measure and uses alert body typography.
    let mut alert_scene = SceneGraph::new(3840.0, 2160.0);
    alert_scene.zone_registry = ZoneRegistry::with_defaults();
    alert_scene
        .publish_to_zone(
            "alert-banner",
            ZoneContent::Notification(NotificationPayload {
                title: "A".repeat(400),
                text: "B".repeat(400),
                urgency: 2,
                ..Default::default()
            }),
            "example",
            None,
            None,
            None,
        )
        .unwrap();
    let big_surface = crate::surface::HeadlessSurface::new(&compositor.device, 1920, 240);
    compositor.set_token_map(tze_hud_config::themes::resolve_config_tokens(
        &HashMap::new(),
    ));
    compositor.prime_markdown_cache(&alert_scene);
    compositor.render_frame_headless(&mut alert_scene, &big_surface);
    let src = alert_scene
        .overlay
        .notification_reveal_regions
        .first()
        .expect("long alert title/body reveals");
    alert_scene.overlay.notification_reveal = Some(NotificationRevealRequest {
        target: src.target,
        scroll: 0.0,
    });
    compositor.render_frame_headless(&mut alert_scene, &big_surface);
    let panel = alert_scene.overlay.notification_reveal_panel.unwrap();
    assert!(
        panel.bounds.width <= 640.5,
        "alert reveal caps width: {}",
        panel.bounds.width
    );
}
