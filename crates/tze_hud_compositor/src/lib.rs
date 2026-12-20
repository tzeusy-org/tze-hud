//! # tze_hud_compositor
//!
//! wgpu compositor for tze_hud. Renders the scene graph to a native window
//! or headless offscreen texture.
//! Satisfies DR-V2: Headless rendering.
//! Satisfies DR-V6: No physical GPU required (llvmpipe/WARP).

pub(crate) mod display;
pub mod fonts;
pub mod markdown;
pub mod overflow;
pub(crate) mod pipeline;
pub mod renderer;
pub mod surface;
pub(crate) mod text;
pub mod vector_primitives;
pub mod vertical_flow;
pub mod widget;
pub(crate) mod widget_gpu;

pub use display::{
    DisplayLayout, DisplayRect, FrameTarget, normalize_display_name, placed_zone_key,
};
pub use markdown::{MarkdownCache, MarkdownTokens, ParsedMarkdown};

pub use pipeline::RoundedRectClip;
pub use renderer::capture::{CaptureError, CapturedFrame};
pub use renderer::frame::PresentSyncMode;
pub use renderer::hit_regions::CONTEXT_MENU_RESET_INTERACTION_ID;
pub use renderer::{
    ComposerPreedit, ComposerVisualLayoutHandle, Compositor, CompositorAdapterInfo,
    CompositorDegradationPolicy, CompositorError, ControlPanelGeometry, ControlPanelModel,
    DragHandleHoverHandle, FocusRingOwner, FocusRingOwnerHandle, KeptComposerDraftsHandle,
    LocalComposerState, LocalComposerStateHandle, NotificationReplyLayoutSnapshot,
    NotificationReplyVisualLayoutHandle, PanelBadge, PanelBody, PanelCaret, PanelChip,
    PanelConnect, PanelControl, PanelFocus, PanelHit, PanelHitTarget, PanelItem, PanelNotice,
    PanelPart, PanelRect, PanelSection, PanelSpan, PanelTone, ResizeGripHoverHandle,
    SystemCardControl, SystemCardControlState, SystemCardGeometry, SystemCardKind, SystemCardModel,
    TextFitMeasurer, TileCloseHoverHandle, estimate_control_panel_geometry,
    estimate_system_card_geometry,
};
pub use surface::{CompositorSurface, HeadlessSurface, SurfaceFactory, WindowSurface};
pub use text::{TextItem, markdown_node_tail_cursor_color};
pub use vector_primitives::{
    AreaFillDrawCmd, SdfArcDrawCmd, SdfSegmentDrawCmd, VectorPrimitiveBatches, polyline_to_segments,
};

#[cfg(test)]
#[path = "../tests/common/pixels.rs"]
mod test_pixels;
