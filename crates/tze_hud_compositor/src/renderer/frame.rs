use std::borrow::Cow;

use super::*;
use crate::display::FrameTarget;
use crate::pipeline::{RoundedRectBorder, RoundedRectClip};
use crate::vector_primitives::VectorPrimitiveBatches;

/// How [`Compositor::present_windowed_display`] synchronizes with the GPU queue
/// after submission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PresentSyncMode {
    /// Block until GPU execution completes (`Maintain::Wait`). Required for
    /// headless/readback targets and CPU software adapters (`llvmpipe`/`WARP`).
    #[default]
    Wait,
    /// Poll without blocking (`Maintain::Poll`) so hardware swapchains can
    /// pipeline frames behind `SwapchainSlot`'s `desired_maximum_frame_latency`.
    NonBlocking,
}

#[derive(PartialEq, Eq)]
struct PreparedKey {
    build_generation: u64,
    display: Option<String>,
    target: (u32, u32, u32, u32, bool),
    include_panel: bool,
    overlay_mode: bool,
    degradation_level: DegradationLevel,
}

/// Retained glyphon-prepared inputs for single-target cached build replay.
pub(super) struct PreparedEncodeCache {
    key: PreparedKey,
    inputs: EncodeInputs,
    render_menu_text: bool,
    render_widget_text: bool,
}

/// One display window's view of a [`WindowedFrameBuild`], in that window's
/// pixel / NDC space (see [`Compositor::target_view`]).
struct TargetView<'a> {
    width: u32,
    height: u32,
    vertices: Cow<'a, [RectVertex]>,
    textured_cmds: Cow<'a, [TexturedDrawCmd]>,
    vector_primitives: Cow<'a, VectorPrimitiveBatches>,
    callout_vectors: Cow<'a, VectorPrimitiveBatches>,
    callout_label_rr: Cow<'a, [RoundedRectDrawCmd]>,
    rr_background: Cow<'a, [RoundedRectDrawCmd]>,
    text_background: Cow<'a, [TextItem]>,
    tile_rr: Cow<'a, [Vec<RoundedRectDrawCmd>]>,
    tile_text: Cow<'a, [Vec<TextItem>]>,
    rr_content: Cow<'a, [RoundedRectDrawCmd]>,
    content_vectors: Cow<'a, VectorPrimitiveBatches>,
    rr_content_overlay: Cow<'a, [RoundedRectDrawCmd]>,
    text_content: Cow<'a, [TextItem]>,
    rr_post: Cow<'a, [RoundedRectDrawCmd]>,
    chrome_vectors: Cow<'a, VectorPrimitiveBatches>,
    rr_chrome_overlay: Cow<'a, [RoundedRectDrawCmd]>,
    text_chrome: Cow<'a, [TextItem]>,
    affordance_items: Cow<'a, [TextItem]>,
    affordance_rects: Cow<'a, [RoundedRectDrawCmd]>,
    card_items: Cow<'a, [TextItem]>,
    drag_handle_vertices: Cow<'a, [RectVertex]>,
    drag_highlight_cmds: Cow<'a, [RoundedRectDrawCmd]>,
    focus_ring_vertices: Cow<'a, [RectVertex]>,
    context_menu_cmds: Cow<'a, [RoundedRectDrawCmd]>,
    context_menu_text: Cow<'a, [TextItem]>,
    safe_mode_vertices: Cow<'a, [RectVertex]>,
    system_card_vertices: &'a [RectVertex],
    system_card_rounded_rects: Cow<'a, [RoundedRectDrawCmd]>,
    panel_here: bool,
    widget_quads: [&'a [crate::widget::WidgetDrawQuad]; 2],
    widget_gpu: [Option<&'a crate::widget_gpu::WidgetGpuDraws>; 2],
}

/// Final chrome already laid out in the chosen secondary's pixel space.
struct SecondaryPanel {
    display: Rect,
    vertices: Vec<RectVertex>,
    shapes: Vec<RoundedRectDrawCmd>,
    text: Vec<TextItem>,
}

fn hash_f32s(hasher: &mut impl std::hash::Hasher, values: &[f32]) {
    for v in values {
        hasher.write_u32(v.to_bits());
    }
}

/// Hash every pixel-affecting field of a [`TextItem`] without allocating.
/// Destructures exhaustively so new fields cannot be silently omitted.
fn hash_text_item(h: &mut impl std::hash::Hasher, item: &TextItem) {
    use std::hash::Hash;
    let TextItem {
        text,
        pixel_x,
        pixel_y,
        bounds_width,
        bounds_height,
        clip_pixel_x,
        clip_pixel_y,
        clip_bounds_width,
        clip_bounds_height,
        font_size_px,
        font_family,
        font_weight,
        color,
        alignment,
        overflow,
        outline_color,
        outline_width,
        opacity,
        color_runs,
        styled_runs,
        viewport,
        line_height_multiplier,
        prose_measure,
    } = item;
    text.hash(h);
    hash_f32s(
        h,
        &[
            *pixel_x,
            *pixel_y,
            *bounds_width,
            *bounds_height,
            *clip_pixel_x,
            *clip_pixel_y,
            *clip_bounds_width,
            *clip_bounds_height,
            *font_size_px,
            *opacity,
            *line_height_multiplier,
        ],
    );
    (
        std::mem::discriminant(font_family),
        font_weight,
        color,
        std::mem::discriminant(alignment),
        std::mem::discriminant(overflow),
        std::mem::discriminant(viewport),
        outline_color,
        outline_width.map(f32::to_bits),
    )
        .hash(h);
    if let Some(m) = prose_measure {
        m.width_px.to_bits().hash(h);
        m.code_lines.hash(h);
    }
    color_runs.len().hash(h);
    for crate::text::ColorRunItem {
        start_byte,
        end_byte,
        color,
    } in color_runs.iter()
    {
        (start_byte, end_byte, color).hash(h);
    }
    styled_runs.len().hash(h);
    for crate::text::StyledRunItem {
        start_byte,
        end_byte,
        weight,
        italic,
        monospace,
        color,
        background_color,
        size_scale,
        fill_line_width,
    } in styled_runs.iter()
    {
        (
            start_byte,
            end_byte,
            weight,
            italic,
            monospace,
            color,
            background_color,
            size_scale.map(f32::to_bits),
            fill_line_width,
        )
            .hash(h);
    }
}

/// Hash the triangles (3 vertices each) that touch the NDC viewport. A
/// triangle's bounding box is tested against `[-1, 1]²`; anything wholly off
/// this window contributes nothing.
fn hash_visible_triangles(hasher: &mut impl std::hash::Hasher, vertices: &[RectVertex]) {
    for tri in vertices.chunks(3) {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for v in tri {
            x0 = x0.min(v.position[0]);
            x1 = x1.max(v.position[0]);
            y0 = y0.min(v.position[1]);
            y1 = y1.max(v.position[1]);
        }
        if x1 < -1.0 || x0 > 1.0 || y1 < -1.0 || y0 > 1.0 {
            continue;
        }
        for v in tri {
            hash_f32s(hasher, &v.position);
            hash_f32s(hasher, &v.color);
        }
    }
}

/// All CPU-side, scene-free frame data produced under the scene lock by
/// [`Compositor::build_windowed_frame`] and consumed lock-free by
/// [`Compositor::present_windowed_frame`].
///
/// The windowed frame loop builds this value while holding the scene lock, then
/// DROPS the lock before calling `present_windowed_frame`, which performs the
/// vsync-blocking `acquire_frame()` + encode + submit + `device.poll(Wait)`.
/// Because every field here is owned (no `&SceneGraph` borrow survives), the
/// entire GPU present tail runs without the scene lock held — collapsing the
/// former ~full-refresh-interval lock hold (which starved the main-thread
/// interaction path's `spin_acquire` and dropped drag-move samples) down to the
/// cheap scene-read build phase.
pub struct WindowedFrameBuild {
    /// Monotonic compositor build generation, used to match cached glyphon prepares.
    build_generation: u64,
    /// Frame telemetry accumulated during the build (tile/node/lease counts,
    /// frame number). `present_windowed_frame` fills in the encode/submit/total
    /// timings and returns it.
    telemetry: FrameTelemetry,
    /// Surface dimensions this frame was built for.
    surf_w: u32,
    surf_h: u32,
    /// Flat-rect geometry (Background → tiles → Content → Chrome) and the vertex
    /// offsets just past Background and at the start of Chrome flat geometry.
    vertices: Vec<RectVertex>,
    bg_vertex_count: usize,
    tile_spans: Vec<TileVertexRange>,
    tiles_vertex_end: usize,
    chrome_vertex_start: usize,
    /// Textured image draw commands (composited above the color geometry).
    textured_cmds: Vec<TexturedDrawCmd>,
    /// GPU SDF vector primitives (area fills, arcs/rings/circles, capsule segments).
    vector_primitives: VectorPrimitiveBatches,
    /// Scene-free encode inputs (rounded-rect cmds + unprepared text). Each
    /// display window maps and glyphon-prepares its own view at present time.
    encode_sources: EncodeSources,
    /// Precomputed drag-handle chrome vertices.
    drag_handle_vertices: Vec<RectVertex>,
    /// Active-drag highlight borders, drawn just before the drag-handle pass.
    drag_highlight_cmds: Vec<RoundedRectDrawCmd>,
    /// Precomputed keyboard focus-ring chrome vertices.
    focus_ring_vertices: Vec<RectVertex>,
    /// Precomputed drag-handle reset context-menu SDF commands.
    context_menu_cmds: Vec<RoundedRectDrawCmd>,
    context_menu_text: Vec<TextItem>,
    /// System card backdrop quads (empty unless a card is set), or the control
    /// panel scrim while the panel is open; the very last pass, above the
    /// safe-mode overlay.
    system_card_vertices: Vec<RectVertex>,
    /// The control panel's rounded shapes (empty while it is closed), drawn in
    /// the same final pass.
    system_card_rounded_rects: Vec<RoundedRectDrawCmd>,
    /// How many leading `system_card_rounded_rects` are the closed panel
    /// notice's (0 while the panel is open).
    notice_shapes: usize,
    /// The panel occupies the primary's final chrome pass.
    panel_on_primary: bool,
    secondary_panel: Option<SecondaryPanel>,
    /// Precomputed per-instance widget draw quads.
    widgets: super::widgets::WidgetDraws,
    /// Card identities correlated with the completed per-display texture.
    notification_candidates: Vec<NotificationPresentation>,
    /// Wall-clock start of the frame, for the total frame-time telemetry.
    frame_start: std::time::Instant,
}

struct NotificationPresentation {
    id: tze_hud_scene::SceneId,
    bounds: Rect,
    needs_lookup: bool,
}

impl WindowedFrameBuild {
    pub fn build_generation(&self) -> u64 {
        self.build_generation
    }

    pub fn vector_primitives_mut(&mut self) -> &mut VectorPrimitiveBatches {
        &mut self.vector_primitives
    }

    pub fn with_vector_primitives(mut self, batches: VectorPrimitiveBatches) -> Self {
        self.vector_primitives = batches;
        self
    }

    pub fn dock_hover(&self) -> Option<&std::sync::Arc<super::DockHoverFrame>> {
        self.widgets.dock_hover()
    }

    /// Bind the compositor's just-built card geometry to this frame before
    /// releasing the scene lock. Only candidates with a caption can match.
    pub fn bind_notification_candidates(&mut self, scene: &SceneGraph) {
        self.notification_candidates = scene
            .overlay
            .notification_geometry
            .iter()
            .filter(|card| {
                card.has_window_caption && card.chosen.is_none() && card.state != "exiting"
            })
            .map(|card| NotificationPresentation {
                id: card.publication_id,
                bounds: card.bounds,
                needs_lookup: !scene
                    .overlay
                    .notification_go_to
                    .contains_key(&card.publication_id),
            })
            .collect();
    }

    fn notifications_in(
        &self,
        target: &FrameTarget,
    ) -> impl Iterator<Item = &NotificationPresentation> {
        let viewport = Rect::new(
            target.x,
            target.y,
            target.width as f32,
            target.height as f32,
        );
        self.notification_candidates
            .iter()
            .filter(move |card| card.bounds.intersects(&viewport))
    }
}

/// Exact GPU-operation outcome for one windowed present attempt.
///
/// These booleans are independent of the aggregate stage-success sentinel in
/// [`FrameTelemetry`]: an acquisition or queue submission remains an actual
/// operation even when a later operation in the stage fails.
pub struct WindowedPresentOutcome {
    pub telemetry: FrameTelemetry,
    /// True only when this build acquired a new surface texture. Reusing a
    /// pending texture before main-thread presentation is render work, not a
    /// second surface acquisition.
    pub surface_acquired: bool,
    pub gpu_submitted: bool,
    /// False when exact raster authority changed after signature prediction.
    pub signature_current: bool,
}

impl WindowedFrameBuild {
    /// Surface dimensions this frame was built for.
    pub fn size(&self) -> (u32, u32) {
        (self.surf_w, self.surf_h)
    }
}

#[cfg(test)]
impl WindowedFrameBuild {
    /// Total flat-rect vertices built this frame (test / diagnostic accessor).
    ///
    /// Exposed so a test can assert that [`Compositor::build_windowed_frame`]
    /// produces scene geometry WITHOUT ever acquiring the surface — the structural
    /// property that lets the windowed loop drop the scene lock before present.
    pub(crate) fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    /// Flat-rect geometry built for this frame (test / diagnostic accessor).
    ///
    /// Kept behind `cfg(test)` because callers must not reuse a frame build's
    /// private staging buffer in production.  Renderer regressions use this to
    /// verify that the first frame after a local reflow derives chrome from the
    /// same layout as its text pass.
    pub(crate) fn flat_rect_vertices(&self) -> &[RectVertex] {
        &self.vertices
    }

    /// Precomputed drag-handle chrome vertices this frame (test accessor).
    pub(crate) fn drag_handle_vertex_count(&self) -> usize {
        self.drag_handle_vertices.len()
    }

    /// Tile count recorded in this frame's telemetry (test accessor).
    pub(crate) fn tile_count(&self) -> u32 {
        self.telemetry.tile_count
    }
}

impl Compositor {
    /// Build the shared per-frame vertex / textured-command lists from the scene.
    ///
    /// Single source of truth for the scene→geometry stage shared by
    /// `render_frame` and `render_frame_headless`. It covers the
    /// canonical layer ordering (Background zones → tiles → Content zones →
    /// Chrome zones), the per-tile background / content / scroll-indicator /
    /// composer-overlay geometry, and the overlay-mode alpha-zeroing quad. The
    /// public render entry points keep their distinct encode tails (windowed
    /// present, headless readback + hit regions) and consume this shared body.
    ///
    /// All colors flow through [`gpu_color_raw`], which is identity outside
    /// overlay mode and applies the sRGB-premultiply transform inside it. This is
    /// correct for every call site: only the windowed path is ever in overlay
    /// mode, so the headless path sees the raw color unchanged — which
    /// is exactly what their hand-written predecessors did. (Unifying here also
    /// removes the previously-latent divergence where the windowed tile
    /// background went through `gpu_color_raw` but the headless copy did
    /// not — benign only because headless never set overlay mode.)
    ///
    /// Returns geometry and the Background-end/Chrome-start flat vertex offsets,
    /// so each layer's SDF can be interleaved by the shared GPU encoder.
    /// Also populates the `tile_count`,
    /// `node_count`, and `active_leases` telemetry fields.
    #[cfg(test)]
    pub(super) fn build_frame_vertices(
        &mut self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
        telemetry: &mut FrameTelemetry,
    ) -> (Vec<RectVertex>, Vec<TexturedDrawCmd>, usize, usize) {
        let (vertices, textured_cmds, bg_vertex_count, _, _, chrome_vertex_start) =
            self.build_frame_vertices_with_tiles(scene, sw, sh, telemetry);
        (
            vertices,
            textured_cmds,
            bg_vertex_count,
            chrome_vertex_start,
        )
    }

    pub(super) fn build_frame_vertices_with_tiles(
        &mut self,
        scene: &SceneGraph,
        sw: f32,
        sh: f32,
        telemetry: &mut FrameTelemetry,
    ) -> (
        Vec<RectVertex>,
        Vec<TexturedDrawCmd>,
        usize,
        Vec<TileVertexRange>,
        usize,
        usize,
    ) {
        let animation_now = self.animation_now();
        self.notification_keyboard_active = scene.overlay.notification_focus.is_some();
        self.prime_notification_layouts(scene, sw, sh);
        self.prime_subtitle_layout(scene, sw, sh);
        // Collect visible tiles, re-sorted with drag-z-order boost applied.
        let tiles = Self::sort_tiles_with_drag_boost(self.policy_visible_tiles(scene), scene);
        telemetry.tile_count = tiles.len() as u32;
        telemetry.node_count = scene.node_count() as u32;
        telemetry.active_leases = scene.leases.len() as u32;

        // Resolve every resize-sensitive local layout BEFORE any geometry reads
        // it.  The composer fill below and the later
        // text pass, must share one same-frame wrapped layout: reflowing only at
        // text collection would leave chrome one frame behind after a resize.
        // These are deliberately once-per-frame measurements, off the transcript
        // hot path.
        self.prime_composer_scroll_offset(scene);
        // resolve vertical-flow child offsets once per frame,
        // before the geometry + text passes read them. No-op for Absolute scenes.
        self.prime_vertical_flow_layout(scene);

        let mut vertices: Vec<RectVertex> = Vec::new();
        let mut textured_cmds: Vec<TexturedDrawCmd> = Vec::new();

        // In overlay mode, prepend a full-screen quad to zero out alpha.
        // No-op for the headless/chrome paths, which are never in overlay mode.
        if self.overlay_mode {
            vertices.extend_from_slice(&rect_vertices(
                0.0,
                0.0,
                sw,
                sh,
                sw,
                sh,
                [0.0, 0.0, 0.0, 0.0],
            ));
        }

        // ── Reclaim stale image textures before admitting this frame ─────────
        // Collect the complete current-frame guard set first, then evict only
        // allocations outside it. This creates headroom before cache admission
        // while ensuring a resource referenced by this frame is never freed.
        let mut image_refs = Self::scene_image_resource_ids(scene);
        image_refs.extend(Self::scene_icon_resource_ids(scene));
        self.evict_unused_image_textures(&image_refs);
        self.evict_unused_resident_image_textures(&Self::scene_resident_image_resource_ids(scene));

        // Ensure current-frame image/icon textures only after the safe eviction
        // pass, so class/aggregate reserve sees all reclaimable headroom.
        self.ensure_scene_image_textures(scene);
        self.ensure_scene_icon_textures(scene);

        // What the owner hid this frame: its animations schedule no frames.
        self.drawn_owner_hidden = scene.owner_hidden();
        // Update zone animation states (fade-in/fade-out) before rendering.
        // Must run before any render_zone_content call below.
        self.last_animation_frame_at = Some(animation_now);
        self.update_zone_animations_at(scene, animation_now);
        // portal transition: advance per-portal-tile fade animations
        // alongside zone animations. Folded in here so all three
        // render entry points share the single update site.
        self.update_portal_tile_animations_at(scene, animation_now);
        // Smooth scroll / animated follow-tail: advance the
        // per-portal-tile scroll smoothers once per frame, BEFORE the tile loop
        // and the later text/encode passes read displayed offsets via
        // `display_tile_scroll_offset`. No-op (snap) in headless mode.
        self.update_scroll_smoothing(scene);

        // ── Layer ordering: Background → Tiles → Content zones → Chrome zones ─
        // Background zones render first so agent tiles occlude them.
        self.render_zone_content_at(
            scene,
            &mut vertices,
            &mut textured_cmds,
            (sw, sh),
            Some(LayerAttachment::Background),
            animation_now,
        );

        // Capture the vertex count after Background zones so the caller can split
        // the flat-rect pass and interleave the Background SDF pass.
        let bg_vertex_count = vertices.len();

        // Resolve scroll-indicator tokens once per frame (not per tile) since
        // the token map does not change during the tile loop.
        let scroll_indicator_tokens = resolve_scroll_indicator_tokens(&self.token_map);
        // Resolve "jump to latest" pill tokens once per frame.
        // Resolve composer overlay tokens once per frame.
        let composer_overlay_tokens = resolve_composer_overlay_tokens(&self.token_map);
        let resize_grip = resolve_resize_grip_tokens(&self.token_map);
        let resize_resting = self.gpu_color_raw(resize_grip.mark_color(false));
        let resize_hover = self.gpu_color_raw(resize_grip.mark_color(true));
        let disconnect_badge = resolve_disconnect_badge_tokens(&self.token_map);
        let disconnect_color = self.gpu_color_raw(disconnect_badge.color);
        let disconnect_strip = self.gpu_color_raw(disconnect_badge.label_background);
        let close_target_id = self.tile_close_target(scene).map(|t| t.id);

        let mut tile_spans: Vec<TileVertexRange> = Vec::with_capacity(tiles.len());
        for tile in &tiles {
            let base_start = vertices.len();
            if let Some(bg_color) = self.tile_background_color(tile, scene) {
                let verts = rect_vertices(
                    tile.bounds.x,
                    tile.bounds.y,
                    tile.bounds.width,
                    tile.bounds.height,
                    sw,
                    sh,
                    self.gpu_color_raw(bg_color),
                );
                vertices.extend_from_slice(&verts);
            }

            // Render nodes within the tile.
            if let Some(root_id) = tile.root_node {
                self.render_node(
                    root_id,
                    tile,
                    scene,
                    &mut vertices,
                    &mut textured_cmds,
                    sw,
                    sh,
                );
            }
            let base_end = vertices.len();

            // ── Lifecycle affordance accent ────────────────────
            // A token-colored bar along the tile's left edge signalling the
            // portal's lifecycle state. Painted from runtime overlay state
            // (`tile_lifecycle_accents`) set by the native driver's checked
            // direct accent method, so it survives transcript-root republishes
            // without per-republish `AddNode` work. Geometry-only; carries no transcript content (redaction
            // is enforced at the producer: a redacted viewer gets no accent). The
            // color is token-resolved upstream — no literal visual value here.
            if self.tile_root_corner_radius(tile, scene).is_none()
                && let Some(accent) = scene.tile_lifecycle_accent(tile.id)
            {
                // Fold the tile's effective + portal-transition opacity so the
                // accent fades with the tile (matches the tile background).
                let opacity = self.tile_effective_opacity(tile, scene);
                if let Some((bar_w, color)) =
                    Self::lifecycle_accent_bar_geom(tile.bounds, accent, opacity)
                {
                    let accent_verts = rect_vertices(
                        tile.bounds.x,
                        tile.bounds.y,
                        bar_w,
                        tile.bounds.height,
                        sw,
                        sh,
                        self.gpu_color_raw(color),
                    );
                    vertices.extend_from_slice(&accent_verts);
                }
            }

            // ── Scroll indicator ───────────────────────────────────
            // Rendered on top of the tile content. Geometry-only; carries no
            // transcript text. Redaction-safe: the indicator reveals only that
            // content overflows and approximately where the viewport sits.
            //
            // Only emitted for tiles that have a registered scroll config with
            // a known content_height (set by the portal adapter via
            // `register_tile_scroll_config`). Indicator is not shown when
            // content fits within the viewport (no overflow).
            if let Some((viewport, content_height)) = scene.output_scroll_geometry(tile.id) {
                let viewport_px = viewport.height;
                let (_, scroll_offset_y) = self.display_tile_scroll_offset(scene, tile.id);
                if let Some(geom) = tze_hud_input::compute_scroll_indicator(
                    viewport_px,
                    content_height,
                    scroll_offset_y,
                    &scroll_indicator_tokens,
                ) {
                    // Clamp indicator width to tile width so an out-of-range
                    // token value can never push the thumb outside the tile.
                    let indicator_w = geom.width_px.min(viewport.width);
                    // Track rect: right edge of the tile, full height.
                    // Thumb rect: inset within the track at thumb_y_px.
                    let track_x = tile.bounds.x + viewport.x + viewport.width - indicator_w;
                    let thumb_color = self.gpu_color_raw([
                        scroll_indicator_tokens.color_r,
                        scroll_indicator_tokens.color_g,
                        scroll_indicator_tokens.color_b,
                        scroll_indicator_tokens.color_a,
                    ]);
                    let thumb_verts = rect_vertices(
                        track_x,
                        tile.bounds.y + viewport.y + geom.thumb_y_px,
                        indicator_w,
                        geom.thumb_height_px,
                        sw,
                        sh,
                        thumb_color,
                    );
                    vertices.extend_from_slice(&thumb_verts);
                }
            }

            // ── Composer echo overlay ─────────────────────────
            // Renders the local draft text background strip on top of the
            // tile.  The text itself is injected in collect_text_items via
            // collect_composer_text_item.  NO adapter round-trip.
            self.render_composer_overlay(
                tile,
                scene,
                &mut vertices,
                sw,
                sh,
                &composer_overlay_tokens,
            );

            // ── Resize-grip affordance (vd-crude-resize-handle-grip) ───────────────
            // A token-colored dot-grid mark at each portal (scrollable) tile's
            // bottom-right resize corner, drawn above the tile content it decorates.
            // Geometry-only; carries no transcript content (redaction-safe). Sized
            // and colored from `portal.window.resize_grip.*`; no literal visual
            // value at the call site.
            self.append_tile_resize_grip_vertices(
                tile,
                scene,
                &resize_grip,
                (resize_resting, resize_hover),
                &mut vertices,
                (sw, sh),
            );

            // ── Disconnection badge on orphaned tiles (invariant 4) ────────────────
            // Colored/sized from `tile.disconnect_badge.*`; reads `Tile::visual_hint`.
            self.append_tile_disconnect_badge_vertices(
                tile,
                &disconnect_badge,
                (disconnect_color, disconnect_strip),
                &mut vertices,
                (sw, sh),
            );

            // ── Viewer close button on the hovered tile ─────────────
            // Drawn only for the runtime-plumbed hover target; tokens come from
            // `tile.close_button.*`.
            if close_target_id == Some(tile.id) {
                self.append_tile_close_button_for_tile(tile, &mut vertices, sw, sh);
            }
            let overlay_end = vertices.len();
            tile_spans.push(TileVertexRange {
                base_flat: base_start..base_end,
                overlay_flat: base_end..overlay_end,
            });
        }
        let tiles_vertex_end = vertices.len();

        // Update streaming word-by-word reveal state.
        self.update_stream_reveals(scene);

        // Update per-portal-tile streaming-reveal fade state: fades
        // newly-appended portal-tile content in segment-by-segment instead of
        // snapping. Mirrors the zone reveal above for the portal-tile path.
        self.update_portal_tile_reveals(scene);

        // Content zones render as a batch after all tiles (above background, below chrome).
        self.render_zone_content_at(
            scene,
            &mut vertices,
            &mut textured_cmds,
            (sw, sh),
            Some(LayerAttachment::Content),
            animation_now,
        );
        let chrome_vertex_start = vertices.len();
        // Chrome zones render last, above tiles and content zones.
        self.render_zone_content_at(
            scene,
            &mut vertices,
            &mut textured_cmds,
            (sw, sh),
            Some(LayerAttachment::Chrome),
            animation_now,
        );
        // The system card is not part of this vertex list: it is drawn by the
        // final `encode_system_card_pass` above every other pass.

        (
            vertices,
            textured_cmds,
            bg_vertex_count,
            tile_spans,
            tiles_vertex_end,
            chrome_vertex_start,
        )
    }

    /// Build all CPU-side, scene-free frame data under the scene lock.
    ///
    /// This is the scene-reading half of the windowed present path. It performs
    /// EVERY read of (and the few writes back into) `scene` that a frame needs —
    /// vertex/geometry build, scroll-offset publish, encode-input collection
    /// (rounded rects + text prepare), drag-handle / focus-ring / context-menu /
    /// widget geometry, and drag-handle hit-region population — and returns an
    /// owned [`WindowedFrameBuild`]. It does NOT touch the swapchain surface.
    ///
    /// The caller (the windowed frame loop) drops the scene lock immediately
    /// after this returns and then calls [`Compositor::present_windowed_frame`],
    /// so the vsync-blocking acquire/submit/poll never runs while the scene lock
    /// is held. This is the core of the drag-input-starvation fix: the lock hold
    /// collapses to this cheap build phase instead of spanning a full refresh
    /// interval.
    ///
    /// Note (behaviour delta, intentional): drag-handle hit regions are now
    /// populated here — from the geometry we are about to present — rather than
    /// only on a successful present. The regions describe where handles ARE
    /// (a pure function of the scene geometry), independent of whether this
    /// particular frame reaches the surface, so refreshing them unconditionally
    /// keeps hit-testing correct even on a skipped-present frame.
    pub fn build_windowed_frame(
        &mut self,
        scene: &mut SceneGraph,
        surf_w: u32,
        surf_h: u32,
    ) -> WindowedFrameBuild {
        let frame_start = std::time::Instant::now();
        self.frame_number += 1;

        // ── Drain local composer echo state ───────────────────
        // Must happen before any render work so the overlay is current for
        // this frame.  Lock contention is negligible: the shared slot is
        // written ≤ once per keystroke and drained once per frame (60 Hz).
        self.drain_local_composer_state();

        let mut telemetry = FrameTelemetry::new(self.frame_number);

        // ── Phase-1 markdown cache prime (commit-time prime) ─────
        // The markdown cache MUST be primed at commit time (before this build
        // runs) by an explicit `prime_markdown_cache` call at the scene-commit
        // site (Stage 3/4 of the pipeline).  By the time the build executes,
        // the cache is already populated and this block is a no-op.
        //
        // Safety fallback: if the render path somehow reaches a frame where the
        // cache has not been primed for the current scene version (e.g., the first
        // frame after compositor creation before any commit-time prime has run),
        // we prime here to preserve correctness.  In steady state this path is
        // never taken.  `markdown_prime_us` stays 0 on all normal (commit-primed)
        // frames, matching the "zero per-frame parse cost" contract.
        //
        // A debug assertion fires in test/dev builds if we ever reach this path
        // in steady state, catching regressions where a call site forgot to call
        // prime_markdown_cache before the build.
        if scene.version != self.markdown_cache_scene_version {
            debug_assert!(
                false,
                "build_windowed_frame: markdown cache was not commit-primed for scene version {} \
                 (cache version {}); falling back to in-render prime",
                scene.version, self.markdown_cache_scene_version,
            );
            self.prime_markdown_cache(scene);
            // Note: markdown_prime_us stays 0 here (the cost is absorbed into Stage 6
            // as a correctness fallback, not the normal commit-time path).
        }

        // ── Phase-1 truncation cache prime  ─────────────
        // The truncation cache MUST be primed at commit time (before this build
        // runs) by an explicit `prime_truncation_cache` call at the scene-commit
        // site, mirroring the markdown cache contract.  By the time the build
        // executes, the cache is already populated and this block is a no-op.
        //
        // Safety fallback: if we reach this path with a stale cache (e.g. the
        // very first frame before any commit-time prime, or a call site that
        // omitted the prime), we fall back here to preserve correctness.  In
        // steady state this path is never taken; the cost is absorbed into Stage 6.
        //
        // Unlike the markdown cache, a version mismatch here is NOT necessarily a
        // contract violation: `prime_truncation_cache` carries a mid-drag cadence
        // gate that intentionally DEFERS a re-prime — leaving the
        // sentinel behind `scene.version` — when geometry changes faster than
        // RESIZE_REPRIME_INTERVAL_MS.  During a fast resize drag (or the headless
        // benchmark's tight 180-frame loop), the cache legitimately lags the scene
        // for one or more frames.  We therefore trace rather than debug_assert; the
        // call to prime_truncation_cache below is itself cadence-gated and will be
        // a no-op defer when appropriate, preserving the per-frame budget.
        if scene.version != self.truncation_cache_scene_version {
            tracing::trace!(
                scene_version = scene.version,
                cache_version = self.truncation_cache_scene_version,
                "build_windowed_frame: truncation cache lags scene (commit-prime not yet \
                 applied or cadence-deferred); applying cadence-gated in-render prime"
            );
            self.prime_truncation_cache(scene);
        }

        // Build the shared per-frame geometry (Background → tiles → Content →
        // Chrome zones). `build_frame_vertices` is the single source of truth for
        // this scene→vertex stage across all three render entry points; it also
        // populates the tile/node/lease telemetry counts and, in overlay mode,
        // the alpha-zeroing full-screen quad.
        let sw = surf_w as f32;
        let sh = surf_h as f32;
        let (
            vertices,
            textured_cmds,
            bg_vertex_count,
            tile_spans,
            tiles_vertex_end,
            chrome_vertex_start,
        ) = self.build_frame_vertices_with_tiles(scene, sw, sh, &mut telemetry);

        // Publish this frame's displayed (smoothed/lagged) scroll offsets into
        // the scene so the live hit-test path maps pointer coordinates against
        // the same offset we just drew with. build_frame_vertices
        // advanced the smoothers above; this records their displayed state.
        // No-op clear in headless/snap mode.
        //
        // Deliberately published here, AFTER the smoothers advanced and BEFORE
        // present. The override is read from the *live* scene by the
        // async input path (`SceneGraph::hit_test` → `effective_tile_scroll_offset_local`;
        // `HitTestSnapshot` does NOT carry the offset), so between frames it must
        // equal the offset currently on screen. For a presented frame that holds:
        // this frame's offset is on screen for the whole inter-frame interval, so
        // recording it post-advance keeps the override aligned. On a *skipped*
        // present (double `acquire_frame()` failure on resize/device-loss, or a
        // contained submit/present panic) the override briefly leads the on-screen
        // pixels by one frame until the next frame re-publishes — a sub-perceptual,
        // self-correcting skew, strictly better than the pre-#942 baseline.
        // Publishing only for actually-presented frames would require re-writing
        // the override AFTER present confirms; but present runs lock-free and never
        // touches the scene (the lock split, which collapsed the lock
        // hold to this build phase to stop drag-input starvation), so that would
        // reintroduce a post-present scene-lock re-acquire. Not worth it for this
        // precision case — the skew is transient and self-heals.
        self.publish_displayed_scroll_offsets(scene);

        let drag_handles = self.collect_drag_handle_entries(scene, sw, sh);
        let mut drag_handle_vertices: Vec<RectVertex> = Vec::new();
        self.append_drag_handle_vertices(scene, &drag_handles, &mut drag_handle_vertices, sw, sh);
        let mut drag_highlight_cmds = self.drag_highlight_cmds(scene, &drag_handles);
        drag_highlight_cmds.extend(self.drag_pill_cmds(scene, &drag_handles));

        // ── Widget texture sync: rasterize dirty SVGs BEFORE frame acquisition.
        // SVG rasterization can be slow; if a resize event arrives while we hold
        // the surface texture, the texture is destroyed and queue.submit panics.
        // Kept in the build phase (under the lock) since it reads scene state.
        let mut widgets = self.prepare_widget_draws(scene, self.degradation_level, surf_w, surf_h);
        telemetry.widget_rasterized = self
            .widget_renderer
            .as_ref()
            .map(|wr| wr.rasterized_last_sync().to_vec())
            .unwrap_or_default();

        // ── Scene-free encode inputs (rounded-rect cmds + prepared text) ─────
        // This is the second big scene read; collecting it here (rather than
        // inside the former post-acquire `encode_frame`) is what lets the encode
        // stage run lock-free.
        let panel_display = self.control_panel_secondary().map(|display| display.rect);
        let panel_on_primary = self.control_panel_open() && panel_display.is_none();
        let encode_sources = self.collect_encode_sources(scene, surf_w, surf_h, panel_on_primary);
        self.publish_portal_document_layouts(scene);

        widgets.publish_geometry(
            self.widget_renderer.as_ref(),
            scene,
            Some(FrameTarget::primary(surf_w, surf_h)),
        );
        self.prepare_dock_tooltip(scene, &mut widgets);

        // ── Keyboard focus ring (chrome layer) ───────────────────
        let mut focus_ring_vertices: Vec<RectVertex> = Vec::new();
        self.append_focus_ring_vertices(scene, &mut focus_ring_vertices, sw, sh);
        // ── Composer caret quad (chrome layer, same pass) ────────
        self.append_composer_caret_vertices(scene, &mut focus_ring_vertices, sw, sh);
        self.append_composer_preedit_underline_vertices(scene, &mut focus_ring_vertices, sw, sh);

        // ── Chrome context menu ─────────────────────────────────
        let (context_menu_cmds, context_menu_text) = self.collect_context_menu(scene, sw, sh);
        let system_card_vertices = self.final_chrome_vertices(sw, sh, panel_on_primary);
        let (system_card_rounded_rects, notice_shapes) =
            self.final_chrome_rounded_rects(sw, sh, panel_on_primary);
        let secondary_panel = panel_display.map(|display| {
            let (w, h) = (display.width, display.height);
            SecondaryPanel {
                display,
                vertices: self.final_chrome_vertices(w, h, true),
                shapes: self.final_chrome_rounded_rects(w, h, true).0,
                text: self.final_chrome_text_items(w, h, true).0,
            }
        });

        // Populate drag-handle hit regions from the geometry we are about to
        // present so the next input snapshot matches this frame (see the method
        // doc-comment for why this is unconditional now). Consumes `drag_handles`.
        self.populate_drag_handle_hit_regions_from(scene, drag_handles);

        self.build_generation = self.build_generation.wrapping_add(1);
        let build_generation = self.build_generation;

        WindowedFrameBuild {
            build_generation,
            telemetry,
            surf_w,
            surf_h,
            vertices,
            bg_vertex_count,
            tile_spans,
            tiles_vertex_end,
            chrome_vertex_start,
            textured_cmds,
            vector_primitives: VectorPrimitiveBatches::default(),
            encode_sources,
            drag_handle_vertices,
            drag_highlight_cmds,
            focus_ring_vertices,
            context_menu_cmds,
            context_menu_text,
            system_card_vertices,
            system_card_rounded_rects,
            notice_shapes,
            panel_on_primary,
            secondary_panel,
            widgets,
            notification_candidates: Vec::new(),
            frame_start,
        }
    }

    /// Present a previously-built frame to the surface, lock-free.
    ///
    /// This is the GPU half of the windowed present path. It acquires the
    /// swapchain frame, encodes every pass from the owned [`WindowedFrameBuild`]
    /// (never touching `&SceneGraph`), submits, presents, and waits — all with
    /// the scene lock already released by the caller. Returns the completed
    /// per-frame telemetry.
    ///
    /// Skips the frame gracefully (returning early with total-time telemetry) if
    /// the surface is unavailable, and contains the submit/present
    /// panic so the compositor thread survives a mid-frame swapchain reconfigure.
    pub(crate) fn present_windowed_frame(
        &mut self,
        build: WindowedFrameBuild,
        surface: &dyn CompositorSurface,
    ) -> FrameTelemetry {
        self.present_windowed_frame_with_outcome(build, surface)
            .telemetry
    }

    /// Present a frame and report each completed GPU-facing operation
    /// independently for runtime efficiency accounting.
    pub(crate) fn present_windowed_frame_with_outcome(
        &mut self,
        build: WindowedFrameBuild,
        surface: &dyn CompositorSurface,
    ) -> WindowedPresentOutcome {
        let target = FrameTarget::primary(build.surf_w, build.surf_h);
        self.present_windowed_frame_to(&build, &target, surface)
    }

    /// Present one display window's view (`target`) of a built frame. The
    /// same build can be presented to several windows.
    pub fn present_windowed_frame_to(
        &mut self,
        build: &WindowedFrameBuild,
        target: &FrameTarget,
        surface: &dyn CompositorSurface,
    ) -> WindowedPresentOutcome {
        self.present_windowed_display(build, target, None, surface)
    }

    /// Present with the verified name of a secondary display, when applicable.
    pub fn present_windowed_display(
        &mut self,
        build: &WindowedFrameBuild,
        target: &FrameTarget,
        display: Option<&str>,
        surface: &dyn CompositorSurface,
    ) -> WindowedPresentOutcome {
        // Acquire frame through the surface trait (surface-agnostic).
        // The CompositorFrame._guard keeps the backing resource alive until drop.
        // Returns None when the swapchain is temporarily unavailable (double
        // failure) — skip this frame gracefully rather than panicking.
        let frame = match surface.acquire_frame() {
            Some(f) => f,
            None => {
                // Surface unavailable: skip render pass, return zeroed telemetry.
                // The runtime will retry on the next frame cycle.
                let mut telemetry = build.telemetry.clone();
                telemetry.frame_time_us = build.frame_start.elapsed().as_micros() as u64;
                return WindowedPresentOutcome {
                    telemetry,
                    surface_acquired: false,
                    gpu_submitted: false,
                    signature_current: false,
                };
            }
        };
        let surface_acquired = frame.acquisition.is_fresh();

        let (encoder, encode_us, signature_current) =
            self.encode_windowed_passes(build, target, display, &frame.view, true);
        let frame_start = build.frame_start;
        let mut telemetry = build.telemetry.clone();
        telemetry.stage6_render_encode_us = encode_us;

        let submit_start = std::time::Instant::now();
        let cmd = encoder.finish();
        // Layer-1 resilience: a swapchain reconfigure (e.g. a resize) can
        // destroy the surface texture between acquire_frame() and queue.submit(), so
        // submit raises a wgpu validation error ("<Surface Texture> has been
        // destroyed") whose default uncaptured-error handler PANICS. On the compositor
        // thread that panic would kill the thread and freeze the whole HUD permanently
        // (FrameReadySignal never fires again). Contain it here so the thread survives;
        // the next acquire_frame() reacquires/reconfigures the surface. The underlying
        // acquire->submit-vs-reconfigure race is the separate Layer-2 fix.
        let submit_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.queue.submit(std::iter::once(cmd));
        }));
        let gpu_submitted = submit_result.is_ok();
        let sync_mode = if surface.prefers_sync_wait() || self.is_software_adapter() {
            PresentSyncMode::Wait
        } else {
            PresentSyncMode::NonBlocking
        };
        let present_result = submit_result.and_then(|_| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                surface.present();
                let poll = if sync_mode == PresentSyncMode::Wait {
                    wgpu::Maintain::Wait
                } else {
                    wgpu::Maintain::Poll
                };
                self.device.poll(poll);
            }))
        });
        if present_result.is_ok() && signature_current {
            frame.record_dock_hover(
                build.widgets.presented_dock_hover(target, display),
                build
                    .widgets
                    .tooltip_for_target(target, display)
                    .map(|paint| paint.request.clone()),
            );
        } else {
            frame.invalidate_dock_hover();
        }
        if present_result.is_ok() && !build.notification_candidates.is_empty() {
            frame.record_notification_candidates(
                build
                    .notifications_in(target)
                    .filter(|card| card.needs_lookup)
                    .map(|card| card.id)
                    .collect(),
            );
        }
        drop(frame);
        telemetry.stage7_gpu_submit_us = submit_start.elapsed().as_micros().max(1) as u64;

        if present_result.is_err() {
            tracing::error!(
                "compositor: queue.submit/present panicked (surface texture likely \
                 destroyed mid-frame) — frame skipped, compositor thread preserved \
                "
            );
            // Zero is the established skipped-stage sentinel. The windowed
            // runtime must not signal or benchmark-count a failed submission.
            telemetry.stage7_gpu_submit_us = 0;
            telemetry.frame_time_us = frame_start.elapsed().as_micros() as u64;
            return WindowedPresentOutcome {
                telemetry,
                surface_acquired,
                gpu_submitted,
                signature_current,
            };
        }

        telemetry.frame_time_us = frame_start.elapsed().as_micros() as u64;
        WindowedPresentOutcome {
            telemetry,
            surface_acquired,
            gpu_submitted,
            signature_current,
        }
    }

    /// Encode every pass of a built frame into `view`, in draw order, and
    /// return the encoder plus the encode time. Shared by the swapchain present
    /// path and the offscreen admin capture so both draw identical pixels.
    ///
    /// `include_panel: false` (the admin capture) leaves the control panel
    /// out, open or as its closed notice pill, so no image of it can leave the
    /// HUD (docs/invariants.md §3).
    pub(super) fn encode_windowed_passes(
        &mut self,
        build: &WindowedFrameBuild,
        target: &FrameTarget,
        display: Option<&str>,
        view: &wgpu::TextureView,
        include_panel: bool,
    ) -> (wgpu::CommandEncoder, u64, bool) {
        let mut tv = self.target_view(build, target, display);
        if tv.panel_here && !include_panel {
            tv.system_card_vertices = &[];
            // Omit panel chrome while keeping any active primary system card
            // above the panel display's safe-mode overlay.
            if target.primary {
                let (sw, sh) = (tv.width as f32, tv.height as f32);
                let (rects, notice) = self.final_chrome_rounded_rects(sw, sh, false);
                tv.system_card_rounded_rects = Cow::Owned(rects[notice..].to_vec());
                let (items, notice_items) = self.final_chrome_text_items(sw, sh, false);
                tv.card_items = Cow::Owned(items[notice_items..].to_vec());
            } else {
                tv.card_items = Cow::Borrowed(&[]);
                tv.system_card_rounded_rects = Cow::Borrowed(&[]);
            }
            // Without the panel's scrim, show the paused state on this display.
            tv.safe_mode_vertices =
                Cow::Owned(self.safe_mode_overlay_vertices(tv.width as f32, tv.height as f32));
        } else if !include_panel && target.primary {
            // Closed: its notice pill leads the final-chrome shapes and text;
            // the system card's stay. (Other displays draw neither.)
            tv.system_card_rounded_rects =
                Cow::Borrowed(&build.system_card_rounded_rects[build.notice_shapes..]);
            tv.card_items = Cow::Borrowed(
                &build.encode_sources.card_items[build.encode_sources.notice_items..],
            );
        }
        let sw = tv.width as f32;
        let sh = tv.height as f32;

        // Reuse already-prepared glyphon GPU buffers when replaying the exact
        // same build onto the same target (e.g. live-surface ticks or retries).
        let geometry = EncodeSourceRefs {
            rr_background: &tv.rr_background,
            callout_vectors: &tv.callout_vectors,
            callout_label_rr: &tv.callout_label_rr,
            text_background: &tv.text_background,
            tile_rr: &tv.tile_rr,
            tile_text: &tv.tile_text,
            rr_content: &tv.rr_content,
            content_vectors: &tv.content_vectors,
            rr_content_overlay: &tv.rr_content_overlay,
            text_content: &tv.text_content,
            rr_post: &tv.rr_post,
            chrome_vectors: &tv.chrome_vectors,
            rr_chrome_overlay: &tv.rr_chrome_overlay,
            text_chrome: &tv.text_chrome,
            card_items: &tv.card_items,
            affordance_items: &tv.affordance_items,
            affordance_rects: &tv.affordance_rects,
        };
        let key = PreparedKey {
            build_generation: build.build_generation,
            display: display.map(str::to_owned),
            target: (
                target.x.to_bits(),
                target.y.to_bits(),
                tv.width,
                tv.height,
                target.primary,
            ),
            include_panel,
            overlay_mode: self.overlay_mode,
            degradation_level: self.degradation_level,
        };
        let cache_hit = self
            .prepared_encode_cache
            .as_ref()
            .is_some_and(|c| c.key == key);
        let cached = if cache_hit {
            self.prepared_encode_cache
                .take()
                .expect("checked cache hit")
        } else {
            self.prepared_encode_cache = None;
            self.glyphon_prepare_count = self.glyphon_prepare_count.wrapping_add(1);
            let render_menu_text =
                self.prepare_menu_text(&tv.context_menu_text, tv.width, tv.height);
            let widget_text: Vec<TextItem> = tv
                .widget_gpu
                .into_iter()
                .flatten()
                .flat_map(|g| g.text.iter().cloned())
                .collect();
            let render_widget_text = self.prepare_widget_text(&widget_text, tv.width, tv.height);
            let inputs = self.prepare_encode_inputs(geometry, (tv.width, tv.height));
            PreparedEncodeCache {
                key,
                inputs,
                render_menu_text,
                render_widget_text,
            }
        };

        let (mut encoder, encode_us, signature_current) = self.encode_from_inputs(
            &tv.vertices,
            view,
            &cached.inputs,
            geometry,
            &tv.textured_cmds,
            tv.vector_primitives.as_ref(),
            tv.width,
            tv.height,
            self.overlay_mode,
            build.bg_vertex_count,
            &build.tile_spans,
            build.tiles_vertex_end,
            build.chrome_vertex_start,
            !cache_hit,
        );

        // ── Image pass: draw textured quads on top of color geometry ─────────
        self.encode_image_pass(&mut encoder, view, &tv.textured_cmds, sw, sh, None);

        // ── Widget pass: composite pre-synced textures + GPU widget layers ──
        self.encode_widget_pass_prepared(&mut encoder, view, tv.widget_quads, sw, sh);
        self.encode_widget_gpu_passes(
            &mut encoder,
            view,
            tv.widget_gpu,
            cached.render_widget_text,
            sw,
            sh,
        );
        self.encode_rounded_rect_pass(&mut encoder, view, &tv.drag_highlight_cmds, sw, sh);
        self.encode_drag_handle_pass(&mut encoder, view, &tv.drag_handle_vertices);

        // ── Keyboard focus ring (chrome layer) ───────────────────
        // Drawn above all agent content (input-model ) for the current focus
        // owner — node OR tile-level, any tile — via the same LoadOp::Load chrome
        // pass the drag handles use.
        if !tv.focus_ring_vertices.is_empty() {
            self.encode_drag_handle_pass(&mut encoder, view, &tv.focus_ring_vertices);
        }

        // ── Chrome context menu ─────────────────────────────────
        // Render the drag-handle reset context menu on top of everything.
        if !tv.context_menu_cmds.is_empty() {
            self.encode_rounded_rect_pass(&mut encoder, view, &tv.context_menu_cmds, sw, sh);
        }
        if cached.render_menu_text {
            self.encode_menu_text_pass(&mut encoder, view);
        }

        // ── Safe-mode overlay: above all scene content and chrome.
        if !tv.safe_mode_vertices.is_empty() {
            self.encode_drag_handle_pass(&mut encoder, view, &tv.safe_mode_vertices);
        }

        // ── System card: the last pass, above the safe-mode overlay,
        // so the pairing code can never be covered.
        self.encode_system_card_pass(
            &mut encoder,
            view,
            tv.system_card_vertices,
            tv.system_card_rounded_rects.as_ref(),
            cached.inputs.render_card_text,
            (sw, sh),
        );
        self.prepared_encode_cache = Some(cached);

        (encoder, encode_us, signature_current)
    }

    /// Map a canvas-space build onto one display window (see
    /// [`crate::display`]). The primary window borrows the build unchanged;
    /// any other window gets translated copies and its own safe-mode overlay
    /// or control panel. Standalone widgets and the system card belong to
    /// the primary; the dock belongs to its verified target.
    fn target_view<'a>(
        &self,
        build: &'a WindowedFrameBuild,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> TargetView<'a> {
        let mut view = self.target_view_base(build, target, display);
        if let Some(tooltip) = build.widgets.tooltip_for_target(target, display) {
            view.affordance_items.to_mut().push(tooltip.text.clone());
            let rects = view.affordance_rects.to_mut();
            rects.push(tooltip.backdrop.clone());
            rects.extend(tooltip.overlays.iter().cloned());
        }
        view
    }

    fn target_view_base<'a>(
        &self,
        build: &'a WindowedFrameBuild,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> TargetView<'a> {
        let (widget_quads, dock_captions, dock_marks) = build.widgets.for_target(target, display);
        let widget_gpu = build.widgets.gpu_for_target(target, display);
        if target.primary && target.is_canvas(build.surf_w, build.surf_h) {
            let text_chrome = if dock_captions.is_empty() {
                Cow::Borrowed(build.encode_sources.text_chrome.as_slice())
            } else {
                Cow::Owned(
                    build
                        .encode_sources
                        .text_chrome
                        .iter()
                        .chain(dock_captions)
                        .cloned()
                        .collect(),
                )
            };
            let rr_post = if dock_marks.is_empty() {
                Cow::Borrowed(build.encode_sources.rr_post.as_slice())
            } else {
                Cow::Owned(
                    build
                        .encode_sources
                        .rr_post
                        .iter()
                        .chain(dock_marks)
                        .cloned()
                        .collect(),
                )
            };
            return TargetView {
                width: build.surf_w,
                height: build.surf_h,
                vertices: Cow::Borrowed(&build.vertices),
                textured_cmds: Cow::Borrowed(&build.textured_cmds),
                vector_primitives: Cow::Borrowed(&build.vector_primitives),
                callout_vectors: Cow::Borrowed(&build.encode_sources.callout_vectors),
                callout_label_rr: Cow::Borrowed(&build.encode_sources.callout_label_rr),
                rr_background: Cow::Borrowed(&build.encode_sources.rr_background),
                text_background: Cow::Borrowed(&build.encode_sources.text_background),
                tile_rr: Cow::Borrowed(&build.encode_sources.tile_rr),
                tile_text: Cow::Borrowed(&build.encode_sources.tile_text),
                rr_content: Cow::Borrowed(&build.encode_sources.rr_content),
                content_vectors: Cow::Borrowed(&build.encode_sources.content_vectors),
                rr_content_overlay: Cow::Borrowed(&build.encode_sources.rr_content_overlay),
                text_content: Cow::Borrowed(&build.encode_sources.text_content),
                rr_post,
                chrome_vectors: Cow::Borrowed(&build.encode_sources.chrome_vectors),
                rr_chrome_overlay: Cow::Borrowed(&build.encode_sources.rr_chrome_overlay),
                text_chrome,
                affordance_items: Cow::Borrowed(&build.encode_sources.affordance_items),
                affordance_rects: Cow::Borrowed(&build.encode_sources.affordance_rects),
                card_items: Cow::Borrowed(&build.encode_sources.card_items),
                drag_handle_vertices: Cow::Borrowed(&build.drag_handle_vertices),
                drag_highlight_cmds: Cow::Borrowed(&build.drag_highlight_cmds),
                focus_ring_vertices: Cow::Borrowed(&build.focus_ring_vertices),
                context_menu_cmds: Cow::Borrowed(&build.context_menu_cmds),
                context_menu_text: Cow::Borrowed(&build.context_menu_text),
                safe_mode_vertices: Cow::Borrowed(&[]),
                system_card_vertices: &build.system_card_vertices,
                system_card_rounded_rects: Cow::Borrowed(&build.system_card_rounded_rects),
                panel_here: build.panel_on_primary,
                widget_quads,
                widget_gpu,
            };
        }
        let (tw, th) = (target.width.max(1), target.height.max(1));
        let affine = target.ndc_affine(build.surf_w, build.surf_h);
        let map = |vertices: &[RectVertex]| -> Vec<RectVertex> {
            vertices
                .iter()
                .map(|v| RectVertex {
                    position: affine.apply(v.position),
                    color: v.color,
                })
                .collect()
        };
        let mut vertices = map(&build.vertices);
        if self.overlay_mode && vertices.len() >= 6 {
            // The leading alpha-zeroing quad must cover this whole window, not
            // the canvas rect mapped into it.
            let clear = rect_vertices(
                0.0, 0.0, tw as f32, th as f32, tw as f32, th as f32, [0.0; 4],
            );
            vertices[..6].copy_from_slice(&clear);
        }
        let (dx, dy) = (-target.x, -target.y);
        let shift_rr = |cmds: &[RoundedRectDrawCmd]| -> Vec<RoundedRectDrawCmd> {
            cmds.iter()
                .map(|cmd| {
                    let mut cmd = cmd.clone();
                    cmd.x += dx;
                    cmd.y += dy;
                    if let Some(clip) = cmd.clip.as_mut() {
                        clip.x += dx;
                        clip.y += dy;
                    }
                    cmd
                })
                .collect()
        };
        let shift_text = |items: &[TextItem]| -> Vec<TextItem> {
            items
                .iter()
                .map(|item| {
                    let mut item = item.clone();
                    item.pixel_x += dx;
                    item.pixel_y += dy;
                    item.clip_pixel_x += dx;
                    item.clip_pixel_y += dy;
                    item
                })
                .collect()
        };
        let text_background = shift_text(&build.encode_sources.text_background);
        let tile_rr: Vec<Vec<RoundedRectDrawCmd>> = build
            .encode_sources
            .tile_rr
            .iter()
            .map(|cmds| shift_rr(cmds))
            .collect();
        let tile_text: Vec<Vec<TextItem>> = build
            .encode_sources
            .tile_text
            .iter()
            .map(|items| shift_text(items))
            .collect();
        let text_content = shift_text(&build.encode_sources.text_content);
        let mut text_chrome = shift_text(&build.encode_sources.text_chrome);
        // Dock captions are already local to the matched display.
        text_chrome.extend_from_slice(dock_captions);
        let textured_cmds = build
            .textured_cmds
            .iter()
            .map(|cmd| {
                let mut cmd = cmd.clone();
                cmd.x += dx;
                cmd.y += dy;
                cmd
            })
            .collect();
        let secondary_panel = build.secondary_panel.as_ref().filter(|panel| {
            !target.primary && (target.x, target.y) == (panel.display.x, panel.display.y)
        });
        let panel_here = (target.primary && build.panel_on_primary) || secondary_panel.is_some();
        let mut rr_post = shift_rr(&build.encode_sources.rr_post);
        rr_post.extend_from_slice(dock_marks);
        TargetView {
            width: tw,
            height: th,
            vertices: Cow::Owned(vertices),
            textured_cmds: Cow::Owned(textured_cmds),
            vector_primitives: if build.vector_primitives.is_empty() {
                Cow::Borrowed(&build.vector_primitives)
            } else {
                Cow::Owned(build.vector_primitives.translated(dx, dy))
            },
            callout_vectors: if build.encode_sources.callout_vectors.is_empty() {
                Cow::Borrowed(&build.encode_sources.callout_vectors)
            } else {
                Cow::Owned(build.encode_sources.callout_vectors.translated(dx, dy))
            },
            callout_label_rr: Cow::Owned(shift_rr(&build.encode_sources.callout_label_rr)),
            rr_background: Cow::Owned(shift_rr(&build.encode_sources.rr_background)),
            text_background: Cow::Owned(text_background),
            tile_rr: Cow::Owned(tile_rr),
            tile_text: Cow::Owned(tile_text),
            rr_content: Cow::Owned(shift_rr(&build.encode_sources.rr_content)),
            content_vectors: if build.encode_sources.content_vectors.is_empty() {
                Cow::Borrowed(&build.encode_sources.content_vectors)
            } else {
                Cow::Owned(build.encode_sources.content_vectors.translated(dx, dy))
            },
            rr_content_overlay: Cow::Owned(shift_rr(&build.encode_sources.rr_content_overlay)),
            text_content: Cow::Owned(text_content),
            rr_post: Cow::Owned(rr_post),
            chrome_vectors: if build.encode_sources.chrome_vectors.is_empty() {
                Cow::Borrowed(&build.encode_sources.chrome_vectors)
            } else {
                Cow::Owned(build.encode_sources.chrome_vectors.translated(dx, dy))
            },
            rr_chrome_overlay: Cow::Owned(shift_rr(&build.encode_sources.rr_chrome_overlay)),
            text_chrome: Cow::Owned(text_chrome),
            affordance_items: Cow::Owned(shift_text(&build.encode_sources.affordance_items)),
            affordance_rects: Cow::Owned(shift_rr(&build.encode_sources.affordance_rects)),
            card_items: Cow::Borrowed(if let Some(panel) = secondary_panel {
                &panel.text
            } else if target.primary {
                &build.encode_sources.card_items
            } else {
                &[]
            }),
            drag_handle_vertices: Cow::Owned(map(&build.drag_handle_vertices)),
            drag_highlight_cmds: Cow::Owned(shift_rr(&build.drag_highlight_cmds)),
            focus_ring_vertices: Cow::Owned(map(&build.focus_ring_vertices)),
            context_menu_cmds: Cow::Owned(shift_rr(&build.context_menu_cmds)),
            context_menu_text: Cow::Owned(shift_text(&build.context_menu_text)),
            safe_mode_vertices: Cow::Borrowed(&[]),
            system_card_vertices: if let Some(panel) = secondary_panel {
                &panel.vertices
            } else if target.primary {
                &build.system_card_vertices
            } else {
                &[]
            },
            system_card_rounded_rects: Cow::Borrowed(if let Some(panel) = secondary_panel {
                &panel.shapes
            } else if target.primary {
                &build.system_card_rounded_rects
            } else {
                &[]
            }),
            panel_here,
            widget_quads,
            widget_gpu,
        }
    }

    fn prepare_menu_text(&mut self, items: &[TextItem], width: u32, height: u32) -> bool {
        if items.is_empty() {
            return false;
        }
        let Some(tr) = self.text_rasterizer.as_mut() else {
            return false;
        };
        tr.update_viewport(&self.queue, width, height);
        if let Err(error) = tr.prepare_menu_text_items(&self.device, &self.queue, items) {
            tracing::warn!(%error, "context menu text prepare failed");
            return false;
        }
        true
    }

    fn encode_menu_text_pass(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
        let Some(tr) = self.text_rasterizer.as_ref() else {
            return;
        };
        let mut pass = Self::begin_load_pass(encoder, view, "context_menu_text");
        if let Err(error) = tr.render_menu_text_pass(&mut pass) {
            tracing::warn!(%error, "context menu text render failed");
        }
    }

    fn prepare_widget_text(&mut self, items: &[TextItem], width: u32, height: u32) -> bool {
        if items.is_empty() {
            return false;
        }
        let Some(tr) = self.text_rasterizer.as_mut() else {
            return false;
        };
        tr.update_viewport(&self.queue, width, height);
        if let Err(error) = tr.prepare_widget_text_items(&self.device, &self.queue, items) {
            tracing::warn!(%error, "widget GPU text prepare failed");
            return false;
        }
        true
    }

    fn encode_widget_gpu_passes(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        groups: [Option<&crate::widget_gpu::WidgetGpuDraws>; 2],
        render_text: bool,
        sw: f32,
        sh: f32,
    ) {
        for g in groups.into_iter().flatten() {
            if !g.rects.is_empty() {
                self.encode_rounded_rect_pass(encoder, view, &g.rects, sw, sh);
            }
            if !g.vectors.is_empty() {
                self.encode_vector_primitives_pass(encoder, view, &g.vectors, sw, sh);
            }
        }
        if render_text && let Some(tr) = self.text_rasterizer.as_ref() {
            let mut pass = Self::begin_load_pass(encoder, view, "widget_gpu_text");
            if let Err(error) = tr.render_widget_text_pass(&mut pass) {
                tracing::warn!(%error, "widget GPU text render failed");
            }
        }
    }

    /// Fingerprint of what `target` would show for `build`: only content that
    /// lands inside the window counts, so a change elsewhere in the scene (a
    /// portal on another display) leaves it unchanged and that window need not
    /// present. Used for non-primary windows; the primary presents every
    /// rendered frame.
    pub fn frame_signature(&self, build: &WindowedFrameBuild, target: &FrameTarget) -> u64 {
        self.display_frame_signature(build, target, None)
    }

    /// Signature for a secondary with its verified name.
    pub fn display_frame_signature(
        &self,
        build: &WindowedFrameBuild,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let tv = self.target_view(build, target, display);
        let (w, h) = (tv.width as f32, tv.height as f32);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // Pixel-identical replacements on this display still have a new card
        // to present. The pending lookup state itself does not change pixels.
        for card in build.notifications_in(target) {
            card.id.hash(&mut hasher);
        }
        (tv.width, tv.height, self.overlay_mode).hash(&mut hasher);
        self.font_epoch.hash(&mut hasher);
        (self.degradation_level as u8).hash(&mut hasher);
        let bg = build.bg_vertex_count.min(tv.vertices.len());
        hash_visible_triangles(&mut hasher, &tv.vertices[..bg]);
        0xB6u8.hash(&mut hasher); // background / rest split
        let chrome = build.chrome_vertex_start.clamp(bg, tv.vertices.len());
        hash_visible_triangles(&mut hasher, &tv.vertices[build.tiles_vertex_end..chrome]);
        0xC6u8.hash(&mut hasher); // Content SDF / Chrome flat split
        hash_visible_triangles(&mut hasher, &tv.vertices[chrome..]);
        for list in [
            tv.drag_handle_vertices.as_ref(),
            tv.focus_ring_vertices.as_ref(),
            tv.safe_mode_vertices.as_ref(),
            tv.system_card_vertices,
        ] {
            0xC7u8.hash(&mut hasher);
            hash_visible_triangles(&mut hasher, list);
        }
        let visible =
            |x: f32, y: f32, cw: f32, ch: f32| x < w && y < h && x + cw > 0.0 && y + ch > 0.0;
        // Destructure exhaustively: a new draw-command field must be hashed
        // (or explicitly ignored) here, or a window would keep stale pixels.
        for cmd in tv.textured_cmds.iter() {
            let TexturedDrawCmd {
                resource_id,
                source,
                x,
                y,
                w: cw,
                h: ch,
                uv_rect,
                tint,
            } = cmd;
            if !visible(*x, *y, *cw, *ch) {
                continue;
            }
            resource_id.hash(&mut hasher);
            std::mem::discriminant(source).hash(&mut hasher);
            if let super::draw_cmds::ImageSource::Resident { layer, .. } = source {
                std::mem::discriminant(layer).hash(&mut hasher);
            }
            hash_f32s(&mut hasher, &[*x, *y, *cw, *ch]);
            hash_f32s(&mut hasher, uv_rect);
            hash_f32s(&mut hasher, tint);
        }
        let hash_rr_list = |hasher: &mut std::collections::hash_map::DefaultHasher,
                            list: &[RoundedRectDrawCmd]| {
            0xD8u8.hash(hasher);
            for cmd in list.iter() {
                let RoundedRectDrawCmd {
                    x,
                    y,
                    width,
                    height,
                    radius,
                    color,
                    border,
                    clip,
                } = cmd;
                if !visible(*x, *y, *width, *height) {
                    continue;
                }
                hash_f32s(hasher, &[*x, *y, *width, *height, *radius]);
                hash_f32s(hasher, color);
                border.is_some().hash(hasher);
                if let Some(RoundedRectBorder { width, color }) = border {
                    hash_f32s(hasher, &[*width]);
                    hash_f32s(hasher, color);
                }
                clip.is_some().hash(hasher);
                if let Some(RoundedRectClip {
                    x,
                    y,
                    width,
                    height,
                }) = clip
                {
                    hash_f32s(hasher, &[*x, *y, *width, *height]);
                }
            }
        };
        hash_rr_list(&mut hasher, tv.rr_background.as_ref());
        tv.callout_vectors
            .hash_visible(tv.width as f32, tv.height as f32, &mut hasher);
        hash_rr_list(&mut hasher, tv.callout_label_rr.as_ref());
        for list in [
            tv.rr_content.as_ref(),
            tv.rr_content_overlay.as_ref(),
            tv.rr_post.as_ref(),
            tv.rr_chrome_overlay.as_ref(),
            tv.affordance_rects.as_ref(),
            tv.drag_highlight_cmds.as_ref(),
            tv.context_menu_cmds.as_ref(),
            tv.system_card_rounded_rects.as_ref(),
        ] {
            hash_rr_list(&mut hasher, list);
        }
        tv.content_vectors.hash_visible(w, h, &mut hasher);
        tv.chrome_vectors.hash_visible(w, h, &mut hasher);
        let hash_text_slice = |hasher: &mut std::collections::hash_map::DefaultHasher,
                               items: &[TextItem]| {
            0xE1u8.hash(hasher);
            for item in items.iter().filter(|i| {
                visible(
                    i.clip_pixel_x,
                    i.clip_pixel_y,
                    i.clip_bounds_width,
                    i.clip_bounds_height,
                )
            }) {
                hash_text_item(hasher, item);
            }
        };
        hash_text_slice(&mut hasher, tv.text_background.as_ref());
        // Match the interleaved tile passes. Separate flat and text streams lose
        // occlusion when identical backdrops swap order. Skip off-display tiles.
        let mut empty = std::collections::hash_map::DefaultHasher::new();
        hash_rr_list(&mut empty, &[]);
        hash_text_slice(&mut empty, &[]);
        for (idx, span) in build.tile_spans.iter().enumerate() {
            let mut tile = std::collections::hash_map::DefaultHasher::new();
            hash_visible_triangles(&mut tile, &tv.vertices[span.base_flat.clone()]);
            hash_rr_list(&mut tile, &tv.tile_rr[idx]);
            hash_visible_triangles(&mut tile, &tv.vertices[span.overlay_flat.clone()]);
            hash_text_slice(&mut tile, &tv.tile_text[idx]);
            let digest = tile.finish();
            if digest != empty.finish() {
                digest.hash(&mut hasher);
            }
        }
        hash_text_slice(&mut hasher, tv.text_content.as_ref());
        hash_text_slice(&mut hasher, tv.text_chrome.as_ref());
        hash_text_slice(&mut hasher, tv.context_menu_text.as_ref());
        hash_text_slice(&mut hasher, tv.affordance_items.as_ref());
        hash_text_slice(&mut hasher, tv.card_items.as_ref());
        tv.vector_primitives.hash_visible(w, h, &mut hasher);
        if let Some(wr) = &self.widget_renderer {
            let [standalone_quads, dock_quads] = tv.widget_quads;
            for (tag, quads) in [(0xAAu8, standalone_quads), (0xA9, dock_quads)] {
                tag.hash(&mut hasher);
                for quad in quads {
                    if let Some((entry, bounds)) = wr.drawable_widget(quad, w, h) {
                        hash_f32s(
                            &mut hasher,
                            &[bounds.x, bounds.y, bounds.width, bounds.height],
                        );
                        entry.pixels_hash.hash(&mut hasher);
                    }
                }
            }
        }
        for (tag, gpu) in [(0xABu8, tv.widget_gpu[0]), (0xAC, tv.widget_gpu[1])] {
            if let Some(g) = gpu {
                tag.hash(&mut hasher);
                g.hash_visible(w, h, &mut hasher);
            }
        }
        // Runtime hover proof has semantic identity as well as pixels. A new
        // instance with identical RGBA still needs its own native receipt.
        if let Some(frame) = build.widgets.presented_dock_hover(target, display) {
            for target in &frame.runtime_targets {
                0xA8u8.hash(&mut hasher);
                target.instance.hash(&mut hasher);
                target.instance_name.hash(&mut hasher);
                let hover = &target.behavior;
                hover.visibility_param.hash(&mut hasher);
                hover.delay_ms.hash(&mut hasher);
                hash_f32s(
                    &mut hasher,
                    &[
                        target.scene_bounds.x,
                        target.scene_bounds.y,
                        target.scene_bounds.width,
                        target.scene_bounds.height,
                        target.trigger.x,
                        target.trigger.y,
                        target.trigger.width,
                        target.trigger.height,
                        hover.hidden_value,
                        hover.visible_value,
                    ],
                );
            }
        }
        hasher.finish()
    }

    /// Render one frame of the scene to the surface (single-lock convenience).
    ///
    /// This is a thin wrapper that runs [`Compositor::build_windowed_frame`]
    /// immediately followed by [`Compositor::present_windowed_frame`]. The
    /// production windowed loop does NOT use this wrapper — it calls the two
    /// halves separately so it can drop the scene lock in between.
    /// Retained for tests and any caller that holds the scene throughout.
    ///
    /// This method is surface-agnostic: it works with any type implementing
    /// `CompositorSurface`.  The same code path executes in headless and windowed
    /// modes — only the surface implementation differs.
    ///
    /// "No conditional compilation for the render path."
    ///
    /// For headless pixel readback, use `render_frame_headless()` instead,
    /// which includes the `copy_to_buffer` step internally so that
    /// `surface.read_pixels()` returns the current frame's data.
    /// `render_frame()` does NOT copy pixels to the readback buffer — the
    /// encoder is created and consumed internally and is not exposed.
    ///
    /// Returns telemetry for this frame.
    pub fn render_frame(
        &mut self,
        scene: &mut SceneGraph,
        surface: &dyn CompositorSurface,
    ) -> FrameTelemetry {
        let (surf_w, surf_h) = surface.size();
        let build = self.build_windowed_frame(scene, surf_w, surf_h);
        self.present_windowed_frame(build, surface)
    }

    /// Render one frame and copy pixel data into the headless readback buffer.
    ///
    /// This is a convenience method for testing/CI that handles the extra
    /// `copy_to_buffer` step required for headless pixel readback.
    ///
    /// `copy_to_buffer` is appended to the encoder before `queue.submit()` via
    /// the shared `encode_frame` helper, which returns the encoder prior to
    /// submission so that this headless-specific step can be inserted cleanly.
    ///
    /// Returns telemetry for this frame.
    pub fn render_frame_headless(
        &mut self,
        scene: &mut SceneGraph,
        surface: &HeadlessSurface,
    ) -> FrameTelemetry {
        self.render_frame_headless_with_submission(scene, surface).0
    }

    /// Render through the same headless pipeline and report whether it submitted.
    ///
    /// This is an actual queue outcome, independent of microsecond rounding.
    /// A local headless submit is not a windowed surface present or scanout.
    pub fn render_frame_headless_with_submission(
        &mut self,
        scene: &mut SceneGraph,
        surface: &HeadlessSurface,
    ) -> (FrameTelemetry, bool) {
        self.invalidate_prepared_encode_cache();
        #[cfg(any(test, feature = "dev-mode"))]
        self.begin_headless_work_observation();
        let frame_start = std::time::Instant::now();
        self.frame_number += 1;

        // ── Drain local composer echo state ───────────────────
        self.drain_local_composer_state();

        let mut telemetry = FrameTelemetry::new(self.frame_number);

        // ── Phase-1 markdown cache prime (commit-time prime) ─────
        // The markdown cache MUST be primed at commit time (before
        // render_frame_headless is called) by an explicit `prime_markdown_cache`
        // call at the scene-commit site (Stage 3/4).  By the time this path
        // executes, the cache is already populated and this block is a no-op.
        //
        // Safety fallback: identical to render_frame — see that method for the
        // full correctness rationale.  In steady state this path is never taken.
        // `markdown_prime_us` stays 0 on all commit-primed frames.
        if scene.version != self.markdown_cache_scene_version {
            debug_assert!(
                false,
                "render_frame_headless: markdown cache was not commit-primed for scene \
                 version {} (cache version {}); falling back to in-render prime",
                scene.version, self.markdown_cache_scene_version,
            );
            self.prime_markdown_cache(scene);
            // Note: markdown_prime_us stays 0 (correctness fallback, not normal path).
        }

        // ── Phase-1 truncation cache prime  ─────────────
        // Same commit-time prime contract as the markdown cache — see render_frame
        // for the full correctness rationale.  In steady state this block is a
        // no-op because the caller already primed at commit time.
        if scene.version != self.truncation_cache_scene_version {
            // A version mismatch is an EXPECTED state: prime_truncation_cache's
            // mid-drag cadence gate defers re-primes during fast
            // geometry changes, so the sentinel legitimately lags scene.version
            // for one or more frames.  Trace (not debug_assert) and apply the
            // cadence-gated in-render prime to preserve correctness.
            tracing::trace!(
                scene_version = scene.version,
                cache_version = self.truncation_cache_scene_version,
                "render_frame_headless: truncation cache lags scene; applying \
                 cadence-gated in-render prime"
            );
            self.prime_truncation_cache(scene);
        }

        // Build the shared per-frame geometry (Background → tiles → Content →
        // Chrome zones) via the single source of truth shared with the windowed
        // and chrome render paths. Uses surface.size() — not self.width/height —
        // so vertex normalization is correct even if the HeadlessSurface was
        // created with different dimensions than the compositor's stored size.
        let (surf_w, surf_h) = surface.size();
        let sw = surf_w as f32;
        let sh = surf_h as f32;
        let (
            vertices,
            textured_cmds,
            bg_vertex_count,
            tile_spans,
            tiles_vertex_end,
            chrome_vertex_start,
        ) = self.build_frame_vertices_with_tiles(scene, sw, sh, &mut telemetry);

        // Collect drag handle entries once and reuse for both rendering and hit-region
        // population, avoiding a redundant second traversal at the end of the frame.
        let drag_handles = self.collect_drag_handle_entries(scene, sw, sh);
        let mut drag_handle_vertices: Vec<RectVertex> = Vec::new();
        self.append_drag_handle_vertices(scene, &drag_handles, &mut drag_handle_vertices, sw, sh);
        let mut drag_highlight_cmds = self.drag_highlight_cmds(scene, &drag_handles);
        drag_highlight_cmds.extend(self.drag_pill_cmds(scene, &drag_handles));

        // ── Widget texture sync before frame acquisition (same as windowed path).
        let widgets = self.prepare_widget_draws(scene, self.degradation_level, surf_w, surf_h);
        telemetry.widget_rasterized = self
            .widget_renderer
            .as_ref()
            .map(|wr| wr.rasterized_last_sync().to_vec())
            .unwrap_or_default();

        // Acquire frame via trait — same code path as render_frame().
        // HeadlessSurface never returns None, but we handle it for API
        // consistency and future-proofing. See WindowSurface for the case
        // where None signals a double swapchain-acquire failure.
        let frame = match surface.acquire_frame() {
            Some(f) => f,
            None => {
                // Surface unavailable: skip render pass, return zeroed telemetry.
                telemetry.frame_time_us = frame_start.elapsed().as_micros() as u64;
                return (telemetry, false);
            }
        };

        let (context_menu_cmds, context_menu_text) = self.collect_context_menu(scene, sw, sh);
        let render_menu_text = self.prepare_menu_text(&context_menu_text, surf_w, surf_h);

        let primary_target = FrameTarget::primary(surf_w, surf_h);
        let (widget_quads, dock_captions, dock_marks) = widgets.for_target(&primary_target, None);
        let widget_gpu = widgets.gpu_for_target(&primary_target, None);
        let widget_text: Vec<TextItem> = widget_gpu
            .into_iter()
            .flatten()
            .flat_map(|g| g.text.iter().cloned())
            .collect();
        let render_widget_text = self.prepare_widget_text(&widget_text, surf_w, surf_h);
        // Headless never uses overlay mode — pass false for the pipeline selector.
        let (mut encoder, encode_us, render_card_text, _) = self.encode_frame(
            &vertices,
            &frame.view,
            scene,
            &textured_cmds,
            surf_w,
            surf_h,
            false,
            bg_vertex_count,
            &tile_spans,
            tiles_vertex_end,
            chrome_vertex_start,
            dock_captions,
            dock_marks,
        );
        telemetry.stage6_render_encode_us = encode_us;

        // ── Image pass: draw textured quads on top of color geometry ─────────
        self.encode_image_pass(&mut encoder, &frame.view, &textured_cmds, sw, sh, None);

        // ── Widget pass: composite pre-synced textures + GPU widget layers ──
        widgets.publish_geometry(self.widget_renderer.as_ref(), scene, None);
        self.encode_widget_pass_prepared(&mut encoder, &frame.view, widget_quads, sw, sh);
        self.encode_widget_gpu_passes(
            &mut encoder,
            &frame.view,
            widget_gpu,
            render_widget_text,
            sw,
            sh,
        );
        self.encode_rounded_rect_pass(&mut encoder, &frame.view, &drag_highlight_cmds, sw, sh);
        self.encode_drag_handle_pass(&mut encoder, &frame.view, &drag_handle_vertices);

        // ── Keyboard focus ring (chrome layer) ───────────────────
        let mut focus_ring_vertices: Vec<RectVertex> = Vec::new();
        self.append_focus_ring_vertices(scene, &mut focus_ring_vertices, sw, sh);
        // ── Composer caret quad (chrome layer, same pass) ────────
        self.append_composer_caret_vertices(scene, &mut focus_ring_vertices, sw, sh);
        self.append_composer_preedit_underline_vertices(scene, &mut focus_ring_vertices, sw, sh);
        if !focus_ring_vertices.is_empty() {
            self.encode_drag_handle_pass(&mut encoder, &frame.view, &focus_ring_vertices);
        }

        // ── Chrome context menu ─────────────────────────────────
        if !context_menu_cmds.is_empty() {
            self.encode_rounded_rect_pass(&mut encoder, &frame.view, &context_menu_cmds, sw, sh);
        }
        if render_menu_text {
            self.encode_menu_text_pass(&mut encoder, &frame.view);
        }

        // System card last, above everything.
        let system_card_vertices = self.final_chrome_vertices(sw, sh, true);
        let (system_card_rounded_rects, _) = self.final_chrome_rounded_rects(sw, sh, true);
        self.encode_system_card_pass(
            &mut encoder,
            &frame.view,
            &system_card_vertices,
            &system_card_rounded_rects,
            render_card_text,
            (sw, sh),
        );

        // Headless-specific: copy rendered texture to readback buffer.
        // Must happen after all render passes and before submit.
        surface.copy_to_buffer(&mut encoder);

        let submit_start = std::time::Instant::now();
        self.queue.submit(std::iter::once(encoder.finish()));
        surface.present(); // no-op for headless
        drop(frame);
        self.device.poll(wgpu::Maintain::Wait);
        telemetry.stage7_gpu_submit_us = submit_start.elapsed().as_micros() as u64;

        telemetry.frame_time_us = frame_start.elapsed().as_micros() as u64;

        // Populate zone interaction hit regions for the next frame's hit-testing.
        // Must run after rendering so the region geometry is consistent with what
        // was just displayed.  This follows the snapshot-based design: regions
        // computed from the rendered geometry are used for hit-testing on the
        // next input event.
        self.populate_zone_hit_regions(scene, sw, sh);
        // Reuse the pre-computed drag_handles list rather than collecting again.
        self.populate_drag_handle_hit_regions_from(scene, drag_handles);

        #[cfg(any(test, feature = "dev-mode"))]
        self.record_headless_work();

        (telemetry, true)
    }
}
