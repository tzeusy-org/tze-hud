//! Canonical app production-config boot gate.
//!
//! This test suite boots the runtime with the committed canonical app config:
//! `app/tze_hud_app/config/production.toml`.
//!
//! The gate is intentionally CI-visible:
//! - startup must succeed
//! - config-declared widget instances/types must be registered
//! - the config-selected theme (`[design_tokens] theme`) must be visible in zone policy
//!
//! If startup silently falls back to a default/headless policy, these assertions
//! fail even when runtime construction itself succeeds.
//!
//! GPU initialization shares the test-only async gate within this binary. The
//! guard is released before assertions or client traffic. Run this suite with
//! `just canonical-app-boot`, which selects the installed llvmpipe ICD.

#[path = "../../../crates/tze_hud_runtime/src/test_support.rs"]
mod gpu_init;

use std::collections::HashMap;

use tze_hud_runtime::HeadlessRuntime;
use tze_hud_runtime::headless::HeadlessConfig;
use tze_hud_scene::types::WidgetParameterValue;

const PRODUCTION_CONFIG: &str = include_str!("../config/production.toml");
fn canonical_headless_config() -> HeadlessConfig {
    HeadlessConfig {
        width: 320,
        height: 240,
        grpc_port: 0,
        agents: tze_hud_scene::config::AgentDirectory::unrestricted(
            "canonical-app-production-boot-test",
        ),
        config_toml: Some(PRODUCTION_CONFIG.to_string()),
    }
}

#[tokio::test]
async fn canonical_app_production_config_boot_succeeds() {
    let result =
        gpu_init::serialized_headless_init(HeadlessRuntime::new(canonical_headless_config())).await;
    assert!(
        result.is_ok(),
        "runtime failed to start with app/tze_hud_app/config/production.toml: {:?}",
        result.err()
    );
}

#[tokio::test]
async fn production_config_boots_with_builtin_widget_bundles() {
    let mut runtime =
        gpu_init::serialized_headless_init(HeadlessRuntime::new(canonical_headless_config()))
            .await
            .expect("runtime must start with canonical app production config");

    let scene_handle = {
        let state = runtime.shared_state().lock().await;
        state.scene.clone()
    };
    let scene = scene_handle.lock().await;

    // Config declares two owner-placed widget instances and docks progress-bar and countdown.
    for instance in ["main-gauge", "main-status"] {
        assert!(
            scene.widget_registry.instances.contains_key(instance),
            "expected widget instance `{instance}` from canonical app config; startup likely fell back"
        );
    }
    assert_eq!(scene.widget_registry.instances.len(), 2);
    assert_eq!(
        scene.dock_types().map(|(n, _)| n).collect::<Vec<_>>(),
        ["progress-bar", "countdown"]
    );
    assert!(
        !scene
            .widget_registry
            .instances
            .values()
            .any(|i| matches!(i.widget_type_name.as_str(), "kpi" | "stepper" | "elapsed"))
    );
    for widget_type in [
        "gauge",
        "progress-bar",
        "status-indicator",
        "countdown",
        "elapsed",
        "kpi",
        "stepper",
    ] {
        assert!(
            scene.widget_registry.get_definition(widget_type).is_some(),
            "expected widget type `{widget_type}` from widget bundles; startup likely fell back"
        );
    }

    // production.toml selects the tonal-glass theme, which sets
    // color.text.primary = #E8EBF0. Verify the resolved zone policy reflects
    // the theme, not the canonical fallback.
    let notification_zone = scene
        .zone_registry
        .zones
        .get("notification-area")
        .expect("notification-area zone must be present");
    let text_color = notification_zone
        .rendering_policy
        .text_color
        .expect("notification-area text_color must be populated");

    // Scene colours are linear; the token hex is sRGB.
    let linear = |v: f32| ((v / 255.0 + 0.055) / 1.055).powf(2.4);
    let expected = (linear(232.0), linear(235.0), linear(240.0));
    let eps = 1e-3f32;
    assert!(
        (text_color.r - expected.0).abs() < eps
            && (text_color.g - expected.1).abs() < eps
            && (text_color.b - expected.2).abs() < eps,
        "expected notification-area text_color to resolve to #E8EBF0 from the tonal-glass theme, got ({:.4}, {:.4}, {:.4})",
        text_color.r,
        text_color.g,
        text_color.b
    );
    drop(scene);

    // Use the registered production widgets and the real scene publication path.
    {
        let mut scene = scene_handle.lock().await;
        for (instance, parameter, value) in [
            ("main-gauge", "level", WidgetParameterValue::F32(0.25)),
            (
                "main-status",
                "status",
                WidgetParameterValue::Enum("online".into()),
            ),
        ] {
            scene
                .publish_to_widget_for_lease(
                    instance,
                    HashMap::from([(parameter.to_string(), value)]),
                    "raster-telemetry-fixture",
                    None,
                    0,
                    None,
                    None,
                )
                .expect("registered widget publication must succeed");
        }
    }
    let first = runtime.render_frame().await;
    let mut first_names = first.widget_rasterized.clone();
    first_names.sort();
    assert_eq!(first_names, ["main-gauge", "main-status"]);

    // Changing only the gauge must preserve that exact same-frame observation.
    {
        let mut scene = scene_handle.lock().await;
        scene
            .publish_to_widget_for_lease(
                "main-gauge",
                HashMap::from([("level".to_string(), WidgetParameterValue::F32(0.75))]),
                "raster-telemetry-fixture",
                None,
                0,
                None,
                None,
            )
            .expect("gauge update must succeed");
    }
    let update = runtime.render_frame().await;
    assert_eq!(update.widget_rasterized, ["main-gauge"]);

    // An actually rendered idle frame must not carry the previous raster list.
    let idle = runtime.render_frame().await;
    assert!(idle.widget_rasterized.is_empty());
}

/// Only agents paired in `agents.toml` may connect: an unpaired PSK is
/// rejected at the handshake, whatever id it claims.
#[tokio::test]
async fn production_config_rejects_unpaired_psk() {
    use tokio_stream::StreamExt;
    use tze_hud_protocol::proto::session::client_message::Payload as Request;
    use tze_hud_protocol::proto::session::hud_session_client::HudSessionClient;
    use tze_hud_protocol::proto::session::server_message::Payload as Reply;
    use tze_hud_protocol::proto::session::{ClientMessage, SessionInit};

    // Keep the actual endpoint owned through initialization into the real server.
    let listener = tokio::net::TcpListener::bind("[::1]:0")
        .await
        .expect("bind IPv6 fixture listener");
    let addr = listener.local_addr().expect("fixture listener address");
    let paired = tze_hud_config::AgentsFile::default()
        .with_agent("paired-agent", "paired-key", &["zone:subtitle"])
        .directory()
        .expect("paired agent directory");
    let runtime = gpu_init::serialized_headless_init(HeadlessRuntime::new(HeadlessConfig {
        grpc_port: addr.port(),
        agents: paired,
        ..canonical_headless_config()
    }))
    .await
    .expect("runtime must start with canonical app production config");
    let _server = runtime.start_grpc_server_on_listener(listener);

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tx.send(ClientMessage {
        sequence: 1,
        timestamp_wall_us: 0,
        payload: Some(Request::SessionInit(SessionInit {
            agent_id: "paired-agent".to_string(),
            auth_credential: Some(tze_hud_protocol::auth::psk_credential("unpaired-key")),
        })),
    })
    .await
    .unwrap();
    let mut replies = HudSessionClient::connect(format!("http://{addr}"))
        .await
        .expect("connect")
        .session(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("open session stream")
        .into_inner();

    let first = replies
        .next()
        .await
        .expect("a reply")
        .expect("no stream error");
    match first.payload {
        Some(Reply::SessionError(e)) => assert_eq!(e.code, "AUTH_FAILED"),
        other => panic!("expected SessionError(AUTH_FAILED), got {other:?}"),
    }
    let state = runtime.shared_state();
    assert_eq!(
        state.lock().await.sessions.session_count(),
        0,
        "rejected authentication must not register a session"
    );
}

#[tokio::test]
async fn default_main_status_does_not_overlap_alert_banner_strip() {
    use tze_hud_scene::types::resolve_zone_geometry;

    let runtime =
        gpu_init::serialized_headless_init(HeadlessRuntime::new(canonical_headless_config()))
            .await
            .expect("runtime must start with canonical app production config");
    let scene_handle = runtime.shared_state().lock().await.scene.clone();
    let scene = scene_handle.lock().await;

    let status = scene
        .widget_registry
        .instances
        .get("main-status")
        .expect("main-status registered");
    let status_geom = scene
        .widget_registry
        .drawn_geometry(status)
        .expect("main-status geometry resolved");
    let alert_geom = scene
        .zone_registry
        .zones
        .get("alert-banner")
        .expect("alert-banner registered")
        .geometry_policy;

    for (sw, sh) in [(1920.0_f32, 1080.0_f32), (3840.0_f32, 2160.0_f32)] {
        let (_, ay, _, ah) = resolve_zone_geometry(&alert_geom, sw, sh);
        let (_, sy, _, sh_px) = resolve_zone_geometry(&status_geom, sw, sh);
        let alert_bottom = ay + ah;
        assert!(
            sy >= alert_bottom,
            "main-status top ({sy}) must sit at or below alert-banner bottom ({alert_bottom}) at {sw}x{sh}"
        );
        assert!(
            sy + sh_px <= sh,
            "main-status bottom ({}) must stay inside display height {sh}",
            sy + sh_px
        );
    }
}

#[tokio::test]
async fn default_main_gauge_is_4x_area_across_themes_and_respects_overrides() {
    use tze_hud_config::themes::builtin_theme_names;
    use tze_hud_scene::types::resolve_zone_geometry;

    for theme in builtin_theme_names() {
        let cfg =
            PRODUCTION_CONFIG.replace("theme = \"tonal-glass\"", &format!("theme = \"{theme}\""));
        let runtime = gpu_init::serialized_headless_init(HeadlessRuntime::new(HeadlessConfig {
            config_toml: Some(cfg),
            ..canonical_headless_config()
        }))
        .await
        .expect("runtime must start for every built-in theme");
        let scene_handle = runtime.shared_state().lock().await.scene.clone();
        let scene = scene_handle.lock().await;
        let gauge = scene
            .widget_registry
            .instances
            .get("main-gauge")
            .expect("main-gauge registered");
        let geom = scene
            .widget_registry
            .drawn_geometry(gauge)
            .expect("main-gauge geometry");
        let (_, _, gw, gh) = resolve_zone_geometry(&geom, 3840.0, 2160.0);
        assert!(
            (gw - 384.0).abs() < 0.5 && (gh - 396.0).abs() < 0.5,
            "theme={theme}: expected 2x wider & 2x taller gauge (384x396 at 4K), got {gw}x{gh}"
        );
    }

    // Saved Layout geometry override retains priority over defaults.
    let overridden = PRODUCTION_CONFIG
        .replace("width_pct  = 0.10", "width_pct  = 0.06")
        .replace("height_pct = 0.1833333", "height_pct = 0.11");
    let runtime = gpu_init::serialized_headless_init(HeadlessRuntime::new(HeadlessConfig {
        config_toml: Some(overridden),
        ..canonical_headless_config()
    }))
    .await
    .expect("overridden config must start");
    let scene_handle = runtime.shared_state().lock().await.scene.clone();
    let scene = scene_handle.lock().await;
    let gauge = &scene.widget_registry.instances["main-gauge"];
    let geom = scene.widget_registry.drawn_geometry(gauge).unwrap();
    let (_, _, gw, gh) = resolve_zone_geometry(&geom, 3840.0, 2160.0);
    assert!(
        (gw - 230.4).abs() < 0.5 && (gh - 237.6).abs() < 0.5,
        "saved Layout override must keep priority, got {gw}x{gh}"
    );
}
