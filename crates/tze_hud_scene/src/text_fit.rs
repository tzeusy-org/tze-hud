//! Admission-time text fit: which published text the renderer would cut,
//! and how much of it is drawn.
//!
//! The scene stays GPU- and font-free; the process that owns the renderer
//! supplies an implementation that measures with the same shaper and tokens
//! it draws with. MCP reports the result once, in the publish reply
//! (`docs/api.md` "clipped").

use crate::blocks::BlockCardPayload;
use crate::graph::SceneGraph;
use crate::types::{NotificationPayload, StatusBarPayload, WidgetParameterValue};
use std::collections::HashMap;

/// Measures published text against the current tokens and geometry.
///
/// Each cut field is reported with the number of characters (Unicode scalar
/// values) of the sent string that are drawn, not counting the renderer's
/// ellipsis: the first that many characters, republished, fit.
pub trait TextFit: Send + Sync + std::fmt::Debug {
    /// The notification fields (`"title"`, `"body"`, `"blocks[i].text"`,
    /// `"blocks[i].v"`, `"blocks[i].caption"`, `"blocks"`, `"actions"`) whose
    /// rendered text or trailing blocks would be cut on `zone`, each with its
    /// drawn character (or rendered block) count. `display` is the assigned
    /// display, if known at admission; `image_size` carries the resolved
    /// resident raster dimensions when the card contains an `image` block.
    /// `"actions"` carries the smallest count among the cut labels.
    /// Empty when everything fits or the zone does not draw notification cards.
    fn notification(
        &self,
        scene: &SceneGraph,
        zone: &str,
        payload: &NotificationPayload,
        display: Option<&str>,
        image_size: Option<(u32, u32)>,
    ) -> Vec<(String, usize)>;

    /// The block-card fields (`"title"`, `"blocks[i].text"`, `"blocks[i].v"`,
    /// `"blocks[i].caption"`, `"blocks"`) whose rendered text or trailing
    /// blocks would be cut on `zone` (such as `zone:pip`). `image_size`
    /// carries the resolved resident raster dimensions when the card contains
    /// an `image` block.
    fn block_card(
        &self,
        scene: &SceneGraph,
        zone: &str,
        payload: &BlockCardPayload,
        image_size: Option<(u32, u32)>,
    ) -> Vec<(String, usize)>;

    /// The string parameters of widget instance `widget` whose rendered text
    /// would be cut with `params` applied, sorted by name, each with its
    /// drawn character count.
    fn widget(
        &self,
        scene: &SceneGraph,
        widget: &str,
        params: &HashMap<String, WidgetParameterValue>,
    ) -> Vec<(String, usize)>;

    /// The entries set by `payload` on status-bar `zone` whose value would
    /// be cut in the bar as it draws right after this publish under
    /// `merge_key`, sorted by entry key, each with its drawn character
    /// count: 0 when the bar does not draw the entry. Values that fit and
    /// empty values (removals) are not reported.
    fn status_bar(
        &self,
        scene: &SceneGraph,
        zone: &str,
        payload: &StatusBarPayload,
        merge_key: Option<&str>,
    ) -> Vec<(String, usize)>;
}
