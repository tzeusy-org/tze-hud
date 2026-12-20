use super::*;

// ── Portal OUTPUT reading decoration (hud-ljhku.2) ───────────────────────────

/// A real rendered portal: the selection highlight paints
/// `portal.transcript.selection_color` behind the selected text and a hovered
/// link is underlined in `portal.transcript.link_color`, both from the shaped
/// document the compositor published; clearing the decoration restores pixels.
#[tokio::test]
async fn selection_highlight_and_link_underline_use_reading_tokens() {
    use tze_hud_portal::{
        OutputKind, TranscriptUnit,
        render::{Size, render},
        tokens::PortalVisualTokens,
    };
    use tze_hud_scene::{LinkFeedbackState, PortalReadingDecor, types::PortalPartKind};

    let (w, h) = (800_u32, 520_u32);
    let (mut compositor, surface) = require_gpu!(make_text_compositor(w, h).await);
    compositor.set_token_map(token_overrides([
        ("portal.transcript.selection_color", "#FF0000"),
        ("portal.transcript.link_color", "#00FF00"),
        ("color.error", "#FF00FF"),
    ]));

    let mut scene = SceneGraph::new(w as f32, h as f32);
    let tile_bounds = Rect::new(40.0, 20.0, 720.0, 480.0);
    let tile_id = scrollable_tile(&mut scene, "reading", tile_bounds, None);
    let mut view = empty_portal_view("reading", "Reading");
    view.visible_transcript.push(TranscriptUnit {
        sequence: 1,
        output_text: "Open [the docs page](https://example.com/docs) now\n\nSelect this whole line"
            .into(),
        output_kind: OutputKind::Assistant,
        expects_reply: false,
        appended_at_wall_us: 0,
    });
    let size = Size {
        width: tile_bounds.width,
        height: tile_bounds.height,
    };
    let tokens = PortalVisualTokens::default();
    let rendered = render(&view, &tokens, size, 3_000_000);
    scene
        .set_portal_surface(tile_id, rendered.surface, "reading")
        .unwrap();
    scene
        .set_tile_root_tree(tile_id, rendered.root, rendered.children)
        .unwrap();
    prime_text(&mut compositor, &scene);
    compositor.update_portal_tile_animations(&scene);
    compositor.portal_tile_anim_states.clear();
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.publish_portal_document_layouts(&mut scene);
    let layout =
        scene.overlay.portal_document_layouts[&(tile_id, PortalPartKind::Transcript)].clone();
    assert_eq!(
        layout.reading.links.len(),
        1,
        "the HTTPS link reaches the layout"
    );
    assert!(
        !layout.reading.glyphs.is_empty(),
        "glyph extents are published"
    );
    let link = layout.reading.links[0].clone();
    assert_eq!(&layout.content[link.start..link.end], "the docs page");
    let sel_start = layout.content.find("Select").unwrap();
    let sel = (sel_start, sel_start + "Select this whole line".len());
    let scroll = scene.tile_scroll_offset_local(tile_id).1;
    let screen = |r: Rect| {
        Rect::new(
            tile_bounds.x + layout.viewport.x + r.x,
            tile_bounds.y + layout.viewport.y + r.y - scroll,
            r.width,
            r.height,
        )
    };
    let before = surface.read_pixels(&compositor.device);

    scene.set_portal_reading(
        tile_id,
        PortalReadingDecor {
            selection: Some(sel),
            link: Some((link.start, link.end)),
            ..Default::default()
        },
    );
    let decorated = render_pixels(&mut compositor, &mut scene, &surface);

    // Selection: the top pixel row of the selected row is glyph-free and red.
    let row = screen(layout.range_rects(sel.0, sel.1)[0]);
    let px = |buf: &[u8], x: f32, y: f32| crate::test_pixels::pixel_at(buf, w, x as u32, y as u32);
    let (sx, sy) = (row.x + row.width / 2.0, row.y + 1.0);
    let lit = px(&decorated, sx, sy);
    assert!(
        lit[0] > 200 && lit[1] < 60 && lit[2] < 60,
        "selection color: {lit:?}"
    );
    assert_ne!(px(&before, sx, sy), lit, "undecorated pixels differ");

    // Underline: the bottom pixel row of the link is the link color.
    let under = screen(layout.range_rects(link.start, link.end)[0]);
    let line = px(
        &decorated,
        under.x + under.width / 2.0,
        under.y + under.height - 0.5,
    );
    assert!(
        line[1] > 200 && line[0] < 60 && line[2] < 60,
        "link underline: {line:?}"
    );
    let outside = px(
        &decorated,
        under.x + under.width + 40.0,
        under.y + under.height - 0.5,
    );
    assert!(outside[1] < 200, "only the link is underlined: {outside:?}");

    scene.set_portal_reading(tile_id, Default::default());
    compositor.render_frame_headless(&mut scene, &surface);
    assert_eq!(
        surface.read_pixels(&compositor.device),
        before,
        "clearing restores the frame"
    );

    // A pressed link's hint pill says what happened in place of the host;
    // failure takes `color.error`.
    let tile = scene.tiles[&tile_id].clone();
    let anchor = Rect::new(10.0, 10.0, 160.0, 20.0);
    let mut host_color = None;
    for (feedback, words) in [
        (None, "example.com"),
        (Some(LinkFeedbackState::Opening), "Opening…"),
        (Some(LinkFeedbackState::Opened), "Opened"),
        (Some(LinkFeedbackState::Failed), "Couldn't open"),
    ] {
        scene.set_portal_reading(
            tile_id,
            PortalReadingDecor {
                link: Some((link.start, link.end)),
                hint: Some(("example.com".into(), anchor)),
                hint_feedback: feedback,
                ..Default::default()
            },
        );
        let (mut rects, mut items) = (Vec::new(), Vec::new());
        compositor.collect_portal_reading_affordances(&tile, &scene, &mut rects, &mut items);
        let pill = items
            .iter()
            .find(|i| i.pixel_x == tile_bounds.x + anchor.x)
            .expect("hint pill label");
        assert_eq!(&*pill.text, words);
        let host = *host_color.get_or_insert(pill.color);
        if feedback == Some(LinkFeedbackState::Failed) {
            assert_eq!(pill.color[..3], [255, 0, 255], "color.error");
        } else {
            assert_eq!(pill.color, host);
        }
    }
    scene.set_portal_reading(tile_id, Default::default());

    // Same visible text, new target (a keyed replacement): the shape
    // signature is unchanged, but the published link must carry the new href.
    view.visible_transcript[0].output_text =
        "Open [the docs page](https://example.org/other) now\n\nSelect this whole line".into();
    let rendered = render(&view, &tokens, size, 3_000_000);
    scene
        .set_tile_root_tree(tile_id, rendered.root, rendered.children)
        .unwrap();
    compositor.prime_markdown_cache(&scene);
    compositor.render_frame_headless(&mut scene, &surface);
    compositor.publish_portal_document_layouts(&mut scene);
    let replaced = &scene.overlay.portal_document_layouts[&(tile_id, PortalPartKind::Transcript)];
    assert_eq!(replaced.signature, layout.signature, "same shaped text");
    assert_eq!(
        &*replaced.reading.links[0].href,
        "https://example.org/other"
    );
    assert_eq!(
        replaced.reading.links[0].host().as_deref(),
        Some("example.org")
    );
}

#[tokio::test]
async fn portal_frame_corners_clip_lifecycle_accent_in_all_themes() {
    use tze_hud_config::portal_tokens::resolve_portal_tokens;
    use tze_hud_config::themes::{THEME_KEY, builtin_theme_names, resolve_config_tokens};
    use tze_hud_portal::{
        ProjectionLifecycleState,
        render::{Size, render},
        tokens::portal_visual_tokens_from_part_tokens,
    };

    let (w, h) = (320_u32, 220_u32);
    let (mut compositor, surface) = require_gpu!(make_text_compositor(w, h).await);
    let bounds = Rect::new(40.0, 30.0, 240.0, 160.0);
    let (tx, ty, tw, th) = (40_usize, 30_usize, 240_usize, 160_usize);
    let size = Size {
        width: bounds.width,
        height: bounds.height,
    };

    for theme_name in builtin_theme_names() {
        let token_map = resolve_config_tokens(&HashMap::from([(
            THEME_KEY.to_owned(),
            theme_name.to_owned(),
        )]));
        compositor.set_token_map(token_map.clone());
        let portal_tokens =
            portal_visual_tokens_from_part_tokens(&resolve_portal_tokens(&token_map));

        let mut scene = SceneGraph::new(w as f32, h as f32);
        let tile_id = scrollable_tile(&mut scene, "portal-corners", bounds, None);
        let mut view = empty_portal_view("portal-corners", "Corners");
        view.lifecycle_state = Some(ProjectionLifecycleState::Active);
        let rendered = render(&view, &portal_tokens, size, 3_000_000);
        let accent = rendered
            .accent
            .expect("active portal emits lifecycle accent");
        scene
            .set_tile_root_tree(tile_id, rendered.root, rendered.children)
            .unwrap();
        scene
            .set_tile_lifecycle_accent_checked(tile_id, accent, "portal-corners")
            .unwrap();
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        compositor.update_portal_tile_animations(&scene);
        compositor.portal_tile_anim_states.clear();
        compositor.render_frame_headless(&mut scene, &surface);

        let pixels = surface.read_pixels(&compositor.device);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * w as usize + x) * 4;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        let bg = px(4, 4);
        let grip_raw = crate::renderer::token_colors::resolve_resize_grip_tokens(&token_map).color;
        let grip = crate::text::rgba_to_srgb_u8(Rgba::new(
            grip_raw[0],
            grip_raw[1],
            grip_raw[2],
            grip_raw[3],
        ));
        // Every pixel strictly outside the 14px rounded corner arc at all four
        // corners must stay on-palette: background on TL/TR/BL, and background
        // or the token resize-grip dot on BR (never stray accent pixels).
        let r = 14.0_f32;
        for dy in 0..14_usize {
            for dx in 0..14_usize {
                let dist =
                    ((r - (dx as f32 + 0.5)).powi(2) + (r - (dy as f32 + 0.5)).powi(2)).sqrt();
                if dist <= r + 0.75 {
                    continue;
                }
                for (cx, cy) in [
                    (tx + dx, ty + dy),
                    (tx + tw - 1 - dx, ty + dy),
                    (tx + dx, ty + th - 1 - dy),
                ] {
                    assert_eq!(
                        px(cx, cy),
                        bg,
                        "theme={theme_name}: outer corner ({cx},{cy}) must match background, not stray accent"
                    );
                }
                let br = px(tx + tw - 1 - dx, ty + th - 1 - dy);
                let is_grip = (0..3).all(|ch| br[ch].abs_diff(grip[ch]) <= 4);
                assert!(
                    br == bg || is_grip,
                    "theme={theme_name}: BR outer corner {br:?} must be background {bg:?} or resize grip {grip:?}"
                );
            }
        }
        // Inside the left edge at mid-height, the clipped lifecycle accent renders on-palette.
        let stripe = px(tx + 1, ty + th / 2);
        let expected = crate::text::rgba_to_srgb_u8(accent.color);
        for ch in 0..3 {
            assert!(
                stripe[ch].abs_diff(expected[ch]) <= 4,
                "theme={theme_name}: mid-left stripe {stripe:?} should match token accent {expected:?}"
            );
        }
    }
}

/// The reading measure caps transcript prose only: a long paragraph wraps at
/// `portal.transcript.max_measure_px` while a long code line and its backdrop
/// keep the full pane width; the canonical `0` leaves prose uncapped.
#[tokio::test]
async fn transcript_measure_caps_prose_but_not_code_blocks() {
    use tze_hud_portal::{
        OutputKind, TranscriptUnit,
        render::{Size, render},
        tokens::PortalVisualTokens,
    };
    use tze_hud_scene::types::PortalPartKind;

    let (w, h) = (1200_u32, 520_u32);
    let (mut compositor, surface) = require_gpu!(make_text_compositor(w, h).await);
    let cap = 300.0_f32;
    let mut scene = SceneGraph::new(w as f32, h as f32);
    let tile_bounds = Rect::new(20.0, 20.0, 1160.0, 480.0);
    let tile_id = scrollable_tile(&mut scene, "measure", tile_bounds, None);
    let title = "Measure header title deliberately longer than the three hundred pixel reading cap";
    let mut view = empty_portal_view("measure", title);
    let prose = "Prose keeps a comfortable reading measure even when the pane is dragged very wide across the screen.";
    let code = "let wide = compute(alpha, beta, gamma, delta, epsilon);";
    let indented = "indented_call(first_argument, second_argument, third);";
    let after = "A closing paragraph after the code also wraps at the measure instead of running across the pane.";
    view.visible_transcript.push(TranscriptUnit {
        sequence: 1,
        output_text: format!("{prose}\n\n```\n{code}\n```\n\n    {indented}\n\n{after}\n"),
        output_kind: OutputKind::Assistant,
        expects_reply: false,
        appended_at_wall_us: 0,
    });
    let size = Size {
        width: tile_bounds.width,
        height: tile_bounds.height,
    };
    let rendered = render(&view, &PortalVisualTokens::default(), size, 3_000_000);
    scene
        .set_portal_surface(tile_id, rendered.surface, "measure")
        .unwrap();
    scene
        .set_tile_root_tree(tile_id, rendered.root, rendered.children)
        .unwrap();

    // (rightmost prose glyph edge, prose rows, rightmost code glyph edge,
    // backdrop pixel past the code line, rightmost indented-code edge,
    // rightmost trailing-paragraph edge) for one token map.
    let mut measure = |map: [(&str, &str); 2]| {
        compositor.set_token_map(token_overrides(map));
        prime_text(&mut compositor, &scene);
        compositor.update_portal_tile_animations(&scene);
        compositor.portal_tile_anim_states.clear();
        compositor.render_frame_headless(&mut scene, &surface);
        compositor.publish_portal_document_layouts(&mut scene);
        // Second frame places the code panel from the published shaped rows.
        compositor.render_frame_headless(&mut scene, &surface);
        let layout =
            scene.overlay.portal_document_layouts[&(tile_id, PortalPartKind::Transcript)].clone();
        let span = |needle: &str| {
            let s = layout.content.find(needle).expect("text in layout") as u32;
            (s, s + needle.len() as u32)
        };
        let ((ps, pe), (cs, ce)) = (span(prose), span(code));
        let glyphs = &layout.reading.glyphs;
        let left = glyphs.iter().map(|g| g.x).fold(f32::MAX, f32::min);
        let right = |lo: u32, hi: u32| {
            glyphs
                .iter()
                .filter(|g| g.start >= lo && g.end <= hi)
                .map(|g| g.x + g.w - left)
                .fold(0.0, f32::max)
        };
        let prose_rows = layout
            .rows
            .iter()
            .filter(|(b, _)| (ps as usize..pe as usize).contains(b))
            .count();
        let code_row = layout
            .rows
            .iter()
            .find(|(b, _)| *b == cs as usize)
            .map(|(_, top)| *top)
            .expect("code row");
        let scroll = scene.tile_scroll_offset_local(tile_id).1;
        let y = tile_bounds.y + layout.viewport.y + code_row - scroll + layout.line_height / 2.0;
        // Halfway between the code line's end and the pane's right edge.
        let code_end = right(cs, ce);
        let x_end = tile_bounds.x
            + layout.viewport.x
            + left
            + (code_end + layout.viewport.width - left) / 2.0;
        let pixels = surface.read_pixels(&compositor.device);
        let px = crate::test_pixels::pixel_at(&pixels, w, x_end as u32, y as u32);
        let items = compositor.collect_text_items(&scene, w as f32, h as f32);
        let capped =
            |i: &crate::text::TextItem| i.prose_measure.as_ref().is_some_and(|m| m.width_px > 0.0);
        let chrome: Vec<String> = items
            .iter()
            .filter(|i| capped(i) != i.text.contains(prose))
            .map(|i| i.text.to_string())
            .collect();
        let header_w = items
            .iter()
            .find(|i| i.text.contains("Measure header"))
            .expect("header title item")
            .bounds_width;
        let tm = scene
            .nodes
            .iter()
            .filter(|(id, _)| {
                scene.portal_document_kind(tile_id, **id) == Some(PortalPartKind::Composer)
            })
            .find_map(|(_, n)| match &n.data {
                NodeData::TextMarkdown(tm) => Some(tm),
                _ => None,
            })
            .expect("composer text node");
        let composer_w = items
            .iter()
            .find(|i| *i.text == *tm.content)
            .expect("composer item")
            .bounds_width;
        let ((is, ie), (as_, ae)) = (span(indented), span(after));
        (
            right(ps, pe),
            prose_rows,
            code_end,
            px,
            right(is, ie),
            right(as_, ae),
            chrome,
            header_w,
            composer_w,
        )
    };

    let (
        prose_right,
        prose_rows,
        code_right,
        edge,
        indented_right,
        after_right,
        chrome,
        header_w,
        composer_w,
    ) = measure([
        ("portal.transcript.max_measure_px", "300"),
        ("portal.transcript.code_background", "#0000FF"),
    ]);
    assert!(
        prose_right <= cap + 0.5,
        "prose wraps at the cap: {prose_right}"
    );
    assert!(prose_rows > 1, "the paragraph wraps onto several rows");
    // Only the transcript carries the cap; header and composer chrome keep
    // their full width.
    assert_eq!(chrome, Vec::<String>::new(), "capped chrome text");
    assert!(header_w > cap, "the header keeps its width: {header_w}");
    assert!(
        composer_w > cap,
        "the composer keeps its width: {composer_w}"
    );
    assert!(
        indented_right > cap,
        "indented code runs past the cap: {indented_right}"
    );
    assert!(
        after_right <= cap + 0.5,
        "prose after code wraps at the cap: {after_right}"
    );
    assert!(
        code_right > cap,
        "the code line runs past the cap: {code_right}"
    );
    assert!(
        edge[2] > 200 && edge[0] < 60 && edge[1] < 60,
        "the code backdrop spans past the code line toward the pane edge: {edge:?}"
    );

    let (uncapped, rows, ..) = measure([
        ("portal.transcript.max_measure_px", "0"),
        ("portal.transcript.code_background", "#0000FF"),
    ]);
    assert!(
        uncapped > cap,
        "canonical 0 leaves prose uncapped: {uncapped}"
    );
    assert_eq!(rows, 1, "uncapped prose fits one row");
}
