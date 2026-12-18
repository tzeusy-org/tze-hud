//! Text-collection methods for the compositor.

use std::collections::HashMap;
use std::sync::Arc;

use tze_hud_scene::DegradationLevel;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::*;

use crate::text::TextItem;

use super::icon::parse_notification_icon;
use super::notification_style::{DISMISS_GLYPH, NotificationStyle, dismiss_bounds, severity_glyph};
use super::token_colors::{
    DISCONNECT_BADGE_LABEL, TILE_CLOSE_GLYPH, resolve_disconnect_badge_tokens,
    resolve_tile_close_tokens, tile_close_button_bounds,
};
use super::token_colors::{resolve_composer_overlay_tokens, resolve_transcript_max_measure_px};

/// Default line-height multiplier (`font_size_px × 1.4 = line_height_px`).
///
/// Mirrors [`crate::markdown::MarkdownTokens::default().line_height_multiplier`]
/// (1.4) and is used by all notification/icon-inset `TextItem` builders below so
/// we avoid constructing a default `MarkdownTokens` struct six times per frame.
const DEFAULT_LINE_HEIGHT_MULTIPLIER: f32 = 1.4;

/// Below this whole-tile opacity a tile contributes no visible text, so the
/// text collector skips shaping/rasterizing its glyphs entirely rather than
/// emitting fully-transparent `TextItem`s.  This mirrors the quad/backdrop path
/// (which paints nothing at a zero-alpha tile) so a minimized tile — opacity
/// driven to 0 by `update_tile_opacity(0.0)` — leaves NO floating glyphs on
/// screen. Chosen well below one 8-bit alpha step (1/255 ≈ 0.0039)
/// so any perceptible fraction still blends.
pub(super) const TILE_TEXT_OPACITY_EPSILON: f32 = 1e-4;

/// Font size of the close button's x mark relative to the button: a `×` fills
/// about half its em, so the mark spans roughly 40% of the button.
const TILE_CLOSE_GLYPH_SCALE: f32 = 0.9;

// ─── Text-collection impl block ───────────────────────────────────────────────

impl super::Compositor {
    /// Build a zone-derived [`TextItem`] with the shared boilerplate filled in.
    ///
    /// All notification and icon-inset `TextItem` literals in
    /// [`Self::collect_text_items`] share four constant tail fields
    /// (`color_runs`, `styled_runs`, `line_height_multiplier`,
    /// `viewport`) and always set `clip_*` to mirror `pixel_*` / `bounds_*`.
    /// This builder centralises those seven fields so each call site only
    /// supplies the twelve fields that actually vary.
    ///
    /// Call sites (all in `collect_text_items`):
    /// - Stack / single-line notification (text = body, `alignment = Start`)
    /// - Stack / two-line title line (`font_weight = notif_title_weight`)
    /// - Stack / two-line body line (`font_size_px = body_font_size`)
    /// - MergeByKey fallback icon-inset notification
    /// - LatestWins/Replace icon-inset notification (identical to MergeByKey)
    // Lint suppressed deliberately: this IS the consolidation the lint would
    // suggest — it already absorbs seven shared fields, leaving only the
    // twelve genuinely-varying `TextItem` fields, each a distinct primitive.
    // Bundling them into a struct would just rename the same flat argument list.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn make_zone_text_item(
        text: Arc<str>,
        pixel_x: f32,
        pixel_y: f32,
        bounds_width: f32,
        bounds_height: f32,
        font_size_px: f32,
        font_family: FontFamily,
        font_weight: u16,
        color: [u8; 4],
        alignment: TextAlign,
        overflow: TextOverflow,
        outline_color: Option<[u8; 4]>,
        outline_width: Option<f32>,
        opacity: f32,
    ) -> TextItem {
        TextItem {
            text,
            pixel_x,
            pixel_y,
            bounds_width,
            bounds_height,
            clip_pixel_x: pixel_x,
            clip_pixel_y: pixel_y,
            clip_bounds_width: bounds_width,
            clip_bounds_height: bounds_height,
            font_size_px,
            font_family,
            font_weight,
            color,
            alignment,
            overflow,
            outline_color,
            outline_width,
            opacity,
            color_runs: Box::default(),
            styled_runs: Box::default(),
            line_height_multiplier: DEFAULT_LINE_HEIGHT_MULTIPLIER,
            viewport: crate::overflow::TruncationViewport::HeadAnchored,
        }
    }

    /// Build a `TextItem` for `ZoneContent::StreamText`, honouring the zone's
    /// tail-anchor opt-in.
    ///
    /// Delegates geometry, color, and typography to
    /// [`TextItem::from_zone_policy`] (so all visual properties still come from
    /// `RenderingPolicy` — no hardcoded styling), then selects the truncation
    /// viewport:
    ///
    /// - `policy.stream_tail_anchored == Some(true)` →
    ///   [`TruncationViewport::TailAnchored`]: a streaming surface shows the
    ///   **newest** content (the tail), mirroring the transcript portal's
    ///   follow-tail behaviour.
    /// - otherwise → [`TruncationViewport::HeadAnchored`] (the default;
    ///   preserves the pre-existing behaviour for all zones that have not opted
    ///   in).
    ///
    /// The viewport only changes which side is truncated when overflow resolves
    /// to [`TextOverflow::Ellipsis`]; for `Clip` it is inert.  This is the single
    /// place the zone-vs-portal tail-anchor decision is made for StreamText, so
    /// the per-frame item and any primed cache entry agree on `viewport` (the
    /// truncation key includes it).
    ///
    /// [`TruncationViewport`]: crate::overflow::TruncationViewport
    /// [`TextOverflow`]: tze_hud_scene::types::TextOverflow
    #[allow(clippy::too_many_arguments)]
    pub(super) fn zone_stream_text_item(
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        policy: &RenderingPolicy,
        opacity: f32,
        scale: f32,
    ) -> TextItem {
        let mut item = TextItem::from_zone_policy(text, x, y, w, h, policy, opacity, scale);
        if policy.stream_tail_anchored == Some(true) {
            item.viewport = crate::overflow::TruncationViewport::TailAnchored;
        }
        item
    }

    /// Collect the `Ellipsis`-overflow `ZoneContent::StreamText` `TextItem`s in
    /// the scene, plus every status-bar row (always ellipsized), for off-frame
    /// truncation-cache priming.
    ///
    /// Zone StreamText items are not produced by the tile-node walk in
    /// [`Compositor::prime_truncation_cache`], so without this pass an
    /// overflowing streaming zone would hit the render path cold and fall back to
    /// raw clipping (never tail- or head-anchored truncation).  This method
    /// rebuilds the same StreamText items `collect_text_items` emits — identical
    /// geometry, policy, and `viewport` (via [`Self::zone_stream_text_item`]) —
    /// so the per-frame key matches the primed cache entry.
    ///
    /// Only `Ellipsis` items are emitted: `effective_truncation_key` returns
    /// `None` for any other overflow, so priming them would be wasted work.
    /// Opacity is irrelevant to the truncation key (which keys on text, geometry,
    /// font, and viewport only), so this pass uses `1.0`.
    ///
    /// # Word-by-word reveal interaction
    ///
    /// This pass primes the **full** StreamText content.  While a
    /// `LatestWins`/`Replace` zone is mid word-by-word reveal, the render path
    /// keys on the partially-revealed *prefix* (`visible_text`), so the primed
    /// full-text entry will not match until the reveal completes — those frames
    /// fall back to raw clipping (the doctrinal arrival≠presentation graceful
    /// path).  Once the reveal finishes (`visible_text == text`) the keys agree
    /// and the steady-state streaming surface renders correctly anchored.  Reveal
    /// prefixes are short and typically fit without overflow, so this is rarely
    /// observable in practice.
    pub(super) fn collect_zone_stream_text_ellipsis_items(
        &self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
    ) -> Vec<TextItem> {
        let mut items: Vec<TextItem> = Vec::new();

        for stack in self.zone_stacks(scene) {
            let _tokens = self.tokens_for_stack(&stack);
            let (zone_name, publishes) = (stack.name, &*stack.publishes);
            if publishes.is_empty() {
                continue;
            }
            let zone_def = match scene.zone_registry.zones.get(zone_name) {
                Some(z) => z,
                None => continue,
            };
            let zone_tokens = self.zone_tokens(zone_name);
            let scale = tze_hud_config::tokens::px_scale(zone_tokens);
            let policy = self.stack_policy(&zone_def.rendering_policy, &stack);
            let policy = policy.as_ref();
            let (zx, zy, zw, zh) =
                self.stack_geometry(&stack, &scene.effective_zone_geometry(zone_def), sw, sh);

            // Status-bar rows are always ellipsized, whatever the policy says,
            // so prime exactly the rows the frame path draws.
            if !matches!(zone_def.contention_policy, ContentionPolicy::Stack { .. }) {
                if let Some(card) = self.status_bar_card(
                    zone_name,
                    publishes,
                    zone_def.contention_policy,
                    policy,
                    Rect::new(zx, zy, zw, zh),
                ) {
                    items.extend(card.text_items(1.0));
                    continue;
                }
            }

            // Truncation (and thus anchoring) only applies to Ellipsis overflow.
            if policy.overflow != Some(TextOverflow::Ellipsis) {
                continue;
            }

            match zone_def.contention_policy {
                ContentionPolicy::Stack { .. } => {
                    let layout = self.zone_slot_layout(scene, zone_name, publishes, policy, zh, zw);
                    for (pub_idx, card) in layout.iter_visible(Rect::new(zx, zy, zw, zh)) {
                        if let ZoneContent::StreamText(text) = &publishes[pub_idx].content {
                            items.push(Self::zone_stream_text_item(
                                text,
                                card.x,
                                card.y,
                                card.width,
                                card.height,
                                policy,
                                1.0,
                                scale,
                            ));
                        }
                    }
                }
                ContentionPolicy::MergeByKey { .. }
                | ContentionPolicy::LatestWins
                | ContentionPolicy::Replace => {
                    // Only the most-recent StreamText publish renders (and is primed).
                    for record in publishes.iter().rev() {
                        if let ZoneContent::StreamText(text) = &record.content {
                            if let Some(pill) = self.subtitle_layout(
                                zone_name,
                                text,
                                policy,
                                Rect::new(zx, zy, zw, zh),
                            ) {
                                items.push(pill.text_item(text, 1.0, zone_tokens));
                            } else if zone_name != "subtitle" {
                                items.push(Self::zone_stream_text_item(
                                    text, zx, zy, zw, zh, policy, 1.0, scale,
                                ));
                            }
                            break;
                        }
                    }
                }
            }
        }

        items
    }

    /// Prime the ellipsized notification bands and labels using the same
    /// collector as drawing.
    pub(super) fn collect_notification_ellipsis_items(
        &self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
    ) -> Vec<TextItem> {
        let mut items = Vec::new();
        self.collect_zone_text_items(scene, sw, sh, true, None, &mut items, None);
        items.retain(|item| item.overflow == TextOverflow::Ellipsis);
        items
    }

    /// Shared zone draw collection; the notification-only projection is used
    /// off-frame to prime the existing truncation cache without walking tiles.
    #[allow(clippy::too_many_arguments)]
    fn collect_zone_text_items(
        &self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
        notifications_only: bool,
        only_layer: Option<LayerAttachment>,
        items: &mut Vec<TextItem>,
        mut reveal: Option<&mut Vec<super::notification_reveal::RevealCandidate>>,
    ) {
        use tze_hud_scene::graph::overlay::NotificationRevealField;
        let now = std::time::Instant::now();
        // ── Zone StreamText, Notification, and StatusBar content ─────────────
        for stack in self.zone_stacks(scene) {
            let _tokens = self.tokens_for_stack(&stack);
            let (zone_name, publishes) = (stack.name, &*stack.publishes);
            if publishes.is_empty() {
                continue;
            }
            let zone_def = match scene.zone_registry.zones.get(zone_name) {
                Some(z) => z,
                None => continue,
            };
            if only_layer.is_some_and(|layer| zone_def.layer_attachment != layer) {
                continue;
            }
            if notifications_only
                && !matches!(zone_def.contention_policy, ContentionPolicy::Stack { .. })
            {
                continue;
            }
            let zone_tokens = self.zone_tokens(zone_name);
            let scale = tze_hud_config::tokens::px_scale(zone_tokens);

            // Resolve zone geometry to pixel bounds.
            let (zx, zy, zw, zh) =
                self.stack_geometry(&stack, &scene.effective_zone_geometry(zone_def), sw, sh);

            let policy = self.stack_policy(&zone_def.rendering_policy, &stack);
            let policy = policy.as_ref();

            // Current animation opacity for this zone.
            let anim_opacity = if self.degradation_policy.level >= DegradationLevel::Simplified {
                1.0
            } else {
                self.zone_animation_states
                    .get(zone_name)
                    .map(|s| s.current_opacity_at(now))
                    .unwrap_or(1.0)
            };
            if tracing::enabled!(target: "tze_hud_delay_diagnostic", tracing::Level::DEBUG) {
                let transition = self.zone_animation_states.get(zone_name);
                let record = (publishes.len() == 1).then(|| &publishes[0]);
                tracing::debug!(
                    target: "tze_hud_delay_diagnostic",
                    event = "zone_text_sample",
                    is_subtitle = zone_name == "subtitle",
                    frame = self.frame_number,
                    scene_version = scene.version,
                    active_publications = publishes.len(),
                    published_at_wall_us = record.map(|r| r.published_at_wall_us),
                    expires_at_wall_us = record.and_then(|r| r.expires_at_wall_us),
                    observed_at_wall_us = scene.now_wall_us(),
                    zones_shown = scene.zones_shown(),
                    normal_animation = self.degradation_policy.level < DegradationLevel::Simplified,
                    // hud-ljhku.13: whether this zone fades in at all, and
                    // whether the Windows animation setting zeroed it, so a
                    // witness can tell a snap from a missed fade.
                    fade_in_ms = policy.transition_in_ms.unwrap_or(0),
                    os_reduce_motion = tze_hud_config::tokens::os_reduce_motion(zone_tokens),
                    opacity = anim_opacity,
                    transition_active = transition.is_some(),
                    transition_elapsed_us = transition
                        .map(|s| now.saturating_duration_since(s.transition_start).as_micros() as u64),
                    transition_duration_ms = transition.map(|s| s.duration_ms),
                );
            }

            // Emit TextItems based on contention policy.
            //
            // Stack: each publication occupies a vertically-stacked slot.
            //   Generic Stack zones: unanswered questions first, newest-first
            //   within the question and non-question groups.
            //   For alert-banner zones: severity-descending (critical first),
            //   then recency-descending (newer first) within the same severity.
            //   Per-slot heights are computed via Self::per_slot_heights() and may
            //   vary by item (two-line notifications occupy a taller slot).
            //   Dynamic height: alert-banner zone height = sum(slot_heights).
            //
            // MergeByKey: collect ALL StatusBar publications, merge their entries
            //   (last write wins per key), render the merged set as one text item.
            //
            // LatestWins / Replace: render only the most-recent publication.
            match zone_def.contention_policy {
                ContentionPolicy::Stack { .. } => {
                    // Slot geometry is computed once by zone_slot_layout and shared
                    // with render_zone_content / collect_all_rounded_rect_cmds.
                    let layout =
                        self.zone_slot_layout_for_stack(scene, &stack, policy, (zy, zw, zh), sh);
                    // Cards and alert banners take every size and colour from
                    // their `NotificationStyle`.
                    let style = NotificationStyle::for_zone(zone_name, zone_tokens, policy);

                    for (pub_idx, card) in layout.iter_visible(Rect::new(zx, zy, zw, zh)) {
                        let record = &publishes[pub_idx];
                        if notifications_only
                            && !matches!(&record.content, ZoneContent::Notification(_))
                        {
                            continue;
                        }

                        // Per-publication fade-out opacity (1.0 when no fade active).
                        let pub_opacity = self.pub_opacity_at(zone_name, record, now);
                        // Combined opacity: zone animation × per-publication fade.
                        let effective_opacity = anim_opacity * pub_opacity;

                        match &record.content {
                            ZoneContent::StreamText(text) => {
                                items.push(Self::zone_stream_text_item(
                                    text,
                                    card.x,
                                    card.y,
                                    card.width,
                                    card.height,
                                    policy,
                                    effective_opacity,
                                    scale,
                                ));
                            }
                            ZoneContent::Notification(payload) => {
                                // Bands come from the shared
                                // `notification_text_layout`, which admission-time
                                // fit measurement also uses.
                                let agent_icon = parse_notification_icon(&payload.icon)
                                    .is_some_and(|id| self.image_texture_cache.contains_key(&id));
                                let text_layout =
                                    super::notification_text::notification_text_layout(
                                        zone_name,
                                        zone_tokens,
                                        policy,
                                        payload,
                                        record.caption.as_deref(),
                                        card.width,
                                        agent_icon,
                                    );
                                let font_family = text_layout.font_family;
                                // Outline: only when the policy sets one.
                                let (oc, ow) = match (policy.outline_color, policy.outline_width) {
                                    (Some(oc), Some(ow)) if ow > 0.0 => {
                                        let oc_srgb = crate::text::apply_opacity_to_color(
                                            crate::text::rgba_to_srgb_u8(oc),
                                            effective_opacity,
                                        );
                                        (Some(oc_srgb), Some(ow))
                                    }
                                    _ => (None, None),
                                };

                                // Each band takes its urgency tone: a lone body
                                // line is the message (title role colour), under
                                // a title it is the variant.
                                let tone = style.tone(payload.urgency);
                                let tone_color = |c: Rgba| {
                                    crate::text::apply_opacity_to_color(
                                        crate::text::rgba_to_srgb_u8(c),
                                        effective_opacity,
                                    )
                                };
                                let goto = {
                                    let mut cache = self.notification_layouts.borrow_mut();
                                    let fonts = cache.fallback_fonts(zone_tokens);
                                    super::notification_style::go_to_control(
                                        scene,
                                        record,
                                        &style,
                                        card,
                                        font_family,
                                        fonts,
                                    )
                                };
                                for band in &text_layout.bands {
                                    // A caption is secondary, like a body under a title.
                                    let band_color = if band.field == "caption"
                                        || (band.field == "body" && !payload.title.is_empty())
                                    {
                                        tone_color(tone.body)
                                    } else {
                                        tone_color(tone.title)
                                    };
                                    let width = match (band.field, goto) {
                                        ("caption", Some((bounds, _))) => text_layout.width.min(
                                            (bounds.x - card.x - text_layout.x - style.dismiss_gap)
                                                .max(1.0),
                                        ),
                                        _ => text_layout.width,
                                    };
                                    let mut item = Self::make_zone_text_item(
                                        Arc::from(band.text),
                                        card.x + text_layout.x,
                                        card.y + band.y,
                                        width,
                                        band.height,
                                        band.font_size_px,
                                        font_family,
                                        band.font_weight,
                                        band_color,
                                        tze_hud_scene::types::TextAlign::Start,
                                        tze_hud_scene::types::TextOverflow::Ellipsis,
                                        oc,
                                        ow,
                                        effective_opacity,
                                    );
                                    if let Some(m) = band.line_multiplier {
                                        item.line_height_multiplier = m;
                                    }
                                    if let Some(reveal) = reveal.as_deref_mut()
                                        && let Some(field) = match band.field {
                                            "title" => Some(NotificationRevealField::Title),
                                            "body" => Some(NotificationRevealField::Body),
                                            _ => None,
                                        }
                                        && self.notification_text_was_ellipsized(&item)
                                    {
                                        reveal.push(
                                            super::notification_reveal::RevealCandidate::new(
                                                record,
                                                card,
                                                &stack.token_key(),
                                                field,
                                                &item,
                                                Rect::new(
                                                    item.pixel_x,
                                                    item.pixel_y,
                                                    width,
                                                    band.height,
                                                ),
                                                style.body,
                                                style.focus_color_on(tone.fill, tone),
                                            ),
                                        );
                                    }
                                    items.push(item);
                                }

                                if let Some((bounds, cue)) = goto {
                                    use tze_hud_scene::graph::overlay::GoToCue;
                                    let is_err = matches!(
                                        cue,
                                        Some(
                                            GoToCue::NotFound
                                                | GoToCue::Ambiguous(_)
                                                | GoToCue::Blocked
                                        )
                                    );
                                    let pad = style.action_gap;
                                    let color = if is_err {
                                        tone_color(style.error_text_on(tone.fill, tone.title))
                                    } else {
                                        tone_color(tone.body)
                                    };
                                    let mut item = Self::make_zone_text_item(
                                        Arc::from(super::notification_style::go_to_label(cue)),
                                        bounds.x + pad,
                                        card.y + style.padding_v,
                                        (bounds.width - 2.0 * pad).max(1.0),
                                        style.body.line_height,
                                        style.body.size,
                                        font_family,
                                        style.body.weight,
                                        color,
                                        tze_hud_scene::types::TextAlign::End,
                                        tze_hud_scene::types::TextOverflow::Ellipsis,
                                        oc,
                                        ow,
                                        effective_opacity,
                                    );
                                    item.line_height_multiplier = style.body.multiplier();
                                    items.push(item);
                                }
                                if self.text_rasterizer.is_none() {
                                    continue;
                                }
                                // Alert banner severity mark: its glyph, in the
                                // ring `collect_all_rounded_rect_cmds` draws.
                                if let Some(mark) = style.mark(payload.urgency, agent_icon) {
                                    let icon = style.icon_bounds(
                                        card.x,
                                        card.y,
                                        !payload.title.is_empty(),
                                        record.caption.as_deref(),
                                    );
                                    let glyph = style.title;
                                    let mut item = Self::make_zone_text_item(
                                        Arc::from(severity_glyph(payload.urgency)),
                                        icon.x,
                                        icon.y + (icon.height - glyph.line_height) * 0.5,
                                        icon.width.max(1.0),
                                        glyph.line_height.max(1.0),
                                        glyph.size,
                                        font_family,
                                        glyph.weight,
                                        tone_color(mark),
                                        tze_hud_scene::types::TextAlign::Center,
                                        tze_hud_scene::types::TextOverflow::Clip,
                                        None,
                                        None,
                                        effective_opacity,
                                    );
                                    item.line_height_multiplier = glyph.multiplier();
                                    items.push(item);
                                }

                                let action_layout = self.notification_action_layout(
                                    scene,
                                    zone_name,
                                    record,
                                    policy,
                                    card.width,
                                    layout.reply_height(record.publication_id),
                                );
                                let (label_size, label_weight) =
                                    (style.action_label.size, style.action_label.weight);
                                let action_bounds =
                                    action_layout.bounds(card.x, card.y, card.width, card.height);
                                let has_preedit = scene
                                    .overlay
                                    .notification_reply_preedit
                                    .as_ref()
                                    .is_some_and(|(t, _)| !t.is_empty());
                                if let Some((field, draft)) = action_layout
                                    .reply_bounds(card, &action_bounds)
                                    .zip(scene.overlay.notification_reply.as_ref())
                                {
                                    let mut cache = self.notification_layouts.borrow_mut();
                                    let (r_style, geometry) =
                                        super::notification_reply::resolve_reply_geometry(
                                            &mut cache,
                                            scene,
                                            zone_name,
                                            zone_tokens,
                                            policy,
                                            field,
                                            draft,
                                        );
                                    items.extend(geometry.text_items(
                                        draft,
                                        has_preedit,
                                        &r_style,
                                        effective_opacity,
                                    ));
                                }
                                for (index, (action, b)) in payload
                                    .actions
                                    .iter()
                                    .zip(action_bounds.iter().copied())
                                    .enumerate()
                                {
                                    // The label splits at the sweep edge: the swept
                                    // part takes the held label (readable on the
                                    // sweep), the rest keeps its resting colour
                                    // (readable on the card). An inverting tone's
                                    // held label matches its card fill.
                                    let sweep_edge = self
                                        .notification_hold_fill(
                                            scene,
                                            &super::hit_regions::notification_action_interaction_id(
                                                zone_name, record, index,
                                            ),
                                        )
                                        .map(|fill| b.x + b.width * fill);
                                    let label_color =
                                        tone_color(style.action_label_color(payload, index, false));
                                    let held_color =
                                        tone_color(style.action_label_color(payload, index, true));
                                    let mut push_label = |item: crate::text::TextItem| {
                                        let Some(edge) = sweep_edge else {
                                            items.push(item);
                                            return;
                                        };
                                        let (left, right) = (
                                            item.clip_pixel_x,
                                            item.clip_pixel_x + item.clip_bounds_width,
                                        );
                                        let edge = edge.clamp(left, right);
                                        if edge > left {
                                            let mut swept = item.clone();
                                            swept.color = held_color;
                                            swept.clip_bounds_width = edge - left;
                                            items.push(swept);
                                        }
                                        if edge < right {
                                            let mut rest = item;
                                            rest.clip_pixel_x = edge;
                                            rest.clip_bounds_width = right - edge;
                                            items.push(rest);
                                        }
                                    };
                                    let available =
                                        (b.width - action_layout.padding * 2.0).max(1.0);
                                    let hint_width = action_layout.hint_width.min(available);
                                    let mark = action_layout
                                        .link_marks
                                        .get(index)
                                        .and_then(Option::as_ref);
                                    let mark_width = mark.map_or(0.0, |(_, width)| {
                                        (*width).min((available - hint_width).max(0.0))
                                    });
                                    let label_y = b.y + action_layout.label_y;
                                    let label_h = action_layout.label_height.max(1.0);
                                    // Local link and copy feedback replaces the
                                    // label without moving the button.
                                    let feedback = match &scene.overlay.link_feedback {
                                        Some((
                                            tze_hud_scene::LinkFeedbackTarget::CardAction {
                                                publication_id,
                                                index: pressed,
                                            },
                                            state,
                                        )) if *publication_id == record.publication_id
                                            && *pressed == index =>
                                        {
                                            Some(*state)
                                        }
                                        _ => None,
                                    };
                                    let copy_feedback =
                                        scene.overlay.notification_copy_feedback.filter(|result| {
                                            action.copy.is_some()
                                                && result.publication_id == record.publication_id
                                                && result.index == index
                                        });
                                    let failed = feedback
                                        == Some(tze_hud_scene::LinkFeedbackState::Failed)
                                        || copy_feedback.is_some_and(|result| !result.succeeded);
                                    let error_color = failed.then(|| {
                                        tone_color(style.action_error_color(payload, index))
                                    });
                                    let label = |text: Arc<str>, x: f32, width: f32, align| {
                                        let mut item = Self::make_zone_text_item(
                                            text,
                                            x,
                                            label_y,
                                            width,
                                            label_h,
                                            label_size,
                                            font_family,
                                            label_weight,
                                            label_color,
                                            align,
                                            tze_hud_scene::types::TextOverflow::Clip,
                                            None,
                                            None,
                                            effective_opacity,
                                        );
                                        if let Some(m) = action_layout.label_line_multiplier {
                                            item.line_height_multiplier = m;
                                        }
                                        item
                                    };
                                    if scene.overlay.notification_answer
                                        == Some(record.publication_id)
                                    {
                                        let hint = style.chord_hint;
                                        let mut digit = Self::make_zone_text_item(
                                            Arc::from((index + 1).to_string()),
                                            b.x + action_layout.padding,
                                            b.y + (b.height - hint.line_height) * 0.5,
                                            hint_width,
                                            hint.line_height.max(1.0),
                                            hint.size,
                                            FontFamily::SystemMonospace,
                                            hint.weight,
                                            label_color,
                                            tze_hud_scene::types::TextAlign::Start,
                                            tze_hud_scene::types::TextOverflow::Clip,
                                            None,
                                            None,
                                            effective_opacity,
                                        );
                                        digit.line_height_multiplier = hint.multiplier();
                                        push_label(digit);
                                    }
                                    let mut text = label(
                                        Arc::from(match (feedback, copy_feedback) {
                                            (_, Some(result)) if result.succeeded => "Copied",
                                            (_, Some(_)) => "Copy failed",
                                            (Some(state), None) => state.label(),
                                            (None, None) => action.label.as_str(),
                                        }),
                                        b.x + action_layout.padding + hint_width,
                                        action_layout.label_width(&b, index),
                                        tze_hud_scene::types::TextAlign::Center,
                                    );
                                    text.overflow = TextOverflow::Ellipsis;
                                    if let Some(reveal) = reveal.as_deref_mut()
                                        && feedback.is_none()
                                        && copy_feedback.is_none()
                                        && self.notification_text_was_ellipsized(&text)
                                    {
                                        reveal.push(
                                            super::notification_reveal::RevealCandidate::new(
                                                record,
                                                card,
                                                &stack.token_key(),
                                                NotificationRevealField::Action(index),
                                                &text,
                                                b,
                                                style.body,
                                                style.focus_color_on(tone.fill, tone),
                                            ),
                                        );
                                    }
                                    if let Some(color) = error_color {
                                        text.color = color;
                                    }
                                    // Only callback actions can be destructive (held),
                                    // only url actions show link feedback; the split
                                    // composes either way.
                                    push_label(text);
                                    if feedback.is_none()
                                        && copy_feedback.is_none()
                                        && let Some((mark, _)) = mark
                                    {
                                        push_label(label(
                                            Arc::from(mark.as_str()),
                                            b.x + b.width - action_layout.padding - mark_width,
                                            mark_width,
                                            tze_hud_scene::types::TextAlign::Start,
                                        ));
                                    }
                                }

                                let dismiss = dismiss_bounds(
                                    zone_name,
                                    zone_tokens,
                                    policy,
                                    card,
                                    record.caption.as_deref(),
                                );
                                let glyph = style.dismiss_glyph;
                                static DISMISS_LABEL: std::sync::OnceLock<Arc<str>> =
                                    std::sync::OnceLock::new();
                                let mut item = Self::make_zone_text_item(
                                    Arc::clone(
                                        DISMISS_LABEL.get_or_init(|| Arc::from(DISMISS_GLYPH)),
                                    ),
                                    dismiss.x,
                                    dismiss.y + (dismiss.height - glyph.line_height) * 0.5,
                                    dismiss.width.max(1.0),
                                    glyph.line_height.max(1.0),
                                    glyph.size,
                                    font_family,
                                    glyph.weight,
                                    tone_color(tone.body),
                                    tze_hud_scene::types::TextAlign::Center,
                                    tze_hud_scene::types::TextOverflow::Clip,
                                    None,
                                    None,
                                    effective_opacity,
                                );
                                item.line_height_multiplier = glyph.multiplier();
                                items.push(item);
                            }
                            _ => {}
                        }
                    }
                }
                ContentionPolicy::MergeByKey { .. } => {
                    if let Some(card) = self.status_bar_card(
                        zone_name,
                        publishes,
                        zone_def.contention_policy,
                        policy,
                        Rect::new(zx, zy, zw, zh),
                    ) {
                        items.extend(card.text_items(anim_opacity));
                    } else {
                        // Fallback: render whatever the latest publication contains.
                        for record in publishes.iter().rev() {
                            match &record.content {
                                ZoneContent::StreamText(text) => {
                                    items.push(Self::zone_stream_text_item(
                                        text,
                                        zx,
                                        zy,
                                        zw,
                                        zh,
                                        policy,
                                        anim_opacity,
                                        scale,
                                    ));
                                    break;
                                }
                                ZoneContent::Notification(payload) => {
                                    // MergeByKey fallback: icon-aware inset, same logic
                                    // as the LatestWins/Replace path.
                                    items.push(self.single_notification_text_item(
                                        payload,
                                        zx,
                                        zy,
                                        zw,
                                        zh,
                                        policy,
                                        zone_tokens,
                                        anim_opacity,
                                        scale,
                                    ));
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                ContentionPolicy::LatestWins | ContentionPolicy::Replace => {
                    // Use the most-recent publish only.
                    for record in publishes.iter().rev() {
                        match &record.content {
                            ZoneContent::StreamText(text) => {
                                // Apply streaming word-by-word reveal if active.
                                // The reveal state truncates the visible text to a
                                // byte offset (breakpoint boundary).  When no reveal
                                // state exists, the full text is rendered immediately.
                                let snap_reveal = self.degradation_policy.level
                                    >= DegradationLevel::Simplified
                                    || tze_hud_config::tokens::os_reduce_motion(zone_tokens);
                                let visible_text: &str = if let Some(state) = (!snap_reveal)
                                    .then(|| self.stream_reveal_states.get(zone_name))
                                    .flatten()
                                {
                                    let offset = state.visible_byte_offset();
                                    if offset == usize::MAX {
                                        text.as_str()
                                    } else {
                                        // Clamp to string length, then walk backward to
                                        // a valid UTF-8 character boundary.  Breakpoints
                                        // come from external input and may not be on a
                                        // char boundary; slicing at a non-boundary panics.
                                        let mut safe_offset = offset.min(text.len());
                                        while safe_offset > 0 && !text.is_char_boundary(safe_offset)
                                        {
                                            safe_offset -= 1;
                                        }
                                        &text[..safe_offset]
                                    }
                                } else {
                                    text.as_str()
                                };
                                if let Some(pill) = self.subtitle_layout(
                                    zone_name,
                                    text,
                                    policy,
                                    Rect::new(zx, zy, zw, zh),
                                ) {
                                    items.push(pill.text_item(
                                        visible_text,
                                        anim_opacity,
                                        zone_tokens,
                                    ));
                                } else if zone_name != "subtitle" {
                                    items.push(Self::zone_stream_text_item(
                                        visible_text,
                                        zx,
                                        zy,
                                        zw,
                                        zh,
                                        policy,
                                        anim_opacity,
                                        scale,
                                    ));
                                }
                                // Only render the most-recent StreamText publish.
                                break;
                            }
                            ZoneContent::Notification(payload) => {
                                // Render the notification text.
                                // When a valid icon texture is cached, inset the text
                                // to the right of the icon (icon_size + gap px).
                                items.push(self.single_notification_text_item(
                                    payload,
                                    zx,
                                    zy,
                                    zw,
                                    zh,
                                    policy,
                                    zone_tokens,
                                    anim_opacity,
                                    scale,
                                ));
                                // Only render the most-recent publish.
                                break;
                            }
                            ZoneContent::StatusBar(_) => {
                                if let Some(card) = self.status_bar_card(
                                    zone_name,
                                    publishes,
                                    zone_def.contention_policy,
                                    policy,
                                    Rect::new(zx, zy, zw, zh),
                                ) {
                                    items.extend(card.text_items(anim_opacity));
                                }
                                // Only render the most-recent StatusBar publish.
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// HTTPS links and fenced blocks of `node_id`'s parsed markdown, kept only
    /// when they index the laid-out `text` (hud-ljhku.2).
    fn document_links(
        &self,
        node_id: SceneId,
        text: &str,
    ) -> (Vec<tze_hud_scene::PortalLink>, Vec<(usize, usize)>) {
        let cache = self.markdown_cache();
        let Some(parsed) = self
            .node_key_cache
            .get(&node_id)
            .and_then(|key| cache.get_by_key(key))
            .filter(|p| *p.plain_text == *text)
        else {
            return Default::default();
        };
        let links = parsed
            .links
            .iter()
            .map(|l| tze_hud_scene::PortalLink {
                start: l.start_byte,
                end: l.end_byte,
                href: l.href.clone(),
            })
            .collect();
        (links, parsed.code_blocks.clone())
    }

    /// Publish actual shaped native pane extents without a new wake channel.
    /// Main consumes these on the existing FrameReady/about_to_wait path.
    pub fn publish_portal_document_layouts(&mut self, scene: &mut SceneGraph) {
        let mut jobs = Vec::new();
        for tile in self.policy_visible_tiles(scene) {
            let mut pending: Vec<_> = tile.root_node.into_iter().collect();
            while let Some(node) = pending.pop() {
                if let Some(value) = scene.nodes.get(&node) {
                    pending.extend(value.children.iter().copied());
                }
                if let Some(pane) = scene.portal_document_kind(tile.id, node) {
                    jobs.push((tile.id, node, pane));
                }
            }
        }
        let mut live = std::collections::HashSet::new();
        for (tile_id, node_id, pane) in jobs {
            let tile = &scene.tiles[&tile_id];
            let (x, y) = self.display_tile_scroll_offset(scene, tile_id);
            let mut items = Vec::new();
            self.collect_text_items_from_node(
                node_id,
                tile,
                scene,
                x,
                y,
                super::tile_at_tail_for_ellipsis(tile_id, scene),
                resolve_transcript_max_measure_px(&self.token_map),
                portal_part_index(scene, tile_id),
                None,
                &mut items,
            );
            let Some(item) = items.first() else {
                continue;
            };
            let (links, code_blocks) = self.document_links(node_id, &item.text);
            let Some(rasterizer) = self.text_rasterizer.as_mut() else {
                continue;
            };
            let metrics = rasterizer.measure_scroll_document(item);
            let key = (tile_id, pane);
            live.insert(key);
            // Glyph geometry only changes with the shaped document, so it is
            // reused on a signature match. Link targets are not part of the
            // shape signature (same text, new href), so they are always fresh.
            let (glyphs, row_glyphs) = scene
                .overlay
                .portal_document_layouts
                .get(&key)
                .filter(|old| old.signature == metrics.signature)
                .map(|old| (old.reading.glyphs.clone(), old.reading.row_glyphs.clone()))
                .unwrap_or_else(|| {
                    let (glyphs, row_glyphs) = rasterizer.shaped_glyphs(item);
                    (glyphs.into(), row_glyphs.into())
                });
            let reading = tze_hud_scene::PortalReadingLayout {
                links: links.into(),
                code_blocks: code_blocks.into(),
                glyphs,
                row_glyphs,
            };
            scene.overlay.portal_document_layouts.insert(
                key,
                tze_hud_scene::PortalDocumentLayout {
                    node_id,
                    signature: metrics.signature,
                    source: match &scene.nodes[&node_id].data {
                        NodeData::TextMarkdown(text) => text.clone(),
                        _ => unreachable!("classified document"),
                    },
                    tile_size: (tile.bounds.width, tile.bounds.height),
                    font_scale: scene.tile_font_scale(tile_id),
                    rows: metrics.rows,
                    content: item.text.clone(),
                    height: metrics.height,
                    viewport: Rect::new(
                        item.clip_pixel_x - tile.bounds.x,
                        item.clip_pixel_y - tile.bounds.y,
                        item.clip_bounds_width,
                        item.clip_bounds_height,
                    ),
                    line_height: item.font_size_px * item.line_height_multiplier,
                    reading,
                },
            );
        }
        scene
            .overlay
            .portal_document_layouts
            .retain(|key, _| live.contains(key));
    }

    /// Collect `TextItem`s for all TextMarkdownNode tiles and zone StreamText
    /// and ShortTextWithIcon/Notification content in the scene.
    ///
    /// All zone `TextItem`s are constructed from `RenderingPolicy` fields —
    /// no hardcoded colors or font choices.  Animation opacity is applied to
    /// the color channels so text fades with the backdrop.
    ///
    /// Returns a flat `Vec<TextItem>` ready for `TextRasterizer::prepare_text_items`.
    #[cfg(any(test, feature = "dev-mode"))]
    pub(super) fn collect_text_items(&self, scene: &SceneGraph, sw: f32, sh: f32) -> Vec<TextItem> {
        let layered = self.collect_layered_text_items_with_reveal(scene, sw, sh, None);
        let mut items = layered.background;
        for tile_items in layered.tiles {
            items.extend(tile_items);
        }
        items.extend(layered.content);
        items.extend(layered.chrome);
        items
    }

    pub(super) fn collect_layered_text_items_with_reveal(
        &self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
        mut reveal: Option<&mut Vec<super::notification_reveal::RevealCandidate>>,
    ) -> super::LayeredTextItems {
        let mut background = Vec::new();
        self.collect_zone_text_items(
            scene,
            sw,
            sh,
            false,
            Some(LayerAttachment::Background),
            &mut background,
            reveal.as_deref_mut(),
        );

        // Transcript optimal-measure cap: resolve once per frame; a
        // positive value narrows portal-surface transcript wrapping, `0` leaves
        // it unbounded. Gated to portal (scrollable) tiles per-tile below, the
        // same surface signal that selects the portal markdown token scope.
        let transcript_max_measure_px = resolve_transcript_max_measure_px(&self.token_map);
        let composer_tokens = resolve_composer_overlay_tokens(&self.token_map);
        let badge = resolve_disconnect_badge_tokens(&self.token_map);
        let close_target_id = self.tile_close_target(scene).map(|t| t.id);
        let close_tokens = close_target_id.map(|_| resolve_tile_close_tokens(&self.token_map));
        let composers: Vec<_> = self.drawn_composers().collect();
        let mut claimed_composers = vec![false; composers.len()];

        // ── TextMarkdownNode tiles (per tile, in drag-boosted z-order) ───────
        let sorted_tiles =
            Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene);
        let mut per_tile: Vec<Vec<TextItem>> = Vec::with_capacity(sorted_tiles.len());
        for tile in &sorted_tiles {
            let mut items: Vec<TextItem> = Vec::new();
            if let Some(root_id) = tile.root_node {
                // Whole-tile opacity, split into its two components:
                //
                //   • `base_opacity` — the DURABLE scene-level `tile.opacity`
                //     (× drag boost). The exemplar minimize path drives this to 0
                //     via `update_tile_opacity(0.0)`; it is a persistent state, not
                //     a per-frame animation.
                //   • the portal-transition animation opacity — a TRANSIENT
                //     per-frame fade that a portal passes through while collapsing
                //     or expanding.
                //
                // Skip shaping ONLY on durable invisibility. A tile fading IN still
                // has `base_opacity == 1` while its animation opacity ramps up from
                // 0; shaping it now (and blending the item alpha down) warms the
                // shaped-buffer cache so the fade reuses one shape instead of
                // re-shaping when it crosses the visibility threshold.
                // Gating the skip on the *combined* value would defer that shape
                // into the middle of the animation — a per-frame re-shape hitch.
                let base_opacity = self.rendered_tile_opacity(tile, scene);
                if base_opacity <= TILE_TEXT_OPACITY_EPSILON {
                    // Durably invisible (minimized / dragged to zero): collect,
                    // shape, truncate, and draw nothing — no floating glyphs
                    //. Matches the quad/backdrop path, which paints
                    // nothing at a zero-alpha tile.
                } else {
                    // The value the quad/backdrop path applies via
                    // `tile_effective_opacity` (== base × portal anim). Text fades in
                    // lockstep with the tile's solid-color backdrop.
                    let tile_opacity = self.tile_effective_opacity(tile, scene);

                    // Compute scroll offset once per tile and pass it down so text
                    // glyph positions track the scrolled content (Bounded Transcript
                    // Viewport requirement — ).
                    let (scroll_x, scroll_y) = self.display_tile_scroll_offset(scene, tile.id);
                    // Determine follow-tail state so Ellipsis TextItems receive the
                    // correct TruncationViewport (TailAnchored vs HeadAnchored).
                    // Uses the shared helper that prime_truncation_cache /
                    // collect_ellipsis_text_items_from_node also calls, so the
                    // per-frame key always matches the primed cache entry.
                    let at_tail = super::tile_at_tail_for_ellipsis(tile.id, scene);

                    // Track item count before so the tile's whole-tile opacity can be
                    // folded into exactly the glyphs this tile just contributed.
                    let items_before = items.len();
                    // Only portal (scrollable) surfaces are transcripts; other
                    // markdown tiles wrap to full width unchanged. Pass 0.0 (no
                    // clamp) for non-portal tiles so the collector is a no-op there.
                    let transcript_measure_px = if scene.tile_scroll_config(tile.id).is_some() {
                        transcript_max_measure_px
                    } else {
                        0.0
                    };
                    // Per-part portal-surface consumption: when the tile
                    // declares a `PortalSurface`, resolve each node's part so the
                    // recursion applies transcript scope + a per-part clip band only
                    // where the schema says. `None` preserves legacy tile-level
                    // overflow/clip behavior; geometry-only resident surfaces still
                    // resolve their chrome-vs-document translation per node below.
                    let part_index = portal_part_index(scene, tile.id);
                    self.collect_text_items_from_node(
                        root_id,
                        tile,
                        scene,
                        scroll_x,
                        scroll_y,
                        at_tail,
                        transcript_measure_px,
                        part_index,
                        None,
                        &mut items,
                    );

                    // Fractional opacity: blend every glyph (transcript, cached
                    // markdown, plain, and ellipsis/truncation items alike) the tile
                    // just contributed, proportionally — matching the backdrop fade.
                    // This includes the portal animation opacity, since
                    // `tile_effective_opacity` already folds it in.
                    if tile_opacity < 1.0 {
                        for item in &mut items[items_before..] {
                            item.opacity *= tile_opacity;
                        }
                    }

                    // The per-segment streaming-reveal fade is applied
                    // inline in `collect_text_items_from_node`, routed by
                    // `(tile, node)` identity, so it never cross-fades a
                    // settled node onto a same-text revealing sibling. Nothing to do
                    // here.
                }
            }

            // ── Composer echo text ───────────────────────────────────
            // Inject a TextItem for the local composer draft + caret glyph on top of
            // the composer-active tile.  The background geometry is handled in
            // render_composer_overlay / render_frame tile loop.
            // Kept drafts of unfocused composers draw the same way, without caret.
            for (idx, &composer) in composers.iter().enumerate() {
                if claimed_composers[idx] {
                    continue;
                }
                if let Some(mut text_item) =
                    self.collect_composer_text_item(composer, tile, scene, sw, sh, &composer_tokens)
                {
                    // Only the first matching tile owns the composer (focus is
                    // exclusive), so claim it regardless of whether it was visible.
                    claimed_composers[idx] = true;
                    // Fold the whole-tile opacity into the composer draft so it
                    // fades with (and vanishes alongside) the tile backdrop
                    // rather than floating over a minimized tile.
                    // Skip only on DURABLE invisibility (scene tile.opacity); a
                    // transient portal fade still shapes and blends.
                    if self.rendered_tile_opacity(tile, scene) > TILE_TEXT_OPACITY_EPSILON {
                        text_item.opacity *= self.tile_effective_opacity(tile, scene);
                        items.push(text_item);
                    }
                }
            }

            // ── "Disconnected" label on orphaned tiles (invariant 4) ─────────
            // Text for the strip `append_disconnect_badge_vertices` draws along the
            // tile's bottom edge.
            if tile.visual_hint == tze_hud_scene::lease::TileVisualHint::DisconnectionBadge {
                let b = tile.bounds;
                let strip_h = badge.label_height_px().min(b.height);
                let strip_y = b.y + b.height - strip_h;
                let width = (b.width - 2.0 * badge.label_padding_px).max(1.0);
                let height = (strip_h - 2.0 * badge.label_padding_px).max(1.0);
                items.push(TextItem {
                    text: Arc::from(DISCONNECT_BADGE_LABEL),
                    pixel_x: b.x + badge.label_padding_px,
                    pixel_y: strip_y + badge.label_padding_px,
                    bounds_width: width,
                    bounds_height: height,
                    clip_pixel_x: b.x,
                    clip_pixel_y: strip_y,
                    clip_bounds_width: b.width,
                    clip_bounds_height: strip_h,
                    font_size_px: badge.label_size_px,
                    font_family: FontFamily::SystemSansSerif,
                    font_weight: badge.label_weight,
                    color: badge.label_color,
                    alignment: TextAlign::Start,
                    overflow: TextOverflow::Ellipsis,
                    outline_color: None,
                    outline_width: None,
                    opacity: self.tile_effective_opacity(tile, scene),
                    color_runs: Box::new([]),
                    styled_runs: Box::new([]),
                    line_height_multiplier: crate::markdown::MarkdownTokens::default()
                        .line_height_multiplier,
                    viewport: crate::overflow::TruncationViewport::HeadAnchored,
                });
            }

            // ── Close button x mark on the hovered tile ──────────────────────
            // Text over the fill `append_tile_close_button_vertices` draws, so the
            // diagonals are antialiased.
            if close_target_id == Some(tile.id)
                && let Some(tokens) = close_tokens.as_ref()
            {
                let button = tile_close_button_bounds(tile.bounds, tokens);
                let font_size_px = button.height * TILE_CLOSE_GLYPH_SCALE;
                items.push(TextItem {
                    text: Arc::from(TILE_CLOSE_GLYPH),
                    pixel_x: button.x,
                    pixel_y: button.y + (button.height - font_size_px) / 2.0,
                    bounds_width: button.width,
                    bounds_height: font_size_px,
                    clip_pixel_x: button.x,
                    clip_pixel_y: button.y,
                    clip_bounds_width: button.width,
                    clip_bounds_height: button.height,
                    font_size_px,
                    font_family: FontFamily::SystemSansSerif,
                    font_weight: 400,
                    color: crate::text::rgba_to_srgb_u8(tokens.glyph_color),
                    alignment: TextAlign::Center,
                    overflow: TextOverflow::Clip,
                    outline_color: None,
                    outline_width: None,
                    opacity: self.tile_effective_opacity(tile, scene),
                    color_runs: Box::new([]),
                    styled_runs: Box::new([]),
                    line_height_multiplier: 1.0,
                    viewport: crate::overflow::TruncationViewport::HeadAnchored,
                });
            }

            per_tile.push(items);
        }

        let mut content = Vec::new();
        self.collect_zone_text_items(
            scene,
            sw,
            sh,
            false,
            Some(LayerAttachment::Content),
            &mut content,
            reveal.as_deref_mut(),
        );
        let mut chrome = Vec::new();
        self.collect_zone_text_items(
            scene,
            sw,
            sh,
            false,
            Some(LayerAttachment::Chrome),
            &mut chrome,
            reveal,
        );

        // System card text is NOT here: it has its own final overlay layer
        // (`encode_system_card_pass`) so nothing can cover it.

        super::LayeredTextItems {
            background,
            tiles: per_tile,
            content,
            chrome,
        }
    }

    /// One-text-item notification in a non-Stack zone: the card style's
    /// padding, beside the icon when its texture is cached.
    #[allow(clippy::too_many_arguments)]
    fn single_notification_text_item(
        &self,
        payload: &tze_hud_scene::types::NotificationPayload,
        zx: f32,
        zy: f32,
        zw: f32,
        zh: f32,
        policy: &tze_hud_scene::types::RenderingPolicy,
        zone_tokens: &HashMap<String, String>,
        opacity: f32,
        scale: f32,
    ) -> TextItem {
        let icon_shown = parse_notification_icon(&payload.icon)
            .is_some_and(|id| self.image_texture_cache.contains_key(&id));
        if !icon_shown {
            return TextItem::from_zone_policy(
                &payload.text,
                zx,
                zy,
                zw,
                zh,
                policy,
                opacity,
                scale,
            );
        }
        let style = NotificationStyle::resolve(zone_tokens, policy);
        let left = style.text_left(true);
        let color = crate::text::apply_opacity_to_color(
            crate::text::rgba_to_srgb_u8(
                policy
                    .text_color
                    .unwrap_or_else(|| style.tone(payload.urgency).title),
            ),
            opacity,
        );
        let (oc, ow) = match (policy.outline_color, policy.outline_width) {
            (Some(oc), Some(ow)) if ow > 0.0 => (
                Some(crate::text::apply_opacity_to_color(
                    crate::text::rgba_to_srgb_u8(oc),
                    opacity,
                )),
                Some(ow),
            ),
            _ => (None, None),
        };
        let mut item = Self::make_zone_text_item(
            Arc::from(payload.text.as_str()),
            zx + left,
            zy + style.padding_v,
            (zw - left - style.padding_h).max(1.0),
            (zh - style.padding_v * 2.0).max(1.0),
            policy.font_size_px.unwrap_or(style.body.size),
            policy
                .font_family
                .unwrap_or(tze_hud_scene::types::FontFamily::SystemSansSerif),
            policy
                .font_weight
                .unwrap_or(style.body.weight)
                .clamp(100, 900),
            color,
            policy
                .text_align
                .unwrap_or(tze_hud_scene::types::TextAlign::Start),
            policy
                .overflow
                .unwrap_or(tze_hud_scene::types::TextOverflow::Clip),
            oc,
            ow,
            opacity,
        );
        item.line_height_multiplier = style.body.multiplier();
        item
    }

    /// Recursively collect `TextItem`s from a node and its children.
    ///
    /// `at_tail`: whether the owning tile is currently in follow-tail/at-tail
    /// mode.  When `true` and the node uses `TextOverflow::Ellipsis`, the
    /// resulting `TextItem`'s viewport is set to `TailAnchored` so the
    /// per-frame truncation key matches the primed cache entry.
    /// Apply the viewer-local whole-portal resize font scaling to a
    /// base `font_size_px`.
    ///
    /// When the tile carries a font-scale multiplier (from a whole-portal
    /// resize), the effective font is `base * scale` clamped to the token-defined
    /// legible min/max — so text grows and shrinks with the portal, and further
    /// shrink past the minimum holds the font at the floor while only the content
    /// window keeps shrinking. At the default
    /// scale (1.0 — no resize) the adapter-published font is returned untouched,
    /// so non-resized portals and all other text are unaffected.
    ///
    /// Both the render collector and the ellipsis/truncation collector call this
    /// with the same inputs, so the truncation cache key (which includes
    /// `font_size_px`) matches what the render path shapes.
    pub(super) fn scaled_portal_font(
        &self,
        base_font_px: f32,
        tile_id: SceneId,
        scene: &SceneGraph,
    ) -> f32 {
        let scale = scene.tile_font_scale(tile_id);
        if (scale - 1.0).abs() < f32::EPSILON {
            return base_font_px;
        }
        let (min, max) = self.portal_font_clamp_range();
        scale_portal_font_px(base_font_px, scale, min, max)
    }

    /// Resolve the legible font clamp range `(min, max)` from the display token
    /// map, falling back to the tze_hud_scene defaults. Shared by
    /// the render path and the truncation-prime path so both clamp identically.
    pub(super) fn portal_font_clamp_range(&self) -> (f32, f32) {
        let min = self
            .token_map
            .get(tze_hud_scene::types::PORTAL_TEXT_MIN_FONT_PX_TOKEN)
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(tze_hud_scene::types::PORTAL_TEXT_MIN_FONT_PX_DEFAULT);
        let max = self
            .token_map
            .get(tze_hud_scene::types::PORTAL_TEXT_MAX_FONT_PX_TOKEN)
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(tze_hud_scene::types::PORTAL_TEXT_MAX_FONT_PX_DEFAULT);
        let scale = tze_hud_config::tokens::px_scale(&self.token_map);
        (min * scale, max * scale)
    }

    #[allow(clippy::only_used_in_recursion)]
    // All arguments are required: node identity, tile geometry, scene reference,
    // scroll offsets, tail-follow state, and the output accumulator.
    // This mirrors the parameter shape of the free-function twin
    // `collect_ellipsis_text_items_from_node` which also carries the same lint.
    #[allow(clippy::too_many_arguments)]
    fn collect_text_items_from_node(
        &self,
        node_id: SceneId,
        tile: &Tile,
        scene: &SceneGraph,
        scroll_x: f32,
        scroll_y: f32,
        at_tail: bool,
        transcript_measure_px: f32,
        part_index: Option<&[PortalPart]>,
        active_part: Option<&PortalPart>,
        items: &mut Vec<TextItem>,
    ) {
        let node = match scene.nodes.get(&node_id) {
            Some(n) => n,
            None => return,
        };

        // The part governing this node: its own declared part, else the one
        // inherited from an ancestor container part. Threaded into children
        // below so a container part scopes its whole
        // subtree.
        let effective_part = resolve_effective_part(part_index, node_id, active_part);
        let (node_scroll_x, node_scroll_y) =
            scene.node_document_scroll_offset(tile.id, node_id, (scroll_x, scroll_y));

        if let NodeData::TextMarkdown(tm) = &node.data {
            // when this node is a `NodeLayout::VerticalFlow` child, its
            // glyph origin moves to the runtime-resolved stacked y. The
            // `from_text_markdown_*` constructors add `node.bounds.y` internally,
            // so fold the delta `(resolved_y - tm.bounds.y)` into the `tile_y`
            // argument below — the constructor then nets exactly `resolved_y`.
            // Zero for Absolute nodes (absent from the map) → byte-identical, and
            // it matches the `effective_y` substitution in `render_node`'s
            // geometry pass so the background quad and glyphs stay aligned. The
            // truncation cache is y-independent (TruncationKey excludes y), so the
            // ellipsis-prime walk needs no matching change.
            let flow_dy = self
                .tile_flow_offsets
                .get(&node_id)
                .map(|resolved_y| resolved_y - tm.bounds.y)
                .unwrap_or(0.0);
            // Subtract scroll offset only for document content. Geometry-only
            // resident portal surfaces keep their frame/header/pane labels fixed;
            // this mirrors `render_node` and the rounded-rect draw-list.
            //
            // Phase-1: try the markdown cache first. Use
            // `get_by_key` with a precomputed key (O(1) — no re-hash on the
            // frame path).  The cache is primed by `prime_markdown_cache` on
            // every scene-version change (commit-time prime).
            //
            // color_runs bypass: `from_text_markdown_cached` uses markdown
            // plain_text as the text base and discards `node.color_runs`.
            // `color_runs` byte offsets are against the *raw* content (not the
            // stripped plain_text), so the cache path is incompatible.  Skip
            // it when the node carries inline color_runs and fall through to
            // `from_text_markdown_node` which preserves them correctly.
            //
            // Key lookup: the per-node key cache (node_key_cache) is populated
            // by prime_markdown_cache at content-commit time, so the frame path
            // never calls MarkdownCache::compute_key (which hashes the full
            // content string).  The lookup is a 32-byte HashMap read — O(1).
            // If the key is absent (first frame before any prime, or a node
            // added mid-frame) the fallback re-computes the key once and
            // consults the markdown_cache directly.
            //
            // Cache-miss fallback: if the markdown cache is cold
            // (first frame before any commit-time prime, or a node added
            // mid-frame after prime_markdown_cache ran), we parse the content
            // inline on the spot and use from_text_markdown_cached so markdown
            // structure and styling are preserved.  This honors the 'never
            // dropped' contract.  A tracing::warn! fires so the
            // miss is observable in production logs.  No debug_assert: the
            // first-frame miss is normal operation, not a bug.
            // In steady-state (commit-time-primed) frames this branch is never taken.
            //
            // Gate on *pixel-bearing* runs, not `is_empty()`: zero-length
            // sentinel runs (lifecycle/stale/at-capacity markers) reference no
            // content bytes, so a node carrying only sentinels stays on the
            // cached/styled markdown path instead of dropping to the lossy
            // raw-content constructor.  Only genuine pixel runs (start < end)
            // force the legacy path.
            // Per-tile token scope: a portal surface (scrollable
            // tile) resolves the portal token set; any other markdown surface
            // resolves the generic set.  Used for the cache-miss key/inline
            // parse so it agrees with the scope `prime_markdown_cache` used.
            let md_tokens = if scene.tile_scroll_config(tile.id).is_some() {
                &self.markdown_tokens
            } else {
                &self.markdown_tokens_generic
            };
            let mut item = if !crate::text::markdown_node_has_pixel_runs(tm) {
                let content_key = self
                    .node_key_cache
                    .get(&node_id)
                    .copied()
                    .unwrap_or_else(|| {
                        crate::markdown::MarkdownCache::compute_key(&tm.content, md_tokens)
                    });
                // Load the current snapshot lock-free. Pinned by the
                // returned Arc for the duration of this lookup.
                let markdown_cache = self.markdown_cache();
                if let Some(parsed) = markdown_cache.get_by_key(&content_key) {
                    TextItem::from_text_markdown_cached(
                        tm,
                        tile.bounds.x - node_scroll_x,
                        tile.bounds.y - node_scroll_y + flow_dy,
                        parsed,
                    )
                } else {
                    // Cache miss: parse inline (non-lossy) so styling is
                    // preserved.  This is the expected path on the first frame
                    // before any commit-time prime and for nodes added mid-frame
                    // after prime_markdown_cache ran — both are normal operation.
                    // In steady-state (commit-time-primed) frames this branch is
                    // never taken.  The warn! makes the miss observable in
                    // production logs without panicking.
                    //
                    // Counted: a growing count past the first
                    // post-prime frame means the primer's background result
                    // never landed and this "rare" fallback became the
                    // permanent per-frame path — see `markdown_cache_miss_count`.
                    self.markdown_cache_miss_count
                        .set(self.markdown_cache_miss_count.get() + 1);
                    tracing::warn!(
                        node_id = ?node_id,
                        content_len = tm.content.len(),
                        "markdown cache miss on render path — expected commit-time prime \
                        ; parsing inline to preserve styling"
                    );
                    // Self-healing fallback cache (defense-in-depth):
                    // check the small side cache before paying a fresh parse.
                    // Whatever caused the primer's authoritative snapshot to
                    // miss this key, we must not re-pay the full parse cost
                    // every single frame — see `Compositor::markdown_fallback_cache`.
                    // Scope the immutable `Ref` to this block so it is
                    // dropped before the `else` branch below might need
                    // `borrow_mut()`.  The scrutinee of `if let... else`
                    // has its temporary lifetime extended to the end of the
                    // WHOLE if/else (not just the `then` arm) — leaving the
                    // `.borrow()` call directly in the `if let` condition
                    // would keep the `Ref` alive into the `else` arm and
                    // panic with `already borrowed: BorrowMutError` on
                    // every genuine fallback-cache miss. Confirmed via a
                    // standalone repro during review.
                    let cache_hit = {
                        self.markdown_fallback_cache
                            .borrow()
                            .get(&content_key)
                            .map(|parsed| {
                                TextItem::from_text_markdown_cached(
                                    tm,
                                    tile.bounds.x - node_scroll_x,
                                    tile.bounds.y - node_scroll_y + flow_dy,
                                    parsed,
                                )
                            })
                    };
                    if let Some(item) = cache_hit {
                        item
                    } else {
                        let parsed = crate::markdown::parse_markdown_subset(&tm.content, md_tokens);
                        let item = TextItem::from_text_markdown_cached(
                            tm,
                            tile.bounds.x - node_scroll_x,
                            tile.bounds.y - node_scroll_y + flow_dy,
                            &parsed,
                        );
                        self.markdown_fallback_cache
                            .borrow_mut()
                            .insert(content_key, parsed);
                        item
                    }
                }
            } else {
                // Pixel-bearing color_runs present: use the legacy path that
                // preserves raw content byte offsets.  The markdown cache is
                // intentionally bypassed here.
                TextItem::from_text_markdown_node(
                    tm,
                    tile.bounds.x - node_scroll_x,
                    tile.bounds.y - node_scroll_y + flow_dy,
                )
            };
            // Viewer-local whole-portal resize font scaling: scale
            // the shaped font by the tile's resize multiplier, clamped to the
            // token legible range. No-op at the default scale. Must mirror the
            // ellipsis collector so truncation keys match this shaped font.
            item.font_size_px = self.scaled_portal_font(item.font_size_px, tile.id, scene);
            // Per-part transcript scope: under the multi-node model
            // only the declared `Transcript` part receives the optimal-measure
            // clamp + tail-anchored ellipsis; composer/header/frame part nodes
            // wrap to their own width and stay head-anchored. `None` (legacy
            // single-node portal / non-portal markdown) → every node inherits
            // the caller's tile-level gate, byte-identical to pre-promotion.
            let node_is_transcript = node_gets_transcript_treatment(part_index, effective_part);
            let node_measure_px = if node_is_transcript {
                transcript_measure_px
            } else {
                0.0
            };
            // Optimal-measure clamp: cap the transcript's effective
            // wrap width to `portal.transcript.max_measure_px` (0 = unbounded).
            // Applied BEFORE the clip computation below so `clip_bounds_width`
            // (derived from `item.bounds_width`) tracks the clamped measure, and
            // BEFORE the item is shaped so the wrap width and truncation key both
            // reflect the cap — matching the prime path in
            // `collect_ellipsis_text_items_from_node`.
            item.bounds_width = clamp_transcript_measure(item.bounds_width, node_measure_px);
            // Override viewport for at-tail Ellipsis tiles.
            // The prime path (collect_ellipsis_text_items_from_node) already
            // primes TailAnchored keys for these tiles; the per-frame key must
            // match or `prepare_text_items` will miss the primed entry and fall
            // back to inline head-anchored truncation — always showing the head
            // of the content instead of the newest lines. Gated to the
            // transcript part so a bounded composer never tail-follows.
            if node_is_transcript && at_tail && tm.overflow == TextOverflow::Ellipsis {
                item.viewport = crate::overflow::TruncationViewport::TailAnchored;
            }
            // Clip envelope: the drawn content is clamped to the
            // tile viewport and — for a declared portal part — additionally to
            // that part's band, so one part's overflow can never paint over a
            // sibling part's region (e.g. a long transcript over the composer
            // strip). The band is a *clip* only: it does not alter
            // `bounds_width`, so the shaped-buffer / truncation caches stay
            // keyed exactly as before. `None` reproduces the legacy content∩tile
            // clip.
            let unscrolled_x = item.pixel_x + node_scroll_x;
            let unscrolled_y = item.pixel_y + node_scroll_y;
            let part_band = portal_part_clip_band(effective_part, tile);
            let (clip_x, clip_y, clip_w, clip_h) = crate::text::portal_part_clip_rect(
                (
                    unscrolled_x,
                    unscrolled_y,
                    item.bounds_width,
                    item.bounds_height,
                ),
                (
                    tile.bounds.x,
                    tile.bounds.y,
                    tile.bounds.width,
                    tile.bounds.height,
                ),
                part_band,
            );
            item.clip_pixel_x = clip_x;
            item.clip_pixel_y = clip_y;
            item.clip_bounds_width = clip_w;
            item.clip_bounds_height = clip_h;
            if scene.portal_document_kind(tile.id, node_id).is_some() {
                // Shape the retained document, independently of its fixed pane scissor.
                item.bounds_height = f32::MAX;
            }

            // Per-segment streaming-reveal fade, routed by node
            // identity. Reveal state is keyed per `(tile, node)`, so
            // look up *this* node's reveal directly instead of matching by
            // plain-text in a tile-wide post-pass. Text-only matching cross-faded
            // a settled node onto a revealing sibling that laid out the same
            // string (e.g. two transcript lines both "ok"), and picked
            // non-deterministically between two same-text reveals. The O(1)
            // lookup here fades each glyph under at most its own node's reveal.
            // Steady nodes (`is_revealing() == false`) are untouched, so their
            // draw output stays byte-identical to the no-reveal path.
            if let Some(reveal) = self.portal_tile_reveal_states.get(&(tile.id, node_id)) {
                if reveal.is_revealing() {
                    let ramp = super::easing::StreamFadeRamp::default();
                    apply_portal_reveal_fade(&mut item, reveal, ramp);
                }
            }

            // Transcript-tail streaming cursor: when the node carries
            // the streaming-cursor tail marker, paint the trailing cursor glyph in
            // its token-resolved accent at the precise, layout-measured tail of the
            // latest agent turn. Derived per-render from the marker (which the
            // adapter emits only while `agent_activity_active`), so it advances with
            // each streaming publish and clears on quiesce (kbm80) with no separate
            // per-frame timer. Applied AFTER the reveal fade so a freshly-revealed
            // tail still shows the cursor accent; a no-op unless the marker is
            // present, keeping steady tiles byte-identical to the no-cursor path.
            if let Some(color) = crate::text::markdown_node_tail_cursor_color(tm) {
                apply_tail_streaming_cursor(&mut item, color);
            }

            items.push(item);
        }

        for child_id in &node.children {
            self.collect_text_items_from_node(
                *child_id,
                tile,
                scene,
                scroll_x,
                scroll_y,
                at_tail,
                transcript_measure_px,
                part_index,
                effective_part,
                items,
            );
        }
    }
}

// ─── Module-level text helpers ────────────────────────────────────────────────

/// Core math for viewer-local resize font scaling: `base * scale`
/// clamped to the legible `[min, max]` range. A `scale` of 1.0 returns `base`
/// unchanged (adapter font untouched). Guards an inverted `(min, max)` pair so
/// `clamp` never panics. Shared by the render path (`scaled_portal_font`) and the
/// truncation-prime path so both produce identical shaped font sizes — the
/// truncation key includes `font_size_px`, so any divergence would miss the cache.
pub(super) fn scale_portal_font_px(base_font_px: f32, scale: f32, min: f32, max: f32) -> f32 {
    if (scale - 1.0).abs() < f32::EPSILON {
        return base_font_px;
    }
    let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
    (base_font_px * scale).clamp(lo, hi)
}

/// Clamp a transcript node's wrapping measure to the optimal-measure cap
/// (`portal.transcript.max_measure_px`).
///
/// A portal transcript wraps its body text to `bounds_width` (the node width).
/// On a wide surface that yields overlong, hard-to-read lines; this cap holds a
/// comfortable line length by shrinking the effective wrap measure.
///
/// `max_measure_px == 0.0` means **unbounded** — returns `bounds_width`
/// unchanged, preserving today's behavior (no regression on the default
/// profile). A positive `max_measure_px` returns `min(bounds_width,
/// max_measure_px)`: the cap only ever *narrows* the measure, never widens a
/// node that is already narrower than the cap.
///
/// The same clamp is applied on BOTH the frame render path
/// (`collect_text_items_from_node`) and the truncation-prime path
/// (`collect_ellipsis_text_items_from_node`) so the primed truncation key
/// (which includes `bounds_width`) matches what the render path shapes.
pub(super) fn clamp_transcript_measure(bounds_width: f32, max_measure_px: f32) -> f32 {
    if max_measure_px > 0.0 {
        bounds_width.min(max_measure_px)
    } else {
        bounds_width
    }
}

/// Borrow a tile's declared [`PortalSurface`](tze_hud_scene::types::PortalSurface)
/// part list for per-part render consumption, if any.
///
/// Returns the surface's `&[PortalPart]` so the text collectors can resolve
/// **per-part** overflow scope (transcript vs. composer/header/…) and the
/// per-part clip envelope by a linear scan — the part count is bounded at
/// [`PORTAL_MAX_PARTS`](tze_hud_scene::types::PORTAL_MAX_PARTS) (8), so a slice
/// scan is both allocation-free on the per-frame hot path and faster than a
/// `HashMap` for such small N (PR #1099 review).
///
/// Returns `None` when the tile carries no surface **or** the surface has no
/// materialized part nodes yet. In both cases, text overflow/clip treatment
/// keeps the pre-promotion tile-level fallback (the whole scrollable tile is
/// treated as one transcript). Geometry-only resident surfaces still use their
/// declared bounds to keep chrome fixed while document text scrolls; that
/// translation policy lives in `tile_render::node_uses_display_tile_scroll`.
pub(super) fn portal_part_index(scene: &SceneGraph, tile_id: SceneId) -> Option<&[PortalPart]> {
    let surface = scene.portal_surface(tile_id)?;
    if surface.parts.iter().any(|p| p.node.is_some()) {
        Some(&surface.parts)
    } else {
        None
    }
}

/// Resolve the [`PortalPart`] whose scope governs `node_id`: the part that
/// directly backs it, or — so a part whose `node` is a *container* (a
/// `SolidColor`/`HitRegion` root with `TextMarkdown` descendants, which the
/// scene contract permits) governs its whole subtree — the `inherited` part
/// carried down from the nearest ancestor part (PR #1099 review, Codex P2).
///
/// A node that directly declares a part overrides any inherited scope. Returns
/// `None` for a node under a surface that is neither a declared part nor a
/// descendant of one, and (trivially) for the legacy no-surface case where
/// `part_index` is `None`.
pub(super) fn resolve_effective_part<'a>(
    part_index: Option<&'a [PortalPart]>,
    node_id: SceneId,
    inherited: Option<&'a PortalPart>,
) -> Option<&'a PortalPart> {
    part_index
        .and_then(|parts| parts.iter().find(|p| p.node == Some(node_id)))
        .or(inherited)
}

/// Resolve whether a node should receive **transcript** overflow treatment
/// (optimal-measure wrap clamp + tail-anchored ellipsis) under the multi-node
/// portal-part model.
///
/// - `part_index == None` (legacy single-node portal, or a non-portal markdown
///   surface): returns `true` so every node inherits the caller's tile-level
///   gate unchanged (the caller passes a `0.0` measure for non-portal tiles, so
///   this is a no-op there and identical to pre-promotion behavior).
/// - `part_index == Some(_)`: only the declared `Transcript` part (or a
///   descendant of it — see [`resolve_effective_part`]) is a transcript;
///   composer/header/frame/… parts and any undeclared node wrap to their own
///   width and stay head-anchored, so a bounded composer never inherits the
///   transcript's tail-follow or measure clamp.
pub(super) fn node_gets_transcript_treatment(
    part_index: Option<&[PortalPart]>,
    effective_part: Option<&PortalPart>,
) -> bool {
    match part_index {
        None => true,
        Some(_) => matches!(
            effective_part.map(|p| p.kind),
            Some(PortalPartKind::Transcript)
        ),
    }
}

/// Absolute-pixel clip band for a node's effective portal part, if any.
///
/// `PortalPart::bounds` is tile-local (origin relative to the host tile), so the
/// band is offset by the tile origin into the same absolute space as the drawn
/// glyphs. Returns `None` for the legacy/no-surface case (and for a node with no
/// effective part) so the caller keeps the plain content∩tile clip.
fn portal_part_clip_band(
    effective_part: Option<&PortalPart>,
    tile: &Tile,
) -> Option<crate::text::ClipBox> {
    let part = effective_part?;
    Some((
        tile.bounds.x + part.bounds.x,
        tile.bounds.y + part.bounds.y,
        part.bounds.width,
        part.bounds.height,
    ))
}

/// Apply the per-segment streaming-reveal fade to a portal-tile markdown
/// [`TextItem`], in place.
///
/// Rewrites `item.styled_runs` into a *full-coverage* run list so every laid-out
/// byte carries an explicit alpha, driven by `reveal.alpha_for_byte`:
/// - pre-existing / already-revealed bytes keep their original style at full
///   alpha,
/// - the leading (currently-fading) segment is dimmed by the [`StreamFadeRamp`],
/// - not-yet-revealed segments are driven to alpha `0` (laid out, invisible).
///
/// Full coverage matters because unstyled gaps would otherwise render at the
/// item's default color (full alpha) and refuse to fade. Style attributes
/// (weight/italic/monospace/color/size/background) are inherited from the
/// original run covering each slice (last-writer-wins, matching the renderer's
/// run precedence); gaps fall back to the item's base color.
///
/// No-op unless the item lays out exactly the snapshot the reveal was anchored
/// to (guards against truncation/mismatch) and is a cached/styled markdown item
/// (empty `color_runs`). Slices never straddle a breakpoint, so `alpha_for_byte`
/// at the slice start is the alpha for the whole slice.
///
/// [`StreamFadeRamp`]: super::easing::StreamFadeRamp
fn apply_portal_reveal_fade(
    item: &mut TextItem,
    reveal: &super::draw_cmds::PortalTileStreamReveal,
    ramp: super::easing::StreamFadeRamp,
) {
    use crate::text::{StyledRunItem, apply_opacity_to_color};

    if !reveal.is_revealing() {
        return;
    }
    // The reveal's offsets index the plain-text snapshot it was built from; only
    // apply when this item lays out that exact text.
    if item.text.as_ref() != reveal.plain_text.as_ref() {
        return;
    }
    // Pixel-bearing color-run items use raw-content offsets (never reached for
    // portal cached markdown, but stay safe).
    if !item.color_runs.is_empty() {
        return;
    }
    let n = item.text.len();
    if n == 0 {
        return;
    }

    // Slice boundaries: existing run edges ∪ breakpoints ∪ reveal_start ∪
    // endpoints. Every breakpoint is a boundary, so no slice crosses a segment
    // and the alpha is constant across each slice.
    let mut bounds: Vec<usize> =
        Vec::with_capacity(item.styled_runs.len() * 2 + reveal.breakpoints.len() + 3);
    bounds.push(0);
    bounds.push(n);
    let push_bound = |bounds: &mut Vec<usize>, off: usize| {
        let off = off.min(n);
        if item.text.is_char_boundary(off) {
            bounds.push(off);
        }
    };
    push_bound(&mut bounds, reveal.reveal_start);
    for &b in &reveal.breakpoints {
        push_bound(&mut bounds, b);
    }
    for run in item.styled_runs.iter() {
        push_bound(&mut bounds, run.start_byte);
        push_bound(&mut bounds, run.end_byte);
    }
    bounds.sort_unstable();
    bounds.dedup();

    let base = item.color;
    let mut faded: Vec<StyledRunItem> = Vec::with_capacity(bounds.len());
    for win in bounds.windows(2) {
        let (s, e) = (win[0], win[1]);
        if s >= e {
            continue;
        }
        let alpha = reveal.alpha_for_byte(s, ramp);
        // Last original run covering `s` supplies the style (last-writer-wins).
        let style = item
            .styled_runs
            .iter()
            .rev()
            .find(|r| r.start_byte <= s && s < r.end_byte);
        let src_color = style.and_then(|r| r.color).unwrap_or(base);
        faded.push(StyledRunItem {
            start_byte: s,
            end_byte: e,
            weight: style.and_then(|r| r.weight),
            italic: style.map(|r| r.italic).unwrap_or(false),
            monospace: style.map(|r| r.monospace).unwrap_or(false),
            color: Some(apply_opacity_to_color(src_color, alpha)),
            background_color: style
                .and_then(|r| r.background_color)
                .map(|c| apply_opacity_to_color(c, alpha)),
            size_scale: style.and_then(|r| r.size_scale),
            fill_line_width: false,
        });
    }
    item.styled_runs = faded.into_boxed_slice();
}

/// The transcript-tail streaming-cursor glyph (U+258D LEFT THREE EIGHTHS BLOCK).
///
/// Mirrors the trailing glyph in `PORTAL_STREAMING_CURSOR_GLYPH` (`" ▍"`) that
/// `tze_hud_portal::resident_grpc` appends to the streaming transcript body.
/// Kept in sync with that constant: if the adapter's cursor glyph changes, change
/// this too (there is no shared crate for the literal).
const STREAMING_CURSOR_GLYPH: char = '\u{258D}';

/// Byte range of the streaming-cursor glyph at the tail of the latest agent turn,
/// located in the LAID-OUT (post-markdown-strip) plain text.
///
/// Measured against the rendered text — the last occurrence of the cursor glyph —
/// never against raw-markdown byte arithmetic, so an emphasized or multibyte tail
/// stays intact. `rfind` returns a char boundary and `len_utf8()` yields the exact
/// glyph end, so the range is always a valid UTF-8 slice. `None` when the glyph is
/// absent (cue quiesced, or the tail was truncated away).
fn tail_cursor_glyph_range(text: &str) -> Option<(usize, usize)> {
    let start = text.rfind(STREAMING_CURSOR_GLYPH)?;
    Some((start, start + STREAMING_CURSOR_GLYPH.len_utf8()))
}

/// Paint the transcript-tail streaming-cursor glyph in its token accent.
///
/// Overlays a color-only styled run on exactly the trailing cursor glyph's byte
/// range (located via [`tail_cursor_glyph_range`] on the laid-out text), so the
/// cursor renders in `portal.streaming_cursor.color` rather than the transcript
/// text color. This is the promotion-era replacement for the old byte-0
/// zero-length sentinel, which the cached-markdown path discarded — the cursor
/// never actually took its accent before.
///
/// Cached-markdown only: like [`apply_portal_reveal_fade`], bail if the item
/// carries pixel-bearing `color_runs` (the legacy raw-content path uses different
/// offsets). Existing styled runs (markdown weight/italic/color) are preserved
/// exactly; only the cursor slice's color is overridden. A no-op when the glyph
/// is absent, keeping non-streaming tiles byte-identical.
fn apply_tail_streaming_cursor(item: &mut TextItem, color: [u8; 4]) {
    use crate::text::StyledRunItem;

    if !item.color_runs.is_empty() {
        return;
    }
    let n = item.text.len();
    let Some((cur_start, cur_end)) = tail_cursor_glyph_range(&item.text) else {
        return;
    };

    // Rebuild styled_runs, splitting at the cursor edges so the accent overlays
    // exactly the glyph. Slices outside the cursor preserve their original run
    // (or stay a gap → base color); slices inside get the accent color while
    // inheriting any weight/italic/monospace so the caret matches its context.
    let mut bounds: Vec<usize> = Vec::with_capacity(item.styled_runs.len() * 2 + 4);
    bounds.push(0);
    bounds.push(n);
    let mut push_bound = |off: usize| {
        if off <= n && item.text.is_char_boundary(off) {
            bounds.push(off);
        }
    };
    push_bound(cur_start);
    push_bound(cur_end);
    for run in item.styled_runs.iter() {
        push_bound(run.start_byte);
        push_bound(run.end_byte);
    }
    bounds.sort_unstable();
    bounds.dedup();

    let mut rebuilt: Vec<StyledRunItem> = Vec::with_capacity(bounds.len());
    for win in bounds.windows(2) {
        let (s, e) = (win[0], win[1]);
        if s >= e {
            continue;
        }
        // Original run covering `s` (last-writer-wins), if any.
        let style = item
            .styled_runs
            .iter()
            .rev()
            .find(|r| r.start_byte <= s && s < r.end_byte);
        let in_cursor = s >= cur_start && e <= cur_end;
        if !in_cursor && style.is_none() {
            // Preserve gaps (base color) — do not synthesize a run.
            continue;
        }
        rebuilt.push(StyledRunItem {
            start_byte: s,
            end_byte: e,
            weight: style.and_then(|r| r.weight),
            italic: style.map(|r| r.italic).unwrap_or(false),
            monospace: style.map(|r| r.monospace).unwrap_or(false),
            color: if in_cursor {
                Some(color)
            } else {
                style.and_then(|r| r.color)
            },
            background_color: style.and_then(|r| r.background_color),
            size_scale: style.and_then(|r| r.size_scale),
            fill_line_width: false,
        });
    }
    item.styled_runs = rebuilt.into_boxed_slice();
}

/// Collect [`TextItem`]s for all `TextOverflow::Ellipsis` nodes reachable from
/// `node_id`, without scroll offset (prime-time geometry).
///
/// This is a free function (not a method) to avoid a split-borrow conflict in
/// [`super::Compositor::prime_truncation_cache`], where `self.text_rasterizer` is
/// borrowed mutably while the markdown snapshot (loaded from the primer) and
/// `self.node_key_cache` are read immutably.
///
/// The geometry produced here is identical to what `collect_text_items_from_node`
/// produces at scroll_x=0, scroll_y=0 (valid because truncation is geometry-
/// dependent only on `bounds_width` / `bounds_height`, which are scroll-invariant).
///
/// `at_tail`: whether the tile owning these nodes is currently in follow-tail/at-tail
/// mode.  Callers must obtain this value via [`super::tile_at_tail_for_ellipsis`] to
/// guarantee alignment with the per-frame key built by `collect_text_items_from_node`.
/// `true` → `TailAnchored` truncation (newest lines visible);
/// `false` → `HeadAnchored` (viewport stability after user scroll-back).
///
/// `markdown_tokens`: used for the cache-miss non-lossy inline parse fallback
///; in steady-state this argument is never consumed.
// All arguments are required: node identity, scene reference, tile position,
// tail-follow state, markdown cache, node key cache, token store, and the output
// accumulator.  The parameter set mirrors the sibling method
// `collect_text_items_from_node`; no subset can be omitted.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_ellipsis_text_items_from_node(
    node_id: SceneId,
    scene: &SceneGraph,
    tile_id: SceneId,
    tile_x: f32,
    tile_y: f32,
    at_tail: bool,
    markdown_cache: &crate::markdown::MarkdownCache,
    node_key_cache: &HashMap<SceneId, [u8; 32]>,
    markdown_tokens: &crate::markdown::MarkdownTokens,
    font_clamp: (f32, f32),
    transcript_measure_px: f32,
    part_index: Option<&[PortalPart]>,
    active_part: Option<&PortalPart>,
    items: &mut Vec<TextItem>,
) {
    let node = match scene.nodes.get(&node_id) {
        Some(n) => n,
        None => return,
    };

    // Effective part for this node (own declared part, else inherited from an
    // ancestor container part) — must mirror the render path exactly so the
    // primed truncation keys match.
    let effective_part = resolve_effective_part(part_index, node_id, active_part);

    if let NodeData::TextMarkdown(tm) = &node.data {
        if tm.overflow == tze_hud_scene::types::TextOverflow::Ellipsis {
            // color_runs bypass: same as in collect_text_items_from_node —
            // the markdown cache path drops color_runs, so skip it when the
            // node carries inline color_runs.
            //
            // Key lookup: use the per-node key cache (populated at prime time)
            // to avoid re-hashing content on the frame path.  Falls back to
            // compute_key only if the entry is absent (pre-prime first frame).
            //
            //
            // Cache-miss fallback: same non-lossy inline-parse
            // strategy as collect_text_items_from_node.  See that site for the
            // full rationale.  In steady-state (commit-time-primed) frames this
            // branch is never taken.
            //
            // Gate on *pixel-bearing* runs, not `is_empty()`: zero-length
            // sentinel runs carry metadata only and must not force the lossy
            // raw-content path.
            let mut item = if !crate::text::markdown_node_has_pixel_runs(tm) {
                let content_key = node_key_cache.get(&node_id).copied().unwrap_or_else(|| {
                    // Key with the tile-scoped tokens the caller selected
                    // so it agrees with prime_markdown_cache.
                    crate::markdown::MarkdownCache::compute_key(&tm.content, markdown_tokens)
                });
                if let Some(parsed) = markdown_cache.get_by_key(&content_key) {
                    TextItem::from_text_markdown_cached(tm, tile_x, tile_y, parsed)
                } else {
                    // Cache miss: same non-lossy inline-parse strategy as
                    // collect_text_items_from_node — normal on first frame /
                    // mid-frame node add. warn! provides observability.
                    tracing::warn!(
                        node_id = ?node_id,
                        content_len = tm.content.len(),
                        "markdown cache miss on ellipsis render path — expected commit-time prime \
                        ; parsing inline to preserve styling"
                    );
                    let parsed =
                        crate::markdown::parse_markdown_subset(&tm.content, markdown_tokens);
                    TextItem::from_text_markdown_cached(tm, tile_x, tile_y, &parsed)
                }
            } else {
                TextItem::from_text_markdown_node(tm, tile_x, tile_y)
            };
            // Apply the SAME viewer-local resize font scaling as the render path
            // so the primed truncation key (which includes
            // font_size_px) matches what collect_text_items_from_node shapes.
            item.font_size_px = scale_portal_font_px(
                item.font_size_px,
                scene.tile_font_scale(tile_id),
                font_clamp.0,
                font_clamp.1,
            );
            // Per-part transcript scope: mirror the render path's
            // `node_gets_transcript_treatment` gate so the primed key (measure +
            // viewport) matches exactly. Under a multi-node surface only the
            // `Transcript` part is clamped/tail-anchored; `None` → legacy
            // tile-level behavior.
            let node_is_transcript = node_gets_transcript_treatment(part_index, effective_part);
            let node_measure_px = if node_is_transcript {
                transcript_measure_px
            } else {
                0.0
            };
            // Optimal-measure clamp: apply the SAME transcript wrap
            // cap as the render path so this primed truncation key (which
            // includes `bounds_width`) matches what `collect_text_items_from_node`
            // shapes.
            item.bounds_width = clamp_transcript_measure(item.bounds_width, node_measure_px);
            // Override viewport based on the tile's follow-tail state (transcript
            // part only, matching the render path).
            if node_is_transcript && at_tail {
                item.viewport = crate::overflow::TruncationViewport::TailAnchored;
            }
            items.push(item);
        }
    }

    for child_id in &node.children {
        collect_ellipsis_text_items_from_node(
            *child_id,
            scene,
            tile_id,
            tile_x,
            tile_y,
            at_tail,
            markdown_cache,
            node_key_cache,
            markdown_tokens,
            font_clamp,
            transcript_measure_px,
            part_index,
            effective_part,
            items,
        );
    }
}

#[cfg(test)]
mod portal_reveal_render_tests {
    use super::super::draw_cmds::{PortalTileStreamReveal, derive_word_breakpoints};
    use super::super::easing::{Easing, StreamFadeRamp};
    use super::apply_portal_reveal_fade;
    use crate::markdown::{ParsedMarkdown, StyleAttr, StyledSpan};
    use crate::text::TextItem;
    use std::sync::Arc;

    // resize font-scale clamp math (pure — no GPU).
    #[test]
    fn scale_portal_font_px_scales_and_clamps() {
        use super::scale_portal_font_px;
        // Grow: base * scale, within the legible range.
        assert!((scale_portal_font_px(16.0, 1.5, 9.0, 48.0) - 24.0).abs() < 1e-4);
        // Grow past the max clamps to max.
        assert!((scale_portal_font_px(16.0, 10.0, 9.0, 48.0) - 48.0).abs() < 1e-4);
        // Shrink past the min clamps to min (spec: font holds at the floor).
        assert!((scale_portal_font_px(16.0, 0.1, 9.0, 48.0) - 9.0).abs() < 1e-4);
        // Scale exactly 1.0 returns the base untouched (adapter font).
        assert!((scale_portal_font_px(16.0, 1.0, 9.0, 48.0) - 16.0).abs() < 1e-4);
        // Inverted (min, max) pair is tolerated (no clamp panic).
        assert!((scale_portal_font_px(16.0, 2.0, 48.0, 9.0) - 32.0).abs() < 1e-4);
    }
    use tze_hud_scene::types::{FontFamily, Rect, Rgba, TextAlign, TextMarkdownNode, TextOverflow};

    /// Build a cached markdown `TextItem` whose laid-out text == `plain`, with a
    /// single bold span over the leading `bold_prefix` bytes.
    fn markdown_item(plain: &str, bold_prefix: usize) -> TextItem {
        let parsed = ParsedMarkdown {
            plain_text: Arc::from(plain),
            spans: vec![StyledSpan {
                start_byte: 0,
                end_byte: bold_prefix,
                attr: StyleAttr {
                    weight: Some(700),
                    ..StyleAttr::plain()
                },
            }],
            code_panels: vec![],
            list_items: vec![],
            thematic_breaks: vec![],
            links: vec![],
            code_blocks: vec![],
            line_height_multiplier: 1.4,
        };
        TextItem::from_text_markdown_cached(&markdown_node(plain), 0.0, 0.0, &parsed)
    }

    fn markdown_node(content: &str) -> TextMarkdownNode {
        TextMarkdownNode {
            content: content.into(),
            bounds: Rect::new(0.0, 0.0, 400.0, 300.0),
            font_size_px: 16.0,
            font_family: FontFamily::SystemSansSerif,
            color: Rgba::WHITE,
            background: None,
            alignment: TextAlign::Start,
            overflow: TextOverflow::Clip,
            color_runs: Box::default(),
        }
    }

    /// Alpha (0..=255) of the styled run covering `byte`, or `None` if uncovered.
    fn alpha_at(item: &TextItem, byte: usize) -> Option<u8> {
        color_at(item, byte).map(|color| color[3])
    }

    #[test]
    fn fade_dims_leading_segment_and_hides_unrevealed_tail() {
        let plain = "old new1 new2";
        let item = markdown_item(plain, 3); // "old" bold
        let start = super::super::draw_cmds::common_prefix_len("old ", plain);
        let bps = derive_word_breakpoints(plain, start);
        let reveal = PortalTileStreamReveal::new(plain.into(), start, bps);
        let ramp = StreamFadeRamp::new(Easing::Linear);

        let mut faded = item.clone();
        apply_portal_reveal_fade(&mut faded, &reveal, ramp);

        // Pre-existing prefix stays fully opaque AND keeps its bold weight.
        assert_eq!(alpha_at(&faded, 0), Some(255), "prefix must stay opaque");
        let prefix_run = faded
            .styled_runs
            .iter()
            .find(|r| r.start_byte == 0 && r.end_byte > 0)
            .unwrap();
        assert_eq!(prefix_run.weight, Some(700), "prefix style must survive");

        // Leading segment (first appended word) is dimmed at t=0 (alpha 0).
        assert_eq!(
            alpha_at(&faded, start),
            Some(0),
            "leading starts transparent"
        );
        // Not-yet-revealed tail word is fully hidden.
        assert_eq!(alpha_at(&faded, plain.len() - 1), Some(0), "tail hidden");
    }

    #[test]
    fn fade_alpha_increases_with_reveal_progress() {
        let plain = "x ab cd";
        let item = markdown_item(plain, 0);
        let bps = derive_word_breakpoints(plain, 0);
        let mut reveal = PortalTileStreamReveal::new(plain.into(), 0, bps);
        let ramp = StreamFadeRamp::new(Easing::Linear);

        let mut a = item.clone();
        apply_portal_reveal_fade(&mut a, &reveal, ramp);
        let alpha0 = alpha_at(&a, 0).unwrap();

        reveal.advance();
        reveal.advance();
        let mut b = item.clone();
        apply_portal_reveal_fade(&mut b, &reveal, ramp);
        let alpha1 = alpha_at(&b, 0).unwrap();

        assert!(
            alpha1 > alpha0,
            "leading-segment draw alpha must rise with reveal progress: {alpha1} > {alpha0}"
        );
    }

    #[test]
    fn settled_reveal_leaves_item_untouched() {
        let plain = "old new1 new2";
        let item = markdown_item(plain, 3);
        // A settled (fully-revealed) reveal must be a no-op: steady tiles render
        // identically to the no-reveal path (deliverable #3).
        let reveal = PortalTileStreamReveal::settled(plain.into());
        let ramp = StreamFadeRamp::default();

        let mut after = item.clone();
        apply_portal_reveal_fade(&mut after, &reveal, ramp);
        assert_eq!(
            format!("{:?}", item.styled_runs),
            format!("{:?}", after.styled_runs),
            "settled reveal must not alter styled runs"
        );
    }

    // ── Transcript-tail streaming cursor ──────────────────────────

    use super::{apply_tail_streaming_cursor, tail_cursor_glyph_range};
    use crate::text::markdown_node_tail_cursor_color;

    /// sRGB color of the styled run covering `byte`, or `None` if uncovered.
    fn color_at(item: &TextItem, byte: usize) -> Option<[u8; 4]> {
        item.styled_runs
            .iter()
            .rev()
            .find(|r| r.start_byte <= byte && byte < r.end_byte)
            .and_then(|r| r.color)
    }

    /// The cursor byte range is located on the LAID-OUT text and is multibyte /
    /// grapheme safe: it targets the LAST `▍`, spans exactly its 3 UTF-8 bytes,
    /// and never splits an adjacent multibyte glyph.
    #[test]
    fn tail_cursor_glyph_range_is_multibyte_safe() {
        // Multibyte content before the cursor; a trailing space then the glyph.
        let text = "héllo 世界 ▍";
        let (s, e) = tail_cursor_glyph_range(text).expect("glyph present");
        assert_eq!(&text[s..e], "▍", "range covers exactly the cursor glyph");
        assert_eq!(e - s, "▍".len(), "range is the glyph's 3 UTF-8 bytes");
        assert!(text.is_char_boundary(s) && text.is_char_boundary(e));
        // Absent glyph → None (quiesced tail).
        assert_eq!(tail_cursor_glyph_range("no cursor here"), None);
        // The LAST occurrence wins if the agent text itself contains a `▍`.
        let two = "a ▍ mid b ▍";
        let (s2, _) = tail_cursor_glyph_range(two).unwrap();
        assert_eq!(s2, two.rfind('▍').unwrap(), "targets the tail-most glyph");
    }

    /// `markdown_node_tail_cursor_color` recognizes ONLY a content-end zero-length
    /// marker (never the byte-0 sentinels) and returns its token color.
    #[test]
    fn tail_cursor_color_reads_content_end_marker_only() {
        use tze_hud_scene::types::TextColorRun;
        let mut node = markdown_node("some transcript ▍");
        let end = node.content.len() as u32;
        let accent = Rgba::new(0.2, 0.4, 0.8, 1.0);
        // Only the content-end marker should be picked up.
        node.color_runs = Box::from([
            TextColorRun {
                start_byte: 0,
                end_byte: 0,
                color: Rgba::WHITE,
            },
            TextColorRun {
                start_byte: end,
                end_byte: end,
                color: accent,
            },
        ]);
        assert_eq!(
            markdown_node_tail_cursor_color(&node),
            Some(crate::text::rgba_to_srgb_u8(accent)),
            "reads the content-end marker's token color"
        );
        // Without the content-end marker (only a byte-0 sentinel) → None.
        node.color_runs = Box::from([TextColorRun {
            start_byte: 0,
            end_byte: 0,
            color: accent,
        }]);
        assert_eq!(
            markdown_node_tail_cursor_color(&node),
            None,
            "a byte-0 sentinel is not the tail cursor"
        );
    }

    /// `apply_tail_streaming_cursor` recolors exactly the trailing cursor glyph in
    /// the accent, leaves surrounding text and pre-existing markdown styling
    /// untouched, and is a no-op when the glyph is absent.
    #[test]
    fn tail_cursor_recolors_only_the_glyph_and_preserves_styling() {
        let plain = "hello ▍"; // "hello" bold, then space + cursor glyph
        let item = markdown_item(plain, 5);
        let accent = [10u8, 20, 30, 255];

        let mut painted = item.clone();
        apply_tail_streaming_cursor(&mut painted, accent);

        let (cur_s, _) = tail_cursor_glyph_range(plain).unwrap();
        assert_eq!(
            color_at(&painted, cur_s),
            Some(accent),
            "cursor glyph takes the accent color"
        );
        // The bold prefix keeps its weight and does NOT take the accent.
        let prefix_run = painted
            .styled_runs
            .iter()
            .find(|r| r.start_byte == 0 && r.end_byte > 0)
            .unwrap();
        assert_eq!(prefix_run.weight, Some(700), "bold prefix weight survives");
        assert_ne!(color_at(&painted, 0), Some(accent), "prefix not recolored");

        // No glyph → untouched.
        let no_cursor = markdown_item("plain tail", 0);
        let mut same = no_cursor.clone();
        apply_tail_streaming_cursor(&mut same, accent);
        assert_eq!(
            format!("{:?}", no_cursor.styled_runs),
            format!("{:?}", same.styled_runs),
            "absent cursor is a no-op"
        );
    }
}

#[cfg(test)]
mod transcript_measure_tests {
    use super::clamp_transcript_measure;
    use crate::renderer::token_colors::resolve_transcript_max_measure_px;
    use std::collections::HashMap;

    #[test]
    fn transcript_measure_clamp_only_narrows_a_bounded_width() {
        for (width, cap, expected) in [
            (400.0, 0.0, 400.0),
            (400.0, 120.0, 120.0),
            (200.0, 640.0, 200.0),
            (300.0, 300.0, 300.0),
        ] {
            let actual = clamp_transcript_measure(width, cap);
            assert!((actual - expected).abs() < 1e-4, "width={width}, cap={cap}");
        }
    }

    #[test]
    fn resolve_transcript_measure_defaults_to_unbounded_without_a_valid_token() {
        const KEY: &str = "portal.transcript.max_measure_px";
        assert_eq!(resolve_transcript_max_measure_px(&HashMap::new()), 0.0);
        for (value, expected) in [
            ("640", 640.0),
            ("-1", 0.0),
            ("nan", 0.0),
            ("inf", 0.0),
            ("not-a-number", 0.0),
            ("", 0.0),
        ] {
            let map = HashMap::from([(KEY.into(), value.into())]);
            assert_eq!(
                resolve_transcript_max_measure_px(&map),
                expected,
                "{value:?}"
            );
        }
    }

    /// End-to-end wrap behavior (CPU shaping, no GPU): a transcript line shaped
    /// at the clamped measure wraps into MORE visual lines than at the full node
    /// width, while the unbounded (0) case shapes to the exact same line count as
    /// the full width — proving the clamp is what drives the tighter wrap and
    /// that `0` is a genuine no-regression pass-through.
    #[test]
    fn clamped_measure_wraps_tighter_than_full_width() {
        let mut fs = crate::fonts::bundled_font_system();
        let font_size_px = 16.0;
        let lhm = 1.4;
        let node_width = 400.0;
        let cap = 120.0;
        let line = "The quick brown fox jumps over the lazy dog near the \
                    riverbank at dawn every single morning without fail.";

        let mut lines_at = |measure: f32| {
            crate::text::composer_wrap_line_widths(&mut fs, line, measure, font_size_px, lhm).len()
        };
        let full = lines_at(node_width);
        let capped = lines_at(clamp_transcript_measure(node_width, cap));
        assert!(
            capped > full,
            "{cap}px cap should wrap into more lines than {node_width}px: {capped} vs {full}"
        );
        assert_eq!(lines_at(clamp_transcript_measure(node_width, 0.0)), full);
    }
}
