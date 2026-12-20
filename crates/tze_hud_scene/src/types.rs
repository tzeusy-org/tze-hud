//! Core types for the scene graph, following.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

// ─── IDs ────────────────────────────────────────────────────────────────────

/// Scene object ID — UUIDv7 (time-ordered, 16 bytes).
///
/// # Wire format
/// Serialized as 16 raw bytes in little-endian UUID byte order (as returned by
/// [`Uuid::to_bytes_le`]). The all-zero value (`[0u8; 16]`) is the null/absent
/// sentinel.
///
/// # Invariants
/// - `size_of::<SceneId>() == 16`
/// - Lexicographic sort order == creation-time order (UUIDv7 property)
/// - `SceneId::null().is_null() == true`
/// - `SceneId::new().is_null() == false` (freshly-generated IDs are never null)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SceneId(Uuid);

impl SceneId {
    pub fn new() -> Self {
        SceneId(Uuid::now_v7())
    }

    /// Create from raw UUID (for testing / deserialization).
    pub fn from_uuid(uuid: Uuid) -> Self {
        SceneId(uuid)
    }

    pub fn as_uuid(&self) -> &Uuid {
        &self.0
    }

    /// Null/zero ID used as the "absent" sentinel.
    ///
    /// When encoded as a protobuf `bytes` field, this value serializes to 16
    /// zero bytes. Note that in proto3 an unset `bytes` field defaults to an
    /// empty vector (length 0), not 16 zero bytes; callers must explicitly
    /// handle the empty-bytes case (`from_bytes_le` returns `None` for empty
    /// input) and decide whether to treat it as this sentinel.
    pub fn null() -> Self {
        SceneId(Uuid::nil())
    }

    /// Returns `true` if this is the null/absent sentinel (`[0u8; 16]`).
    pub fn is_null(&self) -> bool {
        self.0.is_nil()
    }

    /// Nil/zero ID used as "none" sentinel in protobuf.
    ///
    /// Alias for [`Self::null`]; prefer `null()`/`is_null()` in new code.
    #[inline]
    pub fn nil() -> Self {
        Self::null()
    }

    /// Returns `true` if this is the nil/zero sentinel.
    ///
    /// Alias for [`Self::is_null`]; prefer `is_null()` in new code.
    #[inline]
    pub fn is_nil(&self) -> bool {
        self.is_null()
    }

    /// Serialize to 16 bytes in little-endian UUID byte order.
    ///
    /// Used for protobuf `bytes` fields. The encoding is stable and matches
    /// the wire contract.
    pub fn to_bytes_le(&self) -> [u8; 16] {
        self.0.to_bytes_le()
    }

    /// Deserialize from 16 bytes in little-endian UUID byte order.
    ///
    /// Returns `None` if the slice is not exactly 16 bytes.
    pub fn from_bytes_le(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 16] = bytes.try_into().ok()?;
        Some(SceneId(Uuid::from_bytes_le(arr)))
    }
}

impl Default for SceneId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SceneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─── ResourceId ──────────────────────────────────────────────────────────────

/// Content-addressed resource identity — 32-byte BLAKE3 hash.
///
/// Two agents uploading identical content MUST receive the same `ResourceId`;
/// the runtime stores the resource once.
///
/// # Wire format
/// Stored and transmitted as raw 32 bytes. Hex encoding is a display/debug
/// concern only and MUST NOT appear on the wire or in storage.
///
/// # Invariants
/// - `size_of::<ResourceId>() == 32`
/// - Equality is byte equality — no normalisation
/// - `ResourceId::of(bytes) == ResourceId::of(same_bytes)` always
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceId([u8; 32]);

impl ResourceId {
    /// Compute the `ResourceId` for a byte payload using BLAKE3.
    pub fn of(data: &[u8]) -> Self {
        let hash = blake3::hash(data);
        ResourceId(*hash.as_bytes())
    }

    /// Wrap a raw 32-byte array directly (for deserialization / testing).
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        ResourceId(bytes)
    }

    /// Return the raw 32-byte hash.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Try to construct from a byte slice.
    ///
    /// Returns `None` if the slice is not exactly 32 bytes.
    pub fn from_slice(slice: &[u8]) -> Option<Self> {
        let arr: [u8; 32] = slice.try_into().ok()?;
        Some(ResourceId(arr))
    }

    /// Return a lowercase hex string for display / logging only.
    ///
    /// MUST NOT be used on the wire or in storage.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Parse a 64-character hex string (case-insensitive) back into a `ResourceId`.
    ///
    /// Returns `None` if the string is not exactly 64 hex characters.
    ///
    /// Used when a non-wire, non-storage hex representation (for example,
    /// `NotificationPayload.icon` in local/UI-facing data) must be resolved
    /// back into a content-addressed `ResourceId` for GPU texture lookup.
    /// Hex MUST NOT be used as a wire or storage format for `ResourceId`.
    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 {
            return None;
        }
        let mut bytes = [0u8; 32];
        for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
            let hi = (chunk[0] as char).to_digit(16)? as u8;
            let lo = (chunk[1] as char).to_digit(16)? as u8;
            bytes[i] = (hi << 4) | lo;
        }
        Some(ResourceId(bytes))
    }
}

impl std::fmt::Display for ResourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

// ─── Geometry ───────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains_point(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.x + other.width
            && self.x + self.width > other.x
            && self.y < other.y + other.height
            && self.y + self.height > other.y
    }

    /// Check if this rect is fully contained within `outer`.
    pub fn is_within(&self, outer: &Rect) -> bool {
        self.x >= outer.x
            && self.y >= outer.y
            && self.x + self.width <= outer.x + outer.width
            && self.y + self.height <= outer.y + outer.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const WHITE: Rgba = Rgba {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    pub const BLACK: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    pub fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Convert to [f32; 4] for GPU upload.
    pub fn to_array(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// Runtime-owned lifecycle-affordance accent for a portal tile.
///
/// Painted by the compositor as a thin token-colored bar along the tile's left
/// edge to signal the portal's lifecycle state (active / waiting-for-input /
/// blocked / degraded / detached). Stored as overlay state keyed by tile id
/// (see [`crate::graph::overlay`]) rather than as a scene node, so it survives
/// tile-root content republishes and is updated via the native driver's checked
/// direct accent setter without per-republish `AddNode` work.
///
/// Color and width are token-resolved by the producer (the portal adapter
/// reads `portal.lifecycle.*` design tokens); no literal visual value lives in
/// the compositor.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifecycleAccent {
    /// Token-resolved accent color for the current lifecycle group.
    pub color: Rgba,
    /// Bar width in pixels (left edge, full tile height). Always > 0 when stored.
    pub width_px: f32,
}

// ─── Portal surface ──────────────────────────────────────────────────
//
// First-class text-stream portal surface schema. These types define a
// descriptor that groups the portal's named parts, identity, and lifecycle/
// display state into one coalescible object instead of an ad-hoc six-tile
// assembly.
//
// Each named part refers to an existing scene node. This schema carries no
// transcript history and adds no transport: a portal surface is
// declared over an existing lease-governed tile via `set_portal_surface` and its
// lifecycle/display state is patched via `update_portal_surface_state`.
// Per-part layout, styling, and rendering are owned by the renderer;
// this type deliberately holds only the declarative surface contract.

/// Peer class of the party on the far side of a portal's text stream
/// as optional advisory metadata only — the runtime's
/// governance does not branch on it; it exists for identity presentation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortalPeerClass {
    /// Unspecified / unknown peer class.
    #[default]
    Unspecified,
    /// A resident LLM session driving the portal.
    ResidentLlm,
    /// A human operator monitoring/replying into the portal.
    Operator,
    /// A human peer in a chat-style collaboration.
    HumanPeer,
    /// A local adapter bridging an external text environment.
    Adapter,
}

/// Portal lifecycle state. Drives the coalescible
/// left-edge [`LifecycleAccent`] the compositor already paints; carried on the
/// surface descriptor so the promoted surface owns its own lifecycle rather than
/// inferring it from tile state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortalLifecycleState {
    /// Unspecified / not yet reported.
    #[default]
    Unspecified,
    /// Live and streaming.
    Active,
    /// Awaiting a viewer reply.
    WaitingForInput,
    /// Blocked (e.g. backpressured or gated).
    Blocked,
    /// Degraded but still present.
    Degraded,
    /// Owning session disconnected; in the orphan grace window.
    Detached,
}

/// Collapsed vs. expanded portal presentation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PortalDisplayState {
    /// Unspecified / not yet reported.
    #[default]
    Unspecified,
    /// Collapsed summary card (identity + status + unread affordance).
    Collapsed,
    /// Expanded transcript-focused surface with reply affordance.
    Expanded,
}

/// A shaped native portal document, published by the compositor for local input.
#[derive(Clone, Debug, PartialEq)]
pub struct PortalDocumentLayout {
    pub node_id: SceneId,
    pub signature: [u8; 32],
    pub source: TextMarkdownNode,
    pub tile_size: (f32, f32),
    pub font_scale: f32,
    pub content: std::sync::Arc<str>,
    pub height: f32,
    pub viewport: Rect,
    pub line_height: f32,
    /// Plain-text byte start and top of each actually shaped visual row.
    pub rows: std::sync::Arc<[(usize, f32)]>,
    /// Links, glyph extents and fenced blocks for reading (hud-ljhku.2).
    pub reading: crate::portal_reading::PortalReadingLayout,
}

impl PortalDocumentLayout {
    /// Preserve a uniquely identifiable visible row across append, head trim
    /// and wrap changes. Repeated identical lines have no text-only identity;
    /// retain their pixel position and clamp if no unambiguous anchor survives.
    pub fn retained_reading_offset(&self, new: &Self, offset: f32) -> f32 {
        let first = self
            .rows
            .partition_point(|(_, y)| *y <= offset)
            .saturating_sub(1);
        for &(byte, y) in &self.rows[first..] {
            if y > offset + self.viewport.height {
                break;
            }
            let byte = byte.min(self.content.len());
            let start = self.content[..byte].rfind('\n').map_or(0, |i| i + 1);
            let end = self.content[byte..]
                .find('\n')
                .map_or(self.content.len(), |i| byte + i);
            let line = &self.content[start..end];
            if line.trim().is_empty() {
                continue;
            }
            let mapped = if self.content == new.content {
                Some(byte)
            } else if unique_document_line(&self.content, line).is_some() {
                unique_document_line(&new.content, line).map(|i| i + byte - start)
            } else {
                None
            };
            if let Some(mapped) = mapped
                && let Some((_, new_y)) = new.rows.iter().rev().find(|(b, _)| *b <= mapped)
            {
                return (*new_y + offset - y).max(0.0);
            }
        }
        offset
    }
}

fn unique_document_line(text: &str, line: &str) -> Option<usize> {
    let mut hits = text.match_indices(line).filter(|(i, _)| {
        (*i == 0 || text.as_bytes()[i - 1] == b'\n')
            && (*i + line.len() == text.len() || text.as_bytes()[i + line.len()] == b'\n')
    });
    hits.next()
        .filter(|_| hits.next().is_none())
        .map(|(i, _)| i)
}

/// One of the eight named parts of the first-class portal surface, per the
/// `text-portal` component-shape-language part model. Each variant
/// cross-maps to the Phase-0 raw-tile assembly so promotion preserves — rather
/// than redefines — the proven layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PortalPartKind {
    /// Surface backdrop, outer border, and footer/status chrome (Phase-0 `frame`).
    Frame,
    /// Title + subtitle band; also the move/drag handle (header band of `frame`).
    Header,
    /// Bounded draft text, caret, and selection (Phase-0 `input_scroll`).
    Composer,
    /// Markdown-rendered transcript window (Phase-0 `output_scroll`).
    Transcript,
    /// Vertical pane split and resize handle (frame-internal `divider`).
    Divider,
    /// Collapsed/minimized representation (Phase-0 `minimized_icon`).
    CollapsedCard,
    /// Full-bounds input/redaction backstop beneath the surface (Phase-0 `capture_backstop`).
    CaptureBackstop,
    /// Transient move/resize gesture capture; hosts the scroll indicator (Phase-0 `drag_shield`).
    GestureShield,
}

impl PortalPartKind {
    /// All eight portal parts, in canonical (declaration) order.
    pub const ALL: [PortalPartKind; 8] = [
        PortalPartKind::Frame,
        PortalPartKind::Header,
        PortalPartKind::Composer,
        PortalPartKind::Transcript,
        PortalPartKind::Divider,
        PortalPartKind::CollapsedCard,
        PortalPartKind::CaptureBackstop,
        PortalPartKind::GestureShield,
    ];

    /// Whether this part carries text (and therefore participates in
    /// `text-portal` readability enforcement). Geometry-only parts
    /// (`Divider`, `CaptureBackstop`, `GestureShield`) return `false`.
    #[cfg(test)]
    fn is_text_bearing(self) -> bool {
        matches!(
            self,
            PortalPartKind::Frame // footer/status text
                | PortalPartKind::Header
                | PortalPartKind::Composer
                | PortalPartKind::Transcript
                | PortalPartKind::CollapsedCard
        )
    }
}

/// A single named part of a [`PortalSurface`].
///
/// Carries the part's kind, its surface-local geometry, and an optional
/// reference to the scene node that backs its content — "one scene node per
/// part". `node` is `None` for parts whose
/// appearance is purely derived (e.g. a geometry-only `Divider`) or not yet
/// materialized. The referenced node is an ordinary visual node
/// (`TextMarkdown`/`SolidColor`/`HitRegion`/`StaticImage`) within the surface's
/// host tile, so the Phase-0 raw-tile assembly is expressible verbatim: point
/// each part at its existing raw-tile content node.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortalPart {
    /// Which named part this is.
    pub kind: PortalPartKind,
    /// Surface-local geometry (origin + extent relative to the host tile).
    pub bounds: Rect,
    /// Scene node backing this part's content, if materialized.
    pub node: Option<SceneId>,
}

/// Stable identity / status metadata for a portal surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortalIdentity {
    /// Stable adapter-assigned session id (max [`PORTAL_SESSION_ID_MAX_BYTES`]).
    pub session_id: String,
    /// Human-readable display name, limited to 128 UTF-8 bytes.
    pub display_name: String,
    /// Optional peer class of the far side of the stream.
    pub peer_class: PortalPeerClass,
}

/// A first-class text-stream portal surface.
///
/// Groups the [eight named parts](PortalPartKind) under one governed,
/// coalescible descriptor together with the portal's [identity](PortalIdentity)
/// and [lifecycle](PortalLifecycleState)/[display](PortalDisplayState) state,
/// replacing the ad-hoc six-tile raw assembly of the Phase-0 pilot.
///
/// Stored as runtime overlay state keyed by the host **tile id** (mirroring
/// [`LifecycleAccent`]), so it survives `SetTileRoot`/`PublishToTile` transcript
/// republishes that replace the tile's node tree. The surface is **content-layer
/// and lease-governed**; this schema grants no additional permissions and
/// materializes **no transcript history** — parts reference the existing
/// bounded-viewport nodes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortalSurface {
    /// Identity / status metadata.
    pub identity: PortalIdentity,
    /// Current lifecycle state.
    pub lifecycle: PortalLifecycleState,
    /// Current collapsed/expanded display state.
    pub display_state: PortalDisplayState,
    /// The surface's named parts (at most [`PORTAL_MAX_PARTS`], one per kind).
    pub parts: Vec<PortalPart>,
}

/// Maximum number of parts on a portal surface — one per [`PortalPartKind`].
pub const PORTAL_MAX_PARTS: usize = 8;
/// Maximum UTF-8 byte length of [`PortalIdentity::session_id`].
pub const PORTAL_SESSION_ID_MAX_BYTES: usize = 256;
/// Maximum UTF-8 byte length of [`PortalIdentity::display_name`].
const PORTAL_DISPLAY_NAME_MAX_BYTES: usize = 128;

impl PortalSurface {
    /// Validate the structural invariants of a portal surface descriptor:
    /// - at most [`PORTAL_MAX_PARTS`] parts,
    /// - no duplicate part kind,
    /// - identity strings within their byte budgets,
    /// - all part `bounds` finite and non-negative in extent.
    ///
    /// Returns a human-readable reason on the first violation. This is a pure
    /// structural check; tile ownership / node reachability are enforced by the
    /// graph apply path.
    pub fn validate_structure(&self) -> Result<(), String> {
        if self.identity.session_id.len() > PORTAL_SESSION_ID_MAX_BYTES {
            return Err(format!(
                "session_id exceeds {PORTAL_SESSION_ID_MAX_BYTES} bytes (got {})",
                self.identity.session_id.len()
            ));
        }
        if self.identity.display_name.len() > PORTAL_DISPLAY_NAME_MAX_BYTES {
            return Err(format!(
                "display_name exceeds {PORTAL_DISPLAY_NAME_MAX_BYTES} bytes (got {})",
                self.identity.display_name.len()
            ));
        }
        if self.parts.len() > PORTAL_MAX_PARTS {
            return Err(format!(
                "portal surface has {} parts, exceeds max {PORTAL_MAX_PARTS}",
                self.parts.len()
            ));
        }
        let mut seen = 0u16;
        for part in &self.parts {
            let bit = 1u16 << (part.kind as u16);
            if seen & bit != 0 {
                return Err(format!("duplicate portal part kind {:?}", part.kind));
            }
            seen |= bit;
            let b = part.bounds;
            if !(b.x.is_finite() && b.y.is_finite() && b.width.is_finite() && b.height.is_finite())
            {
                return Err(format!("part {:?} has non-finite bounds", part.kind));
            }
            // Negative width/height are invalid for visual layout and can cause
            // rendering anomalies in the compositor; reject them defensively,
            // mirroring the non-negative extent expected of tile/node bounds.
            if b.width < 0.0 || b.height < 0.0 {
                return Err(format!(
                    "part {:?} has negative bounds extent (width {}, height {})",
                    part.kind, b.width, b.height
                ));
            }
        }
        Ok(())
    }
}

// ─── Enums ──────────────────────────────────────────────────────────────────

/// How image content is fitted within the node's bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ImageFitMode {
    /// Scale uniformly so the entire image is visible; may leave letterbox bars.
    #[default]
    Contain,
    /// Scale uniformly to cover the entire bounds; may crop the image.
    Cover,
    /// Stretch non-uniformly to fill bounds exactly.
    Fill,
    /// Like Contain but never scale up; display at native size if smaller than bounds.
    ScaleDown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputMode {
    Passthrough,
    #[default]
    Capture,
    LocalOnly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FontFamily {
    #[default]
    SystemSansSerif,
    SystemMonospace,
    SystemSerif,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextAlign {
    #[default]
    Start,
    Center,
    End,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextOverflow {
    #[default]
    Clip,
    Ellipsis,
}

// ─── Scene Objects ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub id: SceneId,
    pub name: String,
    pub display_order: u32,
    pub created_at_ms: u64,
}

/// Legacy scene budget metadata and the session's default admission rate.
///
/// `Tile` and `Lease` retain these fields in their serialized representation.
/// `Tile` embeds this type and has a 200-byte size limit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResourceBudget {
    /// Legacy per-agent tile limit.
    /// Range [1, 64]. Default: 8.
    pub max_tiles: u32,
    /// Legacy per-agent tile texture limit, in bytes.
    /// Default: 256 MiB.
    pub max_texture_bytes: u64,
    /// Update rate in Hz used for session registration.
    /// Default: 30.0 Hz.
    pub max_update_rate_hz: f32,
    /// Legacy per-agent node limit per tile.
    /// Range [1, 64]. Default: 32.
    pub max_nodes_per_tile: u32,
    /// Legacy per-agent active lease limit.
    ///
    /// Serialized with a default of 8 so that scene snapshots serialized
    /// before this field was added deserialize correctly.
    #[serde(default = "ResourceBudget::default_max_active_leases")]
    pub max_active_leases: u8,
    /// Maximum concurrent media streams.  Always 0 in v1; media deferred.
    ///
    /// Serialized with a default of 0 so that existing scene snapshots
    /// deserialize correctly.
    #[serde(default)]
    pub max_concurrent_streams: u8,
}

impl ResourceBudget {
    const fn default_max_active_leases() -> u8 {
        8
    }
}

impl Default for ResourceBudget {
    fn default() -> Self {
        Self {
            max_tiles: 8,
            max_texture_bytes: 256 * 1024 * 1024, // 256 MiB
            max_update_rate_hz: 30.0,
            max_nodes_per_tile: 32,
            max_active_leases: 8,
            max_concurrent_streams: 0,
        }
    }
}

/// Spatial constraints on a tile's dimensions, enforced at interactive resize time.
///
/// Stored on the `Lease` object (see `Lease::spatial_budget`).  Not embedded in
/// `Tile` — the `Tile` struct size is budgeted at < 200 bytes and
/// spatial limits are not needed on the tile itself.
///
/// `0.0` for either dimension means unconstrained; the display boundary is the
/// hard outer clamp in all cases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TileSpatialBudget {
    /// Maximum tile width the lease permits, in logical pixels.
    /// `0.0` = unconstrained (display boundary is the only clamp).
    pub max_tile_width_px: f32,
    /// Maximum tile height the lease permits, in logical pixels.
    /// `0.0` = unconstrained (display boundary is the only clamp).
    pub max_tile_height_px: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub id: SceneId,
    pub tab_id: SceneId,
    pub namespace: String,
    pub lease_id: SceneId,
    pub bounds: Rect,
    pub z_order: u32,
    pub opacity: f32,
    pub input_mode: InputMode,
    pub present_at: Option<u64>,
    pub resource_budget: ResourceBudget,
    pub root_node: Option<SceneId>,
    /// Visual overlay hint for the compositor.
    ///
    /// Set by the scene graph in response to lease state changes.
    /// The compositor renders the indicated badge/overlay within 1 frame
    /// of this field being set.
    #[serde(default)]
    pub visual_hint: crate::lease::TileVisualHint,
}

/// Runtime-owned scroll configuration for a tile-local viewport.
///
/// This is an ephemeral control surface used by local-first input processing.
/// It is not part of the durable scene snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TileScrollConfig {
    /// Whether horizontal scroll input is accepted.
    pub scrollable_x: bool,
    /// Whether vertical scroll input is accepted.
    pub scrollable_y: bool,
    /// Maximum horizontal offset in pixels from content origin.
    /// `None` disables x clamping.
    pub content_width: Option<f32>,
    /// Maximum vertical offset in pixels from content origin.
    /// `None` disables y clamping.
    pub content_height: Option<f32>,
}

impl TileScrollConfig {
    /// Convenience constructor for a vertically scrollable tile.
    pub fn vertical() -> Self {
        Self {
            scrollable_x: false,
            scrollable_y: true,
            content_width: None,
            content_height: None,
        }
    }
}

// ─── Nodes ──────────────────────────────────────────────────────────────────

/// How a node positions its direct children.
///
/// `Absolute` (the default) is the pre-existing behavior: every child is drawn at
/// its own explicit `bounds.y`, exactly as before this field existed — so an
/// omitted or defaulted `layout` is byte-identical to the historical scene.
///
/// `VerticalFlow` asks the runtime to STACK the node's children vertically:
/// measure each child's wrapped rendered height and position the next child
/// directly below it plus a token-driven gap (see
/// `tze_hud_compositor::vertical_flow`). It exists so a publisher that cannot
/// measure wrapped text (the projection layer emitting one transcript node per
/// conversational turn) can leave child `bounds.y` unset and have the runtime
/// resolve the stack. Layout resolution runs in the runtime/compositor, never in
/// the model (LLM-out-of-frame-loop). The per-turn transcript split that would
/// drive this in production is gated on the Phase-1 Promotion Evidence Gate; the
/// mode is additive and default-off so the raw-tile pilot is unaffected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeLayout {
    /// Children are positioned by their own explicit `bounds` (historical
    /// behavior; the byte-compatible default).
    #[default]
    Absolute,
    /// Children are stacked vertically by the runtime's vertical-flow resolver.
    VerticalFlow,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: SceneId,
    pub children: Vec<SceneId>,
    pub data: NodeData,
    /// How this node lays out its direct children. Defaults to
    /// [`NodeLayout::Absolute`] (each child at its own `bounds.y`), so an
    /// existing node with no explicit layout renders identically to before this
    /// field existed. `#[serde(default)]` keeps older snapshots deserializable.
    #[serde(default)]
    pub layout: NodeLayout,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum NodeData {
    SolidColor(SolidColorNode),
    TextMarkdown(TextMarkdownNode),
    HitRegion(HitRegionNode),
    StaticImage(StaticImageNode),
}

impl NodeData {
    /// The node's tile-local geometry (origin + extent relative to the parent
    /// tile's top-left). Every visual node variant carries its own `bounds`
    /// separate from `Tile::bounds`; the compositor combines the two only at
    /// render time (`tile.bounds.origin + node.bounds`).
    pub fn bounds(&self) -> Rect {
        match self {
            NodeData::SolidColor(n) => n.bounds,
            NodeData::TextMarkdown(n) => n.bounds,
            NodeData::HitRegion(n) => n.bounds,
            NodeData::StaticImage(n) => n.bounds,
        }
    }

    /// Mutable access to the node's tile-local geometry. Used by the viewer
    /// whole-portal resize to scale a tile's node tree in lock-step with the
    /// tile, so text wrap width (`TextMarkdownNode::bounds.width`, which the
    /// compositor uses as the layout column) re-resolves to the new geometry
    /// instead of staying pinned to the attach-time width.
    pub fn bounds_mut(&mut self) -> &mut Rect {
        match self {
            NodeData::SolidColor(n) => &mut n.bounds,
            NodeData::TextMarkdown(n) => &mut n.bounds,
            NodeData::HitRegion(n) => &mut n.bounds,
            NodeData::StaticImage(n) => &mut n.bounds,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SolidColorNode {
    pub color: Rgba,
    pub bounds: Rect,
    #[serde(default)]
    pub radius: Option<f32>,
}

/// A single inline color run for a [`TextMarkdownNode`].
///
/// Byte offsets are UTF-8 byte positions into the **raw** `content` string
/// (before any Markdown stripping).  The renderer remaps these offsets to
/// post-strip positions; if stripping is skipped when runs are present the
/// offsets are used as-is.
///
/// # Invariants (enforced at construction)
/// - `start_byte < end_byte`
/// - both `start_byte` and `end_byte` must be ≤ `content.len()`
/// - both must fall on valid UTF-8 character boundaries
///
/// # Overlap semantics
/// When runs overlap, **last-writer-wins** (the last run in the `Vec` whose
/// range covers a given byte position takes precedence).
///
/// Runs need not be pre-sorted. The compositor's `color_run_spans` helper
/// canonicalizes them into sorted, non-overlapping spans at render time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextColorRun {
    /// Inclusive UTF-8 byte offset into `TextMarkdownNode::content`.
    pub start_byte: u32,
    /// Exclusive UTF-8 byte offset into `TextMarkdownNode::content`.
    pub end_byte: u32,
    /// Color to apply to bytes `[start_byte, end_byte)`.
    pub color: Rgba,
}

/// Default text line height as a multiple of the font size. The compositor
/// lays out text with it (`tze_hud_compositor::text::LINE_HEIGHT_MULTIPLIER`)
/// and the input layer sizes wheel lines with it (hud-ljhku.13).
pub const TEXT_LINE_HEIGHT_MULTIPLIER: f32 = 1.4;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextMarkdownNode {
    pub content: String,
    pub bounds: Rect,
    pub font_size_px: f32,
    pub font_family: FontFamily,
    pub color: Rgba,
    pub background: Option<Rgba>,
    pub alignment: TextAlign,
    pub overflow: TextOverflow,
    /// Optional inline color runs.
    ///
    /// Empty (default) → use `color` for the entire content.
    /// Non-empty → each run colors its `[start_byte, end_byte)` range;
    /// bytes not covered by any run fall back to `color`.
    /// Overlapping runs are resolved last-writer-wins (last entry wins).
    ///
    /// Stored as a boxed slice (16 bytes) rather than `Vec` (24 bytes) to keep
    /// `TextMarkdownNode` within the Node structural size budget.
    #[serde(default)]
    pub color_runs: Box<[TextColorRun]>,
}

/// Per-node visual style overrides applied locally without an agent roundtrip.
///
/// These are compositor-managed overrides — the agent provides the values; the
/// compositor applies them in real time based on `HitRegionLocalState`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalStyle {
    /// Highlight tint applied while the pointer hovers over the node.
    /// `None` means no hover highlight.
    pub hover_tint: Option<Rgba>,
    /// Highlight tint applied while the node is pressed / active.
    pub pressed_tint: Option<Rgba>,
    /// Highlight tint applied while the node has keyboard focus.
    pub focus_outline_color: Option<Rgba>,
}

/// Hit-test spatial query result.
///
/// Returned by [`SceneGraph::hit_test`](crate::graph::SceneGraph::hit_test).  Represents the outcome of mapping a
/// 2D display-coordinate point to the deepest interactive scene element per the
/// traversal contract:
///
/// 1. Chrome layer tiles (lease priority 0) checked first.
/// 2. Content layer tiles in z-order descending; passthrough tiles skipped.
/// 3. Within each tile, nodes in reverse tree order (last sibling first, depth-first).
/// 4. Only [`NodeData::HitRegion`] nodes whose `bounds` contain the point qualify.
///
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HitResult {
    /// A [`NodeData::HitRegion`] node was hit.
    ///
    /// This is the most specific result: a named interactive region on a tile
    /// accepted the point.
    NodeHit {
        /// The tile that owns the hit node.
        tile_id: SceneId,
        /// The `HitRegionNode`'s scene ID.
        node_id: SceneId,
        /// The `interaction_id` string from the `HitRegionNode` — forwarded in
        /// all events dispatched from this hit.
        interaction_id: String,
    },
    /// A tile was hit but no `HitRegionNode` within it accepted the point.
    ///
    /// The tile itself absorbs the event (input_mode != Passthrough).
    TileHit {
        /// The tile that absorbed the point.
        tile_id: SceneId,
    },
    /// The point landed on a passthrough tile (or all tiles are passthrough at
    /// this coordinate).
    ///
    /// The event should be forwarded to the desktop in overlay mode or discarded
    /// in fullscreen.
    Passthrough,
    /// The point hit a runtime-managed zone interaction region (dismiss button
    /// or action button on a notification slot).
    ///
    /// These regions are managed by the compositor and do not require
    /// agent-owned tiles.  The `interaction_id` follows the scheme documented
    /// on [`ZoneHitRegion::interaction_id`].
    ZoneInteraction {
        /// Zone that owns the interactive element.
        zone_name: String,
        /// `published_at_wall_us` of the notification publication.
        published_at_wall_us: u64,
        /// Publisher namespace of the notification.
        publisher_namespace: String,
        /// Interaction identifier (dismiss or action callback id).
        interaction_id: String,
        /// What kind of interaction was hit.
        kind: ZoneInteractionKind,
    },
}

/// HitRegionNode is the sole interactive primitive in v1.
///
/// It defines a rectangular interactive region within a tile.  The runtime
/// performs hit-testing against `bounds` (tile-local coordinates) during
/// Stage 2 of the input dispatch pipeline.
///
/// # Local feedback
/// The runtime updates `HitRegionLocalState` (`hovered`, `pressed`) immediately
/// on hit, without waiting for the owning agent to acknowledge.  This satisfies
/// the "local feedback first" rule.
///
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HitRegionNode {
    /// Bounding rectangle in tile-local coordinates (origin = tile top-left).
    pub bounds: Rect,
    /// Agent-defined interaction identifier forwarded in all events from this node.
    /// Must be non-empty; the runtime treats an empty string as "unnamed".
    pub interaction_id: String,
    /// Whether this node participates in keyboard focus cycling.
    pub accepts_focus: bool,
    /// Whether this node accepts pointer events (hit-test only qualifies nodes
    /// where `accepts_pointer = true`).
    pub accepts_pointer: bool,
    /// When `true`, the runtime automatically acquires pointer capture for this
    /// node on PointerDownEvent without requiring an explicit CaptureRequest.
    #[serde(default)]
    pub auto_capture: bool,
    /// When `true`, pointer capture is released automatically on PointerUpEvent.
    #[serde(default)]
    pub release_on_up: bool,
    /// Tooltip text shown after the pointer has hovered for 500 ms.
    /// `None` means no tooltip.
    ///
    /// Boxed (alongside `composer_placeholder` below) to keep `HitRegionNode`
    /// within the `Node` struct's inline size budget:
    /// a bare new `Option<String>`-sized field here ties
    /// `HitRegionNode`'s size with `TextMarkdownNode`'s and forces the
    /// `NodeData` enum discriminant out of its niche, growing `Node` past
    /// budget (verified empirically — see ).
    #[serde(default)]
    pub tooltip: Box<Option<String>>,
    /// When `true`, keystroke events targeting this focused node are intercepted
    /// by the runtime's `ComposerDraftManager` and routed into a `ComposerDraft`
    /// buffer instead of being forwarded to the owning agent as raw key events.
    ///
    /// Native portal rendering owns this internal flag. Only submitted text
    /// enters the portal hub; resident wire regions cannot enable this behavior.
    ///
    #[serde(default)]
    pub accepts_composer_input: bool,
    /// Per-composer override for the empty-draft placeholder hint rendered by
    /// the compositor (`portal.composer.placeholder_color`).
    /// Ignored when `accepts_composer_input` is `false`.
    ///
    /// - `None` — inherit the runtime's built-in default hint for this
    ///   composer's type (e.g. the portal chat composer's "Type a message…" —
    ///   `COMPOSER_DEFAULT_PLACEHOLDER` in `tze_hud_runtime`).
    /// - `Some("")` — explicit opt-out: never show a placeholder for this
    ///   composer, even while the draft is empty.
    /// - `Some(text)` — show this exact hint instead of the runtime default.
    ///
    /// Boxed alongside `tooltip` above to stay within the `Node` struct's
    /// 160-byte budget.
    ///
    #[serde(default)]
    pub composer_placeholder: Box<Option<String>>,
    /// Compositor-applied visual style overrides for hover/press/focus states.
    ///
    /// Boxed to stay within the 150-byte `Node` struct budget
    #[serde(default)]
    pub local_style: Box<LocalStyle>,
}

impl HitResult {
    /// Returns `true` if the point hit any interactive element (node, tile, or chrome).
    ///
    /// Returns `false` only for [`HitResult::Passthrough`].
    pub fn is_some(&self) -> bool {
        !matches!(self, HitResult::Passthrough)
    }

    /// Returns `true` if the point did not hit any interactive element.
    ///
    /// Equivalent to `!self.is_some()`.
    pub fn is_none(&self) -> bool {
        matches!(self, HitResult::Passthrough)
    }

    /// Returns `true` if this is a [`HitResult::NodeHit`].
    pub fn is_node_hit(&self) -> bool {
        matches!(self, HitResult::NodeHit { .. })
    }

    /// Extract the `(tile_id, node_id)` pair for `NodeHit` results.
    ///
    /// Returns `None` for all other variants.
    #[cfg(any(test, feature = "test-support"))]
    pub fn node_hit_ids(&self) -> Option<(SceneId, SceneId)> {
        if let HitResult::NodeHit {
            tile_id, node_id, ..
        } = self
        {
            Some((*tile_id, *node_id))
        } else {
            None
        }
    }

    /// Extract the tile_id for `NodeHit` or `TileHit` results.
    ///
    /// Returns `None` for `Chrome`, `ZoneInteraction`, and `Passthrough`.
    pub fn tile_id(&self) -> Option<SceneId> {
        match self {
            HitResult::NodeHit { tile_id, .. } | HitResult::TileHit { tile_id } => Some(*tile_id),
            _ => None,
        }
    }

    /// Returns `true` if this is a [`HitResult::ZoneInteraction`] hit.
    pub fn is_zone_interaction(&self) -> bool {
        matches!(self, HitResult::ZoneInteraction { .. })
    }
}

impl Default for HitRegionNode {
    fn default() -> Self {
        Self {
            bounds: Rect::new(0.0, 0.0, 0.0, 0.0),
            interaction_id: String::new(),
            accepts_focus: false,
            accepts_pointer: false,
            auto_capture: false,
            release_on_up: false,
            accepts_composer_input: false,
            tooltip: Box::default(),
            composer_placeholder: Box::default(),
            local_style: Box::default(),
        }
    }
}

/// A static image node that references a resource by its content-addressed identity.
///
/// Ephemeral Storage in V1 (lines 244-246),
/// scene snapshots reference resources by `ResourceId` only — blob data is NOT
/// embedded.  On restart, the resource store is empty; agents must re-upload
/// referenced resources before the scene can fully render.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StaticImageNode {
    /// Content-addressed identity of the image resource (BLAKE3 hash of raw bytes).
    ///
    /// This is the only reference to the backing data.  The blob itself lives in
    /// the runtime's ephemeral resource store, not in the scene graph.
    pub resource_id: ResourceId,
    /// Width of the image in pixels (metadata from upload).
    pub width: u32,
    /// Height of the image in pixels (metadata from upload).
    pub height: u32,
    /// Decoded size metadata retained in the serialized scene representation.
    pub decoded_bytes: u64,
    /// How the image is fitted within `bounds`.
    pub fit_mode: ImageFitMode,
    /// Position and size within the parent tile (in tile-local coordinates).
    pub bounds: Rect,
}

// ─── Hit Region Local State (compositor-managed) ────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HitRegionLocalState {
    pub node_id: SceneId,
    pub hovered: bool,
    pub pressed: bool,
    pub focused: bool,
}

impl HitRegionLocalState {
    pub fn new(node_id: SceneId) -> Self {
        Self {
            node_id,
            hovered: false,
            pressed: false,
            focused: false,
        }
    }
}

// ─── Lease state machine ──────────────────────────────────────────

/// Lease lifecycle state.
///
/// All 8 canonical states from the spec are present.
/// Terminal states (no further transitions): `Denied`, `Revoked`, `Expired`, `Released`.
/// Non-terminal: `Requested`, `Active`, `Suspended`, `Orphaned`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseState {
    /// Lease request received; runtime evaluating. No mutations allowed.
    Requested,
    /// Lease valid — agent holds mutation rights.
    Active,
    /// Lease suspended (safe mode) — mutations blocked, state and tiles preserved.
    Suspended,
    /// Session disconnected — within reconnect grace period. Tiles frozen.
    Orphaned,
    /// Lease request rejected — terminal; agent must submit a new request.
    Denied,
    /// Lease revoked — state destroyed. Terminal.
    Revoked,
    /// Lease expired (TTL exceeded) — state destroyed. Terminal.
    Expired,
    /// Agent voluntarily released lease — state destroyed. Terminal.
    Released,
}

impl LeaseState {
    /// Whether this state is terminal (no further transitions possible).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            LeaseState::Denied | LeaseState::Revoked | LeaseState::Expired | LeaseState::Released
        )
    }
}

/// Lease caps violation error.
#[derive(Clone, Debug, PartialEq)]
pub enum CapsError {
    /// Runtime-wide lease limit (64) exceeded.
    MaxRuntimeLeasesExceeded { current: usize, limit: usize },
}

impl std::fmt::Display for CapsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CapsError::MaxRuntimeLeasesExceeded { current, limit } => {
                write!(f, "MAX_RUNTIME_LEASES_EXCEEDED: {current} / {limit}")
            }
        }
    }
}

/// Error type for lease state transitions.
#[derive(Clone, Debug, PartialEq)]
pub enum LeaseError {
    /// Attempted an invalid state transition.
    InvalidTransition { from: LeaseState, to: LeaseState },
    /// Lease not found in the scene graph.
    LeaseNotFound(SceneId),
    /// Runtime-wide lease cap (`MAX_RUNTIME_LEASES` = 64) exceeded.
    CapsExceeded(CapsError),
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseError::InvalidTransition { from, to } => {
                write!(f, "invalid lease transition: {from:?} -> {to:?}")
            }
            LeaseError::LeaseNotFound(id) => write!(f, "lease not found: {id}"),
            LeaseError::CapsExceeded(e) => write!(f, "caps exceeded: {e}"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// Information about an expired or cleaned-up lease.
#[derive(Clone, Debug, PartialEq)]
pub struct LeaseExpiry {
    /// The lease ID that was expired/cleaned up.
    pub lease_id: SceneId,
    /// The non-terminal state that transitioned into `terminal_state`.
    pub previous_state: LeaseState,
    /// The terminal state it entered.
    pub terminal_state: LeaseState,
    /// Tile IDs that were removed as a result.
    pub removed_tiles: Vec<SceneId>,
}

// ─── Lease ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    /// UUIDv7 lease identifier (time-ordered, SceneId type). Assigned at grant time.
    pub id: SceneId,
    /// Agent identity string (namespace). Established at session auth.
    pub namespace: String,
    /// Parent session identifier. Lease is invalidated if session is revoked.
    pub session_id: SceneId,
    pub state: LeaseState,
    /// Wall-clock grant timestamp in milliseconds since Unix epoch.
    /// Corresponds to `granted_at_wall_us / 1000` in the wire protocol.
    pub granted_at_ms: u64,
    pub ttl_ms: u64,
    pub resource_budget: ResourceBudget,
    /// Spatial constraints on tiles owned by this lease, enforced at
    /// interactive resize time (gesture + hotkey).  `0.0` for either field
    /// means unconstrained.
    #[serde(default)]
    pub spatial_budget: TileSpatialBudget,
    // Suspension tracking
    /// Timestamp when the lease was suspended (ms since epoch).
    pub suspended_at_ms: Option<u64>,
    /// TTL remaining at the moment of suspension (ms).
    pub ttl_remaining_at_suspend_ms: Option<u64>,
    // Orphan/disconnect tracking
    /// Timestamp when the agent disconnected (ms since epoch).
    pub disconnected_at_ms: Option<u64>,
    /// Grace period before an orphaned lease is cleaned up (ms). Default 30_000.
    pub grace_period_ms: u64,
}

impl Lease {
    /// Check if the lease has expired based on effective TTL elapsed.
    ///
    /// Accounts for suspension: time spent in Suspended state does not count
    /// toward TTL consumption.
    pub(crate) fn is_expired(&self, now_ms: u64) -> bool {
        match self.state {
            // Terminal states are already past expiry semantics.
            LeaseState::Denied
            | LeaseState::Revoked
            | LeaseState::Expired
            | LeaseState::Released => true,
            // When suspended, TTL clock is paused — not expired.
            LeaseState::Suspended => false,
            // When orphaned, TTL continues.
            // (Grace period handles cleanup separately.)
            LeaseState::Orphaned | LeaseState::Active | LeaseState::Requested => {
                self.effective_remaining_ms(now_ms) == 0
            }
        }
    }

    /// Remaining TTL in milliseconds (0 if expired).
    ///
    /// If the lease was previously suspended, the suspension duration is
    /// deducted so that the effective TTL is preserved across suspend/resume.
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.effective_remaining_ms(now_ms)
    }

    /// Effective remaining TTL accounting for suspension pauses.
    fn effective_remaining_ms(&self, now_ms: u64) -> u64 {
        match self.state {
            LeaseState::Suspended => {
                // TTL frozen at the value saved when suspension started.
                self.ttl_remaining_at_suspend_ms.unwrap_or(0)
            }
            _ => {
                let expires = self.granted_at_ms + self.ttl_ms;
                expires.saturating_sub(now_ms)
            }
        }
    }

    // ─── State transition methods ────────────────────────────────────────

    /// Transition Active -> Suspended (safe mode entry).
    ///
    /// Pauses the TTL clock and records suspension timestamp.
    pub fn suspend(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        if self.state != LeaseState::Active {
            return Err(LeaseError::InvalidTransition {
                from: self.state,
                to: LeaseState::Suspended,
            });
        }
        let remaining = self.effective_remaining_ms(now_ms);
        self.suspended_at_ms = Some(now_ms);
        self.ttl_remaining_at_suspend_ms = Some(remaining);
        self.state = LeaseState::Suspended;
        Ok(())
    }

    /// Transition Suspended -> Active (safe mode exit).
    ///
    /// Resumes the TTL clock. The `granted_at_ms` and `ttl_ms` are adjusted
    /// so that the remaining TTL equals what was saved at suspension time.
    pub fn resume(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        if self.state != LeaseState::Suspended {
            return Err(LeaseError::InvalidTransition {
                from: self.state,
                to: LeaseState::Active,
            });
        }
        // Restore TTL: set granted_at_ms so that granted_at_ms + ttl_ms
        // equals now_ms + remaining.
        if let Some(remaining) = self.ttl_remaining_at_suspend_ms {
            self.granted_at_ms = now_ms;
            self.ttl_ms = remaining;
        }
        self.suspended_at_ms = None;
        self.ttl_remaining_at_suspend_ms = None;
        self.state = LeaseState::Active;
        Ok(())
    }

    /// Transition Active -> Orphaned (agent disconnect).
    ///
    /// Starts the grace period. TTL continues running.
    /// Only `Active` is accepted as source state; any other state returns `InvalidTransition`.
    pub fn disconnect(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        if self.state != LeaseState::Active {
            return Err(LeaseError::InvalidTransition {
                from: self.state,
                to: LeaseState::Orphaned,
            });
        }
        self.disconnected_at_ms = Some(now_ms);
        self.state = LeaseState::Orphaned;
        Ok(())
    }

    /// Transition Orphaned -> Active (agent reconnect within grace period).
    pub fn reconnect(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        if self.state != LeaseState::Orphaned {
            return Err(LeaseError::InvalidTransition {
                from: self.state,
                to: LeaseState::Active,
            });
        }
        // Check that grace period has not expired.
        if self.check_grace_expired(now_ms) {
            return Err(LeaseError::InvalidTransition {
                from: self.state,
                to: LeaseState::Active,
            });
        }
        self.disconnected_at_ms = None;
        self.state = LeaseState::Active;
        Ok(())
    }

    /// Transition any non-terminal state -> Revoked.
    pub fn revoke(&mut self) -> Result<(), LeaseError> {
        if self.state.is_terminal() {
            return Err(LeaseError::InvalidTransition {
                from: self.state,
                to: LeaseState::Revoked,
            });
        }
        self.state = LeaseState::Revoked;
        Ok(())
    }

    /// Whether the lease is currently in Active state.
    pub fn is_active(&self) -> bool {
        self.state == LeaseState::Active
    }

    /// Whether mutations are allowed. Only Active state permits mutations.
    pub(crate) fn is_mutations_allowed(&self) -> bool {
        self.state == LeaseState::Active
    }

    /// Check if the grace period has expired for an orphaned lease.
    pub(crate) fn check_grace_expired(&self, now_ms: u64) -> bool {
        match (self.state, self.disconnected_at_ms) {
            (LeaseState::Orphaned, Some(disc_at)) => now_ms >= disc_at + self.grace_period_ms,
            _ => false,
        }
    }

    /// Check if a suspended lease has exceeded the maximum suspension time.
    pub(crate) fn check_suspension_expired(&self, now_ms: u64, max_suspend_ms: u64) -> bool {
        match (self.state, self.suspended_at_ms) {
            (LeaseState::Suspended, Some(susp_at)) => now_ms >= susp_at + max_suspend_ms,
            _ => false,
        }
    }
}

// ─── Zone types ─────────────────────────────────────────────────────────────

/// Minimum z-order for Content-layer zone tiles (= 0x8000_0000).
///
/// Content-layer zone tiles must participate in the same z-order traversal as
/// agent tiles but in the reserved upper band (≥ ZONE_TILE_Z_MIN). Agent tiles
/// must use z_order values below this constant.
///
/// Zone Layer Attachment.
pub const ZONE_TILE_Z_MIN: u32 = 0x8000_0000;

/// Layer attachment for a zone instance — determines rendering order.
///
/// and.
///
/// The default is `Content` (within content-layer z-order space).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LayerAttachment {
    /// Rendered behind all agent tiles (below content layer).
    Background,
    /// Rendered within the content layer z-order space at
    /// z_order >= [`ZONE_TILE_Z_MIN`].
    #[default]
    Content,
    /// Rendered above all agent content; managed by runtime chrome rendering.
    Chrome,
}

/// Display edge for edge-anchored zone geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayEdge {
    Top,
    Bottom,
    Left,
    Right,
}

/// Geometry policy — how a zone is positioned on the display.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum GeometryPolicy {
    /// Percentage-based position relative to display area.
    Relative {
        x_pct: f32,
        y_pct: f32,
        width_pct: f32,
        height_pct: f32,
    },
    /// Anchored to a display edge.
    EdgeAnchored {
        edge: DisplayEdge,
        /// Used for Top/Bottom edges.
        height_pct: f32,
        /// Used for Left/Right edges.
        width_pct: f32,
        margin_px: f32,
    },
}

/// Resolve rendered zone bounds. Kept shared with owner drag admission so
/// edge anchoring, margins and relative dimensions match draw/hit geometry.
pub fn resolve_zone_geometry(policy: &GeometryPolicy, sw: f32, sh: f32) -> (f32, f32, f32, f32) {
    match policy {
        GeometryPolicy::EdgeAnchored {
            edge,
            height_pct,
            width_pct,
            margin_px,
        } => {
            let zw = sw * width_pct;
            let zh = sh * height_pct;
            let zx = (sw - zw) / 2.0;
            let zy = match edge {
                DisplayEdge::Top => *margin_px,
                DisplayEdge::Bottom => sh - zh - margin_px,
                DisplayEdge::Left | DisplayEdge::Right => 0.0,
            };
            (zx, zy, zw, zh)
        }
        GeometryPolicy::Relative {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        } => (sw * x_pct, sh * y_pct, sw * width_pct, sh * height_pct),
    }
}

impl GeometryPolicy {
    /// This box at `factor` times its size. A relative box keeps a display
    /// edge it is flush with, else grows from its centre, and stays on the
    /// display. An edge-anchored one keeps its edge and scales its margin,
    /// dropping the margin once it fills the display. Factors that are not
    /// positive and finite change nothing.
    pub fn zoomed(self, factor: f32) -> Self {
        if !(factor.is_finite() && factor > 0.0) || factor == 1.0 {
            return self;
        }
        // (start, length) as display fractions: a flush edge stays flush,
        // otherwise the centre stays put.
        const FLUSH: f32 = 1e-4;
        let grow = |start: f32, len: f32| {
            let grown = (len * factor).min(1.0);
            let start = if start <= FLUSH {
                0.0
            } else if start + len >= 1.0 - FLUSH {
                1.0 - grown
            } else {
                start + (len - grown) / 2.0
            };
            (start.clamp(0.0, (1.0 - grown).max(0.0)), grown)
        };
        match self {
            GeometryPolicy::Relative {
                x_pct,
                y_pct,
                width_pct,
                height_pct,
            } => {
                let (x_pct, width_pct) = grow(x_pct, width_pct);
                let (y_pct, height_pct) = grow(y_pct, height_pct);
                GeometryPolicy::Relative {
                    x_pct,
                    y_pct,
                    width_pct,
                    height_pct,
                }
            }
            GeometryPolicy::EdgeAnchored {
                edge,
                height_pct,
                width_pct,
                margin_px,
            } => {
                let (height_pct, width_pct) = (height_pct * factor, width_pct * factor);
                // A box as big as the display has no room for a margin.
                let fills = match edge {
                    DisplayEdge::Top | DisplayEdge::Bottom => height_pct >= 1.0,
                    DisplayEdge::Left | DisplayEdge::Right => width_pct >= 1.0,
                };
                GeometryPolicy::EdgeAnchored {
                    edge,
                    height_pct: height_pct.min(1.0),
                    width_pct: width_pct.min(1.0),
                    margin_px: if fills { 0.0 } else { margin_px * factor },
                }
            }
        }
    }
}

/// Resolve geometry with four-tier precedence:
/// user override > agent-requested > config override > default policy.
pub fn resolve_geometry_override_chain(
    user_override: Option<GeometryPolicy>,
    agent_requested: Option<GeometryPolicy>,
    config_override: Option<GeometryPolicy>,
    default_policy: Option<GeometryPolicy>,
) -> Option<GeometryPolicy> {
    user_override
        .or(agent_requested)
        .or(config_override)
        .or(default_policy)
}

/// Convert absolute pixel bounds into a display-relative geometry policy.
///
/// When display dimensions are non-positive, this falls back to a zero geometry.
pub fn rect_to_relative_geometry_policy(
    bounds: Rect,
    display_width: f32,
    display_height: f32,
) -> GeometryPolicy {
    if display_width <= 0.0 || display_height <= 0.0 {
        return GeometryPolicy::Relative {
            x_pct: 0.0,
            y_pct: 0.0,
            width_pct: 0.0,
            height_pct: 0.0,
        };
    }

    GeometryPolicy::Relative {
        x_pct: bounds.x / display_width,
        y_pct: bounds.y / display_height,
        width_pct: bounds.width / display_width,
        height_pct: bounds.height / display_height,
    }
}

/// Resolve a geometry policy into absolute pixel bounds for the given display size.
#[cfg(any(test, feature = "test-support"))]
pub fn geometry_policy_to_absolute_rect(
    policy: GeometryPolicy,
    display_width: f32,
    display_height: f32,
) -> Rect {
    match policy {
        GeometryPolicy::Relative {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        } => Rect::new(
            x_pct * display_width,
            y_pct * display_height,
            width_pct * display_width,
            height_pct * display_height,
        ),
        GeometryPolicy::EdgeAnchored {
            edge,
            height_pct,
            width_pct,
            margin_px,
        } => {
            let margin = margin_px.max(0.0);
            match edge {
                DisplayEdge::Top => {
                    let h = (height_pct * display_height).max(0.0);
                    let w = (display_width - 2.0 * margin).max(0.0);
                    Rect::new(margin, margin, w, h)
                }
                DisplayEdge::Bottom => {
                    let h = (height_pct * display_height).max(0.0);
                    let w = (display_width - 2.0 * margin).max(0.0);
                    Rect::new(margin, (display_height - h - margin).max(0.0), w, h)
                }
                DisplayEdge::Left => {
                    let w = (width_pct * display_width).max(0.0);
                    let h = (display_height - 2.0 * margin).max(0.0);
                    Rect::new(margin, margin, w, h)
                }
                DisplayEdge::Right => {
                    let w = (width_pct * display_width).max(0.0);
                    let h = (display_height - 2.0 * margin).max(0.0);
                    Rect::new((display_width - w - margin).max(0.0), margin, w, h)
                }
            }
        }
    }
}

/// Media types that can be published to a zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZoneMediaType {
    /// Stream-text with optional breakpoints.
    StreamText,
    /// Notification: text + icon + urgency.
    ShortTextWithIcon,
    /// Status-bar: key-value map.
    KeyValuePairs,
    /// Static image resource.
    StaticImage,
    /// Solid color fill.
    SolidColor,
    /// Constrained declarative block card.
    BlockCard,
}

/// Design token key for the portal header-band drag-handle height.
///
/// The runtime resolves this from the display token map; when absent the
/// compositor falls back to [`PORTAL_HEADER_DRAG_BAND_PX_DEFAULT`]. Operators can
/// override it to make the draggable titlebar band taller/shorter without a code
/// change (CLAUDE.md "never hardcode visual properties in the compositor").
pub const PORTAL_HEADER_DRAG_BAND_TOKEN: &str = "portal.header.drag_band_px";

/// Fallback height (px) of the portal header drag band when the
/// [`PORTAL_HEADER_DRAG_BAND_TOKEN`] token is not set. Chosen to match the
/// exemplar's header strip height so the invisible drag band lines up with the
/// visible header chrome.
pub const PORTAL_HEADER_DRAG_BAND_PX_DEFAULT: f32 = 52.0;

/// Design token key for the minimum legible font size (px) when whole-portal
/// resize scales text down.
/// The compositor reads this from the display token map; when absent it falls
/// back to [`PORTAL_TEXT_MIN_FONT_PX_DEFAULT`]. Never hardcode the clamp in the
/// compositor (CLAUDE.md "never hardcode visual properties in the compositor").
pub const PORTAL_TEXT_MIN_FONT_PX_TOKEN: &str = "portal.text.min_font_px";

/// Design token key for the maximum legible font size (px) when whole-portal
/// resize scales text up. Fallback: [`PORTAL_TEXT_MAX_FONT_PX_DEFAULT`].
pub const PORTAL_TEXT_MAX_FONT_PX_TOKEN: &str = "portal.text.max_font_px";

/// Fallback minimum legible font size (px) for resize text scaling. Small enough
/// to let a shrunk portal keep several lines visible, large enough to stay
/// readable; below this the font clamps and only the content window shrinks.
pub const PORTAL_TEXT_MIN_FONT_PX_DEFAULT: f32 = 9.0;

/// Fallback maximum legible font size (px) for resize text scaling. Caps how
/// large text grows on a grown portal so a huge window does not produce
/// absurdly large glyphs.
pub const PORTAL_TEXT_MAX_FONT_PX_DEFAULT: f32 = 48.0;

/// Rendering policy — how content is presented in the zone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RenderingPolicy {
    pub font_size_px: Option<f32>,
    pub backdrop: Option<Rgba>,
    pub text_align: Option<TextAlign>,
    pub margin_px: Option<f32>,
    /// Font family for zone text rendering.
    #[serde(default)]
    pub font_family: Option<FontFamily>,
    /// Font weight (CSS-style: 100–900); None = compositor default (400).
    #[serde(default)]
    pub font_weight: Option<u16>,
    /// Primary text color; None = compositor default (white).
    #[serde(default)]
    pub text_color: Option<Rgba>,
    /// Backdrop opacity override (0.0–1.0); None = use `backdrop` alpha.
    #[serde(default)]
    pub backdrop_opacity: Option<f32>,
    /// Outline/border color for the zone frame; None = no outline.
    #[serde(default)]
    pub outline_color: Option<Rgba>,
    /// Outline/border width in pixels; None = no outline.
    #[serde(default)]
    pub outline_width: Option<f32>,
    /// Horizontal margin in pixels (left + right); None = compositor default.
    #[serde(default)]
    pub margin_horizontal: Option<f32>,
    /// Vertical margin in pixels (top + bottom); None = compositor default.
    #[serde(default)]
    pub margin_vertical: Option<f32>,
    /// Duration of the enter/reveal transition in milliseconds; None = no transition.
    #[serde(default)]
    pub transition_in_ms: Option<u32>,
    /// Duration of the exit/dismiss transition in milliseconds; None = no transition.
    #[serde(default)]
    pub transition_out_ms: Option<u32>,
    /// Text overflow mode; None = falls back to Clip.
    #[serde(default)]
    pub overflow: Option<TextOverflow>,
    /// Status-bar key-to-icon SVG mapping.
    ///
    /// Maps merge keys (e.g., `"weather"`, `"battery"`) to SVG file paths or
    /// resource IDs used to render an icon alongside the text value.
    ///
    /// Keys absent from this map are rendered as text-only (backward compatible).
    /// SVG path values are opaque strings resolved by the compositor's resource
    /// loader; they MUST NOT contain unresolved config-layer token placeholders
    /// such as `{{icon.battery}}` — those are resolved at profile load time
    /// before being stored here.
    ///
    /// Only meaningful for zones with `accepted_media_types: [KeyValuePairs]`
    /// (i.e., the `status-bar` zone). Ignored for all other zone types.
    #[serde(default)]
    pub key_icon_map: HashMap<String, String>,
    /// Corner radius for the zone backdrop in pixels.
    ///
    /// When set, the compositor uses the SDF rounded-rectangle pipeline instead
    /// of the axis-aligned quad pipeline to render this zone's backdrop.
    /// The value is clamped to `[0, min(half_width, half_height)]` at render
    /// time so it never exceeds the geometry.
    ///
    /// `None` (the default) means axis-aligned flat rect (existing behaviour).
    #[serde(default)]
    pub backdrop_radius: Option<f32>,
    /// Tail-anchored truncation opt-in for `ZoneContent::StreamText` content.
    ///
    /// `Some(true)` makes a streaming zone show the **newest** content (the tail)
    /// when text overflows the zone bounds — mirroring the text-stream transcript
    /// portal's follow-tail behaviour.  `None` / `Some(false)` (the default)
    /// preserves head-anchored truncation, which pins the **oldest** content.
    ///
    /// Only meaningful when [`Self::overflow`] resolves to
    /// [`TextOverflow::Ellipsis`]: head-anchored truncation shows the first
    /// `max_lines` runs, tail-anchored shows the last `max_lines` runs.  For
    /// `Clip` overflow this field has no effect (clipping always shows the head).
    ///
    /// Only consulted for `ZoneContent::StreamText`; notification and status-bar
    /// content always render head-anchored.
    ///
    /// Populated from zone configuration / design tokens at profile load time;
    /// never hardcoded in the compositor.
    #[serde(default)]
    pub stream_tail_anchored: Option<bool>,
}

/// Contention policy — what happens when multiple agents publish to the same zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentionPolicy {
    /// Most recent publish replaces previous content.
    LatestWins,
    /// Publishes accumulate as a stack; each auto-dismisses.
    Stack { max_depth: u8 },
    /// Each publish includes a key; same key replaces, different keys coexist.
    MergeByKey { max_keys: u8 },
    /// Only one occupant; new publish evicts current one.
    Replace,
}

/// Full zone definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneDefinition {
    pub id: SceneId,
    pub name: String,
    pub description: String,
    pub geometry_policy: GeometryPolicy,
    pub accepted_media_types: Vec<ZoneMediaType>,
    pub rendering_policy: RenderingPolicy,
    pub contention_policy: ContentionPolicy,
    pub max_publishers: u32,
    /// Auto-clear timeout in milliseconds; None = no auto-clear.
    pub auto_clear_ms: Option<u64>,
    /// When true, publishes to this zone are fire-and-forget (no ZonePublishResult).
    /// When false (default), publishes are transactional and receive a ZonePublishResult.
    #[serde(default)]
    pub ephemeral: bool,
    /// Layer attachment — determines rendering order and z-space.
    /// Defaults to [`LayerAttachment::Content`] if not specified.
    #[serde(default)]
    pub layer_attachment: LayerAttachment,
}

// ─── Zone content ────────────────────────────────────────────────────────────

/// What an action means; the theme decides how it looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionRole {
    /// Irreversible: drawn in the error tone and taken only by a press held
    /// for `notification.action.hold.ms`. Callback actions only.
    Destructive,
}

/// One notification button targeting a callback, HTTPS link, local copy, or typed reply.
/// The runtime resolves its target by live publication and zero-based index.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationAction {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
    /// Opens a local one-line field. The value is the publisher callback ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ActionRole>,
}

pub const ACTION_TARGET_HINT: &str = "action needs one of callback_id, url, copy or reply";
pub const NOTIFICATION_REPLY_MAX_BYTES: usize = 280;
pub const NOTIFICATION_REPLY_LINE_BREAKS: [char; 7] = [
    '\r', '\n', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}',
];
const ACTION_REPLY_HINT: &str = "action reply needs a non-empty callback ID";
const MULTIPLE_REPLIES_HINT: &str = "notification allows at most one reply action";
pub const ACTION_URL_HINT: &str = "action url must be https";
pub const ACTION_COPY_HINT: &str = "action copy must contain 1 to 2048 UTF-8 bytes";
pub const ACTION_ROLE_HINT: &str = "action role needs a callback action";
pub const NOTIFICATION_PROGRESS_HINT: &str = "notification.progress must be a number in 0..1";

impl NotificationAction {
    pub fn target_count(&self) -> usize {
        usize::from(self.callback_id.is_some())
            + usize::from(self.url.is_some())
            + usize::from(self.copy.is_some())
            + usize::from(self.reply.is_some())
    }

    fn defaulted_callback_id(&self) -> Option<&str> {
        (self.target_count() == 0).then_some(&self.label)
    }

    /// Resolve label-only callbacks for MCP. gRPC requires a supplied target.
    pub fn resolve_label_callbacks(actions: &mut [Self]) -> Result<(), String> {
        validate_notification_action_count(actions.len())?;
        for (index, action) in actions.iter().enumerate() {
            if let Some(label) = action.defaulted_callback_id() {
                match label {
                    "" => return Err(ACTION_TARGET_HINT.into()),
                    "dismiss" => {
                        return Err(format!(
                            "notification.actions[{index}] label dismiss needs a callback_id"
                        ));
                    }
                    _ => {}
                }
            }
        }
        for (index, action) in actions.iter().enumerate() {
            let defaulted = action.defaulted_callback_id();
            let callback = action.callback_id.as_deref().or(defaulted);
            for (earlier_index, earlier) in actions[..index].iter().enumerate() {
                let earlier_defaulted = earlier.defaulted_callback_id();
                let earlier_callback = earlier.callback_id.as_deref().or(earlier_defaulted);
                if (defaulted.is_some() || earlier_defaulted.is_some())
                    && callback == earlier_callback
                {
                    let (repeat, first) = if defaulted.is_some() {
                        (index, earlier_index)
                    } else {
                        (earlier_index, index)
                    };
                    return Err(format!(
                        "notification.actions[{repeat}] label repeats actions[{first}]; add a callback_id"
                    ));
                }
            }
        }
        for action in actions {
            if let Some(label) = action.defaulted_callback_id() {
                action.callback_id = Some(label.to_owned());
            }
        }
        Ok(())
    }

    /// Preserve transport presence for exclusivity; only the parser's serialized
    /// URL may leave the scene for a local browser handoff.
    pub fn validate(&self) -> Result<(), String> {
        if self.target_count() != 1 {
            return Err(ACTION_TARGET_HINT.into());
        }
        if let Some(callback) = &self.callback_id {
            return if callback.is_empty() {
                Err(ACTION_TARGET_HINT.into())
            } else {
                Ok(())
            };
        }
        if self.role.is_some() {
            return Err(ACTION_ROLE_HINT.into());
        }
        if let Some(copy) = &self.copy {
            if !(1..=2048).contains(&copy.len()) {
                return Err(ACTION_COPY_HINT.into());
            }
            if copy.contains('\0') {
                return Err("action copy cannot contain NUL".into());
            }
            return Ok(());
        }
        if let Some(reply) = &self.reply {
            if self.label.trim().is_empty() {
                return Err("reply action needs a label".into());
            }
            return if reply.is_empty() {
                Err(ACTION_REPLY_HINT.into())
            } else {
                Ok(())
            };
        }
        self.encoded_url().map(|_| ())
    }

    /// Taken only by a completed hold.
    pub fn is_destructive(&self) -> bool {
        self.role == Some(ActionRole::Destructive)
    }

    pub fn encoded_url(&self) -> Result<String, String> {
        let raw = self.url.as_deref().ok_or(ACTION_URL_HINT)?;
        crate::portal_reading::https_link_target(raw).ok_or_else(|| ACTION_URL_HINT.into())
    }
}

/// Notification payload: text + optional icon + urgency + optional two-line layout + optional action buttons.
///
/// ## Single-line vs. two-line rendering
///
/// - When `title` is empty (or absent), the notification renders as a single
///   line using the `text` field (existing behavior, fully backward compatible).
/// - When `title` is non-empty, the notification renders as two lines:
///   - Line 1: `title`, in the zone's title type role
///     (`type.notification.title.*` or `type.alert.title.*`).
///   - Line 2: `text`, in the matching body role.
///
///   The slot height is expanded to fit both lines.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct NotificationPayload {
    /// Body text.  For single-line notifications this is the only displayed
    /// text.  For two-line notifications this is the second (body) line.
    pub text: String,
    /// Resource name or empty string.
    pub icon: String,
    /// 0=low, 1=normal, 2=urgent, 3=critical.
    pub urgency: u32,
    /// Legacy payload member, not an authoritative expiry or fade control.
    /// Transports use top-level Publish TTL/expiry; MCP rejects this inner field.
    /// Rendering follows the publication's absolute expiry and resolved motion.
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    /// Optional bold title for two-line notification layout.
    ///
    /// When non-empty: renders as the first (title) line in bold, with `text`
    /// rendered as the second (body) line in regular weight.
    /// When empty or absent: single-line rendering using `text` only.
    #[serde(default)]
    pub title: String,
    /// Determinate progress in 0..=1. Omission leaves the card's layout unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f32>,
    /// Optional action buttons shown at the bottom of the notification slot.
    ///
    /// Both publish planes accept at most `MAX_NOTIFICATION_ACTIONS` actions;
    /// excess entries reject the whole publish with `INVALID_ARGUMENT`.
    ///
    /// When empty (the default), no action buttons are rendered.
    #[serde(default)]
    pub actions: Vec<NotificationAction>,
    /// Optional constrained semantic blocks rendered inside the notification card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<crate::blocks::CardBlock>,
}

impl NotificationPayload {
    /// No title, no body, and no blocks: it would render as an empty card.
    /// Both publish planes reject it with `INVALID_ARGUMENT`.
    fn is_blank(&self) -> bool {
        self.title.trim().is_empty() && self.text.trim().is_empty() && self.blocks.is_empty()
    }

    /// The primary action: the first that is not destructive. It is the
    /// filled button and the answer chord's initial focus; it is never taken
    /// automatically. `None` when every action is destructive (or none).
    pub fn primary_action(&self) -> Option<usize> {
        self.actions.iter().position(|a| !a.is_destructive())
    }

    /// Validate notification content, preserving `INVALID_ARGUMENT` vs
    /// `CONTENT_REJECTED` error taxonomy for block caps.
    pub fn validate_strict(&self) -> Result<(), crate::blocks::BlockValidationError> {
        if self.is_blank() {
            return Err(crate::blocks::BlockValidationError::InvalidArgument(
                BLANK_NOTIFICATION_HINT.to_string(),
            ));
        }
        if self
            .progress
            .is_some_and(|value| !(0.0..=1.0).contains(&value))
        {
            return Err(crate::blocks::BlockValidationError::InvalidArgument(
                NOTIFICATION_PROGRESS_HINT.into(),
            ));
        }
        validate_notification_action_count(self.actions.len())
            .map_err(crate::blocks::BlockValidationError::InvalidArgument)?;
        let mut has_reply = false;
        for action in &self.actions {
            action
                .validate()
                .map_err(crate::blocks::BlockValidationError::InvalidArgument)?;
            if action.reply.is_some() {
                if has_reply {
                    return Err(crate::blocks::BlockValidationError::InvalidArgument(
                        MULTIPLE_REPLIES_HINT.into(),
                    ));
                }
                has_reply = true;
            }
        }
        if !self.blocks.is_empty() {
            crate::blocks::validate_blocks(&self.blocks, true, 0)?;
        }
        Ok(())
    }

    /// Validate notification content before either publish plane admits or
    /// schedules it. The returned hint accompanies `INVALID_ARGUMENT`.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_strict().map_err(|e| e.hint().to_owned())
    }
}

/// Hint for a rejected blank notification, shared by both planes.
const BLANK_NOTIFICATION_HINT: &str = "notification needs a title or body";

/// Maximum number of action buttons accepted and rendered per notification slot.
pub const MAX_NOTIFICATION_ACTIONS: usize = 4;

fn validate_notification_action_count(count: usize) -> Result<(), String> {
    if count > MAX_NOTIFICATION_ACTIONS {
        return Err(format!(
            "notification allows at most {MAX_NOTIFICATION_ACTIONS} actions"
        ));
    }
    Ok(())
}

// ─── Zone hit regions ────────────────────────────────────────────────────────

/// Element kind within a notification slot's interactive region.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZoneInteractionKind {
    /// The dismiss (×) button in the top-right corner of a notification slot.
    ///
    /// Activating this removes the notification from the zone.  The
    /// `interaction_id` for dismiss elements follows the pattern
    /// `"zone:{zone_name}:dismiss:{publication_id}:{publisher_namespace}"`.
    Dismiss,
    /// Zero-based action index, scoped by the region's exact publication.
    Action { index: usize },
    /// The owner-only Go to control in a notification card's caption row.
    GoTo,
    /// Local editing surface for the notification's open reply.
    ReplyField,
    /// Runtime chrome drag handle for a movable element.
    DragHandle {
        /// Element identity in scene-id wire format.
        element_id: SceneId,
        /// Element class this handle belongs to.
        element_kind: DragHandleElementKind,
        /// `true` when this is a portal header-BAND handle (Windows-titlebar
        /// strip) rather than the legacy small grip. A band is an unambiguous
        /// drag surface, so the runtime activates it IMMEDIATELY on press+move —
        /// no 250 ms long-press hold and no early-movement cancel — while the grip
        /// keeps the long-press hysteresis that disambiguates tap-to-focus from
        /// drag.
        is_header_band: bool,
    },
    /// Runtime "jump to latest" pill shown over a portal tile that is
    /// scrolled away from the tail of its content.
    ///
    /// Activating this snaps the tile's viewport back to the tail via
    /// `ScrollState::reset_to_tail`. The `interaction_id` follows the pattern
    /// `"jump-to-latest:{tile_id}"`.
    JumpToLatest {
        /// Tile the pill belongs to.
        tile_id: SceneId,
    },
    /// Runtime close button shown on a hovered agent tile.
    ///
    /// Activating this is a viewer override: the tile's lease is revoked and its
    /// content disappears immediately. The `interaction_id` follows the
    /// pattern `"tile-close:{tile_id}"`.
    DismissTile {
        /// Tile the button belongs to.
        tile_id: SceneId,
    },
    /// Runtime close button (`×`) shown at the trailing end of a hovered dock
    /// session row. Ends that session's scope via `.4`'s scope-release function
    /// without revoking any lease.
    DockCloseSession {
        /// Scoped namespace (`<agent>\x1f<session_id>`) of the row to close.
        namespace: String,
    },
    /// Owner's action for a single live primary turn. The ID changes with the turn.
    DockReply { send: bool },
    /// Collapsed dock roster summary line (`"N sessions · M unread"`).
    /// Pressing expands the roster section; collapses again by the settle rule.
    DockExpandRoster,
}

/// Element class for runtime drag handle interactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DragHandleElementKind {
    Tile,
    Zone,
    Widget,
}

/// A runtime-managed interactive region derived from zone content layout.
///
/// Zone content (e.g. notification slots) is rendered by the compositor, which
/// also computes the pixel-space bounds of interactive affordances such as
/// dismiss buttons and action buttons.  These bounds are written back into
/// `SceneGraph::overlay.zone_hit_regions` each frame so that the hit-test pipeline can
/// route pointer and keyboard events to zone interactions without requiring
/// agent-owned tiles.
///
/// `ZoneHitRegion`s are ephemeral: they are recomputed every frame by the
/// compositor and discarded when the zone has no active content.  They MUST NOT
/// be serialised alongside the scene graph — use `#[serde(skip)]` on the
/// owning field.
///
/// # Input routing contract
///
/// When [`SceneGraph::hit_test`](crate::graph::SceneGraph::hit_test) finds no tile hit at a point, it falls through
/// to the zone hit region list.  The first region whose `bounds` contain the
/// display-space point produces a [`HitResult::ZoneInteraction`] result.
///
/// rule: HitRegionNode is the sole interactive
/// primitive; zone hit regions are a thin adapter that maps zone geometry
/// to the same `interaction_id`-based routing model without requiring
/// agent-managed tiles for each notification slot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneHitRegion {
    /// Exact runtime publication; null for non-notification chrome.
    pub publication_id: SceneId,
    /// Zone that owns this interactive element.
    pub zone_name: String,
    /// `published_at_wall_us` of the publication this region belongs to.
    pub published_at_wall_us: u64,
    /// Publisher namespace of the publication.
    pub publisher_namespace: String,
    /// Display-space bounding rectangle (absolute pixel coordinates).
    pub bounds: Rect,
    /// What kind of interaction this region represents.
    pub kind: ZoneInteractionKind,
    /// Interaction identifier forwarded in all events from this region.
    ///
    /// Scheme:
    /// - Dismiss: `"zone:{zone_name}:dismiss:{publication_id}:{publisher_namespace}"`
    /// - Action:  `"zone:{zone_name}:action:{publication_id}:{publisher_namespace}:{index}"`
    pub interaction_id: String,
    /// Tab-order index within the zone's interactive elements.
    ///
    /// Zone hit regions participate in keyboard focus cycling alongside
    /// tile-owned HitRegionNodes.  The compositor assigns tab-order indices
    /// in top-to-bottom, left-to-right reading order (dismiss first, then
    /// actions in order of their `Vec` position).
    pub tab_order: u32,
}

/// Runtime-managed chrome-layer drag handle region for movable elements.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DragHandleHitRegion {
    /// Element identity targeted by the drag handle.
    pub element_id: SceneId,
    /// Element class for routing and debug surfaces.
    pub element_kind: DragHandleElementKind,
    /// Display-space bounds for hit-testing and rendering.
    pub bounds: Rect,
    /// Drawn element bounds, which may hug content inside a larger zone region.
    #[serde(default)]
    pub element_bounds: Option<Rect>,
    /// Interaction identifier (`drag-handle:<element_id_hex>`).
    pub interaction_id: String,
    /// Runtime-internal hit-region node contract for this handle.
    pub hit_region: HitRegionNode,
    /// Stable tab-order index across all drag handles.
    pub tab_order: u32,
    /// When `true`, this is a portal **header-band** drag handle (the whole top
    /// header strip of a portal frame, Windows-titlebar style) rather than the
    /// legacy small centered grip.  A band spans a large area that legitimately
    /// overlaps interactive controls (e.g. the minimize button), so — unlike the
    /// grip — it yields to any `accepts_pointer` HitRegionNode under the point:
    /// the band drags empty header space but a control on the band still wins.
    /// Legacy grips leave this `false` and keep their original
    /// chrome-priority precedence.
    #[serde(default)]
    pub is_header_band: bool,
    /// For a pip zone or widget resize grip, the corner it sits in as
    /// `(left, top)`; `None` for a move handle (aspect-locked resize).
    #[serde(default)]
    pub resize_grip: Option<(bool, bool)>,
}

/// The picture-in-picture zone: the one zone with a resize grip.
pub const PIP_ZONE: &str = "pip";

/// Interaction-id prefix of the pip resize grip (`resize-grip:<zone id>`);
/// the move handle's is `drag-handle:`.
pub const RESIZE_GRIP_PREFIX: &str = "resize-grip:";

/// The corner of `rect` toward the point `(x, y)`, as `(left, top)`.
///
/// The pip's resize grip sits in the corner toward the display centre (the
/// side with room to grow); the opposite corner stays put while resizing.
pub fn rect_corner_toward(rect: Rect, x: f32, y: f32) -> (bool, bool) {
    (
        x < rect.x + rect.width * 0.5,
        y < rect.y + rect.height * 0.5,
    )
}

/// Local-first hover/press state for runtime chrome controls: drag handles
/// and notification dismiss/action buttons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromeLocalState {
    pub hovered: bool,
    pub pressed: bool,
    #[serde(default)]
    pub focused: bool,
}

/// Runtime-managed chrome context menu anchored to a drag handle.
///
/// Shown on right-click (desktop) or short-tap (touch) of a drag handle.
/// Contains a single "Reset to default" action.  Auto-dismisses after 3 s or
/// on click-outside.
///
/// Stored in `SceneGraph::overlay.drag_handle_context_menu` (ephemerally; never
/// serialised).  The compositor renders it as a chrome-layer overlay and
/// registers its pixel bounds in `reset_button_rect` so the input path
/// can route a left-click to the reset action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DragHandleContextMenuState {
    /// Element to reset when the user activates the menu item.
    pub element_id: SceneId,
    /// Display-space anchor point (top-left of menu).
    pub anchor_x: f32,
    pub anchor_y: f32,
    /// Monotonic nanosecond timestamp when the menu was shown.
    /// Used for the 3-second auto-dismiss timer.
    pub shown_at_ns: u64,
    /// Pixel-space bounding rect of the "Reset to default" button, populated
    /// by the compositor after each render pass (used for hit-testing).
    #[serde(skip, default)]
    pub reset_button_rect: Option<Rect>,
    /// Originating window's viewport in scene physical pixels; no desktop-wide capture.
    #[serde(skip, default)]
    pub viewport: Option<Rect>,
    /// Monitor DPI times owner UI scale, supplied by the originating window.
    #[serde(skip, default)]
    pub px_scale: Option<f32>,
}

/// Status-bar payload: key → display string map.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBarPayload {
    pub entries: HashMap<String, String>,
}

/// Content that can be published to a zone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ZoneContent {
    StreamText(String),
    Notification(NotificationPayload),
    StatusBar(StatusBarPayload),
    SolidColor(Rgba),
    /// Static image reference (v1-mandatory: content-addressed resource).
    StaticImage(ResourceId),
    /// Constrained declarative block card (used on `zone:pip`).
    BlockCard(crate::blocks::BlockCardPayload),
}

impl ZoneContent {
    /// Resident raster resource referenced by this publication, if any.
    pub fn image_resource_id(&self) -> Option<ResourceId> {
        match self {
            Self::StaticImage(id) => Some(*id),
            Self::Notification(n) => crate::blocks::blocks_image_resource_id(&n.blocks),
            Self::BlockCard(c) => c.image_resource_id(),
            Self::StreamText(_) | Self::StatusBar(_) | Self::SolidColor(_) => None,
        }
    }
}

/// Runtime-only proof linking a resident publication to its retained store
/// pixels and current pairing. Never serialized or reconstructed from a hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentRasterSource {
    resource_id: ResourceId,
    width: u32,
    height: u32,
    pixels: std::sync::Arc<[u8]>,
    authorization: crate::config::agents::PairingAuthorization,
}

impl ResidentRasterSource {
    /// Called by the resident boundary with the store's validated allocation.
    pub fn new(
        resource_id: ResourceId,
        width: u32,
        height: u32,
        pixels: std::sync::Arc<[u8]>,
        authorization: crate::config::agents::PairingAuthorization,
    ) -> Self {
        Self {
            resource_id,
            width,
            height,
            pixels,
            authorization,
        }
    }

    pub fn resource_id(&self) -> ResourceId {
        self.resource_id
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Authorize one synchronous scene admission with the pairing's grant.
    pub fn with_authorized<T>(&self, commit: impl FnOnce() -> T) -> Option<T> {
        self.authorization
            .with_live_grants(|grants| grants.contains(self.resource_id.as_bytes()).then(commit))
            .flatten()
    }

    pub fn is_authorized(&self) -> bool {
        self.with_authorized(|| ()).is_some()
    }

    /// Borrow the same immutable CPU allocation for this frame. The store
    /// retains its lifetime/charge even when there is no scene publication.
    pub fn pixels_if_authorized(&self) -> Option<(std::sync::Arc<[u8]>, u32, u32)> {
        self.with_authorized(|| (std::sync::Arc::clone(&self.pixels), self.width, self.height))
    }
}

// ─── Zone publish records ────────────────────────────────────────────────────

/// Record of a single publish event into a zone.
///
/// This is the publication event (third level of the zone ontology:
/// ZoneType → ZoneInstance → ZonePublication → ZoneOccupancy).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZonePublishRecord {
    /// Runtime identity, independent of wall-clock resolution. Restored records
    /// receive fresh identities; cloning a live scene preserves them.
    #[serde(skip, default = "SceneId::new")]
    pub publication_id: SceneId,
    pub zone_name: String,
    pub publisher_namespace: String,
    pub content: ZoneContent,
    /// UTC wall-clock timestamp in microseconds.
    pub published_at_wall_us: u64,
    /// Exact publisher-scoped routing key for notifications; also used by
    /// generic MergeByKey contention for other zone content.
    pub merge_key: Option<String>,
    /// Optional wall-clock expiry timestamp (microseconds since epoch).
    /// Removal is due at this time. A focused, nonempty notification reply
    /// can defer removal until the owner leaves the field.
    /// None = no expiry (publication lives until explicitly cleared or zone cleared).
    pub expires_at_wall_us: Option<u64>,
    /// Optional content classification tag (e.g., "public", "private", "pii").
    /// Used by policy and redaction layers; treated as opaque by the scene graph.
    pub content_classification: Option<String>,
    /// Optional byte-offset breakpoints for `StreamText` word-by-word reveal.
    ///
    /// When non-empty, the compositor reveals text progressively: it shows text
    /// up to `breakpoints[i]` bytes at frame `i`, then advances to the next
    /// breakpoint on subsequent frames.  Breakpoints identify word boundaries in
    /// the UTF-8 text string (byte offsets, not character indices).
    ///
    /// When empty (default), the full text is revealed immediately.
    ///
    /// Only meaningful when `content` is `ZoneContent::StreamText`.  Ignored for
    /// all other content types.
    ///
    /// `u64` is used (rather than `usize`) so that the wire format is stable
    /// across 32-bit and 64-bit platforms.  Callers convert to `usize` at
    /// indexing time (e.g., `bp as usize`).
    #[serde(default)]
    pub breakpoints: Vec<u64>,
    /// The lease this publication was made under. A terminal lease clears
    /// exactly the publications carrying its id; `None` belongs to no lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<SceneId>,
    /// In-memory gRPC origin for publications made before a lease claim.
    /// Not part of snapshots or the wire; leased and MCP publications use None.
    #[serde(skip)]
    pub publication_origin: Option<SceneId>,
    /// Admitted resident raster provenance; snapshots convey no authority.
    #[serde(skip)]
    pub resident_raster: Option<std::sync::Arc<ResidentRasterSource>>,
    /// The publishing MCP session's label, fixed when the publication is
    /// admitted; a card draws it as a caption. `None` (unscoped) draws none.
    /// Runtime-only, like the session itself: not part of snapshots.
    #[serde(skip)]
    pub caption: Option<String>,
    /// Runtime-only, unsuffixed and untruncated caption token for Go to.
    #[serde(skip)]
    pub window_token: Option<String>,
    /// The display a question card was placed on when it was presented
    /// (normalized OS name, e.g. `DISPLAY2`). `None` draws it on the zone's
    /// own display. Set once; a same-key replacement keeps it.
    #[serde(skip)]
    pub display: Option<String>,
    /// The expiry came from the owner's answer window, not the agent: a
    /// pointer press in progress on the card may outlive it
    /// ([`crate::graph::SceneGraph::notification_press_holds`]). Cleared by
    /// `hud_hold`. Runtime-only: never on the wire or in snapshots.
    #[serde(skip)]
    pub answer_window: bool,
}

/// A zone instance — zone type bound to a specific tab.
///
/// In v1, zone instances are static (loaded from config; one instance per tab
/// per zone type). Agents MUST NOT create zone instances.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneInstance {
    /// The zone type (definition) this instance belongs to.
    pub zone_type_name: String,
    /// The tab this instance is bound to.
    pub tab_id: SceneId,
    /// Instance-level geometry override (None = use zone type's geometry_policy).
    pub geometry_override: Option<GeometryPolicy>,
}

/// Zone occupancy — the resolved state after applying the contention policy.
///
/// This is the fourth level of the zone ontology. In v1, effective_geometry
/// is NOT exposed.
///
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneOccupancy {
    pub zone_name: String,
    pub tab_id: SceneId,
    /// Active publications after applying contention policy.
    pub active_publications: Vec<ZonePublishRecord>,
    /// Occupant count after contention resolution.
    pub occupant_count: u32,
    // NOTE: effective_geometry intentionally absent in v1.
}

// ─── Zone registry ───────────────────────────────────────────────────────────

/// Snapshot of the zone registry (all zones + active publishes).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneRegistrySnapshot {
    pub zones: Vec<ZoneDefinition>,
    pub active_publishes: Vec<ZonePublishRecord>,
}

// ─── Widget types ────────────────────────────────────────────────────────────

/// Minimum z-order for widget tiles. Widget tiles appear above zone tiles when
/// they overlap spatially.
pub const WIDGET_TILE_Z_MIN: u32 = 0x9000_0000;

/// Parameter types supported by the widget system in v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WidgetParamType {
    /// Integer relative milliseconds, snapshotted to wall time on presentation.
    Deadline,
    /// IEEE 754 32-bit float. Admission rejects values outside [min, max]
    /// (and fractions of a whole-number count); nothing is clamped.
    F32,
    /// UTF-8 string, max 1024 bytes by default.
    String,
    /// RGBA color as 4x u8 in [0, 255].
    Color,
    /// Enumerated string value from a declared allowed-values set.
    Enum,
    /// Bounded array of finite IEEE 754 floats (at most 64 elements).
    F32Series,
    /// Bounded array of flat `{ label, value?, state? }` items (at most 16 elements).
    Items,
}

/// A typed parameter value for a widget parameter.
///
/// Invariants:
/// - `F32` / `F32Series` / `WidgetItem::value` MUST be finite (no NaN, no infinity).
/// - `String` values MUST be at most 1024 UTF-8 bytes.
/// - `Enum` values MUST match one of the `allowed_values` in the
///   corresponding `WidgetParamConstraints`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WidgetParameterValue {
    Deadline(crate::WidgetDeadline),
    F32(f32),
    String(std::string::String),
    /// RGBA color as 4x u8 in [0, 255].
    Color(Rgba),
    Enum(std::string::String),
    F32Series(Vec<f32>),
    Items(Vec<crate::WidgetItem>),
}

/// Constraints for a widget parameter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct WidgetParamConstraints {
    /// Minimum value (f32 / f32_series parameters only). None = unconstrained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f32_min: Option<f32>,
    /// Maximum value (f32 / f32_series parameters only). None = unconstrained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f32_max: Option<f32>,
    /// Whole numbers only (f32 parameters): a value with a fractional part is
    /// refused, never floored. Bounds and default must be whole too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub f32_integer: bool,
    /// Deadline parameters only: the value counts up ("started this long
    /// ago", an elapsed timer) instead of down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deadline_counts_up: bool,
    /// Maximum UTF-8 byte length for string parameters. 0 / None = default 1024.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub string_max_bytes: Option<u32>,
    /// Allowed values for enum parameters. Empty = unconstrained.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_allowed_values: Vec<std::string::String>,
    /// Maximum number of elements for `f32_series` (1..=64, default 64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_max_len: Option<u32>,
    /// Maximum number of entries for `items` (1..=16, default 16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items_max_len: Option<u32>,
    /// Maximum UTF-8 byte length for `items[].label` (1..=64, default 32).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_label_max_bytes: Option<u32>,
    /// Minimum finite value for `items[].value`. None = unconstrained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_value_min: Option<f32>,
    /// Maximum finite value for `items[].value`. None = unconstrained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_value_max: Option<f32>,
    /// Allowed values for `items[].state`. Empty = `state` must be omitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_allowed_states: Vec<std::string::String>,
}

/// Who may write a widget parameter. Hidden values remain instance-local.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetParamAudience {
    #[default]
    Model,
    Owner,
    Runtime,
}

/// A single parameter declaration in a widget's parameter schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetParameterDeclaration {
    pub name: std::string::String,
    #[serde(default)]
    pub audience: WidgetParamAudience,
    pub param_type: WidgetParamType,
    pub default_value: WidgetParameterValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<WidgetParamConstraints>,
}

impl WidgetParameterDeclaration {
    /// A deadline that counts up (an elapsed timer).
    pub fn deadline_counts_up(&self) -> bool {
        self.param_type == WidgetParamType::Deadline
            && self
                .constraints
                .as_ref()
                .is_some_and(|c| c.deadline_counts_up)
    }

    /// Expected value for actionable transport errors; discovery uses its compact notation.
    pub fn value_hint(&self) -> std::string::String {
        let constraints = self.constraints.as_ref();
        match self.param_type {
            WidgetParamType::Deadline if self.deadline_counts_up() => {
                "elapsed<=24h (integer milliseconds 0..86400000)".into()
            }
            WidgetParamType::Deadline => "deadline<=24h (integer milliseconds 0..86400000)".into(),
            WidgetParamType::F32 => {
                let min = constraints.and_then(|c| c.f32_min);
                let max = constraints.and_then(|c| c.f32_max);
                if constraints.is_some_and(|c| c.f32_integer) {
                    return match (min, max) {
                        (Some(lo), Some(hi)) => format!("an integer in {lo}..{hi}"),
                        (Some(lo), None) => format!("an integer >= {lo}"),
                        (None, Some(hi)) => format!("an integer <= {hi}"),
                        (None, None) => "an integer".into(),
                    };
                }
                match (min, max) {
                    (Some(lo), Some(hi)) => format!("a finite f32 in {lo}..{hi} inclusive"),
                    (Some(lo), None) => format!("a finite f32 >= {lo}"),
                    (None, Some(hi)) => format!("a finite f32 <= {hi}"),
                    (None, None) => "a finite f32".into(),
                }
            }
            WidgetParamType::String => {
                let limit = constraints
                    .and_then(|c| c.string_max_bytes)
                    .filter(|n| *n > 0)
                    .unwrap_or(1024);
                format!("a string of at most {limit} UTF-8 bytes")
            }
            WidgetParamType::Color => "an RGBA color with finite channels in 0..1".into(),
            WidgetParamType::Enum => match constraints {
                Some(c) if !c.enum_allowed_values.is_empty() => {
                    format!("one of {}", c.enum_allowed_values.join("|"))
                }
                _ => "an enum string".into(),
            },
            WidgetParamType::F32Series => {
                let max = constraints
                    .and_then(|c| c.series_max_len)
                    .filter(|&n| n > 0)
                    .unwrap_or(crate::WIDGET_F32_SERIES_MAX_LEN as u32);
                match (
                    constraints.and_then(|c| c.f32_min),
                    constraints.and_then(|c| c.f32_max),
                ) {
                    (Some(lo), Some(hi)) => format!("series<={max} in {lo}..{hi}"),
                    (Some(lo), None) => format!("series<={max} >= {lo}"),
                    (None, Some(hi)) => format!("series<={max} <= {hi}"),
                    (None, None) => format!("series<={max} finite floats"),
                }
            }
            WidgetParamType::Items => {
                let max = constraints
                    .and_then(|c| c.items_max_len)
                    .filter(|&n| n > 0)
                    .unwrap_or(crate::WIDGET_ITEMS_MAX_LEN as u32);
                format!("items<={max} ({{label,value?,state?}})")
            }
        }
    }
}

/// How a parameter value is mapped to an SVG attribute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WidgetBindingMapping {
    /// f32 parameter: opacity/visibility switches on at the inclusive threshold.
    Threshold {
        threshold: f32,
        below: f32,
        at_or_above: f32,
    },
    /// f32 / reduced f32_series parameter: sorted multi-stop threshold output.
    ThresholdStops {
        below: std::string::String,
        stops: Vec<crate::WidgetThresholdStop>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series_reduce: Option<crate::WidgetSeriesReduce>,
    },
    /// f32 / f32_series parameter: safe closed transform + format pipeline.
    Formatted(crate::WidgetFormatSpec),
    /// f32 parameter: maps [min, max] range to [attr_min, attr_max] via linear interpolation.
    Linear { attr_min: f32, attr_max: f32 },
    /// String and Color parameters: use the value as-is.
    Direct,
    /// Enum parameters: maps each enum value to a specific attribute value.
    Discrete {
        value_map: std::collections::BTreeMap<std::string::String, std::string::String>,
    },
}

/// A single parameter-to-SVG-attribute binding.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetBinding {
    /// Parameter name from the widget's parameter schema.
    pub param: std::string::String,
    /// SVG element ID within the layer's SVG file.
    pub target_element: std::string::String,
    /// SVG attribute name (or the synthetic target `"text-content"`).
    pub target_attribute: std::string::String,
    pub mapping: WidgetBindingMapping,
}

/// An SVG layer in a widget type definition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetSvgLayer {
    /// Filename within the bundle directory.
    pub svg_file: std::string::String,
    pub bindings: Vec<WidgetBinding>,
}

/// A normalized rectangle in widget-local coordinates.
///
/// Coordinates are relative fractions in `[0.0, 1.0]` where:
/// - `x_pct`, `y_pct` are the top-left origin
/// - `width_pct`, `height_pct` are the rectangle size
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetNormalizedRect {
    pub x_pct: f32,
    pub y_pct: f32,
    pub width_pct: f32,
    pub height_pct: f32,
}

/// Runtime-managed hover behavior for a widget instance.
///
/// When configured, the runtime tracks cursor dwell inside `trigger_rect` and
/// writes `visibility_param` to `visible_value` after `delay_ms`. When cursor
/// leaves the region, it writes `hidden_value`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetHoverBehavior {
    pub trigger_rect: WidgetNormalizedRect,
    pub delay_ms: u32,
    pub visibility_param: std::string::String,
    pub hidden_value: f32,
    pub visible_value: f32,
}

/// Full widget type definition (the first level of the widget ontology).
///
/// Widget types are registered at startup from asset bundles and are
/// immutable after registration. Agents MUST NOT create widget types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetDefinition {
    /// Kebab-case unique id matching `[a-z][a-z0-9-]*`.
    pub id: std::string::String,
    pub name: std::string::String,
    pub description: std::string::String,
    pub parameter_schema: Vec<WidgetParameterDeclaration>,
    pub layers: Vec<WidgetSvgLayer>,
    /// Additive GPU-native vector/text layers (rendered above SVG layers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_layers: Vec<crate::WidgetGpuLayer>,
    /// Authored logical viewBox `(width, height)` for GPU-only or hybrid bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_box: Option<(f32, f32)>,
    pub default_geometry_policy: GeometryPolicy,
    pub default_rendering_policy: RenderingPolicy,
    pub default_contention_policy: ContentionPolicy,
    /// Maximum number of active publications per publisher namespace.
    ///
    /// Mirrors `ZoneDefinition::max_publishers`. Enforced by `publish_to_widget`
    /// under `Stack` contention (the only policy where multiple records from the
    /// same namespace can coexist). Defaults to `u32::MAX` (unbounded) for
    /// backward compatibility when deserializing older widget definitions.
    #[serde(default = "WidgetDefinition::default_max_publishers")]
    pub max_publishers: u32,
    /// When true, publishes to this widget are fire-and-forget (no WidgetPublishResult).
    #[serde(default)]
    pub ephemeral: bool,
    /// Optional runtime-managed hover behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover_behavior: Option<WidgetHoverBehavior>,
}

impl WidgetDefinition {
    /// Default value for `max_publishers` when deserializing older definitions
    /// that predate the field.  `u32::MAX` means "unbounded" and preserves the
    /// behavior of every existing widget definition that did not set the field.
    pub fn default_max_publishers() -> u32 {
        u32::MAX
    }
}

/// A widget instance — a widget type bound to a specific tab.
///
/// Widget instances are static in v1 (loaded from config; not agent-created).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetInstance {
    /// Stable element ID for this widget instance.
    #[serde(default = "SceneId::null")]
    pub id: SceneId,
    /// References `WidgetDefinition.id`.
    pub widget_type_name: std::string::String,
    /// The tab this instance is bound to.
    pub tab_id: SceneId,
    /// Instance-level geometry override (None = use type's default_geometry_policy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry_override: Option<GeometryPolicy>,
    /// Instance-level contention override (None = use type's default_contention_policy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contention_override: Option<ContentionPolicy>,
    /// Addressing key: explicit instance_id from config, or widget_type_name if absent.
    pub instance_name: std::string::String,
    /// Current effective parameter values (HashMap for runtime use).
    pub current_params: HashMap<std::string::String, WidgetParameterValue>,
    /// The owner's limit on how long a publication stays up (`[[tabs.widgets]]
    /// auto_clear_ms`, or the control panel): each one clears this long after
    /// it was published, or sooner if the agent asked. `None`: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_clear_ms: Option<u64>,
}

/// A recorded widget publication (the third level of the widget ontology).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetPublishRecord {
    /// Completed safe-mode time excluded from the owner's auto-clear limit.
    #[serde(default)]
    pub ttl_paused_us: u64,
    /// Instance addressing key.
    pub widget_name: std::string::String,
    pub publisher_namespace: std::string::String,
    pub params: HashMap<std::string::String, WidgetParameterValue>,
    /// UTC wall-clock timestamp in microseconds since Unix epoch.
    pub published_at_wall_us: u64,
    /// For MergeByKey contention: the key under which this record is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_key: Option<std::string::String>,
    /// Optional expiry timestamp (microseconds since epoch). None = no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_wall_us: Option<u64>,
    pub transition_ms: u32,
    /// The lease this publication was made under (see `ZonePublishRecord`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<SceneId>,
    /// In-memory gRPC origin for publications made before a lease claim.
    /// Not part of snapshots or the wire; leased and MCP publications use None.
    #[serde(skip)]
    pub publication_origin: Option<SceneId>,
}

/// Resolved occupancy state for a widget instance after contention policy.
///
/// This is the fourth level of the widget ontology. The compositor reads
/// `effective_params` to determine current visual property values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetOccupancy {
    /// Instance addressing key.
    pub widget_name: std::string::String,
    pub tab_id: SceneId,
    pub active_publications: Vec<WidgetPublishRecord>,
    pub occupant_count: u32,
    /// Resolved parameters after contention policy; falls back to
    /// `WidgetDefinition` defaults when no publications are active.
    pub effective_params: HashMap<std::string::String, WidgetParameterValue>,
}

// ─── Widget registry ─────────────────────────────────────────────────────────

/// Runtime-owned widget registry, parallel to ZoneRegistry.
///
/// Populated at startup from asset bundles (widget types) and
/// configuration (widget instances). Read-only from the agent perspective.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WidgetRegistry {
    /// Widget type definitions keyed by widget id.
    pub definitions: HashMap<std::string::String, WidgetDefinition>,
    /// Widget instances keyed by instance_name.
    pub instances: HashMap<std::string::String, WidgetInstance>,
    /// Active publishes per widget instance_name.
    pub active_publishes: HashMap<std::string::String, Vec<WidgetPublishRecord>>,
    /// Runtime-registered widget SVG asset handles keyed by `"{type}:{svg_file}"`.
    ///
    /// This tracks stage-1 asset registration state so publish paths can stay
    /// lightweight (parameter-only).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub runtime_svg_handles: HashMap<std::string::String, std::string::String>,
    /// Owner-loaded visual alternates. Agent SVG registration still uses
    /// the files named by the default widget definition.
    #[serde(skip)]
    dock_presentations: HashMap<String, crate::dock::DockPresentationEntry>,
    /// Natural SVG viewBox aspect ratio (`width / height`) per widget type.
    #[serde(skip)]
    pub natural_aspect_ratios: HashMap<String, f32>,
    /// The owner's zoom (`ui.scale`): every widget box is drawn at this
    /// multiple of its configured size ([`Self::drawn_geometry`]). Set by
    /// the runtime; not part of the layout.
    #[serde(skip, default = "unit_zoom")]
    pub zoom: f32,
    /// The OS asks for no animation (Windows "Show animations" off): gRPC
    /// publishes snap their explicit `transition_ms` to 0. Set by the
    /// runtime at startup and config reload (hud-ljhku.13).
    #[serde(skip)]
    pub reduce_motion: bool,
    /// Monotonic visual epoch bumped on live visual bundle reload so
    /// compositors invalidate retained SVG render plans.
    #[serde(skip)]
    pub visual_epoch: u64,
    /// Origin of every loaded widget bundle (standalone and dock-capable) for
    /// strict origin-preservation checks on live visual hot-reload.
    #[serde(skip)]
    bundle_origins: HashMap<String, crate::dock::WidgetBundleOrigin>,
}

fn unit_zoom() -> f32 {
    1.0
}

impl WidgetRegistry {
    pub fn new() -> Self {
        Self {
            definitions: HashMap::new(),
            instances: HashMap::new(),
            active_publishes: HashMap::new(),
            runtime_svg_handles: HashMap::new(),
            dock_presentations: HashMap::new(),
            natural_aspect_ratios: HashMap::new(),
            zoom: unit_zoom(),
            reduce_motion: false,
            visual_epoch: 0,
            bundle_origins: HashMap::new(),
        }
    }

    /// Where `instance` is drawn: its own geometry, else its type's
    /// default, at the owner's [`Self::zoom`]. Every draw, raster-size and
    /// hover read of a widget box goes through this; the layout itself
    /// (`geometry_override`) stays at 100%.
    pub fn drawn_geometry(&self, instance: &WidgetInstance) -> Option<GeometryPolicy> {
        instance
            .geometry_override
            .or_else(|| {
                self.definitions
                    .get(&instance.widget_type_name)
                    .map(|d| d.default_geometry_policy)
            })
            .map(|g| g.zoomed(self.zoom))
    }

    fn runtime_svg_key(widget_type_id: &str, svg_filename: &str) -> String {
        format!("{widget_type_id}:{svg_filename}")
    }

    /// Register a widget definition. Overwrites any existing definition with the same id.
    pub fn register_definition(&mut self, def: WidgetDefinition) {
        self.definitions.insert(def.id.clone(), def);
    }

    /// Update only visual fields of an already-registered definition when its
    /// `parameter_schema` is unchanged (live visual bundle reload).
    pub fn update_definition_visuals(&mut self, incoming: &WidgetDefinition) -> bool {
        let Some(existing) = self.definitions.get_mut(&incoming.id) else {
            return false;
        };
        if existing.parameter_schema != incoming.parameter_schema {
            return false;
        }
        existing.layers = incoming.layers.clone();
        existing.gpu_layers = incoming.gpu_layers.clone();
        existing.view_box = incoming.view_box;
        existing.hover_behavior = incoming.hover_behavior.clone();
        self.visual_epoch = self.visual_epoch.wrapping_add(1);
        true
    }

    /// Register a widget instance. Overwrites any existing instance with the same instance_name.
    pub fn register_instance(&mut self, instance: WidgetInstance) {
        self.instances
            .insert(instance.instance_name.clone(), instance);
    }

    /// Look up a widget definition by id.
    pub fn get_definition(&self, id: &str) -> Option<&WidgetDefinition> {
        self.definitions.get(id)
    }

    /// Access a loaded alternate without applying the instance ownership rule.
    pub fn dock_presentation(
        &self,
        widget_type: &str,
    ) -> Option<&std::sync::Arc<crate::dock::DockPresentation>> {
        self.dock_presentations
            .get(widget_type)
            .map(|entry| &entry.presentation)
    }

    pub fn dock_presentation_origin(
        &self,
        widget_type: &str,
    ) -> Option<&crate::dock::WidgetBundleOrigin> {
        self.dock_presentations
            .get(widget_type)
            .map(|entry| &entry.origin)
    }

    pub fn bundle_origin(&self, widget_type: &str) -> Option<&crate::dock::WidgetBundleOrigin> {
        self.bundle_origins
            .get(widget_type)
            .or_else(|| self.dock_presentation_origin(widget_type))
    }

    pub fn set_dock_presentation(
        &mut self,
        widget_type: &str,
        origin: crate::dock::WidgetBundleOrigin,
        presentation: Option<crate::dock::DockPresentation>,
    ) -> bool {
        self.bundle_origins
            .insert(widget_type.to_owned(), origin.clone());
        let Some(presentation) = presentation else {
            return self.dock_presentations.remove(widget_type).is_some();
        };
        if self
            .dock_presentations
            .get(widget_type)
            .is_some_and(|current| {
                current.origin == origin && *current.presentation == presentation
            })
        {
            return false;
        }
        self.dock_presentations.insert(
            widget_type.into(),
            crate::dock::DockPresentationEntry {
                origin,
                presentation: std::sync::Arc::new(presentation),
            },
        );
        true
    }

    /// Register or update the runtime asset handle for a widget SVG layer.
    pub fn register_runtime_svg_handle(
        &mut self,
        widget_type_id: &str,
        svg_filename: &str,
        asset_handle: &str,
    ) {
        let key = Self::runtime_svg_key(widget_type_id, svg_filename);
        self.runtime_svg_handles
            .insert(key, asset_handle.to_string());
    }

    /// Retrieve a previously registered runtime SVG handle.
    pub fn runtime_svg_handle(&self, widget_type_id: &str, svg_filename: &str) -> Option<&str> {
        let key = Self::runtime_svg_key(widget_type_id, svg_filename);
        self.runtime_svg_handles.get(&key).map(String::as_str)
    }

    /// Look up a widget instance by instance_name.
    #[cfg(any(test, feature = "test-support"))]
    pub fn get_instance(&self, instance_name: &str) -> Option<&WidgetInstance> {
        self.instances.get(instance_name)
    }

    /// Get the current active publish(es) for a widget instance.
    pub fn active_for_widget(&self, instance_name: &str) -> &[WidgetPublishRecord] {
        self.active_publishes
            .get(instance_name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Query occupancy for a widget instance (resolved state after contention policy).
    ///
    /// Returns `None` if the instance is not found.
    ///
    /// # effective_params resolution
    ///
    /// `effective_params` is computed by applying the widget's contention policy
    /// to the current set of active publications:
    ///
    /// - **LatestWins**: the sole active publication's params are merged over
    ///   the schema defaults.
    /// - **Stack**: the top-of-stack (most recent, i.e. last) publication's
    ///   params are merged over the schema defaults.
    /// - **MergeByKey**: each active publication holds the most recent value for
    ///   its key; all publications' params are merged over schema defaults in
    ///   insertion order (later entries win on overlap).
    /// - **Replace**: the sole active publication's params are used as-is,
    ///   without falling back to schema defaults for missing keys.
    ///
    /// When no publications are active, `effective_params` always falls back to
    /// the schema defaults regardless of policy.
    pub fn get_occupancy(&self, instance_name: &str, tab_id: SceneId) -> Option<WidgetOccupancy> {
        let instance = self.instances.get(instance_name)?;
        let def = self.definitions.get(&instance.widget_type_name)?;
        let pubs = self
            .active_publishes
            .get(instance_name)
            .cloned()
            .unwrap_or_default();
        let occupant_count = pubs.len() as u32;

        let contention_policy = instance
            .contention_override
            .unwrap_or(def.default_contention_policy);

        let mut effective_params: HashMap<_, _> =
            if !pubs.is_empty() && contention_policy == ContentionPolicy::Replace {
                HashMap::new()
            } else {
                def.parameter_schema
                    .iter()
                    .map(|p| (p.name.clone(), p.default_value.clone()))
                    .collect()
            };
        // Only MergeByKey combines multiple publications. Stack takes the top.
        let visible: &[_] = match contention_policy {
            ContentionPolicy::MergeByKey { .. } => &pubs,
            ContentionPolicy::Stack { .. } => &pubs[pubs.len().saturating_sub(1)..],
            ContentionPolicy::LatestWins | ContentionPolicy::Replace => &pubs[..pubs.len().min(1)],
        };
        for record in visible {
            effective_params.extend(record.params.clone());
        }

        // Agent publication policies never replace owner configuration or local UI state.
        for declaration in &def.parameter_schema {
            if declaration.audience != WidgetParamAudience::Model {
                let value = instance
                    .current_params
                    .get(&declaration.name)
                    .unwrap_or(&declaration.default_value);
                effective_params.insert(declaration.name.clone(), value.clone());
            }
        }

        Some(WidgetOccupancy {
            widget_name: instance_name.to_string(),
            tab_id,
            active_publications: pubs,
            occupant_count,
            effective_params,
        })
    }

    /// Snapshot the registry (all definitions + instances + all active publishes).
    pub fn snapshot(&self) -> WidgetRegistrySnapshot {
        WidgetRegistrySnapshot {
            widget_types: self.definitions.values().cloned().collect(),
            widget_instances: self.instances.values().cloned().collect(),
            active_publishes: self
                .active_publishes
                .values()
                .flat_map(|v| v.iter().cloned())
                .collect(),
        }
    }
}

impl Default for WidgetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Snapshot of the widget registry (all types + instances + active publishes).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetRegistrySnapshot {
    pub widget_types: Vec<WidgetDefinition>,
    pub widget_instances: Vec<WidgetInstance>,
    pub active_publishes: Vec<WidgetPublishRecord>,
}

/// Deterministic snapshot of the widget registry for inclusion in SceneGraphSnapshot.
///
/// Uses BTreeMap/sorted Vec for deterministic iteration order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneGraphWidgetRegistry {
    /// Widget definitions sorted by id for deterministic serialization.
    pub widget_types: std::collections::BTreeMap<std::string::String, WidgetDefinition>,
    /// Widget instances sorted by instance_name for determinism.
    pub widget_instances: Vec<WidgetInstance>,
    /// Active publications sorted by instance_name then publisher_namespace for determinism.
    pub active_publications:
        std::collections::BTreeMap<std::string::String, Vec<WidgetPublishRecord>>,
}

// ─── Scene Snapshot ──────────────────────────────────────────────────────────

/// Deterministic snapshot of the zone registry for inclusion in SceneGraphSnapshot.
///
/// Uses BTreeMap/sorted Vec for deterministic iteration order.
/// MUST NOT include effective_geometry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneGraphZoneRegistry {
    /// Zone definitions sorted by zone name for deterministic serialization.
    pub zone_types: std::collections::BTreeMap<String, ZoneDefinition>,
    /// Zone instances sorted by zone_type_name then tab_id for determinism.
    pub zone_instances: Vec<ZoneInstance>,
    /// Active publications sorted by zone name then publisher_namespace for determinism.
    /// Includes zone publications but MUST NOT include effective_geometry.
    pub active_publications: std::collections::BTreeMap<String, Vec<ZonePublishRecord>>,
}

/// Full deterministic scene snapshot at a specific sequence number.
///
/// Snapshot behavior:
/// - Complete, deterministic serialization at a single point in time
/// - All maps use BTreeMap for deterministic iteration order
/// - BLAKE3 checksum over the canonical serialized content (excluding the
///   checksum field itself, see [`SceneGraphSnapshot::compute_checksum`])
///
/// # Determinism
/// Given identical scene state, two calls to [`SceneGraph::take_snapshot`](crate::graph::SceneGraph::take_snapshot)
/// at the same sequence number MUST produce byte-identical output.
///
/// # v1 Scope Constraints
/// - Resources are ephemeral: snapshot references ResourceIds but MUST NOT
///   embed blob data
/// - effective_geometry is NOT included
/// - Incremental diff is NOT available
///
/// # Reconnection
/// When an agent reconnects, the runtime MUST send a full SceneGraphSnapshot.
/// The agent discards prior state and resumes from `sequence`.
///
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneGraphSnapshot {
    /// Sequence number at the time this snapshot was taken.
    pub sequence: u64,

    /// UTC wall-clock at snapshot time, microseconds since Unix epoch.
    pub snapshot_wall_us: u64,

    /// Monotonic timestamp at snapshot time, microseconds since process start.
    pub snapshot_mono_us: u64,

    /// All tabs, ordered by display_order (BTreeMap keyed by display_order for
    /// stable iteration; value is the Tab with its SceneId).
    pub tabs: std::collections::BTreeMap<u32, Tab>,

    /// All tiles, keyed by SceneId (BTreeMap for deterministic iteration order).
    pub tiles: std::collections::BTreeMap<SceneId, Tile>,

    /// All nodes, keyed by SceneId (BTreeMap for deterministic iteration order).
    pub nodes: std::collections::BTreeMap<SceneId, Node>,

    /// First-class text-stream portal surface descriptors, keyed by host tile id
    /// (BTreeMap for deterministic iteration order).
    ///
    /// These are runtime overlay state (`RuntimeOverlayState::portal_surfaces`,
    /// `#[serde(skip)]`) rather than scene nodes, so they are otherwise invisible
    /// to the serialized graph. Including them here lets a reconnecting resident
    /// session recover its declared surfaces from the snapshot instead of
    /// re-declaring blindly.
    ///
    /// Visibility mirrors [`tiles`](Self::tiles): a surface is keyed by its host
    /// tile id, so a session filtering the snapshot to the tiles it owns keeps
    /// exactly the surfaces on those tiles and no others. A `PortalPart.node` that
    /// was nulled by `revalidate_portal_surface_part_nodes` after a transcript
    /// republish is serialized as `null` faithfully — the snapshot never fabricates
    /// a node reference.
    ///
    ///
    /// Serde: `default` on read (older snapshots that predate this field
    /// deserialize to an empty map) and `skip_serializing_if` empty on write, so
    /// an empty map is omitted from the canonical JSON. This keeps the checksum
    /// bytes byte-identical to a pre-field snapshot, so
    /// recomputing with [`Self::compute_checksum`] still matches the stored checksum for older
    /// surface-less snapshots instead of failing on a spurious `"portal_surfaces":{}`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub portal_surfaces: std::collections::BTreeMap<SceneId, PortalSurface>,

    /// Zone registry snapshot: types, instances, active publications.
    /// Does NOT include effective_geometry.
    pub zone_registry: SceneGraphZoneRegistry,

    /// Widget registry snapshot: types, instances, active publications.
    /// Populated from WidgetRegistry via deterministic BTreeMap ordering.
    pub widget_registry: SceneGraphWidgetRegistry,

    /// The currently active tab, or None if no tab is active.
    pub active_tab: Option<SceneId>,

    /// Display area used for tile bounds validation and viewport-relative placement.
    #[serde(default = "default_snapshot_display_area")]
    pub display_area: Rect,

    /// BLAKE3 checksum (32 bytes as hex) of the canonical serialized content.
    ///
    /// Computed over the JSON-serialized bytes of this struct with the
    /// `checksum` field set to the empty string. See [`SceneGraphSnapshot::compute_checksum`].
    pub checksum: String,
}

fn default_snapshot_display_area() -> Rect {
    Rect::new(0.0, 0.0, 1920.0, 1080.0)
}

impl SceneGraphSnapshot {
    /// Compute the BLAKE3 checksum of the canonical snapshot content.
    ///
    /// The checksum is computed over the JSON-serialized bytes of this snapshot
    /// with the `checksum` field set to the empty string `""`. This ensures the
    /// checksum is computed over the content, not over itself.
    ///
    /// The returned value is a 64-character lowercase hex string.
    ///
    /// # Protocol
    /// 1. Clone this snapshot with `checksum = String::new()`.
    /// 2. Serialize to compact JSON (no pretty-printing for byte stability).
    /// 3. Compute BLAKE3 hash of the UTF-8 bytes.
    /// 4. Encode as lowercase hex.
    pub fn compute_checksum(&self) -> String {
        // Build a version with empty checksum to hash
        let mut canonical = self.clone();
        canonical.checksum = String::new();
        let json = serde_json::to_string(&canonical)
            .expect("SceneGraphSnapshot serialization must not fail");
        let hash = blake3::hash(json.as_bytes());
        hash.to_hex().to_string()
    }

    /// Verify the embedded checksum matches the snapshot content.
    ///
    /// Returns `true` if the stored `checksum` matches the result of
    /// [`Self::compute_checksum`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn verify_checksum(&self) -> bool {
        let expected = self.compute_checksum();
        self.checksum == expected
    }

    /// Serialize this snapshot to compact JSON.
    ///
    /// Uses compact (non-pretty) JSON for byte stability. The same scene state
    /// will always produce the same bytes.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Deserialize a snapshot from JSON.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }
}

/// Runtime-owned zone registry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ZoneRegistry {
    /// Zone definitions keyed by zone name.
    pub zones: HashMap<String, ZoneDefinition>,
    /// Active publishes per zone name.
    /// For LatestWins/Replace: at most one entry per zone.
    /// For Stack: ordered oldest-first, bounded by max_depth.
    /// For MergeByKey: keyed by merge_key, bounded by max_keys.
    pub active_publishes: HashMap<String, Vec<ZonePublishRecord>>,
}

impl ZoneRegistry {
    pub const DOCK_PLACEMENT: &str = "dock";

    /// The built-in dock is placeable on a display without being a publishable zone.
    pub fn dock_aperture() -> GeometryPolicy {
        GeometryPolicy::Relative {
            x_pct: 0.05,
            y_pct: 0.12,
            width_pct: 0.35,
            height_pct: 0.73,
        }
    }

    pub fn new() -> Self {
        Self {
            zones: HashMap::new(),
            active_publishes: HashMap::new(),
        }
    }

    /// Create a registry pre-populated with the default v1 zones.
    ///
    /// V1 zone set:
    /// subtitle, notification-area, status-bar, pip, ambient-background, alert-banner.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();

        // 1. status-bar: a content-sized horizontal pill at bottom-right.
        // The compositor applies the token outer inset inside this maximum region.
        registry.register(ZoneDefinition {
            id: SceneId::new(),
            name: "status-bar".to_string(),
            description: "Status bar — compact horizontal key/value pill".to_string(),
            geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.0,
                y_pct: 0.0,
                width_pct: 1.0,
                height_pct: 1.0,
            },
            accepted_media_types: vec![ZoneMediaType::KeyValuePairs],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::MergeByKey { max_keys: 32 },
            max_publishers: 16,
            auto_clear_ms: None,
            ephemeral: false,
            layer_attachment: LayerAttachment::Chrome,
        });

        // 2. notification-area: top-right relative, Stack, Chrome layer.
        // Starts just below the main-status badge (production config: top-right
        // corner, badge bottom at ~4.7% of display height) so cards never sit
        // under it.
        registry.register(ZoneDefinition {
            id: SceneId::new(),
            name: "notification-area".to_string(),
            description: "Notification overlay area".to_string(),
            geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.75,
                y_pct: 0.055,
                width_pct: 0.24,
                height_pct: 0.30,
            },
            accepted_media_types: vec![ZoneMediaType::ShortTextWithIcon],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::Stack { max_depth: 5 },
            max_publishers: 16,
            auto_clear_ms: Some(8_000),
            ephemeral: false,
            layer_attachment: LayerAttachment::Chrome,
        });

        // 3. subtitle: edge-anchored bottom, LatestWins, Content layer
        registry.register(ZoneDefinition {
            id: SceneId::new(),
            name: "subtitle".to_string(),
            description: "Subtitle / caption overlay".to_string(),
            geometry_policy: GeometryPolicy::EdgeAnchored {
                edge: DisplayEdge::Bottom,
                height_pct: 0.10,
                width_pct: 0.80,
                // The config/runtime layer applies space.subtitle.bottom.
                margin_px: 0.0,
            },
            accepted_media_types: vec![ZoneMediaType::StreamText],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::LatestWins,
            max_publishers: 1,
            auto_clear_ms: None,
            ephemeral: false,
            layer_attachment: LayerAttachment::Content,
        });

        // 4. pip: picture-in-picture, Relative geometry, Replace, Content layer.
        // Right side, between the notification column and the status-bar card.
        registry.register(ZoneDefinition {
            id: SceneId::new(),
            name: "pip".to_string(),
            description: "Picture-in-picture overlay zone".to_string(),
            geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.75,
                y_pct: 0.40,
                width_pct: 0.22,
                height_pct: 0.26,
            },
            accepted_media_types: vec![
                ZoneMediaType::SolidColor,
                ZoneMediaType::StaticImage,
                ZoneMediaType::BlockCard,
            ],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::Replace,
            max_publishers: 1,
            auto_clear_ms: None,
            ephemeral: false,
            layer_attachment: LayerAttachment::Content,
        });

        // 5. ambient-background: full-screen, Replace, Background layer
        registry.register(ZoneDefinition {
            id: SceneId::new(),
            name: "ambient-background".to_string(),
            description: "Ambient background zone — full display, behind all content".to_string(),
            geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.0,
                y_pct: 0.0,
                width_pct: 1.0,
                height_pct: 1.0,
            },
            accepted_media_types: vec![ZoneMediaType::SolidColor, ZoneMediaType::StaticImage],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::Replace,
            max_publishers: 1,
            auto_clear_ms: None,
            ephemeral: false,
            layer_attachment: LayerAttachment::Background,
        });

        // 6. alert-banner: edge-anchored top, Stack-by-severity, Chrome layer.
        //
        // Styling (fill, text, type, padding, corners, inset) comes from the
        // alert banner design-token roles (`color.alert.*`, `type.alert.*`,
        // `space.alert.*`,...) through the config policy builder and the
        // compositor; the zone default carries none.
        //
        // Chrome-layer positioning: renders above all agent content, full
        // display width. height_pct is the nominal geometry for edge anchoring
        // and debug tints; the runtime sizes the stack to its banners (zero
        // height, no pixels, when none are active).
        //
        // Multiple banners stack vertically ordered by severity (critical at
        // top), newer above older within the same severity.
        registry.register(ZoneDefinition {
            id: SceneId::new(),
            name: "alert-banner".to_string(),
            description: "Alert banner — top edge, severity-stacked multi-occupant, chrome layer"
                .to_string(),
            geometry_policy: GeometryPolicy::EdgeAnchored {
                edge: DisplayEdge::Top,
                // Nominal 6% of display height; the stack sizes itself to its banners.
                height_pct: 0.06,
                width_pct: 1.0,
                margin_px: 0.0,
            },
            accepted_media_types: vec![ZoneMediaType::ShortTextWithIcon, ZoneMediaType::StreamText],
            rendering_policy: RenderingPolicy::default(),
            contention_policy: ContentionPolicy::Stack { max_depth: 8 },
            // max_publishers is enforced per publisher_namespace (one active banner
            // per agent).  max_depth=8 allows up to 8 simultaneous banners from
            // 8 different agents; keeping max_publishers=1 ensures no single agent
            // can flood the stack.
            max_publishers: 1,
            auto_clear_ms: Some(10_000),
            ephemeral: false,
            layer_attachment: LayerAttachment::Chrome,
        });

        registry
    }

    /// Register a zone definition. Overwrites any existing definition with the same name.
    pub fn register(&mut self, zone: ZoneDefinition) {
        self.zones.insert(zone.name.clone(), zone);
    }

    /// Remove a zone definition by name. Returns the removed definition if present.
    pub fn unregister(&mut self, name: &str) -> Option<ZoneDefinition> {
        self.active_publishes.remove(name);
        self.zones.remove(name)
    }

    /// Look up a zone by name.
    pub fn get_by_name(&self, name: &str) -> Option<&ZoneDefinition> {
        self.zones.get(name)
    }

    /// Query zones that accept a given media type.
    #[cfg(any(test, feature = "test-support"))]
    pub fn zones_accepting(&self, media_type: ZoneMediaType) -> Vec<&ZoneDefinition> {
        self.zones
            .values()
            .filter(|z| z.accepted_media_types.contains(&media_type))
            .collect()
    }

    /// Return all zone definitions.
    #[cfg(any(test, feature = "test-support"))]
    pub fn all_zones(&self) -> Vec<&ZoneDefinition> {
        self.zones.values().collect()
    }

    /// Get the current active publish(es) for a zone.
    pub fn active_for_zone(&self, zone_name: &str) -> &[ZonePublishRecord] {
        self.active_publishes
            .get(zone_name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Query occupancy for a zone instance (resolved state after contention policy).
    ///
    /// In v1, active publishes are global (not tab-scoped); `tab_id` is echoed
    /// through to the returned `ZoneOccupancy` but is NOT used as a filter.
    /// Tab-scoped zone instances are not supported; `effective_geometry`
    /// is also not exposed.
    ///
    /// Returns `None` if the zone is not found.
    #[cfg(any(test, feature = "test-support"))]
    pub fn get_occupancy(&self, zone_name: &str, tab_id: SceneId) -> Option<ZoneOccupancy> {
        let _zone = self.zones.get(zone_name)?;
        let pubs = self
            .active_publishes
            .get(zone_name)
            .map(|records| {
                records
                    .iter()
                    .cloned()
                    .map(|mut record| {
                        record.resident_raster = None;
                        record
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let occupant_count = pubs.len() as u32;
        Some(ZoneOccupancy {
            zone_name: zone_name.to_string(),
            tab_id,
            active_publications: pubs,
            occupant_count,
        })
    }

    /// Snapshot the registry (all definitions + all active publishes).
    pub fn snapshot(&self) -> ZoneRegistrySnapshot {
        ZoneRegistrySnapshot {
            zones: self.zones.values().cloned().collect(),
            active_publishes: self
                .active_publishes
                .values()
                .flat_map(|v| v.iter().cloned())
                .map(|mut record| {
                    record.resident_raster = None;
                    record
                })
                .collect(),
        }
    }
}

impl Default for ZoneRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_action_is_the_first_that_is_not_destructive() {
        let action = |destructive: bool| NotificationAction {
            label: "x".into(),
            callback_id: Some("x".into()),
            role: destructive.then_some(ActionRole::Destructive),
            ..Default::default()
        };
        let card = |roles: &[bool]| NotificationPayload {
            text: "t".into(),
            actions: roles.iter().map(|d| action(*d)).collect(),
            ..Default::default()
        };
        assert_eq!(card(&[false, false]).primary_action(), Some(0));
        assert_eq!(card(&[true, false]).primary_action(), Some(1));
        assert_eq!(card(&[true, true]).primary_action(), None);
        assert_eq!(card(&[]).primary_action(), None);
        // A role on a link is refused; a role-less action serializes as before.
        let link = NotificationAction {
            label: "Docs".into(),
            url: Some("https://example.com/".into()),
            role: Some(ActionRole::Destructive),
            ..Default::default()
        };
        assert_eq!(link.validate(), Err(ACTION_ROLE_HINT.into()));
        assert_eq!(
            serde_json::to_string(&action(false)).unwrap(),
            r#"{"label":"x","callback_id":"x"}"#
        );
        assert_eq!(
            serde_json::to_string(&action(true)).unwrap(),
            r#"{"label":"x","callback_id":"x","role":"destructive"}"#
        );
    }
    use std::mem::size_of;

    // ── Portal surface structural validation ──────────────────────────

    fn portal_part(kind: PortalPartKind) -> PortalPart {
        PortalPart {
            kind,
            bounds: Rect::new(0.0, 0.0, 10.0, 10.0),
            node: None,
        }
    }

    #[test]
    fn portal_surface_validate_accepts_all_eight_parts() {
        let surface = PortalSurface {
            parts: PortalPartKind::ALL
                .iter()
                .copied()
                .map(portal_part)
                .collect(),
            ..Default::default()
        };
        assert_eq!(surface.parts.len(), PORTAL_MAX_PARTS);
        assert!(surface.validate_structure().is_ok());
    }

    #[test]
    fn portal_surface_validate_rejects_duplicate_kind() {
        let surface = PortalSurface {
            parts: vec![
                portal_part(PortalPartKind::Transcript),
                portal_part(PortalPartKind::Transcript),
            ],
            ..Default::default()
        };
        assert!(
            surface
                .validate_structure()
                .unwrap_err()
                .contains("duplicate")
        );
    }

    #[test]
    fn portal_surface_validate_rejects_oversized_identity() {
        let surface = PortalSurface {
            identity: PortalIdentity {
                session_id: "x".repeat(PORTAL_SESSION_ID_MAX_BYTES + 1),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            surface
                .validate_structure()
                .unwrap_err()
                .contains("session_id")
        );

        let surface = PortalSurface {
            identity: PortalIdentity {
                display_name: "y".repeat(PORTAL_DISPLAY_NAME_MAX_BYTES + 1),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            surface
                .validate_structure()
                .unwrap_err()
                .contains("display_name")
        );
    }

    #[test]
    fn portal_surface_validate_rejects_non_finite_bounds() {
        let surface = PortalSurface {
            parts: vec![PortalPart {
                kind: PortalPartKind::Frame,
                bounds: Rect::new(f32::NAN, 0.0, 10.0, 10.0),
                node: None,
            }],
            ..Default::default()
        };
        assert!(
            surface
                .validate_structure()
                .unwrap_err()
                .contains("non-finite")
        );
    }

    #[test]
    fn portal_surface_validate_rejects_negative_extent_bounds() {
        for bounds in [
            Rect::new(0.0, 0.0, -10.0, 10.0),
            Rect::new(0.0, 0.0, 10.0, -10.0),
        ] {
            let surface = PortalSurface {
                parts: vec![PortalPart {
                    kind: PortalPartKind::Frame,
                    bounds,
                    node: None,
                }],
                ..Default::default()
            };
            assert!(
                surface
                    .validate_structure()
                    .unwrap_err()
                    .contains("negative bounds extent"),
                "negative-extent bounds {bounds:?} must be rejected"
            );
        }
    }

    #[test]
    fn portal_part_kind_text_bearing_classification() {
        // Geometry-only parts are NOT text-bearing (readability technique None).
        for k in [
            PortalPartKind::Divider,
            PortalPartKind::CaptureBackstop,
            PortalPartKind::GestureShield,
        ] {
            assert!(!k.is_text_bearing(), "{k:?} must be geometry-only");
        }
        for k in [
            PortalPartKind::Frame,
            PortalPartKind::Header,
            PortalPartKind::Composer,
            PortalPartKind::Transcript,
            PortalPartKind::CollapsedCard,
        ] {
            assert!(k.is_text_bearing(), "{k:?} must be text-bearing");
        }
    }

    // ── SceneId size invariant ────────────────────────────────────────────────

    #[test]
    fn scene_id_size_is_16_bytes() {
        assert_eq!(size_of::<SceneId>(), 16, "SceneId must be exactly 16 bytes");
    }

    // ── SceneId null sentinel ─────────────────────────────────────────────────

    #[test]
    fn scene_id_null_is_all_zeros() {
        let null = SceneId::null();
        assert!(
            null.is_null(),
            "SceneId::null() must report is_null() == true"
        );
        assert_eq!(
            null.to_bytes_le(),
            [0u8; 16],
            "null SceneId must serialize to 16 zero bytes"
        );
    }

    #[test]
    fn scene_id_new_is_never_null() {
        let id = SceneId::new();
        assert!(!id.is_null(), "freshly-generated SceneId must not be null");
    }

    #[test]
    fn scene_id_nil_aliases_null() {
        assert_eq!(SceneId::nil(), SceneId::null());
        assert!(SceneId::nil().is_nil());
    }

    // ── SceneId byte round-trip ───────────────────────────────────────────────

    #[test]
    fn scene_id_bytes_le_round_trip() {
        let id = SceneId::new();
        let bytes = id.to_bytes_le();
        let restored = SceneId::from_bytes_le(&bytes).expect("must decode 16 bytes");
        assert_eq!(id, restored, "SceneId bytes LE round-trip must be lossless");
    }

    #[test]
    fn scene_id_from_bytes_le_rejects_wrong_length() {
        assert!(SceneId::from_bytes_le(&[0u8; 15]).is_none());
        assert!(SceneId::from_bytes_le(&[0u8; 17]).is_none());
        assert!(SceneId::from_bytes_le(&[]).is_none());
    }

    #[test]
    fn scene_id_null_round_trips_via_bytes() {
        let null = SceneId::null();
        let bytes = null.to_bytes_le();
        let restored = SceneId::from_bytes_le(&bytes).unwrap();
        assert!(restored.is_null());
    }

    // ── SceneId lexicographic / monotonicity ─────────────────────────────────

    #[test]
    fn scene_id_monotonic_small_batch() {
        // Generate a small batch synchronously and verify they're non-decreasing.
        // (A full 10,000-ID property test is in the proptest suite below.)
        let ids: Vec<SceneId> = (0..64).map(|_| SceneId::new()).collect();
        for w in ids.windows(2) {
            assert!(
                w[0] <= w[1],
                "SceneId sequence must be non-decreasing: {:?} > {:?}",
                w[0],
                w[1]
            );
        }
    }

    // ── ResourceId size invariant ─────────────────────────────────────────────

    #[test]
    fn resource_id_size_is_32_bytes() {
        assert_eq!(
            size_of::<ResourceId>(),
            32,
            "ResourceId must be exactly 32 bytes"
        );
    }

    // ── ResourceId content deduplication ─────────────────────────────────────

    #[test]
    fn resource_id_same_content_same_id() {
        let data = b"hello world";
        let id1 = ResourceId::of(data);
        let id2 = ResourceId::of(data);
        assert_eq!(
            id1, id2,
            "identical content must produce the same ResourceId"
        );
    }

    #[test]
    fn resource_id_different_content_different_id() {
        let id1 = ResourceId::of(b"foo");
        let id2 = ResourceId::of(b"bar");
        assert_ne!(
            id1, id2,
            "different content must produce different ResourceIds"
        );
    }

    #[test]
    fn resource_id_empty_content() {
        let id = ResourceId::of(b"");
        assert_eq!(id.as_bytes().len(), 32);
    }

    // ── ResourceId byte round-trip ────────────────────────────────────────────

    #[test]
    fn resource_id_from_bytes_round_trip() {
        let id = ResourceId::of(b"round-trip test payload");
        let bytes = *id.as_bytes();
        let restored = ResourceId::from_bytes(bytes);
        assert_eq!(id, restored);
    }

    #[test]
    fn resource_id_from_slice_round_trip() {
        let id = ResourceId::of(b"slice round-trip");
        let restored = ResourceId::from_slice(id.as_bytes()).expect("must accept 32-byte slice");
        assert_eq!(id, restored);
    }

    #[test]
    fn resource_id_from_slice_rejects_wrong_length() {
        assert!(ResourceId::from_slice(&[0u8; 31]).is_none());
        assert!(ResourceId::from_slice(&[0u8; 33]).is_none());
        assert!(ResourceId::from_slice(&[]).is_none());
    }

    // ── ResourceId display / hex is debug-only ────────────────────────────────

    #[test]
    fn resource_id_to_hex_is_64_chars() {
        let id = ResourceId::of(b"hex display test");
        let hex = id.to_hex();
        assert_eq!(hex.len(), 64, "hex of 32-byte hash must be 64 chars");
        assert!(
            hex.chars().all(|c| c.is_ascii_hexdigit()),
            "must be valid hex"
        );
    }

    // ── ResourceId::from_hex round-trip ──────────────────────────────────────

    /// `from_hex(to_hex(id)) == id` for any ResourceId.
    #[test]
    fn resource_id_from_hex_round_trip() {
        let id = ResourceId::of(b"from_hex round-trip test");
        let hex = id.to_hex();
        let restored = ResourceId::from_hex(&hex).expect("from_hex must succeed on valid hex");
        assert_eq!(id, restored, "from_hex(to_hex(id)) must equal id");
    }

    /// `from_hex` rejects a non-64-character string.
    #[test]
    fn resource_id_from_hex_rejects_short_string() {
        assert!(ResourceId::from_hex("abc").is_none());
        assert!(ResourceId::from_hex("").is_none());
    }

    /// `from_hex` rejects a 64-character string with non-hex characters
    /// (e.g. a human-readable name like `"shield"`).
    #[test]
    fn resource_id_from_hex_rejects_non_hex_string() {
        // 64 chars but not valid hex (contains 'g' and 'z').
        let bad = "gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg";
        assert_eq!(bad.len(), 64);
        assert!(ResourceId::from_hex(bad).is_none());
    }

    /// `from_hex` rejects a human-readable icon name like `"shield"`.
    #[test]
    fn resource_id_from_hex_rejects_human_readable_name() {
        assert!(ResourceId::from_hex("shield").is_none());
        assert!(ResourceId::from_hex("update").is_none());
        assert!(ResourceId::from_hex("").is_none());
    }

    // ── Layer 0 identity invariant check helper ───────────────────────────────

    /// Validates the core Layer 0 identity invariants for `SceneId` and `ResourceId`.
    /// This function mirrors what `assert_layer0_invariants` checks at the graph level
    /// but focuses on the type-level contracts.
    pub(super) fn assert_identity_invariants() -> Vec<String> {
        let mut violations = Vec::new();

        if size_of::<SceneId>() != 16 {
            violations.push(format!("SceneId size {} != 16", size_of::<SceneId>()));
        }
        if size_of::<ResourceId>() != 32 {
            violations.push(format!("ResourceId size {} != 32", size_of::<ResourceId>()));
        }
        if !SceneId::null().is_null() {
            violations.push("SceneId::null() does not report is_null()".into());
        }
        if SceneId::new().is_null() {
            violations.push("freshly-generated SceneId reports is_null()".into());
        }
        let id = ResourceId::of(b"test");
        if ResourceId::of(b"test") != id {
            violations.push("ResourceId deduplication failed".into());
        }

        violations
    }

    #[test]
    fn layer0_identity_invariants_pass() {
        let violations = assert_identity_invariants();
        assert!(
            violations.is_empty(),
            "Layer 0 identity violations: {violations:?}"
        );
    }

    #[test]
    fn widget_instance_missing_id_defaults_to_null() {
        let tab_id = SceneId::new();
        let mut value = serde_json::to_value(WidgetInstance {
            id: SceneId::new(),
            widget_type_name: "gauge".to_string(),
            tab_id,
            geometry_override: None,
            contention_override: None,
            instance_name: "main".to_string(),
            current_params: HashMap::new(),
            auto_clear_ms: None,
        })
        .expect("serialize widget instance");
        value
            .as_object_mut()
            .expect("widget instance encodes as object")
            .remove("id");

        let restored: WidgetInstance =
            serde_json::from_value(value).expect("deserialize widget instance without id");
        assert!(
            restored.id.is_null(),
            "missing id must default to SceneId::null()"
        );
    }

    #[test]
    fn geometry_override_resolution_order_is_user_then_agent_then_config_then_default() {
        let user = GeometryPolicy::Relative {
            x_pct: 0.10,
            y_pct: 0.10,
            width_pct: 0.20,
            height_pct: 0.20,
        };
        let agent = GeometryPolicy::Relative {
            x_pct: 0.30,
            y_pct: 0.30,
            width_pct: 0.20,
            height_pct: 0.20,
        };
        let config = GeometryPolicy::Relative {
            x_pct: 0.50,
            y_pct: 0.50,
            width_pct: 0.20,
            height_pct: 0.20,
        };
        let default = GeometryPolicy::Relative {
            x_pct: 0.70,
            y_pct: 0.70,
            width_pct: 0.20,
            height_pct: 0.20,
        };

        assert_eq!(
            resolve_geometry_override_chain(Some(user), Some(agent), Some(config), Some(default)),
            Some(user)
        );
        assert_eq!(
            resolve_geometry_override_chain(None, Some(agent), Some(config), Some(default)),
            Some(agent)
        );
        assert_eq!(
            resolve_geometry_override_chain(None, None, Some(config), Some(default)),
            Some(config)
        );
        assert_eq!(
            resolve_geometry_override_chain(None, None, None, Some(default)),
            Some(default)
        );
        assert_eq!(
            resolve_geometry_override_chain(None, None, None, None),
            None
        );
    }

    #[test]
    fn rect_to_relative_geometry_policy_converts_expected_percentages() {
        let rect = Rect::new(192.0, 108.0, 960.0, 540.0);
        let policy = rect_to_relative_geometry_policy(rect, 1920.0, 1080.0);
        assert_eq!(
            policy,
            GeometryPolicy::Relative {
                x_pct: 0.10,
                y_pct: 0.10,
                width_pct: 0.50,
                height_pct: 0.50,
            }
        );
    }

    /// Zoom draws a widget box bigger about its centre, kept on the display,
    /// while the stored layout stays at 100%.
    #[test]
    fn widget_boxes_are_drawn_at_the_owners_zoom() {
        let rel = |x_pct, y_pct, width_pct, height_pct| GeometryPolicy::Relative {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        };
        let close = |a: GeometryPolicy, b: GeometryPolicy| {
            let (
                GeometryPolicy::Relative {
                    x_pct,
                    y_pct,
                    width_pct,
                    height_pct,
                },
                GeometryPolicy::Relative {
                    x_pct: x2,
                    y_pct: y2,
                    width_pct: w2,
                    height_pct: h2,
                },
            ) = (a, b)
            else {
                panic!("{a:?} vs {b:?}");
            };
            for (u, v) in [(x_pct, x2), (y_pct, y2), (width_pct, w2), (height_pct, h2)] {
                assert!((u - v).abs() < 1e-6, "{a:?} vs {b:?}");
            }
        };
        // Grows about its centre.
        close(
            rel(0.4, 0.4, 0.2, 0.1).zoomed(1.5),
            rel(0.35, 0.375, 0.3, 0.15),
        );
        // A box at the right edge stays on screen.
        close(
            rel(0.8, 0.0, 0.2, 0.1).zoomed(1.5),
            rel(0.7, 0.0, 0.3, 0.15),
        );
        // Never more than the display.
        close(rel(0.1, 0.1, 0.8, 0.8).zoomed(3.0), rel(0.0, 0.0, 1.0, 1.0));
        // Smaller zooms shrink about the centre.
        close(
            rel(0.4, 0.4, 0.2, 0.2).zoomed(0.5),
            rel(0.45, 0.45, 0.1, 0.1),
        );
        //...but a box in a corner stays in it.
        close(
            rel(0.8, 0.0, 0.2, 0.1).zoomed(0.5),
            rel(0.9, 0.0, 0.1, 0.05),
        );
        close(
            rel(0.0, 0.9, 0.2, 0.1).zoomed(0.5),
            rel(0.0, 0.95, 0.1, 0.05),
        );
        // 1x and nonsense change nothing.
        let same = rel(0.3, 0.2, 0.1, 0.1);
        for factor in [1.0, 0.0, -2.0, f32::NAN] {
            assert_eq!(same.zoomed(factor), same);
        }
        assert_eq!(
            GeometryPolicy::EdgeAnchored {
                edge: DisplayEdge::Bottom,
                height_pct: 0.1,
                width_pct: 0.5,
                margin_px: 8.0,
            }
            .zoomed(2.0),
            GeometryPolicy::EdgeAnchored {
                edge: DisplayEdge::Bottom,
                height_pct: 0.2,
                width_pct: 1.0,
                margin_px: 16.0,
            }
        );

        // Filling the display leaves no room for the margin.
        assert_eq!(
            GeometryPolicy::EdgeAnchored {
                edge: DisplayEdge::Bottom,
                height_pct: 0.4,
                width_pct: 0.5,
                margin_px: 8.0,
            }
            .zoomed(3.0),
            GeometryPolicy::EdgeAnchored {
                edge: DisplayEdge::Bottom,
                height_pct: 1.0,
                width_pct: 1.0,
                margin_px: 0.0,
            }
        );

        let mut registry = WidgetRegistry::new();
        registry.register_definition(WidgetDefinition {
            id: "gauge".to_string(),
            name: "Gauge".to_string(),
            description: "test".to_string(),
            parameter_schema: vec![],
            layers: vec![],
            gpu_layers: vec![],
            view_box: None,
            default_geometry_policy: rel(0.4, 0.4, 0.2, 0.1),
            default_rendering_policy: RenderingPolicy::default(),
            default_contention_policy: ContentionPolicy::LatestWins,
            max_publishers: WidgetDefinition::default_max_publishers(),
            ephemeral: false,
            hover_behavior: None,
        });
        let instance = WidgetInstance {
            id: SceneId::new(),
            widget_type_name: "gauge".to_string(),
            tab_id: SceneId::new(),
            geometry_override: None,
            contention_override: None,
            instance_name: "g".to_string(),
            current_params: HashMap::new(),
            auto_clear_ms: None,
        };
        assert_eq!(registry.zoom, 1.0, "unzoomed by default");
        assert_eq!(
            registry.drawn_geometry(&instance),
            Some(rel(0.4, 0.4, 0.2, 0.1))
        );
        registry.zoom = 1.5;
        close(
            registry.drawn_geometry(&instance).unwrap(),
            rel(0.35, 0.375, 0.3, 0.15),
        );
        let placed = WidgetInstance {
            geometry_override: Some(rel(0.0, 0.0, 0.1, 0.1)),
            ..instance
        };
        close(
            registry.drawn_geometry(&placed).unwrap(),
            rel(0.0, 0.0, 0.15, 0.15),
        );
        assert_eq!(
            placed.geometry_override,
            Some(rel(0.0, 0.0, 0.1, 0.1)),
            "layout unchanged"
        );
    }
}

// ─── Property tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    /// Generates 10,000 SceneIds and asserts they are monotonically non-decreasing.
    ///
    /// UUIDv7 guarantees creation-time ordering via a monotonic counter within the
    /// same millisecond, so lexicographic sort == chronological sort.
    #[test]
    fn scene_id_monotonic_10k() {
        let ids: Vec<SceneId> = (0..10_000).map(|_| SceneId::new()).collect();
        for w in ids.windows(2) {
            assert!(
                w[0] <= w[1],
                "SceneId not monotonically non-decreasing: {:?} > {:?}",
                w[0],
                w[1]
            );
        }
    }

    proptest! {
        /// Verifies that any 16-byte input round-trips through SceneId bytes LE encoding.
        #[test]
        fn scene_id_bytes_le_roundtrip_arb(raw in proptest::array::uniform16(0u8..)) {
            // from_bytes_le -> to_bytes_le must be identity
            let id = SceneId::from_bytes_le(&raw).expect("uniform16 is always 16 bytes");
            prop_assert_eq!(id.to_bytes_le(), raw);
        }

        /// Verifies that any 32-byte slice round-trips through ResourceId.
        #[test]
        fn resource_id_bytes_roundtrip_arb(raw in proptest::array::uniform32(0u8..)) {
            let id = ResourceId::from_bytes(raw);
            prop_assert_eq!(*id.as_bytes(), raw);
        }

        /// Verifies BLAKE3 determinism: same input always produces the same ResourceId.
        #[test]
        fn resource_id_deterministic(data in proptest::collection::vec(0u8.., 0..1024)) {
            let id1 = ResourceId::of(&data);
            let id2 = ResourceId::of(&data);
            prop_assert_eq!(id1, id2);
        }

        /// Verifies that distinct inputs produce distinct ResourceIds (collision resistance).
        #[test]
        fn resource_id_distinct_inputs_distinct_ids(
            a in proptest::collection::vec(0u8.., 1..512),
            b in proptest::collection::vec(0u8.., 1..512),
        ) {
            // Only assert when inputs differ
            if a != b {
                let id_a = ResourceId::of(&a);
                let id_b = ResourceId::of(&b);
                prop_assert_ne!(id_a, id_b, "distinct content must yield distinct ResourceIds");
            }
        }
    }
}
