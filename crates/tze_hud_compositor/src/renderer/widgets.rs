//! Widget renderer methods for the compositor.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tze_hud_scene::dock::{DockPassiveColumn, DockWidgetSlot};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::{
    FontFamily, RenderingPolicy, TextOverflow, WidgetHoverBehavior, WidgetParamAudience,
};
use tze_hud_scene::widget_deadline::widget_params_at;
use tze_hud_scene::{DegradationLevel, Rect};
use tze_hud_scene::{SceneId, WidgetParameterValue};

use crate::display::{DisplayRect, FrameTarget};
use crate::pipeline::{RoundedRectBorder, RoundedRectDrawCmd};
use crate::text::TextItem;
use crate::widget::{
    WidgetDrawGeometry, WidgetDrawQuad, WidgetRenderer, same_dock_presentation, snap_composite_rect,
};

use super::token_colors::{canonical_color, canonical_number, resolve_token_color};

/// The visible label identity and exact successful upload of one compact card.
#[derive(Clone, Debug)]
pub struct DockHoverCard {
    pub instance: SceneId,
    pub label: Arc<str>,
    pub bounds: Rect,
    pub delay: Duration,
    pub pixels: [u8; 32],
}

impl DockHoverCard {
    pub fn same_visit(&self, other: &Self) -> bool {
        self.same_place(other) && self.label == other.label
    }

    pub fn same_pixels(&self, other: &Self) -> bool {
        self.same_place(other) && self.pixels == other.pixels
    }

    fn same_place(&self, other: &Self) -> bool {
        self.instance == other.instance && self.bounds == other.bounds
    }
}

/// An authored runtime parameter and its trigger on an actually drawn dock quad.
#[derive(Debug)]
pub struct DockRuntimeHoverTarget {
    pub instance: SceneId,
    pub instance_name: String,
    /// Authoritative unsnapped Scene slot, checked again before a local write.
    pub scene_bounds: Rect,
    /// The snapped quad and its authored trigger in Scene pixels.
    pub bounds: Rect,
    pub trigger: Rect,
    pub behavior: WidgetHoverBehavior,
    pub pixels: [u8; 32],
}

/// One drawn dock session caption that can show a hover tooltip.
#[derive(Clone, Debug)]
pub struct DockCaptionHover {
    pub namespace: Arc<str>,
    pub label: Arc<str>,
    pub bounds: Rect,
    pub row_bounds: Rect,
    pub waiting: bool,
    pub reported: Option<tze_hud_scene::dock::DockScopePresence>,
    pub unread: usize,
    pub reply_status: Option<&'static str>,
    pub last_call_ms: Option<Arc<std::sync::atomic::AtomicU64>>,
    pub delay: Duration,
}

impl DockCaptionHover {
    pub fn same_visit(&self, other: &Self) -> bool {
        self.namespace == other.namespace
            && self.bounds == other.bounds
            && self.row_bounds == other.row_bounds
            && self.label == other.label
            && self.waiting == other.waiting
            && self.reported == other.reported
            && self.unread == other.unread
            && self.reply_status == other.reply_status
    }
}

/// Captured from drawable texture entries for one verified display. The
/// swapchain acknowledges this receipt only when the image actually presents.
#[derive(Debug)]
pub struct DockHoverFrame {
    pub column: DockPassiveColumn,
    pub cards: Vec<Arc<DockHoverCard>>,
    pub runtime_targets: Vec<DockRuntimeHoverTarget>,
    pub captions: Vec<Arc<DockCaptionHover>>,
}

/// Ties actual presented pixels to the lifetime of one drawable.
#[derive(Clone, Debug)]
pub struct PresentedDockHover {
    pub frame: Arc<DockHoverFrame>,
    pub surface_epoch: Arc<AtomicBool>,
}

impl DockHoverFrame {
    pub fn presented_equivalent(&self, column: &DockPassiveColumn, card: &DockHoverCard) -> bool {
        self.column.shares_attachment(column)
            && self.cards.iter().any(|painted| painted.same_pixels(card))
    }

    /// The old proof still represents this already-started semantic visit.
    /// This grants continuity while a successful new raster awaits present.
    pub fn retains_visit(&self, column: &DockPassiveColumn, card: &DockHoverCard) -> bool {
        self.column.shares_attachment(column)
            && self
                .cards
                .iter()
                .any(|painted| painted.same_visit(card) || painted.same_pixels(card))
    }

    pub fn presented_caption(
        &self,
        column: &DockPassiveColumn,
        caption: &DockCaptionHover,
    ) -> bool {
        self.column.shares_attachment(column)
            && self
                .captions
                .iter()
                .any(|painted| painted.same_visit(caption))
    }
}

#[derive(Clone, Debug)]
pub enum DockTooltipTarget {
    Card(Arc<DockHoverCard>),
    Caption {
        caption: Arc<DockCaptionHover>,
        text: Arc<str>,
    },
}

impl DockTooltipTarget {
    pub fn bounds(&self) -> Rect {
        match self {
            Self::Card(card) => card.bounds,
            Self::Caption { caption, .. } => caption.bounds,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Self::Card(card) => &card.label,
            Self::Caption { text, .. } => text,
        }
    }

    pub fn band(&self, column: Rect) -> Rect {
        match self {
            Self::Card(_) => column,
            Self::Caption { caption, .. } => caption.row_bounds,
        }
    }
}

#[derive(Debug)]
pub struct DockTooltipRequest {
    pub column: DockPassiveColumn,
    pub target: DockTooltipTarget,
    pub surface_epoch: Arc<AtomicBool>,
    /// Verified available rectangle in Scene pixels.
    pub work_area: Rect,
    presented: AtomicBool,
}

impl DockTooltipRequest {
    pub fn new(
        column: DockPassiveColumn,
        card: Arc<DockHoverCard>,
        surface_epoch: Arc<AtomicBool>,
        work_area: Rect,
    ) -> Self {
        Self {
            column,
            target: DockTooltipTarget::Card(card),
            surface_epoch,
            work_area,
            presented: AtomicBool::new(false),
        }
    }

    pub fn new_caption(
        column: DockPassiveColumn,
        caption: Arc<DockCaptionHover>,
        text: Arc<str>,
        surface_epoch: Arc<AtomicBool>,
        work_area: Rect,
    ) -> Self {
        Self {
            column,
            target: DockTooltipTarget::Caption { caption, text },
            surface_epoch,
            work_area,
            presented: AtomicBool::new(false),
        }
    }

    pub fn card(&self) -> Option<&Arc<DockHoverCard>> {
        match &self.target {
            DockTooltipTarget::Card(card) => Some(card),
            DockTooltipTarget::Caption { .. } => None,
        }
    }

    pub fn is_presented(&self) -> bool {
        self.presented.load(Ordering::Acquire)
    }

    pub(crate) fn acknowledge_present(&self) {
        self.presented.store(true, Ordering::Release);
    }

    #[cfg(feature = "dev-mode")]
    #[doc(hidden)]
    pub fn acknowledge_for_testing(&self) {
        self.acknowledge_present();
    }
}

pub type DockTooltipHandle = Arc<arc_swap::ArcSwapOption<DockTooltipRequest>>;

pub(super) struct DockTooltipPaint {
    pub(super) backdrop: RoundedRectDrawCmd,
    pub(super) overlays: Vec<RoundedRectDrawCmd>,
    pub(super) text: TextItem,
    pub(super) request: Arc<DockTooltipRequest>,
}

#[derive(Default)]
pub(super) struct WidgetDraws {
    primary: Vec<WidgetDrawQuad>,
    primary_gpu: crate::widget_gpu::WidgetGpuDraws,
    primary_gpu_bounds: Vec<(String, Rect)>,
    dock: Option<DockDraws>,
}

struct DockDraws {
    display: DisplayRect,
    quads: Vec<WidgetDrawQuad>,
    gpu: crate::widget_gpu::WidgetGpuDraws,
    gpu_bounds: Vec<(String, Rect)>,
    captions: Vec<TextItem>,
    marks: Vec<RoundedRectDrawCmd>,
    hover: Option<Arc<DockHoverFrame>>,
    tooltip: Option<DockTooltipPaint>,
}

impl DockDraws {
    fn matches(&self, target: &FrameTarget, display: Option<&str>) -> bool {
        self.display.rect == target_rect(target)
            && self.display.primary == target.primary
            && match display {
                Some(name) => name == self.display.name,
                None => target.primary,
            }
    }
}

fn target_rect(target: &FrameTarget) -> Rect {
    Rect::new(
        target.x,
        target.y,
        target.width as f32,
        target.height as f32,
    )
}

impl WidgetDraws {
    pub(super) fn for_target(
        &self,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> ([&[WidgetDrawQuad]; 2], &[TextItem], &[RoundedRectDrawCmd]) {
        let primary = if target.primary {
            self.primary.as_slice()
        } else {
            &[]
        };
        let dock = self
            .dock
            .as_ref()
            .filter(|dock| dock.matches(target, display));
        match dock {
            Some(dock) => ([primary, &dock.quads], &dock.captions, &dock.marks),
            None => ([primary, &[]], &[], &[]),
        }
    }

    pub(super) fn gpu_for_target(
        &self,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> [Option<&crate::widget_gpu::WidgetGpuDraws>; 2] {
        let primary = (target.primary && !self.primary_gpu.is_empty()).then_some(&self.primary_gpu);
        let dock = self
            .dock
            .as_ref()
            .filter(|dock| dock.matches(target, display) && !dock.gpu.is_empty())
            .map(|dock| &dock.gpu);
        [primary, dock]
    }

    pub(super) fn tooltip_for_target(
        &self,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> Option<&DockTooltipPaint> {
        self.dock
            .as_ref()
            .filter(|dock| dock.matches(target, display))?
            .tooltip
            .as_ref()
    }

    pub(super) fn dock_hover(&self) -> Option<&Arc<DockHoverFrame>> {
        self.dock.as_ref()?.hover.as_ref()
    }

    pub(super) fn presented_dock_hover(
        &self,
        target: &FrameTarget,
        display: Option<&str>,
    ) -> Option<Arc<DockHoverFrame>> {
        self.dock
            .as_ref()
            .filter(|dock| dock.matches(target, display))?
            .hover
            .clone()
    }

    fn collect_dock_hover(&mut self, scene: &SceneGraph, wr: Option<&WidgetRenderer>) {
        let Some(dock) = &mut self.dock else { return };
        let Some(column) = scene.dock_passive_column() else {
            return;
        };
        if column.target != dock.display.name || column.display != dock.display.rect {
            return;
        }
        let mut cards = Vec::new();
        let mut runtime_targets = Vec::new();
        if let Some(wr) = wr {
            for quad in &dock.quads {
                let Some((entry, mut bounds)) =
                    wr.drawable_widget(quad, dock.display.rect.width, dock.display.rect.height)
                else {
                    continue;
                };
                let Some(pixels) = entry.dock_pixels.filter(|_| !entry.dirty) else {
                    continue;
                };
                let Some(instance) = scene.widget_registry.instances.get(&quad.instance_name)
                else {
                    continue;
                };
                let Some(def) = scene
                    .widget_registry
                    .get_definition(&instance.widget_type_name)
                else {
                    continue;
                };
                bounds.x += dock.display.rect.x;
                bounds.y += dock.display.rect.y;

                let presentation = entry.dock_presentation.as_deref();
                if let Some(presentation) = presentation
                    && presentation.uses_builtin_countdown_layout()
                {
                    let Some(uploaded_label) = entry.clipped_compact_label.as_ref() else {
                        continue;
                    };
                    let Some(WidgetParameterValue::String(label)) =
                        instance.current_params.get("label")
                    else {
                        continue;
                    };
                    let Some(hover) = presentation
                        .hover_behavior
                        .as_ref()
                        .or(def.hover_behavior.as_ref())
                    else {
                        continue;
                    };
                    if uploaded_label.as_ref() == label.as_str() {
                        cards.push(Arc::new(DockHoverCard {
                            instance: instance.id,
                            label: Arc::clone(uploaded_label),
                            bounds,
                            delay: Duration::from_millis(u64::from(hover.delay_ms)),
                            pixels: *pixels.as_bytes(),
                        }));
                    }
                    continue;
                }

                let behavior = match presentation {
                    Some(presentation) => presentation.hover_behavior.as_ref(),
                    None => def.hover_behavior.as_ref(),
                };
                let Some(behavior) = behavior.filter(|behavior| {
                    entry.dock_raster_current
                        && def.parameter_schema.iter().any(|param| {
                            param.name == behavior.visibility_param
                                && param.audience == WidgetParamAudience::Runtime
                        })
                }) else {
                    continue;
                };
                let DockWidgetSlot::Placed(scene_bounds) =
                    scene.dock_widget_slot(&quad.instance_name)
                else {
                    continue;
                };
                let trigger = behavior.trigger_rect;
                runtime_targets.push(DockRuntimeHoverTarget {
                    instance: instance.id,
                    instance_name: quad.instance_name.clone(),
                    scene_bounds,
                    bounds,
                    trigger: Rect::new(
                        bounds.x + bounds.width * trigger.x_pct,
                        bounds.y + bounds.height * trigger.y_pct,
                        bounds.width * trigger.width_pct,
                        bounds.height * trigger.height_pct,
                    ),
                    behavior: behavior.clone(),
                    pixels: *pixels.as_bytes(),
                });
            }
            for (instance_name, local_bounds) in &dock.gpu_bounds {
                let Some(instance) = scene.widget_registry.instances.get(instance_name) else {
                    continue;
                };
                let Some(def) = scene
                    .widget_registry
                    .get_definition(&instance.widget_type_name)
                else {
                    continue;
                };
                let presentation = scene.widget_dock_presentation(instance);
                let behavior = match presentation {
                    Some(p) => p.hover_behavior.as_ref(),
                    None => def.hover_behavior.as_ref(),
                };
                let Some(behavior) = behavior.filter(|behavior| {
                    def.parameter_schema.iter().any(|param| {
                        param.name == behavior.visibility_param
                            && param.audience == WidgetParamAudience::Runtime
                    })
                }) else {
                    continue;
                };
                let DockWidgetSlot::Placed(scene_bounds) = scene.dock_widget_slot(instance_name)
                else {
                    continue;
                };
                let mut bounds = *local_bounds;
                bounds.x += dock.display.rect.x;
                bounds.y += dock.display.rect.y;
                let trigger = behavior.trigger_rect;
                let mut h = blake3::Hasher::new();
                h.update(instance_name.as_bytes());
                for f in [bounds.x, bounds.y, bounds.width, bounds.height] {
                    h.update(&f.to_le_bytes());
                }
                h.update(&scene.widget_registry.visual_epoch.to_le_bytes());
                runtime_targets.push(DockRuntimeHoverTarget {
                    instance: instance.id,
                    instance_name: instance_name.clone(),
                    scene_bounds,
                    bounds,
                    trigger: Rect::new(
                        bounds.x + bounds.width * trigger.x_pct,
                        bounds.y + bounds.height * trigger.y_pct,
                        bounds.width * trigger.width_pct,
                        bounds.height * trigger.height_pct,
                    ),
                    behavior: behavior.clone(),
                    pixels: *h.finalize().as_bytes(),
                });
            }
        }
        let mut captions = Vec::new();
        if scene.widgets_shown()
            && let Some(roster) = scene.dock_roster_view()
        {
            for row in roster.rows {
                let Some(bounds) = row.caption_rect.filter(|_| row.drawn) else {
                    continue;
                };
                let label = row.session.unwrap_or(row.agent);
                let reply_status = match scene.dock_reply_target(&row.namespace) {
                    Err("Queued") => Some("instruction queued"),
                    Err("Reply unavailable") => Some("reply unavailable"),
                    _ => None,
                };
                captions.push(Arc::new(DockCaptionHover {
                    namespace: Arc::from(row.namespace),
                    label: Arc::from(label),
                    bounds,
                    row_bounds: row.row_rect.unwrap_or(bounds),
                    waiting: row.waiting,
                    reported: row.reported,
                    unread: row.unread,
                    reply_status,
                    last_call_ms: row.last_call_ms,
                    delay: Duration::from_millis(180),
                }));
            }
        }
        if !cards.is_empty() || !runtime_targets.is_empty() || !captions.is_empty() {
            dock.hover = Some(Arc::new(DockHoverFrame {
                column: column.clone(),
                cards,
                runtime_targets,
                captions,
            }));
        }
    }

    pub(super) fn publish_geometry(
        &self,
        wr: Option<&WidgetRenderer>,
        scene: &mut SceneGraph,
        windowed_primary: Option<FrameTarget>,
    ) {
        if let Some(dock) = &self.dock
            && windowed_primary.is_some()
        {
            scene.certify_dock_passive_column(&dock.display.name, dock.display.rect);
        }
        let geometry = &mut scene.overlay.widget_geometry;
        geometry.clear();
        let Some(wr) = wr else { return };
        let publish = |geometry: &mut Vec<tze_hud_scene::graph::overlay::WidgetGeometry>,
                       quads: &[WidgetDrawQuad],
                       gpu_bounds: &[(String, Rect)],
                       display: Rect| {
            geometry.extend(quads.iter().filter_map(|quad| {
                let (_, mut bounds) = wr.drawable_widget(quad, display.width, display.height)?;
                bounds.x += display.x;
                bounds.y += display.y;
                Some(tze_hud_scene::graph::overlay::WidgetGeometry {
                    instance_name: quad.instance_name.clone(),
                    bounds,
                })
            }));
            for (name, mut bounds) in gpu_bounds.iter().cloned() {
                bounds.x += display.x;
                bounds.y += display.y;
                geometry.push(tze_hud_scene::graph::overlay::WidgetGeometry {
                    instance_name: name,
                    bounds,
                });
            }
        };
        if let Some(primary) = windowed_primary {
            publish(
                geometry,
                &self.primary,
                &self.primary_gpu_bounds,
                target_rect(&primary),
            );
        }
        // Direct headless only submits its primary surface.
        if let Some(dock) = &self.dock
            && (windowed_primary.is_some() || dock.display.primary)
        {
            publish(geometry, &dock.quads, &dock.gpu_bounds, dock.display.rect);
        }
    }
}

impl super::Compositor {
    pub fn poll_dock_tooltip(&mut self) -> bool {
        let request = self.dock_tooltip.load_full();
        if match (&request, &self.dock_tooltip_current) {
            (Some(next), Some(old)) => Arc::ptr_eq(next, old),
            (None, None) => true,
            _ => false,
        } {
            return false;
        }
        self.dock_tooltip_current = request;
        true
    }

    pub(super) fn prepare_dock_tooltip(&mut self, scene: &SceneGraph, widgets: &mut WidgetDraws) {
        widgets.collect_dock_hover(scene, self.widget_renderer.as_ref());
        let Some(dock) = &mut widgets.dock else {
            return;
        };
        let Some(hover) = &dock.hover else { return };
        // Pin the local editor to its live caption, even when the pointer leaves.
        let editor = scene.overlay.dock_reply.as_ref().and_then(|view| {
            let row = hover
                .captions
                .iter()
                .find(|row| scene.dock_reply_target(&row.namespace) == Ok(view.publication_id))?;
            let limit = if view.at_capacity {
                " · 512 byte limit"
            } else {
                ""
            };
            let header = format!("{}{limit}\n", row.label);
            let label = format!("{header}{}\nEnter to send · Esc to close", view.text);
            let len = view.text.len();
            let req = Arc::new(DockTooltipRequest::new_caption(
                hover.column.clone(),
                row.clone(),
                label.into(),
                Arc::new(AtomicBool::new(true)),
                hover.column.display,
            ));
            Some((
                req,
                (view.cursor_byte.min(len), view.selection_anchor.min(len)),
            ))
        });
        let (request, editor_cursor) = match editor.as_ref() {
            Some((req, cur)) => (req, Some(*cur)),
            None => match self.dock_tooltip_current.as_ref() {
                Some(req) => (req, None),
                None => return,
            },
        };
        let target_matches = match &request.target {
            DockTooltipTarget::Card(req_card) => hover.cards.iter().any(|card| {
                req_card.same_visit(card) && (request.is_presented() || req_card.same_pixels(card))
            }),
            DockTooltipTarget::Caption { caption, .. } => hover
                .captions
                .iter()
                .any(|painted| painted.same_visit(caption)),
        };
        if !request.surface_epoch.load(Ordering::Acquire)
            || !hover.column.shares_attachment(&request.column)
            || !target_matches
        {
            return;
        }
        let Some(projection) = scene.dock_projection() else {
            return;
        };
        let Some(rasterizer) = self.text_rasterizer.as_mut() else {
            return;
        };
        let Some(mut layout) = layout_dock_tooltip(
            request,
            editor_cursor,
            projection.pixels_per_dp,
            &self.token_map,
            rasterizer.font_system_mut(),
        ) else {
            return;
        };
        layout.backdrop.color = self.gpu_color(layout.fill);
        if let (Some(style), Some(color)) = (&mut layout.backdrop.border, layout.border) {
            style.color = self.gpu_color(color);
        }
        let overlays = layout
            .overlays
            .into_iter()
            .map(|(mut cmd, color)| {
                cmd.color = self.gpu_color(color);
                cmd
            })
            .collect();
        dock.tooltip = Some(DockTooltipPaint {
            backdrop: layout.backdrop,
            overlays,
            text: layout.text,
            request: request.clone(),
        });
    }

    /// Settle dock geometry before the ordinary frame gate, using the existing
    /// exit motion. Headless has no pointer and can always settle.
    pub fn advance_dock_compaction(&self, scene: &mut SceneGraph, windowed: bool) -> bool {
        use super::easing::Easing;
        let _ = scene.expire_dock_roster_done();
        let _ = scene.reconcile_dock_roster_collapse(windowed);
        let ease: fn(f32) -> f32 = match self.zone_motion.exit {
            Easing::Linear => |t| Easing::Linear.apply(t),
            Easing::EaseInOut => |t| Easing::EaseInOut.apply(t),
            Easing::EaseOutQuad => |t| Easing::EaseOutQuad.apply(t),
            Easing::EaseInQuad => |t| Easing::EaseInQuad.apply(t),
        };
        let duration = if tze_hud_config::tokens::os_reduce_motion(&self.token_map) {
            0
        } else {
            u64::from(self.zone_motion.exit_ms) * 1_000
        };
        scene.advance_dock_compaction(windowed, duration, ease)
    }

    /// Countdowns are a one-shot display deadline, never a frame-rate animation.
    pub fn next_widget_deadline_wall_us(&self, scene: &SceneGraph) -> Option<u64> {
        if self.safe_mode_overlay {
            None
        } else {
            let dock_missing = self.named_dock_target_missing(scene);
            scene.next_widget_deadline_wall_us_where(|instance| {
                !dock_missing || !scene.is_dock_widget(&instance.instance_name)
            })
        }
    }

    /// The idle gate runs before texture sync. Compare the text that would be
    /// drawn now against the last submitted widget parameters before parking.
    pub fn widget_deadline_needs_render(&self, scene: &SceneGraph) -> bool {
        if self.safe_mode_overlay || scene.widget_time_paused() || !scene.widgets_shown() {
            return false;
        }
        let Some(renderer) = self.widget_renderer.as_ref() else {
            return false;
        };
        let dock_missing = self.named_dock_target_missing(scene);
        let now = scene.now_wall_us();
        scene.widget_registry.instances.values().any(|instance| {
            (!dock_missing || !scene.is_dock_widget(&instance.instance_name))
                && scene.widget_visible(instance)
                && instance.current_params.iter().any(|(name, value)| {
                    let WidgetParameterValue::Deadline(deadline) = value else {
                        return false;
                    };
                    let displayed = WidgetParameterValue::String(deadline.display_at(now));
                    renderer
                        .texture_entry(&instance.instance_name)
                        .and_then(|e| e.last_rendered_params.get(name))
                        != Some(&displayed)
                })
        })
    }

    /// Initialize (or re-initialize) the widget renderer for the given surface format.
    ///
    /// Must be called once before widget textures can be composited. For headless
    /// compositors, `format` should be `Rgba8UnormSrgb`. For windowed compositors,
    /// use the negotiated swapchain format.
    ///
    /// Calling this multiple times replaces the existing renderer (e.g. on surface
    /// reconfiguration or format change). Any cached textures are discarded.
    pub fn init_widget_renderer(&mut self, format: wgpu::TextureFormat) {
        let mut renderer = WidgetRenderer::new(&self.device, format);
        if let Some(ledger) = &self.resident_ledger {
            renderer.set_resident_ledger(ledger.clone());
        }
        if let Some(fit) = &self.text_fit {
            renderer.set_text_fit(std::sync::Arc::clone(fit));
        }
        self.widget_renderer = Some(renderer);
        tracing::debug!(format = ?format, "widget renderer initialized");
    }

    pub fn set_resident_ledger(&mut self, ledger: tze_hud_resource::ResidentLedger) {
        if let Some(renderer) = &mut self.widget_renderer {
            renderer.set_resident_ledger(ledger.clone());
        }
        self.resident_ledger = Some(ledger);
    }

    /// Get a mutable reference to the widget renderer, if initialized.
    pub fn widget_renderer_mut(&mut self) -> Option<&mut WidgetRenderer> {
        self.widget_renderer.as_mut()
    }

    /// Get a reference to the widget renderer, if initialized.
    pub fn widget_renderer(&self) -> Option<&WidgetRenderer> {
        self.widget_renderer.as_ref()
    }

    pub(super) fn dock_draw_display(
        &self,
        scene: &SceneGraph,
        primary: &FrameTarget,
    ) -> Option<&DisplayRect> {
        let projection = scene.dock_projection()?;
        let target = projection.target.as_deref()?;
        self.display_layout.displays().iter().find(|display| {
            display.name == target
                && display.rect == projection.layout.display
                && (!display.primary || display.rect == target_rect(primary))
        })
    }

    fn named_dock_target_missing(&self, scene: &SceneGraph) -> bool {
        scene.dock_projection().is_some_and(|p| p.target.is_some())
            && self
                .dock_draw_display(scene, &FrameTarget::primary(self.width, self.height))
                .is_none()
    }

    #[cfg(test)]
    pub(super) fn dock_caption_items(
        &self,
        scene: &SceneGraph,
        display: &DisplayRect,
    ) -> Vec<TextItem> {
        self.dock_captions_and_marks(scene, display, false).0
    }

    pub(super) fn dock_caption_items_for_cache(
        &self,
        scene: &SceneGraph,
        display: &DisplayRect,
    ) -> Vec<TextItem> {
        self.dock_captions_and_marks(scene, display, true).0
    }

    fn dock_captions_and_marks(
        &self,
        scene: &SceneGraph,
        display: &DisplayRect,
        for_cache: bool,
    ) -> (Vec<TextItem>, Vec<RoundedRectDrawCmd>) {
        let Some(projection) = scene.dock_projection() else {
            return (Vec::new(), Vec::new());
        };
        if !scene.widgets_shown()
            || !scene.dock_has_visible_rows()
            || self.text_rasterizer.is_none()
            || (!scene.dock_roster_enabled() && self.widget_renderer.is_none())
        {
            return (Vec::new(), Vec::new());
        }
        let tokens = &self.token_map;
        let number = |key| {
            tokens
                .get(key)
                .and_then(|value| tze_hud_config::tokens::parse_numeric(value))
                .filter(|value| *value > 0.0)
                .unwrap_or_else(|| canonical_number(key))
        };
        let scale = projection.pixels_per_dp * projection.layout.scale;
        let size = number("type.label.m.size") * scale * 1.5;
        let line = number("type.label.m.line_height") * scale * 1.5;
        if !size.is_finite() || !line.is_finite() || size <= 0.0 || line < 1.0 {
            return (Vec::new(), Vec::new());
        }
        let font = match tokens.get("type.label.m.family").map(String::as_str) {
            Some("monospace") => FontFamily::SystemMonospace,
            Some("serif") => FontFamily::SystemSerif,
            _ => FontFamily::SystemSansSerif,
        };
        let tok_color =
            |key: &str| resolve_token_color(tokens, key).or_else(|| canonical_color(key));
        let secondary_color = tok_color("color.on_surface.variant");
        let primary_color = tok_color("color.on_surface");
        let pill_fill = tok_color("color.surface.container.low").map(|mut c| {
            c.a *= number("opacity.surface").clamp(0.0, 1.0);
            c
        });
        let pill_border = tok_color("color.outline.variant");
        let accent_color = tok_color("color.primary");
        let pill_radius = number("shape.s") * scale;
        let border_w = number("stroke.border.width") * scale;
        let pill_pad = number("space.xs") * scale;
        let solid_rect =
            |r: Rect, radius: f32, color: tze_hud_scene::Rgba, border| RoundedRectDrawCmd {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
                radius,
                color: self.gpu_color(color),
                border,
                clip: None,
            };
        let push_pill =
            |marks: &mut Vec<RoundedRectDrawCmd>, r: Rect, edge: Option<tze_hud_scene::Rgba>| {
                if !for_cache && let Some(fill) = pill_fill {
                    let border = edge.map(|c| RoundedRectBorder {
                        width: border_w,
                        color: self.gpu_color(c),
                    });
                    marks.push(solid_rect(r, pill_radius.min(r.height * 0.5), fill, border));
                }
            };
        let base_policy = |text_color| RenderingPolicy {
            font_family: Some(font),
            font_size_px: Some(size),
            font_weight: Some(number("type.label.m.weight") as u16),
            text_color,
            overflow: Some(TextOverflow::Ellipsis),
            margin_px: Some(0.0),
            ..Default::default()
        };
        let secondary_policy = base_policy(secondary_color);
        let make_text = |text: &str, r: Rect, policy: &RenderingPolicy| {
            let y = r.y + (r.height - line) * 0.5;
            let mut item =
                TextItem::from_zone_policy(text, r.x, y, r.width, line, policy, 1.0, 1.0);
            item.line_height_multiplier = line / item.font_size_px;
            item.clip_pixel_y = r.y.max(y);
            item.clip_bounds_height = (r.y + r.height - item.clip_pixel_y).min(line);
            item
        };

        if !scene.dock_roster_enabled() {
            let layout = &projection.layout;
            let (mut items, mut marks) = (Vec::new(), Vec::new());
            for (index, row) in scene.dock_rows().iter().enumerate() {
                let Some(caption) = scene.dock_caption(&row.namespace) else {
                    continue;
                };
                let bounds = if for_cache {
                    (index < layout.capacity).then(|| layout.caption(index))
                } else {
                    scene.dock_caption_rect(index)
                };
                let Some(bounds) = bounds.filter(|b| b.width >= 1.0) else {
                    continue;
                };
                let local = Rect::new(
                    bounds.x - display.rect.x,
                    bounds.y - display.rect.y,
                    bounds.width,
                    bounds.height,
                );
                push_pill(&mut marks, local, pill_border);
                items.push(make_text(
                    caption,
                    Rect::new(
                        local.x + pill_pad,
                        local.y,
                        (local.width - 2.0 * pill_pad).max(1.0),
                        local.height,
                    ),
                    &secondary_policy,
                ));
            }
            return (items, marks);
        }

        let Some(roster) = scene.dock_roster_view() else {
            return (Vec::new(), Vec::new());
        };
        let primary_policy = base_policy(primary_color);
        let caution_color = tok_color("color.caution");
        let swatch_w = 3.0 * scale;
        let swatch_reserve = if scene.dock_session_hue() {
            swatch_w + 2.0 * scale
        } else {
            0.0
        };
        let mark_size = projection.layout.mark_size();
        let slot_reserve = pill_pad + swatch_reserve + mark_size + pill_pad;
        let hovered_row = scene.overlay.dock_hovered_row.as_deref();
        let hover_opacity = number("state.hover.opacity").clamp(0.0, 1.0);
        let pressed_opacity = number("state.pressed.opacity").clamp(0.0, 1.0);
        let draw_chip = |marks: &mut Vec<RoundedRectDrawCmd>,
                         items: &mut Vec<TextItem>,
                         r: Rect,
                         label: &str,
                         chrome: tze_hud_scene::ChromeLocalState,
                         always_accent: bool,
                         centered: bool| {
            let active = chrome.hovered || chrome.pressed;
            let edge = if always_accent || active {
                accent_color.or(pill_border)
            } else {
                pill_border
            };
            push_pill(marks, r, edge);
            if !for_cache
                && active
                && let Some(base) = primary_color
            {
                let alpha = if chrome.pressed {
                    pressed_opacity
                } else {
                    hover_opacity
                };
                let bg = tze_hud_scene::Rgba::new(base.r, base.g, base.b, base.a * alpha);
                marks.push(solid_rect(r, pill_radius.min(r.height * 0.5), bg, None));
            }
            let base = if always_accent || active {
                &primary_policy
            } else {
                &secondary_policy
            };
            let (text_rect, policy) = if centered {
                (
                    r,
                    RenderingPolicy {
                        text_align: Some(tze_hud_scene::types::TextAlign::Center),
                        ..base.clone()
                    },
                )
            } else {
                (
                    Rect::new(
                        r.x + pill_pad,
                        r.y,
                        (r.width - 2.0 * pill_pad).max(1.0),
                        r.height,
                    ),
                    base.clone(),
                )
            };
            items.push(make_text(label, text_rect, &policy));
        };
        let (mut items, mut marks) = (Vec::new(), Vec::new());
        for row in &roster.rows {
            let bounds = if row.drawn {
                row.caption_rect
            } else if for_cache {
                let h = match row.section {
                    tze_hud_scene::dock::DockRowSection::Widget => projection.layout.row_height(),
                    tze_hud_scene::dock::DockRowSection::Roster => {
                        projection.layout.roster_row_height()
                    }
                };
                Some(Rect::new(
                    projection.layout.column.x,
                    projection.layout.column.y,
                    projection.layout.caption_width(),
                    h,
                ))
            } else {
                None
            };
            let Some(bounds) = bounds else { continue };
            let local = Rect::new(
                bounds.x - display.rect.x,
                bounds.y - display.rect.y,
                bounds.width,
                bounds.height,
            );
            let is_hovered = hovered_row == Some(row.namespace.as_str());
            push_pill(
                &mut marks,
                local,
                if is_hovered {
                    accent_color.or(pill_border)
                } else {
                    pill_border
                },
            );
            if !for_cache
                && let Some(hue_n) = row.hue_index
                && swatch_w >= 1.0
            {
                let key = format!("color.session.{hue_n}");
                if let Some(hue_color) = tok_color(&key) {
                    let sh = (local.height - 8.0 * scale)
                        .max(mark_size)
                        .min(local.height);
                    let sr = Rect::new(
                        local.x + pill_pad,
                        local.y + (local.height - sh) * 0.5,
                        swatch_w,
                        sh,
                    );
                    marks.push(solid_rect(
                        sr,
                        (swatch_w * 0.5).min(sh * 0.5),
                        hue_color,
                        None,
                    ));
                }
            }
            if mark_size >= 1.0 {
                let mr = Rect::new(
                    local.x + pill_pad + swatch_reserve,
                    local.y + (local.height - mark_size) * 0.5,
                    mark_size,
                    mark_size,
                );
                let ring_stroke = (2.25 * scale).max(1.0).min(mark_size * 0.3);
                match row.mark {
                    Some(tze_hud_scene::dock::DockRowMark::Waiting) if !for_cache => {
                        if let Some(c) = caution_color {
                            marks.push(solid_rect(mr, mark_size * 0.5, c, None));
                        }
                    }
                    Some(tze_hud_scene::dock::DockRowMark::Blocked(_)) if !for_cache => {
                        if let Some(c) = caution_color {
                            marks.push(self.border_only_cmd(mr, mark_size * 0.5, ring_stroke, c));
                        }
                    }
                    Some(tze_hud_scene::dock::DockRowMark::Working) if !for_cache => {
                        if let Some(c) = secondary_color {
                            marks.push(self.border_only_cmd(mr, mark_size * 0.5, ring_stroke, c));
                        }
                    }
                    Some(tze_hud_scene::dock::DockRowMark::Done) => {
                        let cs = mark_size.min(size).max(1.0);
                        let cp = RenderingPolicy {
                            font_size_px: Some(cs),
                            overflow: Some(TextOverflow::Clip),
                            text_align: Some(tze_hud_scene::types::TextAlign::Center),
                            ..secondary_policy.clone()
                        };
                        let y = local.y + (local.height - cs) * 0.5;
                        let mut item = TextItem::from_zone_policy(
                            "\u{2713}", mr.x, y, mr.width, cs, &cp, 1.0, 1.0,
                        );
                        item.line_height_multiplier = 1.0;
                        item.clip_pixel_y = local.y.max(y);
                        item.clip_bounds_height =
                            (local.y + local.height - item.clip_pixel_y).min(cs);
                        items.push(item);
                    }
                    _ => {}
                }
            }
            if let Some(caption) = row.caption() {
                let text_w = local.width - slot_reserve - pill_pad;
                if text_w >= 1.0 {
                    let policy = if row.unread > 0 || is_hovered {
                        &primary_policy
                    } else {
                        &secondary_policy
                    };
                    items.push(make_text(
                        &caption,
                        Rect::new(local.x + slot_reserve, local.y, text_w, local.height),
                        policy,
                    ));
                }
            }
            let target = scene.dock_reply_target(&row.namespace);
            let editing = scene
                .overlay
                .dock_reply
                .as_ref()
                .is_some_and(|v| target == Ok(v.publication_id));
            if row.drawn
                && (editing || is_hovered)
                && let Ok(turn) = target
                && let Some(rr) = row.reply_rect
                && rr.width >= 1.0
                && rr.height >= 1.0
            {
                let chrome = scene
                    .overlay
                    .chrome_states
                    .get(&format!("dock-reply:{turn}:{editing}"))
                    .copied()
                    .unwrap_or_default();
                draw_chip(
                    &mut marks,
                    &mut items,
                    Rect::new(
                        rr.x - display.rect.x,
                        rr.y - display.rect.y,
                        rr.width,
                        rr.height,
                    ),
                    if editing { "Send" } else { "Reply" },
                    chrome,
                    true,
                    true,
                );
            }
            if row.drawn
                && is_hovered
                && let Some(cr) = row.close_rect
                && cr.width >= 1.0
                && cr.height >= 1.0
            {
                let chrome = scene
                    .overlay
                    .chrome_states
                    .get(&format!("dock-close:{}", row.namespace))
                    .copied()
                    .unwrap_or_default();
                draw_chip(
                    &mut marks,
                    &mut items,
                    Rect::new(
                        cr.x - display.rect.x,
                        cr.y - display.rect.y,
                        cr.width,
                        cr.height,
                    ),
                    super::notification_style::DISMISS_GLYPH,
                    chrome,
                    false,
                    true,
                );
            }
        }
        if let Some(summary) = &roster.summary
            && summary.rect.width >= 1.0
        {
            let chrome = if summary.expandable {
                scene
                    .overlay
                    .chrome_states
                    .get("dock-roster-expand")
                    .copied()
                    .unwrap_or_default()
            } else {
                Default::default()
            };
            let text = if summary.expandable {
                format!("\u{25B8} {}", summary.text)
            } else {
                summary.text.clone()
            };
            draw_chip(
                &mut marks,
                &mut items,
                Rect::new(
                    summary.rect.x - display.rect.x,
                    summary.rect.y - display.rect.y,
                    summary.rect.width,
                    summary.rect.height,
                ),
                &text,
                chrome,
                false,
                false,
            );
        }
        (items, marks)
    }

    /// Update visible textures and prepare scene-free draw geometry in the
    /// same pass, using the accepted dock slots for both work and placement.
    pub(super) fn prepare_widget_draws(
        &mut self,
        scene: &SceneGraph,
        degradation_level: DegradationLevel,
        width: u32,
        height: u32,
    ) -> WidgetDraws {
        let primary_target = FrameTarget::primary(width, height);
        let dock = self
            .dock_draw_display(scene, &primary_target)
            .map(|display| {
                let (captions, marks) = self.dock_captions_and_marks(scene, display, false);
                DockDraws {
                    display: display.clone(),
                    quads: Vec::new(),
                    gpu: crate::widget_gpu::WidgetGpuDraws::default(),
                    gpu_bounds: Vec::new(),
                    captions,
                    marks,
                    hover: None,
                    tooltip: None,
                }
            });
        let countdowns_paused = self.safe_mode_overlay || scene.widget_time_paused();
        let overlay_mode = self.overlay_mode;
        let deg_level = self.degradation_policy.level;
        let tokens = &self.token_map;
        let gpu_color_fn = |rgba: tze_hud_scene::Rgba| -> [f32; 4] {
            let mut color = rgba.to_array();
            if deg_level >= DegradationLevel::Simplified && color[3] > 0.0 {
                color[3] = 1.0;
            }
            if overlay_mode {
                let a = color[3];
                [
                    super::token_colors::srgb_to_linear(
                        super::token_colors::linear_to_srgb(color[0].clamp(0.0, 1.0)) * a,
                    ),
                    super::token_colors::srgb_to_linear(
                        super::token_colors::linear_to_srgb(color[1].clamp(0.0, 1.0)) * a,
                    ),
                    super::token_colors::srgb_to_linear(
                        super::token_colors::linear_to_srgb(color[2].clamp(0.0, 1.0)) * a,
                    ),
                    a,
                ]
            } else {
                color
            }
        };
        let wr = match &mut self.widget_renderer {
            Some(r) => r,
            None => {
                return if scene.widgets_shown() && scene.dock_roster_enabled() {
                    WidgetDraws {
                        dock,
                        ..Default::default()
                    }
                } else {
                    WidgetDraws::default()
                };
            }
        };
        wr.begin_sync();
        let registry = &scene.widget_registry;
        if wr.sync_visual_epoch(registry.visual_epoch) {
            self.prepared_encode_cache = None;
        }
        wr.retire_absent_dock_instances(registry);
        // Hidden by the owner: no raster or upload. Cached textures stay for
        // when they are shown again; transitions stop rather than tick frames
        // nobody sees, and the first shown sync snaps to the newest values.
        if !scene.widgets_shown() {
            wr.hide();
            return WidgetDraws::default();
        }
        let snap = wr.take_snap_on_show();

        let now_us = scene.now_monotonic_us();

        // Retire inactive and out-of-capacity textures before admitting
        // replacement rasters. Overflow keeps the scene publication alive.
        let mut visible = Vec::with_capacity(registry.instances.len());
        for (name, instance) in &registry.instances {
            if registry
                .active_publishes
                .get(name)
                .is_none_or(Vec::is_empty)
            {
                wr.remove_texture(name);
                wr.remove_gpu_state(name);
                continue;
            }
            let dock_bounds = match (scene.dock_widget_slot(name), dock.as_ref()) {
                (DockWidgetSlot::Registry, _) => None,
                (DockWidgetSlot::Placed(bounds), Some(dock)) => {
                    let display = &dock.display;
                    let (x, y, w, h) = snap_composite_rect(
                        bounds.x - display.rect.x,
                        bounds.y - display.rect.y,
                        bounds.width,
                        bounds.height,
                        display.rect.width,
                        display.rect.height,
                    );
                    Some(Rect::new(x, y, w, h))
                }
                _ => {
                    wr.remove_texture(name);
                    wr.remove_gpu_state(name);
                    continue;
                }
            };
            visible.push((instance, dock_bounds));
        }

        visible.sort_unstable_by(|a, b| a.0.instance_name.cmp(&b.0.instance_name));
        let mut draws = WidgetDraws {
            dock,
            ..Default::default()
        };
        let mut registry_names = Vec::new();
        for (instance, dock_bounds) in visible {
            let instance_name = &instance.instance_name;
            if let Some(bounds) = dock_bounds {
                draws
                    .dock
                    .as_mut()
                    .expect("placed dock display")
                    .quads
                    .push(WidgetDrawQuad {
                        instance_name: instance_name.clone(),
                        geometry: WidgetDrawGeometry::Dock(bounds),
                    });
            } else {
                registry_names.push(instance_name.as_str());
            }
            let Some(def) = registry.definitions.get(&instance.widget_type_name) else {
                continue;
            };
            let dock = scene.widget_dock_presentation(instance);
            let selected_layers = dock.map_or(def.layers.as_slice(), |d| d.layers.as_slice());
            let selected_gpu = dock.map_or(def.gpu_layers.as_slice(), |d| d.gpu_layers.as_slice());
            let has_svg = !selected_layers.is_empty();
            let has_gpu = !selected_gpu.is_empty();

            // Resolve drawn bounds for GPU layers (and pixel size for SVG rasters).
            let drawn_rect = if let Some(bounds) = dock_bounds {
                bounds
            } else {
                let Some(rect) = tze_hud_widget::resolve_widget_drawn_rect(
                    registry,
                    instance,
                    width as f32,
                    height as f32,
                ) else {
                    wr.remove_texture(instance_name);
                    wr.remove_gpu_state(instance_name);
                    continue;
                };
                rect
            };
            let (pw, ph) = (
                drawn_rect.width.round().max(0.0) as u32,
                drawn_rect.height.round().max(0.0) as u32,
            );
            if pw == 0 || ph == 0 {
                continue;
            }

            let has_deadline = instance
                .current_params
                .values()
                .any(|v| matches!(v, WidgetParameterValue::Deadline(_)));
            if has_deadline && dock_bounds.is_none() && !scene.widget_visible(instance) {
                wr.remove_texture(instance_name);
                wr.remove_gpu_state(instance_name);
                continue;
            }
            if has_deadline && countdowns_paused {
                if let Some(entry) = wr.texture_entry_mut(instance_name) {
                    entry.animation = None;
                }
                if let Some(state) = wr.gpu_state(instance_name)
                    && state.animation.is_some()
                {
                    wr.gpu_state_mut(instance_name).animation = None;
                }
                // Retain last-rendered GPU visuals while paused instead of making them vanish.
                if has_gpu {
                    if !has_svg {
                        if dock_bounds.is_some() {
                            draws
                                .dock
                                .as_mut()
                                .expect("placed dock display")
                                .gpu_bounds
                                .push((instance_name.clone(), drawn_rect));
                        } else {
                            draws
                                .primary_gpu_bounds
                                .push((instance_name.clone(), drawn_rect));
                        }
                    }
                    let paused_params = wr
                        .gpu_state(instance_name)
                        .map(|s| &s.last_rendered_params)
                        .or_else(|| {
                            wr.texture_entry(instance_name)
                                .map(|e| &e.last_rendered_params)
                        })
                        .unwrap_or(&instance.current_params);
                    let authored_h = dock
                        .map(|d| d.height)
                        .or_else(|| def.view_box.map(|(_, h)| h));
                    let gpu_scale = authored_h
                        .filter(|h| *h > 0.0)
                        .map_or(registry.zoom, |vh| drawn_rect.height / vh)
                        .clamp(0.4, 4.0);
                    let out = if dock_bounds.is_some() {
                        &mut draws.dock.as_mut().expect("placed dock display").gpu
                    } else {
                        &mut draws.primary_gpu
                    };
                    crate::widget_gpu::compile_gpu_layers(
                        selected_gpu,
                        def,
                        paused_params,
                        drawn_rect,
                        gpu_scale,
                        tokens,
                        gpu_color_fn,
                        out,
                    );
                }
                continue;
            }
            let projected = has_deadline
                .then(|| widget_params_at(&instance.current_params, scene.now_wall_us()));
            let current_params = projected.as_ref().unwrap_or(&instance.current_params);

            let transition_ms = registry
                .active_publishes
                .get(instance_name)
                .and_then(|p| p.iter().max_by_key(|r| r.published_at_wall_us))
                .map_or(0, |r| r.transition_ms);

            let effective_params = if !has_svg && has_gpu {
                // GPU-only fast path: zero SVG texture allocation and zero resvg work.
                wr.remove_texture(instance_name);
                if transition_ms == 0 || snap {
                    if wr.gpu_state(instance_name).is_some() {
                        wr.gpu_state_mut(instance_name).animation = None;
                    }
                } else if let Some(state) = wr.gpu_state(instance_name) {
                    let target = state
                        .animation
                        .as_ref()
                        .map_or(&state.last_rendered_params, |a| &a.to_params);
                    let interpolated_change = current_params.iter().any(|(name, value)| {
                        matches!(
                            value,
                            WidgetParameterValue::F32(_)
                                | WidgetParameterValue::Color(_)
                                | WidgetParameterValue::F32Series(_)
                                | WidgetParameterValue::Items(_)
                        ) && target.get(name).is_some_and(|old| old != value)
                    });
                    if interpolated_change {
                        let from = state.last_rendered_params.clone();
                        wr.gpu_state_mut(instance_name).animation =
                            Some(crate::widget::WidgetAnimationState {
                                start_us: now_us,
                                duration_ms: transition_ms,
                                from_params: from,
                                to_params: current_params.clone(),
                            });
                    } else if let Some(anim) = wr.gpu_state_mut(instance_name).animation.as_mut() {
                        anim.to_params.clone_from(current_params);
                    }
                }
                let (effective, _) = wr.resolve_gpu_animated_params(
                    instance_name,
                    current_params,
                    degradation_level,
                    now_us,
                );
                wr.gpu_state_mut(instance_name).last_rendered_params = effective.clone();
                if dock_bounds.is_some() {
                    draws
                        .dock
                        .as_mut()
                        .expect("placed dock display")
                        .gpu_bounds
                        .push((instance_name.clone(), drawn_rect));
                } else {
                    draws
                        .primary_gpu_bounds
                        .push((instance_name.clone(), drawn_rect));
                }
                effective
            } else {
                if wr.texture_entry(instance_name).is_some_and(|entry| {
                    !same_dock_presentation(entry.dock_presentation.as_ref(), dock)
                }) {
                    wr.remove_texture(instance_name);
                }
                let needs_initial = wr.texture_entry(instance_name).is_none();
                if transition_ms == 0 || snap {
                    if let Some(entry) = wr.texture_entry_mut(instance_name) {
                        entry.animation = None;
                    }
                } else if let Some(entry) = wr.texture_entry(instance_name) {
                    let target = entry
                        .animation
                        .as_ref()
                        .map_or(&entry.last_rendered_params, |a| &a.to_params);
                    let interpolated_change = current_params.iter().any(|(name, value)| {
                        matches!(
                            value,
                            WidgetParameterValue::F32(_)
                                | WidgetParameterValue::Color(_)
                                | WidgetParameterValue::F32Series(_)
                                | WidgetParameterValue::Items(_)
                        ) && target.get(name).is_some_and(|old| old != value)
                    });
                    if interpolated_change {
                        let from = entry.last_rendered_params.clone();
                        wr.start_transition(
                            instance_name,
                            from,
                            current_params.clone(),
                            transition_ms,
                            now_us,
                        );
                    } else if let Some(animation) = wr
                        .texture_entry_mut(instance_name)
                        .and_then(|e| e.animation.as_mut())
                    {
                        animation.to_params.clone_from(current_params);
                    }
                }
                let (effective_params, still_animating) = wr.resolve_animated_params(
                    instance_name,
                    current_params,
                    degradation_level,
                    now_us,
                );
                let svg_params_changed = wr.texture_entry(instance_name).is_some_and(|e| {
                    if has_gpu {
                        selected_layers.iter().any(|l| {
                            l.bindings.iter().any(|b| {
                                e.last_rendered_params.get(&b.param)
                                    != effective_params.get(&b.param)
                            })
                        })
                    } else {
                        e.last_rendered_params != effective_params
                    }
                });
                let resized = wr
                    .texture_entry(instance_name)
                    .is_some_and(|e| (e.width, e.height) != (pw, ph));
                let dirty = needs_initial
                    || svg_params_changed
                    || (still_animating && !has_gpu)
                    || resized
                    || wr.restyled(&def.id, selected_layers)
                    || wr.texture_entry(instance_name).is_some_and(|e| e.dirty);
                if dirty {
                    let uploaded = wr.rasterize_and_upload(
                        &self.device,
                        &self.queue,
                        instance_name,
                        def,
                        dock_bounds.is_some()
                            || dock.is_some()
                            || scene.is_dock_widget(instance_name),
                        dock,
                        &effective_params,
                        pw,
                        ph,
                    );
                    if let Some(entry) = wr.texture_entry_mut(instance_name) {
                        entry.dock_raster_current = uploaded && entry.dock_pixels.is_some();
                        if uploaded {
                            entry.dock_presentation = dock.cloned();
                        } else {
                            entry.clipped_compact_label = None;
                        }
                        entry.last_rendered_params = effective_params.clone();
                        entry.dirty = false;
                    }
                } else if let Some(entry) = wr.texture_entry_mut(instance_name) {
                    entry.last_rendered_params = effective_params.clone();
                }
                effective_params
            };

            if has_gpu {
                let authored_h = dock
                    .map(|d| d.height)
                    .or_else(|| def.view_box.map(|(_, h)| h));
                let gpu_scale = authored_h
                    .filter(|h| *h > 0.0)
                    .map_or(registry.zoom, |vh| drawn_rect.height / vh)
                    .clamp(0.4, 4.0);
                let out = if dock_bounds.is_some() {
                    &mut draws.dock.as_mut().expect("placed dock display").gpu
                } else {
                    &mut draws.primary_gpu
                };
                crate::widget_gpu::compile_gpu_layers(
                    selected_gpu,
                    def,
                    &effective_params,
                    drawn_rect,
                    gpu_scale,
                    tokens,
                    gpu_color_fn,
                    out,
                );
            }
        }
        let active_names: std::collections::HashSet<String> =
            registry.instances.keys().cloned().collect();
        wr.prune_gpu_states(&active_names);
        wr.end_sync();
        draws.primary =
            wr.collect_registry_widget_quads(registry, width as f32, height as f32, registry_names);
        if let Some(dock) = &mut draws.dock {
            dock.quads.retain(|quad| {
                wr.drawable_widget(quad, dock.display.rect.width, dock.display.rect.height)
                    .is_some()
            });
            dock.quads
                .sort_unstable_by(|a, b| a.instance_name.cmp(&b.instance_name));
        }
        draws
    }
}

pub(super) struct DockTooltipLayout {
    pub(super) backdrop: RoundedRectDrawCmd,
    pub(super) overlays: Vec<(RoundedRectDrawCmd, tze_hud_scene::Rgba)>,
    pub(super) text: TextItem,
    pub(super) fill: tze_hud_scene::Rgba,
    pub(super) border: Option<tze_hud_scene::Rgba>,
}

pub(super) fn layout_dock_tooltip(
    request: &DockTooltipRequest,
    editor_cursor: Option<(usize, usize)>,
    scale: f32,
    tokens: &std::collections::HashMap<String, String>,
    fonts: &mut glyphon::FontSystem,
) -> Option<DockTooltipLayout> {
    use glyphon::{Attrs, Buffer, Family, Metrics, Shaping, Weight};
    let (area, display) = (request.work_area, request.column.display);
    if !area.is_within(&display) || area.width <= 0.0 || area.height <= 0.0 {
        return None;
    }
    let number = |key| {
        tokens
            .get(key)
            .and_then(|value| tze_hud_config::tokens::parse_numeric(value))
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or_else(|| canonical_number(key))
    };
    let color = |key| resolve_token_color(tokens, key).or_else(|| canonical_color(key));
    let padding = number("space.s") * scale;
    let size = (number("type.body.m.size") * scale).clamp(6.0, 200.0);
    let line = f32::max(number("type.body.m.line_height") * scale, size);
    if !padding.is_finite() || !line.is_finite() || !size.is_finite() {
        return None;
    }
    let weight = (number("type.body.m.weight") as u16).clamp(100, 900);
    let (font, family) = match tokens.get("type.body.m.family").map(String::as_str) {
        Some("monospace") => (FontFamily::SystemMonospace, Family::Monospace),
        Some("serif") => (FontFamily::SystemSerif, Family::Serif),
        _ => (FontFamily::SystemSansSerif, Family::SansSerif),
    };
    let label = request.target.text();
    let natural = label
        .lines()
        .map(|part| crate::text::single_line_width(fonts, part, size, font, weight))
        .fold(0.0f32, f32::max)
        .ceil()
        + 2.0 * padding
        + 2.0;
    let band = request.target.band(request.column.column);
    let (outer_edge, inside_edge) = (band.x - padding, band.x + band.width + padding);
    let left_room = (outer_edge - area.x).min(area.width);
    let right_room = (area.x + area.width - inside_edge).min(area.width);
    let outward = left_room >= natural || (natural > right_room && left_room > right_room);
    let width = natural.min(if outward { left_room } else { right_room });
    let inner_width = width - 2.0 * padding;
    if inner_width < size {
        return None;
    }

    let mut wrapped = Buffer::new(fonts, Metrics::new(size, line));
    wrapped.set_size(fonts, Some(inner_width), None);
    wrapped.set_wrap(fonts, crate::text::WRAPPED_TEXT_WRAP);
    let attrs = Attrs::new().family(family).weight(Weight(weight));
    wrapped.set_text(fonts, label, attrs, Shaping::Advanced);
    wrapped.shape_until_scroll(fonts, false);
    let height = wrapped.layout_runs().count().max(1) as f32 * line + 2.0 * padding;
    if height > area.height {
        return None;
    }
    let raw_x = if outward {
        outer_edge - width
    } else {
        inside_edge
    };
    let x = raw_x.clamp(area.x, area.x + area.width - width) - display.x;
    let anchor = request.target.bounds();
    let y = (anchor.y + (anchor.height - height) * 0.5)
        .clamp(area.y, area.y + area.height - height)
        - display.y;
    let mut fill = color("color.surface.container.high")?;
    fill.a *= number("opacity.surface").clamp(0.0, 1.0);
    let border = color("color.outline.variant");
    let backdrop = RoundedRectDrawCmd {
        x,
        y,
        width,
        height,
        radius: number("shape.m") * scale,
        color: fill.to_array(),
        border: border.map(|border| RoundedRectBorder {
            width: number("stroke.border.width") * scale,
            color: border.to_array(),
        }),
        clip: None,
    };
    let mut text = TextItem::from_zone_policy(
        label,
        x,
        y,
        width,
        height,
        &RenderingPolicy {
            font_family: Some(font),
            font_size_px: Some(size),
            font_weight: Some(weight),
            text_color: color("color.on_surface"),
            margin_px: Some(padding),
            ..Default::default()
        },
        1.0,
        1.0,
    );
    text.line_height_multiplier = line / size;
    let mut overlays = Vec::new();
    if let Some((cursor_byte, anchor)) = editor_cursor {
        let (sel_start, sel_end) = (cursor_byte.min(anchor), cursor_byte.max(anchor));
        if sel_start < sel_end {
            let [r, g, b, a] =
                super::token_colors::resolve_composer_overlay_tokens(tokens).selection_bg;
            let sel_color = tze_hud_scene::Rgba::new(
                f32::from(r) / 255.0,
                f32::from(g) / 255.0,
                f32::from(b) / 255.0,
                f32::from(a) / 255.0,
            );
            for run in wrapped.layout_runs().filter(|r| r.line_i == 1) {
                let (mut left, mut right) = (f32::INFINITY, f32::NEG_INFINITY);
                for g in run.glyphs {
                    if g.end > sel_start && g.start < sel_end {
                        left = left.min(g.x);
                        right = right.max(g.x + g.w);
                    }
                }
                if right > left {
                    let sx = (x + padding + left).clamp(x + padding, x + width - padding);
                    let sw = (right - left).min((x + width - padding - sx).max(0.0));
                    if sw > 0.0 {
                        overlays.push((
                            RoundedRectDrawCmd {
                                x: sx,
                                y: y + padding + run.line_top,
                                width: sw,
                                height: line,
                                radius: 0.0,
                                color: sel_color.to_array(),
                                border: None,
                                clip: None,
                            },
                            sel_color,
                        ));
                    }
                }
            }
        }
        let mut caret_pos = (0.0f32, line);
        let mut found = false;
        for run in wrapped.layout_runs().filter(|r| r.line_i == 1) {
            caret_pos = (run.line_w, run.line_top);
            if cursor_byte == 0 && !found {
                caret_pos = (0.0, run.line_top);
                break;
            }
            for g in run.glyphs {
                if cursor_byte <= g.start || cursor_byte < g.end {
                    caret_pos = (g.x, run.line_top);
                    found = true;
                    break;
                }
                if cursor_byte == g.end {
                    caret_pos = (g.x + g.w, run.line_top);
                    found = true;
                }
            }
            if found {
                break;
            }
        }
        let caret_w = (2.0 * scale).max(1.0).min(inner_width);
        if let Some(caret_color) = color("color.on_surface") {
            overlays.push((
                RoundedRectDrawCmd {
                    x: (x + padding + caret_pos.0)
                        .clamp(x + padding, x + width - padding - caret_w),
                    y: y + padding + caret_pos.1,
                    width: caret_w,
                    height: line,
                    radius: 0.0,
                    color: caret_color.to_array(),
                    border: None,
                    clip: None,
                },
                caret_color,
            ));
        }
    }
    Some(DockTooltipLayout {
        backdrop,
        overlays,
        text,
        fill,
        border,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tze_hud_scene::{dock::*, scope::scoped_namespace};

    /// An active dock chip's label (`color.on_surface`) holds 4.5:1 on the
    /// `color.surface.container.low` pill colour (taken as opaque; the pill
    /// itself is drawn at `opacity.surface`) under the theme's own hover
    /// layer, blended in linear light, in every shipped theme.
    #[test]
    fn dock_chip_label_holds_contrast_under_theme_hover() {
        use super::super::control_panel::{MIN_TEXT_CONTRAST, contrast};
        for theme in tze_hud_config::themes::builtin_theme_names() {
            let tokens =
                tze_hud_config::themes::resolve_config_tokens(&std::collections::HashMap::from([
                    ("theme".to_string(), theme.to_string()),
                ]));
            let col = |k: &str| resolve_token_color(&tokens, k).unwrap();
            let (text, pill) = (col("color.on_surface"), col("color.surface.container.low"));
            let h: f32 = tokens["state.hover.opacity"].parse().unwrap();
            let hovered = tze_hud_scene::Rgba::new(
                pill.r + (text.r - pill.r) * h,
                pill.g + (text.g - pill.g) * h,
                pill.b + (text.b - pill.b) * h,
                1.0,
            );
            let ratio = contrast(text, hovered);
            assert!(
                ratio >= MIN_TEXT_CONTRAST,
                "{theme}: hovered dock chip label {ratio:.2}:1"
            );
        }
    }
    #[test]
    fn dock_tooltip_anchors_captions_to_visible_row_band_and_clamps_edges() {
        let d = Rect::new(-3840.0, 0.0, 3840.0, 2160.0);
        let pad = canonical_number("space.s") * 2.0;
        let mut s = SceneGraph::new(3840.0, 2160.0);
        let m = DockMetrics {
            row_height: 104.0,
            caption_width: 192.0,
            gap: 16.0,
        };
        let layout = DockLayout::new(d, 8, m, [240.0 / 52.0, 160.0 / 52.0]);
        let proj = DockProjection {
            target: Some("L".into()),
            layout,
            pixels_per_dp: 2.0,
            aspect_ratios: vec![],
        };
        s.set_dock_projection(&[], Some(proj), std::num::NonZeroU64::new(60_000).unwrap());
        s.set_dock_roster_enabled(true);
        s.register_scope(&scoped_namespace("c", "r"), None, None, None);
        s.certify_dock_passive_column("L", d);
        let c = s.dock_passive_column().unwrap().clone();
        let row = &s.dock_roster_view().unwrap().rows[0];
        let (cr, band) = (row.caption_rect.unwrap(), row.row_rect.unwrap());
        let (right, close) = (band.x + band.width, row.close_rect.unwrap());
        assert!(c.column.width - band.width > 700.0 && right >= close.x + close.width - 0.5);
        let (mut f, _) = crate::fonts::build_font_system(&Default::default());
        let e = Arc::new(AtomicBool::new(true));
        let cap = |y, w| {
            Arc::new(DockCaptionHover {
                namespace: Arc::from(row.namespace.as_str()),
                label: Arc::from("tze-hud (2)"),
                bounds: Rect::new(cr.x, y, cr.width, cr.height),
                row_bounds: Rect::new(band.x, y, w, band.height),
                waiting: false,
                reported: None,
                unread: 0,
                reply_status: None,
                last_call_ms: None,
                delay: Duration::from_millis(180),
            })
        };
        let mut tip = |y, w, t: &str, (ax, aw): (f32, f32)| {
            let a = Rect::new(ax, 40.0, aw, 2060.0);
            let r = DockTooltipRequest::new_caption(c.clone(), cap(y, w), t.into(), e.clone(), a);
            let b = layout_dock_tooltip(&r, None, 2.0, &Default::default(), &mut f)
                .unwrap()
                .backdrop;
            let rect = Rect::new(b.x + d.x, b.y + d.y, b.width, b.height);
            assert!(rect.is_within(&a));
            (rect.x, rect.x + rect.width, rect.y, rect.y + rect.height)
        };
        let long = "tze-hud (2)\nworking 2 min · 1 unread\nlast call 5 s ago";
        let (y0, w0, full) = (cr.y, band.width, (d.x, d.width));
        assert!((tip(y0, w0, long, full).0 - (right + pad)).abs() < 1.0);
        assert!((tip(y0, w0, "hud", full).1 - (cr.x - pad)).abs() < 1.0);
        assert!((tip(y0, 760.0, long, full).0 - (band.x + 760.0 + pad)).abs() < 1.0);
        assert!(!cap(y0, w0).same_visit(&cap(y0, 760.0)));
        assert!(tip(y0, w0, "hud", (cr.x - 4.0, 3500.0)).0 >= right + pad - 0.5);
        assert!(tip(y0, w0, long, (d.x, right + 20.0 - d.x)).1 <= cr.x - pad + 0.5);
        assert!((tip(40.0, w0, long, full).2 - 40.0).abs() < 0.5);
        assert!((tip(2100.0 - cr.height, w0, long, full).3 - 2100.0).abs() < 0.5);
        let edit_req = DockTooltipRequest::new_caption(
            c,
            cap(y0, w0),
            Arc::from("sess\nship it\nEnter to send · Esc to close"),
            e,
            Rect::new(d.x, 40.0, d.width, 2060.0),
        );
        let edit =
            layout_dock_tooltip(&edit_req, Some((4, 0)), 2.0, &Default::default(), &mut f).unwrap();
        assert!(!edit.text.text.contains('\u{2502}') && edit.overlays.len() == 2);
        assert!(edit.overlays[0].0.width > edit.overlays[1].0.width);
    }
}
