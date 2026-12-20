//! Zone rendering and zone layout methods for the compositor.

use std::collections::HashMap;

use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::*;

use super::Compositor;
use super::draw_cmds::TexturedDrawCmd;
use super::notification_style::NotificationStyle;
use super::token_colors::{
    is_alert_banner_zone, sort_alert_banner_indices, static_image_placeholder_color,
    zone_opacity_ceiling,
};
use crate::pipeline::RectVertex;
use crate::pipeline::rect_vertices;

impl Compositor {
    /// Emit a cached static image draw cmd, or return the themed placeholder backdrop.
    #[allow(clippy::too_many_arguments)]
    fn static_image_or_placeholder(
        &self,
        record: &ZonePublishRecord,
        resource_id: ResourceId,
        layer: LayerAttachment,
        rect: Rect,
        opacity: f32,
        zone_tokens: &HashMap<String, String>,
        textured_cmds: &mut Vec<TexturedDrawCmd>,
    ) -> Option<Rgba> {
        let (source, cache) = if let Some(proof) = &record.resident_raster {
            (
                super::draw_cmds::ImageSource::Resident {
                    proof: proof.clone(),
                    layer,
                },
                &self.resident_image_texture_cache,
            )
        } else {
            (
                super::draw_cmds::ImageSource::Generic,
                &self.image_texture_cache,
            )
        };
        if cache.contains_key(&resource_id) {
            textured_cmds.push(TexturedDrawCmd {
                source,
                resource_id,
                x: rect.x,
                y: rect.y,
                w: rect.width,
                h: rect.height,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                tint: [1.0, 1.0, 1.0, opacity],
            });
            None
        } else {
            Some(static_image_placeholder_color(zone_tokens))
        }
    }

    /// Render zone content backdrop quads driven by `RenderingPolicy`.
    #[cfg(test)]
    pub(super) fn render_zone_content(
        &self,
        scene: &tze_hud_scene::graph::SceneGraph,
        vertices: &mut Vec<RectVertex>,
        textured_cmds: &mut Vec<TexturedDrawCmd>,
        sw: f32,
        sh: f32,
        only_layer: Option<LayerAttachment>,
    ) {
        self.render_zone_content_at(
            scene,
            vertices,
            textured_cmds,
            (sw, sh),
            only_layer,
            self.animation_now(),
        );
    }

    pub(super) fn render_zone_content_at(
        &self,
        scene: &tze_hud_scene::graph::SceneGraph,
        vertices: &mut Vec<RectVertex>,
        textured_cmds: &mut Vec<TexturedDrawCmd>,
        viewport: (f32, f32),
        only_layer: Option<LayerAttachment>,
        now: std::time::Instant,
    ) {
        let (sw, sh) = viewport;
        if !scene.zones_shown() {
            return;
        }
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
            // Layer filter: skip zones that don't match the requested layer.
            if let Some(required_layer) = only_layer {
                if zone_def.layer_attachment != required_layer {
                    continue;
                }
            }
            let (x, y, w, h) =
                self.stack_geometry(&stack, &scene.effective_zone_geometry(zone_def), sw, sh);

            let policy = self.stack_policy(&zone_def.rendering_policy, &stack);
            let policy = policy.as_ref();

            // Zones with backdrop_radius use the SDF rounded-rect pipeline instead.
            // Skip flat-rect backdrop emission for those zones; collect_all_rounded_rect_cmds
            // handles their backdrops separately in encode_rounded_rect_pass.
            let use_rounded_rect = self.degradation_policy.level
                < tze_hud_scene::DegradationLevel::Simplified
                && policy.backdrop_radius.is_some_and(|r| r > 0.0);

            // A zone's own fill/image never exceeds this (ambient-background).
            let ceiling = zone_opacity_ceiling(zone_name, zone_tokens);

            // Determine current animation opacity for this zone.
            let anim_opacity =
                if self.degradation_policy.level >= tze_hud_scene::DegradationLevel::Simplified {
                    1.0
                } else {
                    self.zone_animation_states
                        .get(zone_name)
                        .map(|s| s.current_opacity_at(now))
                        .unwrap_or(1.0)
                };

            match zone_def.contention_policy {
                ContentionPolicy::Stack { .. } => {
                    // Slot geometry is computed once by zone_slot_layout and shared
                    // with collect_text_items / collect_all_rounded_rect_cmds.
                    let layout =
                        self.zone_slot_layout_for_stack(scene, &stack, policy, (y, w, h), sh);

                    for (pub_idx, card) in layout.iter_visible(Rect::new(x, y, w, h)) {
                        let record = &publishes[pub_idx];
                        let (x, slot_y, w, effective_slot_h) =
                            (card.x, card.y, card.width, card.height);

                        // Per-publication fade-out opacity (1.0 when no fade active).
                        let pub_opacity = self.pub_opacity_at(zone_name, record, now);
                        // Combined opacity: zone animation × per-publication fade.
                        let combined_opacity = (anim_opacity * pub_opacity).clamp(0.0, 1.0);

                        let is_notification_content =
                            matches!(&record.content, ZoneContent::Notification(_));
                        let backdrop_rgba: Option<Rgba> = match &record.content {
                            ZoneContent::SolidColor(rgba) => Some(*rgba),
                            ZoneContent::StaticImage(resource_id) => {
                                let img_opacity = (anim_opacity
                                    * self.pub_opacity_at(zone_name, record, now))
                                .clamp(0.0, ceiling);
                                self.static_image_or_placeholder(
                                    record,
                                    *resource_id,
                                    zone_def.layer_attachment,
                                    Rect::new(x, slot_y, w, effective_slot_h),
                                    img_opacity,
                                    zone_tokens,
                                    textured_cmds,
                                )
                            }
                            ZoneContent::Notification(n) => policy.backdrop.map(|_| {
                                NotificationStyle::for_zone(zone_name, zone_tokens, policy)
                                    .tone(n.urgency)
                                    .fill
                            }),
                            _ => policy.backdrop,
                        };

                        if let Some(mut rgba) = backdrop_rgba {
                            // For non-notification content: apply policy backdrop_opacity.
                            // For Notification content opacity is already set by the
                            // card style above; skip policy override.
                            if !is_notification_content {
                                if let Some(opacity) = policy.backdrop_opacity {
                                    rgba.a = opacity.clamp(0.0, 1.0);
                                }
                            }
                            // Fill, placeholder or policy opacity: never above the
                            // zone's ceiling (ambient-background).
                            rgba.a = rgba.a.min(ceiling);
                            rgba.a *= combined_opacity;
                            // Skip flat-rect emission for rounded zones — handled by the SDF pass.
                            if !use_rounded_rect {
                                vertices.extend_from_slice(&rect_vertices(
                                    x,
                                    slot_y,
                                    w,
                                    effective_slot_h,
                                    sw,
                                    sh,
                                    self.gpu_color(rgba),
                                ));
                            }
                        }

                        // Action buttons are SDF commands drawn after the backdrop
                        // (`collect_all_rounded_rect_cmds`): a flat fill here would
                        // sit under a rounded Chrome-layer backdrop.

                        // Notification icon: emit a textured draw command for the icon
                        // left-aligned inside the slot, vertically centred.
                        // Renders only when: icon is a valid hex ResourceId AND the
                        // texture is cached.  Falls back to text-only (no icon) otherwise.
                        if let ZoneContent::Notification(payload) = &record.content {
                            let agent_icon = super::icon::parse_notification_icon(&payload.icon)
                                .is_some_and(|id| self.image_texture_cache.contains_key(&id));
                            if let Some(icon_id) =
                                super::icon::parse_notification_icon(&payload.icon)
                            {
                                if self.image_texture_cache.contains_key(&icon_id) {
                                    // At the padding, centred on the text block
                                    // (cards and banners alike).
                                    let icon =
                                        NotificationStyle::for_zone(zone_name, zone_tokens, policy)
                                            .icon_bounds(
                                                x,
                                                slot_y,
                                                !payload.title.is_empty(),
                                                record.caption.as_deref(),
                                            );
                                    let (icon_x, icon_y, size) = (icon.x, icon.y, icon.width);
                                    textured_cmds.push(TexturedDrawCmd {
                                        source: super::draw_cmds::ImageSource::Generic,
                                        resource_id: icon_id,
                                        x: icon_x,
                                        y: icon_y,
                                        w: size,
                                        h: size,
                                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                                        tint: [1.0, 1.0, 1.0, combined_opacity],
                                    });
                                }
                            }
                            if !payload.blocks.is_empty()
                                && let Some(img_id) = record.content.image_resource_id()
                            {
                                let style =
                                    NotificationStyle::for_zone(zone_name, zone_tokens, policy);
                                let usable_h = (super::stack_display_bottom_in(
                                    &self.display_layout,
                                    &stack,
                                    sh,
                                ) - y)
                                    .max(1.0);
                                let actions = self.notification_layouts.borrow_mut().resolve(
                                    zone_tokens,
                                    zone_name,
                                    record,
                                    policy,
                                    w,
                                );
                                let (x_off, y_off, content_w, max_blocks_h, first_right_inset) =
                                    super::block_layout::notification_blocks_origin_and_budget(
                                        &style,
                                        payload,
                                        record.caption.as_deref(),
                                        w,
                                        agent_icon,
                                        actions.reserve(),
                                        usable_h,
                                        sh,
                                    );
                                let img_size = super::block_layout::record_image_size(record);
                                let block_layout =
                                    self.notification_layouts.borrow_mut().resolve_blocks(
                                        zone_tokens,
                                        zone_name,
                                        record.publication_id,
                                        None,
                                        &payload.blocks,
                                        content_w,
                                        max_blocks_h,
                                        img_size,
                                        Some(
                                            tze_hud_scene::blocks::DEFAULT_NOTIFICATION_IMAGE_MAX_HEIGHT_DP,
                                        ),
                                        first_right_inset,
                                    );
                                super::block_layout::emit_block_images(
                                    &block_layout,
                                    x + x_off,
                                    slot_y + y_off,
                                    combined_opacity,
                                    record,
                                    zone_def.layer_attachment,
                                    self.resident_image_texture_cache.contains_key(&img_id),
                                    textured_cmds,
                                );
                            }
                        }
                    }
                }
                ContentionPolicy::MergeByKey { .. }
                | ContentionPolicy::LatestWins
                | ContentionPolicy::Replace => {
                    // For MergeByKey and single-publish policies: render a single backdrop
                    // for the zone using the latest publication's content type.
                    let latest = &publishes[publishes.len() - 1];
                    let subtitle_pill = if zone_name == "subtitle"
                        && let ZoneContent::StreamText(text) = &latest.content
                    {
                        let Some(pill) =
                            self.subtitle_layout(zone_name, text, policy, Rect::new(x, y, w, h))
                        else {
                            continue;
                        };
                        Some(pill)
                    } else {
                        None
                    };
                    // Status-bar content draws as a pill hugging its entries; with no
                    // entries nothing is drawn at all.
                    let card = self.status_bar_card(
                        zone_name,
                        publishes,
                        zone_def.contention_policy,
                        policy,
                        Rect::new(x, y, w, h),
                    );
                    if card.is_none() && matches!(&latest.content, ZoneContent::StatusBar(_)) {
                        continue;
                    }
                    let (x, y, w, h) = card.as_ref().map_or((x, y, w, h), |c| {
                        (c.rect.x, c.rect.y, c.rect.width, c.rect.height)
                    });
                    let is_notification_content =
                        matches!(&latest.content, ZoneContent::Notification(_));
                    let backdrop_rgba: Option<Rgba> = match &latest.content {
                        ZoneContent::SolidColor(rgba) => Some(*rgba),
                        ZoneContent::StaticImage(resource_id) => self.static_image_or_placeholder(
                            latest,
                            *resource_id,
                            zone_def.layer_attachment,
                            Rect::new(x, y, w, h),
                            anim_opacity.clamp(0.0, ceiling),
                            zone_tokens,
                            textured_cmds,
                        ),
                        ZoneContent::StatusBar(_) => card.as_ref().map(|c| c.style.fill),
                        ZoneContent::Notification(n) => policy.backdrop.map(|_| {
                            NotificationStyle::for_zone(zone_name, zone_tokens, policy)
                                .tone(n.urgency)
                                .fill
                        }),
                        ZoneContent::BlockCard(payload) => {
                            if let Some(img_id) = payload.image_resource_id() {
                                let style =
                                    super::block_layout::BlockCardStyle::resolve(zone_tokens);
                                let (ix, iy, iw, ih) =
                                    super::block_layout::pip_block_card_inner_box(
                                        Rect::new(x, y, w, h),
                                        &style,
                                    );
                                let img_size = super::block_layout::record_image_size(latest);
                                let block_layout =
                                    self.notification_layouts.borrow_mut().resolve_blocks(
                                        zone_tokens,
                                        zone_name,
                                        latest.publication_id,
                                        payload.title.as_deref(),
                                        &payload.blocks,
                                        iw,
                                        ih,
                                        img_size,
                                        None,
                                        0.0,
                                    );
                                super::block_layout::emit_block_images(
                                    &block_layout,
                                    ix,
                                    iy,
                                    anim_opacity.clamp(0.0, ceiling),
                                    latest,
                                    zone_def.layer_attachment,
                                    self.resident_image_texture_cache.contains_key(&img_id),
                                    textured_cmds,
                                );
                            }
                            None
                        }
                        _ => policy.backdrop,
                    };

                    if let Some(mut rgba) = backdrop_rgba {
                        // For non-notification content: apply policy backdrop_opacity.
                        // For Notification content opacity is already set by the
                        // card style above; skip policy override.
                        if !is_notification_content && card.is_none() {
                            if let Some(opacity) = policy.backdrop_opacity {
                                rgba.a = opacity.clamp(0.0, 1.0);
                            }
                        }
                        // Fill, placeholder or policy opacity: never above the
                        // zone's ceiling (ambient-background).
                        rgba.a = rgba.a.min(ceiling);
                        // Apply zone animation opacity.
                        rgba.a *= anim_opacity.clamp(0.0, 1.0);

                        // Skip flat-rect emission for rounded zones — handled by the SDF pass.
                        if !card.as_ref().map_or(use_rounded_rect, |c| {
                            c.style.radius > 0.0
                                && self.degradation_policy.level
                                    < tze_hud_scene::DegradationLevel::Simplified
                        }) {
                            vertices.extend_from_slice(&rect_vertices(
                                x,
                                y,
                                w,
                                h,
                                sw,
                                sh,
                                self.gpu_color(rgba),
                            ));
                        }
                    }

                    // Match the normal SDF composition: optional whole-zone
                    // contrast first, content-hugging pill on top. Simplified
                    // rendering drops corners/hairline and makes fills opaque,
                    // while preserving the layer order.
                    if self.degradation_policy.level >= tze_hud_scene::DegradationLevel::Simplified
                        && let Some(pill) = subtitle_pill
                        && pill.style.fill.a > 0.0
                    {
                        let mut fill = pill.style.fill;
                        fill.a *= anim_opacity;
                        vertices.extend_from_slice(&rect_vertices(
                            pill.rect.x,
                            pill.rect.y,
                            pill.rect.width,
                            pill.rect.height,
                            sw,
                            sh,
                            self.gpu_color(fill),
                        ));
                    }

                    // Notification icon for LatestWins/MergeByKey/Replace zones.
                    if let ZoneContent::Notification(payload) = &latest.content {
                        if let Some(icon_id) = super::icon::parse_notification_icon(&payload.icon) {
                            if self.image_texture_cache.contains_key(&icon_id) {
                                let style =
                                    NotificationStyle::for_zone(zone_name, zone_tokens, policy);
                                let size = style.icon_size;
                                let eff_opacity = anim_opacity.clamp(0.0, 1.0);
                                textured_cmds.push(TexturedDrawCmd {
                                    source: super::draw_cmds::ImageSource::Generic,
                                    resource_id: icon_id,
                                    x: x + style.padding_h,
                                    y: y + (h - size) * 0.5,
                                    w: size,
                                    h: size,
                                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                                    tint: [1.0, 1.0, 1.0, eff_opacity],
                                });
                            }
                        }
                    }

                    // Explicit owner icons share the measured horizontal entry positions.
                    if let Some(card) = card.as_ref() {
                        let icon = card.style.icon;
                        for entry in &card.entries {
                            let Some(svg_path) = &entry.icon else {
                                continue;
                            };
                            let resource_id = ResourceId::of(svg_path.as_bytes());
                            if !self.image_texture_cache.contains_key(&resource_id) {
                                continue;
                            }
                            textured_cmds.push(TexturedDrawCmd {
                                source: super::draw_cmds::ImageSource::Generic,
                                resource_id,
                                x: card.rect.x + entry.x,
                                y: card.rect.y + (card.rect.height - icon) * 0.5,
                                w: icon,
                                h: icon,
                                uv_rect: [0.0, 0.0, 1.0, 1.0],
                                tint: [1.0, 1.0, 1.0, anim_opacity.clamp(0.0, 1.0)],
                            });
                        }
                        let mut divider = card.style.outline;
                        divider.a *= anim_opacity;
                        for rect in card.dividers() {
                            vertices.extend_from_slice(&rect_vertices(
                                rect.x,
                                rect.y,
                                rect.width,
                                rect.height,
                                sw,
                                sh,
                                self.gpu_color(divider),
                            ));
                        }
                    }
                }
            }
        }

        // Debug zone tints (--debug-zones), emitted once on Chrome or unfiltered pass.
        let emit_debug_tints =
            self.debug_zone_tints && matches!(only_layer, None | Some(LayerAttachment::Chrome));
        if emit_debug_tints {
            const A: f32 = 0.001;
            vertices.extend_from_slice(&rect_vertices(
                0.0,
                0.0,
                sw,
                sh,
                sw,
                sh,
                [0.0, 0.0, 0.0, A],
            ));

            // Rainbow palette for zone tints (1% opacity, premultiplied).
            const ZA: f32 = 0.005;
            let palette: &[[f32; 4]] = &[
                [1.0 * ZA, 0.2 * ZA, 0.2 * ZA, ZA], // red
                [1.0 * ZA, 0.6 * ZA, 0.1 * ZA, ZA], // orange
                [1.0 * ZA, 1.0 * ZA, 0.2 * ZA, ZA], // yellow
                [0.2 * ZA, 0.9 * ZA, 0.2 * ZA, ZA], // green
                [0.2 * ZA, 0.6 * ZA, 1.0 * ZA, ZA], // blue
                [0.7 * ZA, 0.3 * ZA, 1.0 * ZA, ZA], // violet
            ];
            for (idx, (zone_name, zone_def)) in scene.zone_registry.zones.iter().enumerate() {
                let color = palette[idx % palette.len()];
                let (x, y, w, h) =
                    self.zone_geometry(zone_name, &scene.effective_zone_geometry(zone_def), sw, sh);
                vertices.extend_from_slice(&rect_vertices(x, y, w, h, sw, sh, color));
            }
        }
    }

    /// Compute the per-slot height for a non-Notification Stack item (e.g.
    /// `StreamText`), driven by `space.xs`, `space.s`, and `type.body.m.*`.
    pub(crate) fn stack_slot_height(
        policy: &RenderingPolicy,
        tokens: &HashMap<String, String>,
    ) -> f32 {
        let gap = super::notification_style::dp(tokens, "space.xs");
        let default_size = super::notification_style::dp(tokens, "type.body.m.size");
        let default_line = super::notification_style::dp(tokens, "type.body.m.line_height");
        let line_height = match policy.font_size_px {
            Some(sz) => {
                let ratio = if default_size > 0.0 {
                    default_line / default_size
                } else {
                    1.0
                };
                sz.clamp(6.0, 200.0) * ratio
            }
            None => default_line.max(default_size.clamp(6.0, 200.0)),
        };
        let margin_v = policy
            .margin_vertical
            .or(policy.margin_px)
            .unwrap_or_else(|| super::notification_style::dp(tokens, "space.s"));
        (line_height + 2.0 * margin_v + gap).max(1.0)
    }

    /// Resolve changed publications before the first slot/animation/draw read,
    /// using the rasterizer's actual font database (including uploaded fonts).
    pub(super) fn prime_notification_layouts(&mut self, scene: &SceneGraph, sw: f32, sh: f32) {
        let Some(rasterizer) = self.text_rasterizer.as_mut() else {
            return;
        };
        let mut cache = self.notification_layouts.borrow_mut();
        cache.retain(scene);
        for stack in super::zone_stacks_in(&self.display_layout, scene) {
            let (name, records) = (stack.name, &*stack.publishes);
            let Some(zone) = scene.zone_registry.zones.get(name) else {
                continue;
            };
            let tokens = tze_hud_config::tokens::for_zone(&self.token_map, &stack.token_key());
            let policy = super::policy_for_stack(&zone.rendering_policy, &self.token_map, &stack);
            let policy = policy.as_ref();
            let (_, _, width, _) = super::stack_geometry_in(
                &self.display_layout,
                &stack,
                &scene.effective_zone_geometry(zone),
                sw,
                sh,
            );
            // Banner actions occupy the inset card, matching every slot and
            // draw consumer. Priming at zone width would immediately discard
            // this live-font descriptor for a narrower fallback layout.
            let width = if is_alert_banner_zone(name) {
                let style = NotificationStyle::for_zone(name, &tokens, policy);
                (width - 2.0 * style.margin).max(1.0)
            } else {
                width
            };
            for record in records {
                cache.resolve_with_fonts(
                    &tokens,
                    name,
                    record,
                    policy,
                    width,
                    Some(rasterizer.font_system_mut()),
                );
                if let Some(reply) = &scene.overlay.notification_reply
                    && reply.publication_id == record.publication_id
                {
                    let card_style = NotificationStyle::for_zone(name, &tokens, policy);
                    let urgency = match &record.content {
                        ZoneContent::Notification(n) => n.urgency,
                        _ => 1,
                    };
                    let r_style =
                        super::notification_reply::reply_style(name, &tokens, policy, urgency);
                    let clip_w = ((width - 2.0 * card_style.padding_h).max(1.0)
                        - 2.0 * r_style.chrome.content_inset_px)
                        .max(1.0);
                    let (displayed_text, _, _, preedit_range) =
                        super::notification_reply::displayed_reply(
                            reply,
                            scene.overlay.notification_reply_preedit.as_ref(),
                        );
                    cache.reply_layout(
                        &tokens,
                        &displayed_text,
                        clip_w,
                        &r_style,
                        Some(rasterizer.font_system_mut()),
                    );
                    if preedit_range.is_some() {
                        cache.reply_layout(
                            &tokens,
                            &reply.text,
                            clip_w,
                            &r_style,
                            Some(rasterizer.font_system_mut()),
                        );
                    }
                }
            }
        }
    }

    pub(super) fn notification_action_layout(
        &self,
        scene: &SceneGraph,
        zone: &str,
        record: &ZonePublishRecord,
        policy: &RenderingPolicy,
        width: f32,
        reply_height: Option<f32>,
    ) -> super::notification_layout::NotificationActionLayout {
        let tokens = self.zone_tokens(zone);
        self.notification_layouts
            .borrow_mut()
            .resolve(tokens, zone, record, policy, width)
            .with_reply_height(scene, record, reply_height)
    }

    pub(super) fn zone_slot_layout_for_stack(
        &self,
        scene: &SceneGraph,
        stack: &super::ZoneStack<'_>,
        policy: &RenderingPolicy,
        (y, w, h): (f32, f32, f32),
        sh: f32,
    ) -> super::ZoneSlotLayout {
        let usable_h =
            (super::stack_display_bottom_in(&self.display_layout, stack, sh) - y).max(1.0);
        Self::zone_slot_layout_with_tokens(
            self.zone_tokens(stack.name),
            scene,
            stack.name,
            &stack.publishes,
            policy,
            (w, h, usable_h, sh),
            &self.notification_layouts,
        )
    }

    /// Authoritative [`ZoneSlotLayout`] for a Stack zone.
    pub(super) fn zone_slot_layout(
        &self,
        scene: &SceneGraph,
        zone_name: &str,
        publishes: &[ZonePublishRecord],
        policy: &RenderingPolicy,
        zh: f32,
        zw: f32,
    ) -> super::ZoneSlotLayout {
        let display_h = scene.display_area.height.max(zh);
        Self::zone_slot_layout_with_tokens(
            self.zone_tokens(zone_name),
            scene,
            zone_name,
            publishes,
            policy,
            (zw, zh, display_h, display_h),
            &self.notification_layouts,
        )
    }

    /// The order a stack draws (and tabs through) its publications.
    pub(super) fn stack_order(
        scene: &SceneGraph,
        zone_name: &str,
        publishes: &[ZonePublishRecord],
    ) -> Vec<usize> {
        if is_alert_banner_zone(zone_name) {
            sort_alert_banner_indices(publishes)
        } else {
            // A spared question must stay reachable when the bounded zone
            // cannot draw every retained card. Keep newest-first within each
            // group and use the same answered/expiry predicate as admission.
            let mut indices: Vec<_> = (0..publishes.len()).rev().collect();
            // Evaluate expiry once per card so its key cannot change mid-sort.
            indices.sort_by_cached_key(|&index| !scene.is_unanswered_question(&publishes[index]));
            indices
        }
    }

    /// [`Self::zone_slot_layout`] without a compositor, so GPU-free hit-region
    /// population lays slots out with the exact same function as drawing.
    pub(super) fn zone_slot_layout_with_tokens(
        token_map: &HashMap<String, String>,
        scene: &SceneGraph,
        zone_name: &str,
        publishes: &[ZonePublishRecord],
        policy: &RenderingPolicy,
        size: (f32, f32, f32, f32),
        layouts: &std::cell::RefCell<super::notification_layout::NotificationLayoutCache>,
    ) -> super::ZoneSlotLayout {
        let (zw, zh, usable_zone_h, display_h) = size;
        let usable_zone_h = usable_zone_h.max(1.0);
        let display_h = display_h.max(1.0);
        let ordered_indices = Self::stack_order(scene, zone_name, publishes);
        let ordered_refs: Vec<&ZonePublishRecord> =
            ordered_indices.iter().map(|&i| &publishes[i]).collect();
        // Every notification (card or banner) sizes from its style; other
        // content takes a single-line stack slot.
        let style = NotificationStyle::for_zone(zone_name, token_map, policy);
        let card_w = (zw - 2.0 * style.margin).max(1.0);
        let mut slot_heights = Vec::with_capacity(ordered_refs.len());
        let mut slot_offsets = Vec::with_capacity(ordered_refs.len());
        let mut reply_field = None;
        let mut acc = style.margin;
        for record in &ordered_refs {
            slot_offsets.push(acc);
            let slot_h = match &record.content {
                ZoneContent::Notification(n) => {
                    let actions = layouts
                        .borrow_mut()
                        .resolve(token_map, zone_name, record, policy, card_w);
                    let base_card_h = if n.blocks.is_empty() {
                        style.text_block_height(!n.title.is_empty())
                            + style.caption_height(record.caption.as_deref())
                            + style.progress_reserve(n)
                            + actions.reserve()
                    } else {
                        let agent_icon = super::icon::parse_notification_icon(&n.icon)
                            .is_some_and(|id| scene.registered_resources.contains_key(&id));
                        let (_, y_off, content_w, max_blocks_h, first_right_inset) =
                            super::block_layout::notification_blocks_origin_and_budget(
                                &style,
                                n,
                                record.caption.as_deref(),
                                card_w,
                                agent_icon,
                                actions.reserve(),
                                usable_zone_h,
                                display_h,
                            );
                        let img_size = super::block_layout::record_image_size(record);
                        let block_layout = layouts.borrow_mut().resolve_blocks(
                            token_map,
                            zone_name,
                            record.publication_id,
                            None,
                            &n.blocks,
                            content_w,
                            max_blocks_h,
                            img_size,
                            Some(tze_hud_scene::blocks::DEFAULT_NOTIFICATION_IMAGE_MAX_HEIGHT_DP),
                            first_right_inset,
                        );
                        let max_card_h = usable_zone_h.min((0.55 * display_h).max(1.0)).max(1.0);
                        (y_off + block_layout.total_height + actions.reserve() + style.padding_v)
                            .max(style.padding_v * 2.0 + style.dismiss_size)
                            .min(max_card_h)
                    };
                    if let Some(reply) = scene.overlay.notification_reply.as_ref().filter(|r| {
                        r.publication_id == record.publication_id
                            && r.action_index < actions.heights.len()
                    }) {
                        let r_style = super::notification_reply::reply_style(
                            zone_name, token_map, policy, n.urgency,
                        );
                        let line_h = r_style.text.line_height.max(1.0);
                        let inset = r_style.chrome.content_inset_px;
                        let counter_h = r_style.counter_reserve(reply);
                        let clip_w =
                            ((card_w - 2.0 * actions.inset).max(1.0) - 2.0 * inset).max(1.0);
                        let (displayed_text, _, _, _) = super::notification_reply::displayed_reply(
                            reply,
                            scene.overlay.notification_reply_preedit.as_ref(),
                        );
                        let total_rows = layouts
                            .borrow_mut()
                            .reply_layout(token_map, &displayed_text, clip_w, &r_style, None)
                            .lines
                            .len()
                            .max(1);
                        let max_rows =
                            super::notification_reply::NOTIFICATION_REPLY_MAX_VISIBLE_ROWS;
                        let avail = (usable_zone_h - acc).max(0.0);
                        let min_card_h = actions.inset_bottom
                            + actions.rows_height()
                            + actions.gap
                            + line_h
                            + counter_h
                            + 2.0 * inset;
                        let fit = ((avail - base_card_h - actions.gap - counter_h - 2.0 * inset)
                            / line_h)
                            .floor()
                            .clamp(1.0, max_rows as f32) as usize;
                        let visible_rows = total_rows.clamp(1, max_rows).min(fit).max(1);
                        let field_h = visible_rows as f32 * line_h + counter_h + 2.0 * inset;
                        reply_field = Some((record.publication_id, visible_rows, field_h));
                        (base_card_h + actions.gap + field_h)
                            .min(avail.max(min_card_h))
                            .min(usable_zone_h)
                    } else {
                        base_card_h
                    }
                }
                _ => Self::stack_slot_height(policy, token_map),
            };
            slot_heights.push(slot_h);
            acc += slot_h + style.stack_gap;
        }
        let effective_h = if is_alert_banner_zone(zone_name) {
            slot_offsets
                .last()
                .zip(slot_heights.last())
                .map_or(0.0, |(offset, h)| offset + h)
        } else {
            let first_bottom = slot_offsets
                .first()
                .zip(slot_heights.first())
                .map_or(0.0, |(offset, h)| offset + h);
            let open_field_bottom = scene
                .overlay
                .notification_reply
                .as_ref()
                .and_then(|reply| {
                    ordered_refs
                        .iter()
                        .position(|record| record.publication_id == reply.publication_id)
                })
                .map_or(0.0, |index| slot_offsets[index] + slot_heights[index]);
            zh.max(first_bottom)
                .max(open_field_bottom)
                .min(usable_zone_h)
        };

        super::ZoneSlotLayout {
            ordered_indices,
            slot_heights,
            slot_offsets,
            inset: style.margin,
            effective_h,
            reply_field,
        }
    }

    /// Resolve a zone's geometry policy to pixel bounds (x, y, w, h).
    pub(super) fn resolve_zone_geometry(
        policy: &GeometryPolicy,
        sw: f32,
        sh: f32,
    ) -> (f32, f32, f32, f32) {
        tze_hud_scene::resolve_zone_geometry(policy, sw, sh)
    }
}
