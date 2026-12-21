use super::notification_style::{NotificationStyle, severity_glyph};
use super::*;
use crate::surface::HeadlessSurface;
use image_cache::{
    CARET_BLINK_HALF_PERIOD, ComposerLayout, caret_visible_at, composer_scroll_offset,
    composer_vertical_line_offset, composer_visible_line_count,
};
use tze_hud_scene::graph::SceneGraph;

fn animation_clock(compositor: &mut Compositor) -> Arc<tze_hud_scene::TestClock> {
    let clock = Arc::new(tze_hud_scene::TestClock::new(0));
    compositor.enable_windowed_animations(clock.clone());
    clock
}

fn empty_portal_view(id: &str, name: &str) -> tze_hud_portal::PortalView {
    use tze_hud_portal::{ComposerStatus, PortalView, ProjectedPortalPresentation};
    PortalView {
        portal_id: id.into(),
        presentation: ProjectedPortalPresentation::Expanded,
        connection_degraded: false,
        has_ever_connected: true,
        interaction_enabled: true,
        composer: ComposerStatus::Ready,
        display_name: Some(name.into()),
        lifecycle_state: None,
        status_text: None,
        visible_transcript: vec![],
        input_history: vec![],
        latest_assistant_turn: None,
        latest_viewer_turn: None,
        scrolled_up: false,
        unread_output_count: Some(0),
        visible_unread_output_count: Some(0),
        pending_input_count: Some(0),
        latest_viewer_delivery_state: None,
        last_input_feedback: None,
    }
}

// Use the same optional local fallback and mandatory CI checks as the
// integration tests, including one initialization lock per libtest process.
#[path = "../../../tests/common/gpu.rs"]
mod gpu;
use gpu::{GPU_INIT_MUTEX, gpu_required};

/// Process-wide count of GPU-gated tests that hit `require_gpu!`'s early
/// return (no wgpu adapter available, or `TZE_HUD_SKIP_GPU_TESTS=1`).
///
/// Without this, a skipped test reports as an ordinary `test... ok` in
/// `cargo test` output — indistinguishable from a test that actually
/// exercised the render path. PR #1148's RefCell double-borrow panic escaped
/// exactly this way: the render-path regression tests that would have caught
/// it (`markdown_primer_landing_converges_on_render_path`,
/// `reused_compositor_across_scenes_lands_markdown_primer`) silently
/// no-op'd in a no-GPU sandbox; only CI's GPU/llvmpipe lane actually ran them.
/// `require_gpu!` now `eprintln!`s a loud, greppable
/// `"SKIPPED (no GPU)"` marker — carrying the exact call-site location and
/// this running count. When TZE_HUD_REQUIRE_GPU=1, the shared helper
/// fails on missing adapters before reaching this local-only fallback.
static GPU_SKIP_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

macro_rules! require_gpu {
    ($expr:expr) => {
        match $expr {
            Some(v) => v,
            None => {
                let skip_count =
                    GPU_SKIP_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                eprintln!(
                    "SKIPPED (no GPU) [{skip_count} skipped so far] at {}:{} — this \
                     render-path test did NOT exercise the real render path in this \
                     environment; only a GPU- or llvmpipe-backed lane actually runs it",
                    file!(),
                    line!(),
                );
                return;
            }
        }
    };
}

/// Convenience: build a minimal scene with one tile containing the given node.
fn scene_with_node(node: Node) -> SceneGraph {
    let mut scene = SceneGraph::new(256.0, 256.0);
    let tab_id = scene.create_tab("test", 0).unwrap();
    let lease_id = scene.grant_lease("test", 60_000);
    let tile_id = scene
        .create_tile(
            tab_id,
            "test",
            lease_id,
            Rect::new(0.0, 0.0, 256.0, 256.0),
            1,
        )
        .unwrap();
    scene.set_tile_root(tile_id, node).unwrap();
    scene
}

/// Create a headless compositor and surface pair for testing.
///
/// Returns `None` (and prints a skip notice) when:
/// - `TZE_HUD_SKIP_GPU_TESTS=1` is set, or
/// - no wgpu adapter is available in the current environment.
///
/// Use the `require_gpu!` macro at the call site to early-return from the
/// test when `None` is returned:
/// ```ignore
/// let (mut compositor, surface) = require_gpu!(make_compositor_and_surface(256, 256).await);
/// ```
async fn make_compositor_and_surface(w: u32, h: u32) -> Option<(Compositor, HeadlessSurface)> {
    gpu::new_gpu(w, h).await
}

fn token_overrides<const N: usize>(pairs: [(&str, &str); N]) -> HashMap<String, String> {
    pairs
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
}

fn leaf(data: NodeData) -> Node {
    Node {
        id: SceneId::new(),
        children: Vec::new(),
        layout: Default::default(),
        data,
    }
}

fn solid_node(bounds: Rect, color: Rgba, radius: Option<f32>) -> Node {
    leaf(NodeData::SolidColor(SolidColorNode {
        bounds,
        color,
        radius,
    }))
}

fn markdown_text(content: impl Into<String>, bounds: Rect, font_size_px: f32) -> TextMarkdownNode {
    TextMarkdownNode {
        content: content.into(),
        bounds,
        font_size_px,
        font_family: FontFamily::SystemSansSerif,
        color: Rgba::WHITE,
        background: None,
        alignment: TextAlign::Start,
        overflow: TextOverflow::Clip,
        color_runs: Box::default(),
    }
}

async fn make_text_compositor(width: u32, height: u32) -> Option<(Compositor, HeadlessSurface)> {
    let (mut compositor, surface) = make_compositor_and_surface(width, height).await?;
    compositor.init_text_renderer(wgpu::TextureFormat::Rgba8UnormSrgb);
    Some((compositor, surface))
}

fn prime_text(compositor: &mut Compositor, scene: &SceneGraph) {
    compositor.prime_markdown_cache(scene);
    compositor.prime_truncation_cache(scene);
}

fn render_pixels(
    compositor: &mut Compositor,
    scene: &mut SceneGraph,
    surface: &HeadlessSurface,
) -> Vec<u8> {
    compositor.render_frame_headless(scene, surface);
    surface.read_pixels(&compositor.device)
}

fn scrollable_tile(
    scene: &mut SceneGraph,
    name: &str,
    viewport: Rect,
    content_height: Option<f32>,
) -> SceneId {
    let tab_id = scene.create_tab("test", 0).unwrap();
    let lease = scene.grant_lease(name, 120_000);
    let tile = scene.create_tile(tab_id, name, lease, viewport, 1).unwrap();
    scene
        .register_tile_scroll_config(
            tile,
            TileScrollConfig {
                content_height,
                ..TileScrollConfig::vertical()
            },
        )
        .unwrap();
    tile
}

fn publish_zone(scene: &mut SceneGraph, zone: &str, publisher: &str, content: ZoneContent) {
    scene
        .publish_to_zone(zone, content, publisher, None, None, None)
        .unwrap();
}

fn relative(x_pct: f32, y_pct: f32, width_pct: f32, height_pct: f32) -> GeometryPolicy {
    GeometryPolicy::Relative {
        x_pct,
        y_pct,
        width_pct,
        height_pct,
    }
}

fn zone_fixture(
    name: &str,
    geometry_policy: GeometryPolicy,
    media: ZoneMediaType,
    layer_attachment: LayerAttachment,
) -> ZoneDefinition {
    ZoneDefinition {
        id: SceneId::new(),
        name: name.into(),
        description: name.into(),
        geometry_policy,
        accepted_media_types: vec![media],
        rendering_policy: RenderingPolicy::default(),
        contention_policy: ContentionPolicy::LatestWins,
        max_publishers: 1,
        auto_clear_ms: None,
        layer_attachment,
        ephemeral: false,
    }
}

mod action_roles;
mod alert_banner;
mod block_cards;
mod composer;
mod control_panel;
mod focus_chrome;
mod font_fallback;
mod hit_drag;
mod idle_gate;
mod markdown_cache;
mod markdown_primer;
mod notification_label;
mod notification_layout;
mod notification_progress;
mod notification_reveal;
mod portal_animation;
mod portal_reading;
mod portal_reveal;
mod retained_image;
mod scroll;
mod status_bar;
mod surface;
mod text_render;
mod tile_opacity;
mod tokens;
mod zone_layers;
mod zone_notification;
mod zone_stack;
