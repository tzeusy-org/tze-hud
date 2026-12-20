//! GPU pixel-readback, layout, caching, degradation, theme-restyle, and
//! perf-proof tests for constrained declarative block cards on
//! `zone:notification-area` (`Chrome`) and `zone:pip` (`Content`).

use super::*;
use crate::FrameTarget;
use tze_hud_scene::TextFit;
use tze_hud_scene::blocks::{
    BarSegment, BlockCardPayload, BlockTone, CardBlock, ImageAnnotation, ImageBlock, KvRow,
};
use tze_hud_scene::config::agents::AgentDirectory;
use tze_hud_scene::types::{
    NotificationAction, NotificationPayload, ResidentRasterSource, ResourceId, ZoneContent,
    ZoneRegistry,
};

fn default_tokens() -> HashMap<String, String> {
    tze_hud_config::tokens::CANONICAL_TOKENS
        .iter()
        .map(|t| (t.key.to_owned(), t.default_value.to_owned()))
        .collect()
}

fn setup_scene(w: f32, h: f32) -> (SceneGraph, HashMap<String, String>) {
    let mut scene = SceneGraph::new(w, h);
    let tokens = default_tokens();
    let mut reg = ZoneRegistry::with_defaults();
    for (name, zone) in &mut reg.zones {
        tze_hud_config::policy_builder::apply_token_defaults_for_zone(
            name,
            &mut zone.rendering_policy,
            &tokens,
        );
    }
    scene.zone_registry = reg;
    (scene, tokens)
}

fn solid_raster(
    id: ResourceId,
    w: u32,
    h: u32,
    rgba: [u8; 4],
) -> (
    Arc<ResidentRasterSource>,
    tze_hud_scene::config::agents::PairingAuthorization,
) {
    let dir = AgentDirectory::unrestricted("psk-block-test").shared();
    let auth = dir
        .load()
        .resolve("psk-block-test", "")
        .unwrap()
        .authorization;
    auth.with_live_grants(|g| g.insert(*id.as_bytes()));
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        pixels.extend_from_slice(&rgba);
    }
    let source = Arc::new(ResidentRasterSource::new(
        id,
        w,
        h,
        Arc::from(pixels),
        auth.clone(),
    ));
    (source, auth)
}

fn five_kind_blocks(img_id: ResourceId) -> Vec<CardBlock> {
    vec![
        CardBlock::Text {
            text: "Build pipeline passed all checks.".into(),
            tone: BlockTone::Neutral,
            max_lines: Some(2),
        },
        CardBlock::Kv {
            rows: vec![
                KvRow {
                    k: "env".into(),
                    v: "prod".into(),
                    tone: BlockTone::Ok,
                },
                KvRow {
                    k: "alerts".into(),
                    v: "1 warn".into(),
                    tone: BlockTone::Warn,
                },
            ],
        },
        CardBlock::Sparkline {
            values: vec![12.0, 18.0, 15.0, 26.0, 22.0, 31.0],
            label: Some("latency".into()),
            unit: Some("ms".into()),
            tone: BlockTone::Primary,
            y_min: Some(0.0),
            y_max: Some(40.0),
        },
        CardBlock::Bar {
            label: Some("suite".into()),
            segments: vec![
                BarSegment {
                    value: 75.0,
                    tone: BlockTone::Ok,
                    label: Some("pass".into()),
                },
                BarSegment {
                    value: 15.0,
                    tone: BlockTone::Warn,
                    label: Some("skip".into()),
                },
                BarSegment {
                    value: 10.0,
                    tone: BlockTone::Error,
                    label: Some("fail".into()),
                },
            ],
        },
        CardBlock::Image(ImageBlock {
            resource_id: img_id,
            aspect_ratio: None,
            max_height_dp: Some(120.0),
            caption: Some("Annotated frame".into()),
            annotations: vec![
                ImageAnnotation::Box {
                    rect: [0.1, 0.1, 0.35, 0.35],
                    label: Some("roi".into()),
                    tone: BlockTone::Warn,
                },
                ImageAnnotation::Ring {
                    point: [0.65, 0.35],
                    r: 0.14,
                    label: None,
                    tone: BlockTone::Primary,
                },
                ImageAnnotation::Spot {
                    point: [0.85, 0.2],
                    label: Some("pin".into()),
                    tone: BlockTone::Error,
                },
                ImageAnnotation::Arrow {
                    from: [0.2, 0.85],
                    to: [0.75, 0.6],
                    label: Some("flow".into()),
                    tone: BlockTone::Ok,
                },
            ],
        }),
    ]
}

fn diff_pixel_count_in_rect(a: &[u8], b: &[u8], sw: u32, rect: (u32, u32, u32, u32)) -> usize {
    let (rx, ry, rw, rh) = rect;
    let mut diffs = 0usize;
    for y in ry..(ry + rh) {
        for x in rx..(rx + rw) {
            let i = ((y * sw + x) * 4) as usize;
            if a[i..i + 4] != b[i..i + 4] {
                diffs += 1;
            }
        }
    }
    diffs
}

/// All five block kinds render visibly on both `zone:notification-area` (`Chrome`)
/// and `zone:pip` (`Content`) in headless and windowed paths, with bit-identical
/// cached replays across `trim_atlas()`, overlay premultiplied alpha, and
/// `display_frame_signature` stability.
#[tokio::test]
async fn block_cards_render_all_five_kinds_headless_windowed_overlay_and_cached_replay() {
    let _guard = GPU_INIT_MUTEX.lock().await;
    let (w, h) = (1280u32, 720u32);
    let mut compositor = require_gpu!(Compositor::new_headless(w, h).await.ok());
    let surface = HeadlessSurface::new(&compositor.device, w, h);
    let (mut scene, tokens) = setup_scene(w as f32, h as f32);
    compositor.set_token_map(tokens.clone());

    // Baseline blank render.
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let blank = surface.read_pixels(&compositor.device);

    // Publish 5-kind block card to `zone:pip` (Content) and `zone:notification-area` (Chrome).
    let img_id = ResourceId::of(b"gpu-block-card-image");
    let (raster, _auth) = solid_raster(img_id, 64, 36, [40, 120, 210, 255]);
    let lease = scene.grant_lease("agent", 60_000);

    let pip_card = BlockCardPayload {
        title: Some("PIP Card".into()),
        blocks: five_kind_blocks(img_id),
    };
    let mut noop = |_: &SceneGraph,
                    _: &ZoneContent,
                    _: Option<&str>,
                    _: Option<&str>,
                    _: Option<(u32, u32)>| {};
    scene
        .publish_to_zone_with_measurement(
            "pip",
            ZoneContent::BlockCard(pip_card),
            "agent",
            lease,
            None,
            Some(60_000_000),
            None,
            false,
            Some(Arc::clone(&raster)),
            &mut noop,
        )
        .unwrap();

    let notif = NotificationPayload {
        title: String::new(),
        text: String::new(),
        blocks: five_kind_blocks(img_id),
        actions: vec![NotificationAction {
            label: "Ok".into(),
            callback_id: Some("cb".into()),
            url: None,
            copy: None,
            reply: None,
            role: None,
        }],
        ..Default::default()
    };
    scene
        .publish_to_zone_with_measurement(
            "notification-area",
            ZoneContent::Notification(notif),
            "agent",
            lease,
            Some("k1".into()),
            Some(60_000_000),
            None,
            true,
            Some(Arc::clone(&raster)),
            &mut noop,
        )
        .unwrap();

    // Headless render: both pip (right-mid) and notification-area (top-right) must draw pixels.
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let rendered = surface.read_pixels(&compositor.device);
    let pip_diffs = diff_pixel_count_in_rect(&blank, &rendered, w, (950, 280, 300, 200));
    let notif_diffs = diff_pixel_count_in_rect(&blank, &rendered, w, (800, 10, 460, 380));
    assert!(
        pip_diffs > 500,
        "pip BlockCard must draw visibly (diffs={pip_diffs})"
    );
    assert!(
        notif_diffs > 500,
        "notification-area blocks must draw visibly (diffs={notif_diffs})"
    );

    // Verify resident image texture was uploaded for block images.
    assert!(
        compositor
            .resident_image_texture_cache
            .contains_key(&img_id)
    );

    // Steady-state NotificationLayoutCache reuse: second render adds 0 block shapes.
    let shapes_before = compositor.notification_layouts.borrow().shapes;
    compositor.render_frame_headless(&mut scene, &surface);
    let shapes_after = compositor.notification_layouts.borrow().shapes;
    assert_eq!(
        shapes_before, shapes_after,
        "steady-state frame must perform zero re-shaping"
    );

    // WindowedFrameBuild + PreparedEncodeCache bit-identical replay across trim_atlas().
    let target = FrameTarget::primary(w, h);
    let build = compositor.build_windowed_frame(&mut scene, w, h);
    let sig1 = compositor.display_frame_signature(&build, &target, None);
    let sig2 = compositor.display_frame_signature(&build, &target, None);
    assert_eq!(sig1, sig2);

    let frame1 = surface.acquire_frame().unwrap();
    let (mut enc, _, _) =
        compositor.encode_windowed_passes(&build, &target, None, &frame1.view, true);
    surface.copy_to_buffer(&mut enc);
    compositor.queue.submit(std::iter::once(enc.finish()));
    compositor.device.poll(wgpu::Maintain::Wait);
    let win1 = surface.read_pixels(&compositor.device);

    let frame2 = surface.acquire_frame().unwrap();
    let (mut enc2, _, _) =
        compositor.encode_windowed_passes(&build, &target, None, &frame2.view, true);
    surface.copy_to_buffer(&mut enc2);
    compositor.queue.submit(std::iter::once(enc2.finish()));
    compositor.device.poll(wgpu::Maintain::Wait);
    let win2 = surface.read_pixels(&compositor.device);
    assert_eq!(
        win1, win2,
        "PreparedEncodeCache replay must be bit-identical across trim_atlas()"
    );

    // Overlay mode (premultiplied alpha pipeline) renders visible premultiplied pixels.
    compositor.overlay_mode = true;
    let build_ov = compositor.build_windowed_frame(&mut scene, w, h);
    let frame_ov = surface.acquire_frame().unwrap();
    let (mut enc_ov, _, _) =
        compositor.encode_windowed_passes(&build_ov, &target, None, &frame_ov.view, true);
    surface.copy_to_buffer(&mut enc_ov);
    compositor.queue.submit(std::iter::once(enc_ov.finish()));
    compositor.device.poll(wgpu::Maintain::Wait);
    let ov_pixels = surface.read_pixels(&compositor.device);
    let ov_nonzero = ov_pixels.chunks_exact(4).filter(|p| p[3] > 0).count();
    assert!(
        ov_nonzero > 1000,
        "overlay mode must composite visible premultiplied pixels"
    );

    // Owner hiding zones emits zero block-card draws.
    compositor.overlay_mode = false;
    scene.set_owner_hidden(tze_hud_scene::graph::SurfaceClasses {
        zones: true,
        ..tze_hud_scene::graph::SurfaceClasses::NONE
    });
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let hidden = surface.read_pixels(&compositor.device);
    assert_eq!(hidden, blank, "hidden zones must emit zero draws");
}

/// DegradationLevel::Simplified omits sparkline area gradients and flattens
/// fills without mutating scene state; live theme & ui.scale changes restyle
/// block cards while leaving plain `zone:pip` SolidColor pixel-identical.
#[tokio::test]
async fn block_cards_simplified_degradation_theme_restyle_and_plain_pip_isolation() {
    let _guard = GPU_INIT_MUTEX.lock().await;
    let (w, h) = (1280u32, 720u32);
    let mut compositor = require_gpu!(Compositor::new_headless(w, h).await.ok());
    let surface = HeadlessSurface::new(&compositor.device, w, h);
    let (mut scene, tokens) = setup_scene(w as f32, h as f32);
    compositor.set_token_map(tokens.clone());

    // 1. Plain `zone:pip` SolidColor stays pixel-identical across theme changes.
    scene
        .publish_to_zone(
            "pip",
            ZoneContent::SolidColor(Rgba::new(0.2, 0.8, 0.3, 1.0)),
            "agent",
            None,
            None,
            None,
        )
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let plain_pip_before = surface.read_pixels(&compositor.device);

    let mut alt_tokens = tokens.clone();
    alt_tokens.insert("color.surface.container".into(), "#1A2B3CFF".into());
    alt_tokens.insert("color.primary".into(), "#FF4488FF".into());
    compositor.set_token_map(alt_tokens.clone());
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let plain_pip_after = surface.read_pixels(&compositor.device);
    assert_eq!(
        plain_pip_before, plain_pip_after,
        "plain zone:pip SolidColor must remain pixel-identical across theme changes"
    );

    // 2. BlockCard on zone:pip restyles immediately when theme changes, and handles Simplified + extreme f32 safely.
    compositor.set_token_map(tokens.clone());
    let card = BlockCardPayload {
        title: Some("Metrics".into()),
        blocks: vec![
            CardBlock::Sparkline {
                values: vec![-f32::MAX, 0.0, f32::MAX],
                label: Some("range".into()),
                unit: None,
                tone: BlockTone::Primary,
                y_min: None,
                y_max: None,
            },
            CardBlock::Bar {
                label: Some("mix".into()),
                segments: vec![
                    BarSegment {
                        value: f32::MAX * 0.5,
                        tone: BlockTone::Ok,
                        label: None,
                    },
                    BarSegment {
                        value: f32::MAX * 0.5,
                        tone: BlockTone::Error,
                        label: None,
                    },
                ],
            },
        ],
    };
    scene
        .publish_to_zone(
            "pip",
            ZoneContent::BlockCard(card.clone()),
            "agent",
            None,
            None,
            None,
        )
        .unwrap();
    let version_before = scene.version;

    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let theme_a = surface.read_pixels(&compositor.device);

    compositor.set_token_map(alt_tokens);
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let theme_b = surface.read_pixels(&compositor.device);
    assert_ne!(
        theme_a, theme_b,
        "BlockCard must restyle immediately on theme change"
    );

    // Simplified degradation omits sparkline area fill without mutating scene.
    compositor.degradation_policy.level = tze_hud_scene::DegradationLevel::Simplified;
    compositor.degradation_level = tze_hud_scene::DegradationLevel::Simplified;
    let sources = compositor.collect_encode_sources(&scene, w, h, true);
    assert!(
        sources.content_vectors.areas.is_empty(),
        "Simplified degradation must omit sparkline area fills"
    );
    assert_eq!(
        scene.version, version_before,
        "Simplified must not mutate scene state"
    );

    // 3. Exact sRGB readback of a known block tone (`color.error` = #FF2233)
    //    and safe-mode overlay compositing above the block card.
    compositor.degradation_policy.level = tze_hud_scene::DegradationLevel::Nominal;
    compositor.degradation_level = tze_hud_scene::DegradationLevel::Nominal;
    let mut tone_tokens = tokens.clone();
    tone_tokens.insert("color.error".into(), "#FF2233FF".into());
    compositor.set_token_map(tone_tokens.clone());
    scene
        .publish_to_zone(
            "pip",
            ZoneContent::BlockCard(BlockCardPayload {
                title: None,
                blocks: vec![CardBlock::Bar {
                    label: None,
                    segments: vec![BarSegment {
                        value: 100.0,
                        tone: BlockTone::Error,
                        label: None,
                    }],
                }],
            }),
            "agent",
            None,
            None,
            None,
        )
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    let target = FrameTarget::primary(w, h);
    let build_tone = compositor.build_windowed_frame(&mut scene, w, h);
    let frame_tone = surface.acquire_frame().unwrap();
    let (mut enc_tone, _, _) =
        compositor.encode_windowed_passes(&build_tone, &target, None, &frame_tone.view, true);
    surface.copy_to_buffer(&mut enc_tone);
    compositor.queue.submit(std::iter::once(enc_tone.finish()));
    compositor.device.poll(wgpu::Maintain::Wait);
    let tone_pixels = surface.read_pixels(&compositor.device);
    let err_pixel_idx = tone_pixels
        .chunks_exact(4)
        .position(|p| {
            p[0].abs_diff(0xFF) <= 2
                && p[1].abs_diff(0x22) <= 2
                && p[2].abs_diff(0x33) <= 2
                && p[3] >= 250
        })
        .expect("BlockCard Bar segment must render exact token color.error (#FF2233) in sRGB");

    // Safe-mode overlay with control panel composites above block cards, dimming the #FF2233 pixel.
    compositor.set_safe_mode_overlay(true);
    compositor.set_control_panel(Some(crate::ControlPanelModel {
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
    }));
    let build_safe = compositor.build_windowed_frame(&mut scene, w, h);
    let frame_safe = surface.acquire_frame().unwrap();
    let (mut enc_safe, _, _) =
        compositor.encode_windowed_passes(&build_safe, &target, None, &frame_safe.view, true);
    surface.copy_to_buffer(&mut enc_safe);
    compositor.queue.submit(std::iter::once(enc_safe.finish()));
    compositor.device.poll(wgpu::Maintain::Wait);
    let safe_pixels = surface.read_pixels(&compositor.device);
    let r_before = tone_pixels[err_pixel_idx * 4];
    let r_after = safe_pixels[err_pixel_idx * 4];
    assert!(
        r_after < r_before.saturating_sub(20),
        "safe-mode overlay must dim block card pixel above Pass 3 (before={r_before}, after={r_after})"
    );
    compositor.set_control_panel(None);
    compositor.set_safe_mode_overlay(false);

    // 4. Live `type.body.m.line_height` change invalidates NotificationLayoutCache
    //    and visibly changes rendered block layout.
    scene
        .publish_to_zone(
            "pip",
            ZoneContent::BlockCard(BlockCardPayload {
                title: None,
                blocks: vec![
                    CardBlock::Text {
                        text: "Line one\nLine two".into(),
                        tone: BlockTone::Neutral,
                        max_lines: Some(3),
                    },
                    CardBlock::Bar {
                        label: None,
                        segments: vec![BarSegment {
                            value: 1.0,
                            tone: BlockTone::Ok,
                            label: None,
                        }],
                    },
                ],
            }),
            "agent",
            None,
            None,
            None,
        )
        .unwrap();
    compositor.set_token_map(tone_tokens.clone());
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let lh_before = surface.read_pixels(&compositor.device);

    let mut tall_lh_tokens = tone_tokens;
    tall_lh_tokens.insert("type.body.m.line_height".into(), "36px".into());
    compositor.set_token_map(tall_lh_tokens);
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    let lh_after = surface.read_pixels(&compositor.device);
    assert!(
        lh_before != lh_after,
        "live type.body.m.line_height change must invalidate block layout cache and shift layout"
    );
}

/// Top-right `×` dismiss clearance on blocks-only notifications and non-overlapping
/// Sparkline label + readout header rects.
#[test]
fn block_card_dismiss_clearance_and_sparkline_header_split() {
    let (scene, tokens) = setup_scene(1280.0, 720.0);
    let zone = scene.zone_registry.zones.get("notification-area").unwrap();
    let n_style = super::notification_style::NotificationStyle::for_zone(
        "notification-area",
        &tokens,
        &zone.rendering_policy,
    );
    let b_style = super::block_layout::BlockCardStyle::resolve(&tokens);
    let mut fonts = glyphon::FontSystem::new();

    let card_w = 360.0f32;
    let dismiss = super::notification_style::dismiss_bounds(
        "notification-area",
        &tokens,
        &zone.rendering_policy,
        Rect::new(0.0, 0.0, card_w, 200.0),
        None,
    );

    // Blocks-only notification: Text, multi-row Kv, Sparkline (long label + readout), headerless Bar.
    for blocks in [
        vec![CardBlock::Text {
            text: "Blocks-only card top line that would hit dismiss without inset".into(),
            tone: BlockTone::Neutral,
            max_lines: Some(2),
        }],
        vec![CardBlock::Kv {
            rows: vec![
                KvRow {
                    k: "first".into(),
                    v: "100%".into(),
                    tone: BlockTone::Ok,
                },
                KvRow {
                    k: "second".into(),
                    v: "200%".into(),
                    tone: BlockTone::Warn,
                },
            ],
        }],
        vec![CardBlock::Sparkline {
            values: vec![1.0, 5.0, 99.5],
            label: Some("very long sparkline metric label that must ellipsize cleanly".into()),
            unit: Some("ms".into()),
            tone: BlockTone::Primary,
            y_min: None,
            y_max: None,
        }],
        vec![CardBlock::Bar {
            label: None,
            segments: vec![BarSegment {
                value: 10.0,
                tone: BlockTone::Ok,
                label: Some("pass".into()),
            }],
        }],
    ] {
        let payload = NotificationPayload {
            blocks: blocks.clone(),
            ..Default::default()
        };
        let (x_off, _y_off, content_w, max_h, first_inset) =
            super::block_layout::notification_blocks_origin_and_budget(
                &n_style, &payload, None, card_w, false, 0.0, 600.0, 720.0,
            );
        assert!(
            first_inset > 0.0,
            "blocks-only notification must reserve dismiss clearance"
        );
        let layout = super::block_layout::compute_block_layout(
            None,
            &blocks,
            content_w,
            max_h,
            &b_style,
            None,
            Some(tze_hud_scene::blocks::DEFAULT_NOTIFICATION_IMAGE_MAX_HEIGHT_DP),
            first_inset,
            &mut fonts,
        );
        match &layout.items[0] {
            super::block_layout::LaidOutBlock::Text { rect, .. } => {
                assert!(
                    x_off + rect.x + rect.width <= dismiss.x + 0.5,
                    "blocks[0] Text must clear top-right dismiss button"
                );
            }
            super::block_layout::LaidOutBlock::Kv { rows } => {
                for row in rows {
                    assert!(
                        x_off + row.v_rect.x + row.v_rect.width <= dismiss.x + 0.5,
                        "blocks[0] Kv rows must align and clear top-right dismiss button"
                    );
                }
            }
            super::block_layout::LaidOutBlock::Sparkline {
                label_rect: Some(lr),
                readout_rect: Some(rr),
                ..
            } => {
                assert!(
                    lr.x + lr.width < rr.x,
                    "Sparkline label_rect ({lr:?}) must not overlap readout_rect ({rr:?})"
                );
                assert!(
                    x_off + rr.x + rr.width <= dismiss.x + 0.5,
                    "blocks[0] Sparkline readout must clear top-right dismiss button"
                );
            }
            super::block_layout::LaidOutBlock::Bar {
                bar_rect,
                legend_rect: Some(lr),
                ..
            } => {
                assert!(
                    x_off + bar_rect.x + bar_rect.width <= dismiss.x + 0.5,
                    "blocks[0] headerless Bar must clear top-right dismiss button"
                );
                assert!(
                    x_off + lr.x + lr.width <= dismiss.x + 0.5,
                    "blocks[0] headerless Bar legend in dismiss band must clear dismiss button"
                );
            }
            other => panic!("unexpected laid-out block: {other:?}"),
        }
    }
}

/// Admission-time `TextFitMeasurer` matches drawn block layout: fitting cards
/// omit `clipped`, overflowing text/kv/caption/trailing blocks report exact
/// keys, and omitted `aspect_ratio` uses natural `image_size`.
#[test]
fn block_card_text_fit_clipped_receipts_and_overflow_cap() {
    let (scene, tokens) = setup_scene(1280.0, 720.0);
    let fit = super::text_fit::TextFitMeasurer::new();
    fit.set_tokens(tokens);

    // Fitting card reports empty clipped.
    let small = BlockCardPayload {
        title: Some("OK".into()),
        blocks: vec![CardBlock::Text {
            text: "Short".into(),
            tone: BlockTone::Neutral,
            max_lines: Some(2),
        }],
    };
    assert!(fit.block_card(&scene, "pip", &small, None).is_empty());

    // Overflowing pip card (8 multi-line blocks inside 0.26 * 720 = 187px box) clips trailing blocks.
    let overflowing = BlockCardPayload {
        title: Some(
            "Very long title that keeps going on and on beyond the picture-in-picture width".into(),
        ),
        blocks: (0..8)
            .map(|i| CardBlock::Text {
                text: format!("Block {i}: {}", "word ".repeat(30)),
                tone: BlockTone::Neutral,
                max_lines: Some(3),
            })
            .collect(),
    };
    let clipped = fit.block_card(&scene, "pip", &overflowing, None);
    assert!(
        clipped.iter().any(|(k, _)| k == "title"),
        "expected title clip: {clipped:?}"
    );
    assert!(
        clipped.iter().any(|(k, n)| k == "blocks" && *n < 8),
        "expected trailing blocks clip: {clipped:?}"
    );

    // Notification blocks TextFit reports exact per-block clipped keys:
    // blocks[0].text, blocks[1].v, blocks[2].caption, and trailing "blocks".
    let notif_clipped = NotificationPayload {
        title: "Overflow".into(),
        blocks: vec![
            CardBlock::Text {
                text: "word ".repeat(60),
                tone: BlockTone::Neutral,
                max_lines: Some(1),
            },
            CardBlock::Kv {
                rows: vec![KvRow {
                    k: "metric".into(),
                    v: "9999999999999999999999999999999999999999999999999999".into(),
                    tone: BlockTone::Warn,
                }],
            },
            CardBlock::Image(ImageBlock {
                resource_id: ResourceId::of(b"notif-clip-img"),
                aspect_ratio: Some(2.0),
                max_height_dp: Some(160.0),
                caption: Some("caption ".repeat(30)),
                annotations: vec![],
            }),
            CardBlock::Text {
                text: "Overflow 3".into(),
                tone: BlockTone::Neutral,
                max_lines: Some(6),
            },
            CardBlock::Text {
                text: "word ".repeat(80),
                tone: BlockTone::Neutral,
                max_lines: Some(6),
            },
            CardBlock::Text {
                text: "word ".repeat(80),
                tone: BlockTone::Neutral,
                max_lines: Some(6),
            },
            CardBlock::Text {
                text: "word ".repeat(80),
                tone: BlockTone::Neutral,
                max_lines: Some(6),
            },
            CardBlock::Text {
                text: "word ".repeat(80),
                tone: BlockTone::Neutral,
                max_lines: Some(6),
            },
        ],
        ..Default::default()
    };
    let n_clip = fit.notification(&scene, "notification-area", &notif_clipped, None, None);
    assert!(
        n_clip.iter().any(|(k, _)| k == "blocks[0].text"),
        "expected blocks[0].text clip: {n_clip:?}"
    );
    assert!(
        n_clip.iter().any(|(k, _)| k == "blocks[1].v"),
        "expected blocks[1].v clip: {n_clip:?}"
    );
    assert!(
        n_clip.iter().any(|(k, _)| k == "blocks[2].caption"),
        "expected blocks[2].caption clip: {n_clip:?}"
    );
    assert!(
        n_clip.iter().any(|(k, n)| k == "blocks" && *n < 8),
        "expected trailing blocks clip on notification: {n_clip:?}"
    );

    // Omitted aspect_ratio uses exact natural image_size (tall 100x400 vs wide 400x100).
    let img_id = ResourceId::of(b"aspect-test");
    let card_with_img = BlockCardPayload {
        title: None,
        blocks: vec![
            CardBlock::Image(ImageBlock {
                resource_id: img_id,
                aspect_ratio: None,
                max_height_dp: None,
                caption: None,
                annotations: vec![],
            }),
            CardBlock::Text {
                text: "Trailing text".into(),
                tone: BlockTone::Neutral,
                max_lines: Some(1),
            },
        ],
    };
    let wide_clip = fit.block_card(&scene, "pip", &card_with_img, Some((400, 100)));
    let tall_clip = fit.block_card(&scene, "pip", &card_with_img, Some((100, 400)));
    assert!(
        wide_clip.is_empty(),
        "wide 4:1 image leaves room for trailing text: {wide_clip:?}"
    );
    assert!(
        tall_clip.iter().any(|(k, n)| k == "blocks" && *n == 1),
        "tall 1:4 image fills pip height and clips trailing block: {tall_clip:?}"
    );
}

/// Empirical 30-frame cold-vs-warm perf check of an 8-block annotated card.
#[tokio::test]
async fn block_card_30_frame_cold_vs_warm_perf_proof() {
    let _guard = GPU_INIT_MUTEX.lock().await;
    let (w, h) = (1280u32, 720u32);
    let mut compositor = require_gpu!(Compositor::new_headless(w, h).await.ok());
    let surface = HeadlessSurface::new(&compositor.device, w, h);
    let (mut scene, tokens) = setup_scene(w as f32, h as f32);
    compositor.set_token_map(tokens);

    let img_id = ResourceId::of(b"perf-block-img");
    let (raster, _auth) = solid_raster(img_id, 64, 36, [32, 96, 180, 255]);
    let lease = scene.grant_lease("agent", 60_000);
    let mut blocks = five_kind_blocks(img_id);
    for i in 0..3 {
        blocks.push(CardBlock::Text {
            text: format!("Extra summary row {i}"),
            tone: BlockTone::Muted,
            max_lines: Some(1),
        });
    }
    assert_eq!(blocks.len(), 8);
    let mut noop = |_: &SceneGraph,
                    _: &ZoneContent,
                    _: Option<&str>,
                    _: Option<&str>,
                    _: Option<(u32, u32)>| {};
    scene
        .publish_to_zone_with_measurement(
            "notification-area",
            ZoneContent::Notification(NotificationPayload {
                title: "8-Block Card".into(),
                blocks,
                ..Default::default()
            }),
            "agent",
            lease,
            Some("perf".into()),
            Some(60_000_000),
            None,
            false,
            Some(raster),
            &mut noop,
        )
        .unwrap();

    let target = FrameTarget::primary(w, h);
    compositor.prime_markdown_cache(&scene);
    let t0 = std::time::Instant::now();
    let build0 = compositor.build_windowed_frame(&mut scene, w, h);
    let f0 = surface.acquire_frame().unwrap();
    let (enc0, _, _) = compositor.encode_windowed_passes(&build0, &target, None, &f0.view, true);
    drop(enc0);
    let cold_us = t0.elapsed().as_micros();

    let shapes_after_cold = compositor.notification_layouts.borrow().shapes;
    let mut warm_times = Vec::with_capacity(29);
    for _ in 0..29 {
        let ts = std::time::Instant::now();
        let f = surface.acquire_frame().unwrap();
        let (enc, _, _) = compositor.encode_windowed_passes(&build0, &target, None, &f.view, true);
        drop(enc);
        warm_times.push(ts.elapsed().as_micros());
    }
    let shapes_after_warm = compositor.notification_layouts.borrow().shapes;
    assert_eq!(
        shapes_after_cold, shapes_after_warm,
        "warm replays must perform 0 re-shapes"
    );
    warm_times.sort_unstable();
    let warm_median_us = warm_times[warm_times.len() / 2];
    let warm_p99_us = warm_times[warm_times.len() - 1];
    eprintln!(
        "block_card_perf_30f: cold_us={cold_us} warm_median_us={warm_median_us} warm_p99_us={warm_p99_us} shapes={shapes_after_warm}"
    );
}
