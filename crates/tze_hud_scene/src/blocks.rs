//! Constrained declarative block cards and image-local vector annotations.
//!
//! Block cards let agents publish structured semantic blocks (`text`, `kv`,
//! `sparkline`, `bar`, `image`) onto `zone:notification-area` and `zone:pip`
//! while the runtime owns layout, token-only styling, and hard caps.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::agents::PairingAuthorization;
use crate::types::{ResidentRasterSource, ResourceId};

/// Maximum number of blocks permitted in one card.
pub const MAX_CARD_BLOCKS: usize = 8;

/// Maximum deterministic `measured_bytes()` permitted for one card's blocks.
pub const MAX_BLOCK_CARD_BYTES: usize = 4096;

/// Maximum number of `image` blocks permitted in one card.
pub const MAX_IMAGE_BLOCKS_PER_CARD: usize = 1;

/// Maximum number of vector annotations on a single `image` block.
pub const MAX_IMAGE_ANNOTATIONS: usize = 16;

/// Maximum UTF-8 byte length of `BlockCardPayload.title`.
pub const MAX_BLOCK_TITLE_BYTES: usize = 96;

/// Maximum UTF-8 byte length of a `text` block body.
pub const MAX_BLOCK_TEXT_BYTES: usize = 512;

/// Default maximum rendered lines for a `text` block.
pub const DEFAULT_BLOCK_TEXT_LINES: u8 = 3;

/// Maximum rendered lines for a `text` block.
pub const MAX_BLOCK_TEXT_LINES: u8 = 6;

/// Maximum rows in a `kv` block.
pub const MAX_KV_ROWS: usize = 6;

/// Maximum UTF-8 byte length of a `kv` key.
pub const MAX_KV_KEY_BYTES: usize = 32;

/// Maximum UTF-8 byte length of a `kv` value.
pub const MAX_KV_VALUE_BYTES: usize = 96;

/// Maximum sample points in a `sparkline` block.
pub const MAX_SPARKLINE_VALUES: usize = 64;

/// Maximum UTF-8 byte length of a block or annotation label.
pub const MAX_BLOCK_LABEL_BYTES: usize = 32;

/// Maximum UTF-8 byte length of a `sparkline` unit suffix.
pub const MAX_SPARKLINE_UNIT_BYTES: usize = 8;

/// Maximum segments in a `bar` block.
pub const MAX_BAR_SEGMENTS: usize = 8;

/// Maximum UTF-8 byte length of a `bar` segment label.
pub const MAX_BAR_SEGMENT_LABEL_BYTES: usize = 24;

/// Minimum allowed explicit image aspect ratio (width / height).
pub const MIN_IMAGE_ASPECT_RATIO: f32 = 0.25;

/// Maximum allowed explicit image aspect ratio (width / height).
pub const MAX_IMAGE_ASPECT_RATIO: f32 = 4.0;

/// Minimum allowed explicit image `max_height_dp`.
pub const MIN_IMAGE_MAX_HEIGHT_DP: f32 = 48.0;

/// Maximum allowed explicit image `max_height_dp`.
pub const MAX_IMAGE_MAX_HEIGHT_DP: f32 = 320.0;

/// Default `max_height_dp` for an `image` block on `zone:notification-area`.
pub const DEFAULT_NOTIFICATION_IMAGE_MAX_HEIGHT_DP: f32 = 160.0;

/// Maximum UTF-8 byte length of an `image` block caption.
pub const MAX_IMAGE_CAPTION_BYTES: usize = 96;

/// Minimum normalized radius for a `ring` annotation.
pub const MIN_ANNOTATION_RING_R: f32 = 0.005;

/// Maximum normalized radius for a `ring` annotation.
pub const MAX_ANNOTATION_RING_R: f32 = 0.5;

/// Minimum normalized Euclidean distance for an `arrow` annotation.
pub const MIN_ANNOTATION_ARROW_DIST: f64 = 1e-3;

/// Floating-point slack for `x + w <= 1.0` and `y + h <= 1.0` bounds checks.
pub const ANNOTATION_BOUND_EPS: f64 = 1e-5;

/// Closed semantic tone vocabulary for block cards (token-only, no raw hex).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockTone {
    #[default]
    Neutral,
    Muted,
    Primary,
    Ok,
    Warn,
    Error,
}

impl BlockTone {
    /// Design token color key resolved for this semantic tone.
    pub const fn token_key(self) -> &'static str {
        match self {
            Self::Neutral => "color.on_surface",
            Self::Muted => "color.on_surface.variant",
            Self::Primary => "color.primary",
            Self::Ok => "color.success",
            Self::Warn => "color.caution",
            Self::Error => "color.error",
        }
    }
}

/// Image-local normalized `0..1` vector annotation (unified with `callout:overlay`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImageAnnotation {
    Box {
        rect: [f32; 4],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default)]
        tone: BlockTone,
    },
    Ring {
        point: [f32; 2],
        r: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default)]
        tone: BlockTone,
    },
    Spot {
        point: [f32; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default)]
        tone: BlockTone,
    },
    Arrow {
        from: [f32; 2],
        to: [f32; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default)]
        tone: BlockTone,
    },
}

impl ImageAnnotation {
    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Box { label, .. }
            | Self::Ring { label, .. }
            | Self::Spot { label, .. }
            | Self::Arrow { label, .. } => label.as_deref(),
        }
    }

    pub fn tone(&self) -> BlockTone {
        match self {
            Self::Box { tone, .. }
            | Self::Ring { tone, .. }
            | Self::Spot { tone, .. }
            | Self::Arrow { tone, .. } => *tone,
        }
    }

    /// Deterministic byte weight for card budget enforcement.
    pub fn measured_bytes(&self) -> usize {
        let base_and_scalars = match self {
            Self::Box { .. } | Self::Arrow { .. } => 8usize + 16,
            Self::Ring { .. } => 8usize + 12,
            Self::Spot { .. } => 8usize + 8,
        };
        base_and_scalars.saturating_add(self.label().map_or(0, str::len))
    }

    pub fn validate(&self, index: usize) -> Result<(), BlockValidationError> {
        if let Some(label) = self.label() {
            validate_single_line(
                label,
                MAX_BLOCK_LABEL_BYTES,
                false,
                &format!("annotations[{index}].label"),
            )?;
        }
        match self {
            Self::Box {
                rect: [x, y, w, h], ..
            } => {
                if !in_unit_range(*x)
                    || !in_unit_range(*y)
                    || !w.is_finite()
                    || !h.is_finite()
                    || *w <= 0.0
                    || *h <= 0.0
                    || f64::from(*x) + f64::from(*w) > 1.0 + ANNOTATION_BOUND_EPS
                    || f64::from(*y) + f64::from(*h) > 1.0 + ANNOTATION_BOUND_EPS
                {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "annotations[{index}].rect must fit within 0..=1 with positive width and height"
                    )));
                }
            }
            Self::Ring {
                point: [x, y], r, ..
            } => {
                if !in_unit_range(*x) || !in_unit_range(*y) {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "annotations[{index}].point must be finite in 0..=1"
                    )));
                }
                if !r.is_finite() || !(MIN_ANNOTATION_RING_R..=MAX_ANNOTATION_RING_R).contains(r) {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "annotations[{index}].r must be finite in {MIN_ANNOTATION_RING_R}..={MAX_ANNOTATION_RING_R}"
                    )));
                }
            }
            Self::Spot { point: [x, y], .. } => {
                if !in_unit_range(*x) || !in_unit_range(*y) {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "annotations[{index}].point must be finite in 0..=1"
                    )));
                }
            }
            Self::Arrow {
                from: [x1, y1],
                to: [x2, y2],
                ..
            } => {
                if !in_unit_range(*x1)
                    || !in_unit_range(*y1)
                    || !in_unit_range(*x2)
                    || !in_unit_range(*y2)
                {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "annotations[{index}] arrow endpoints must be finite in 0..=1"
                    )));
                }
                let dist = (f64::from(*x2) - f64::from(*x1)).hypot(f64::from(*y2) - f64::from(*y1));
                if !dist.is_finite() || dist < MIN_ANNOTATION_ARROW_DIST {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "annotations[{index}] arrow length must be at least {MIN_ANNOTATION_ARROW_DIST}"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// One key-value row in a `kv` block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KvRow {
    pub k: String,
    pub v: String,
    #[serde(default)]
    pub tone: BlockTone,
}

/// One proportional segment in a `bar` block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarSegment {
    pub value: f32,
    #[serde(default)]
    pub tone: BlockTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Resident image block with optional normalized `0..1` vector annotations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageBlock {
    #[serde(with = "resource_id_hex")]
    pub resource_id: ResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height_dp: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<ImageAnnotation>,
}

/// One constrained semantic block inside a card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum CardBlock {
    Text {
        text: String,
        #[serde(default)]
        tone: BlockTone,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_lines: Option<u8>,
    },
    Kv {
        rows: Vec<KvRow>,
    },
    Sparkline {
        values: Vec<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
        #[serde(default)]
        tone: BlockTone,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y_min: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y_max: Option<f32>,
    },
    Bar {
        segments: Vec<BarSegment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Image(ImageBlock),
}

impl CardBlock {
    /// Deterministic byte weight for card budget enforcement, identical across
    /// MCP JSON and gRPC protobuf representations.
    pub fn measured_bytes(&self) -> usize {
        let base = 16usize;
        match self {
            Self::Text { text, .. } => base.saturating_add(text.len()),
            Self::Kv { rows } => rows.iter().fold(base, |acc, r| {
                acc.saturating_add(8)
                    .saturating_add(r.k.len())
                    .saturating_add(r.v.len())
            }),
            Self::Sparkline {
                values,
                label,
                unit,
                y_min,
                y_max,
                ..
            } => base
                .saturating_add(values.len().saturating_mul(4))
                .saturating_add(label.as_deref().map_or(0, str::len))
                .saturating_add(unit.as_deref().map_or(0, str::len))
                .saturating_add(usize::from(y_min.is_some()) * 4)
                .saturating_add(usize::from(y_max.is_some()) * 4),
            Self::Bar { segments, label } => segments.iter().fold(
                base.saturating_add(label.as_deref().map_or(0, str::len)),
                |acc, s| {
                    acc.saturating_add(8)
                        .saturating_add(4)
                        .saturating_add(s.label.as_deref().map_or(0, str::len))
                },
            ),
            Self::Image(img) => {
                let head = base
                    .saturating_add(32)
                    .saturating_add(usize::from(img.aspect_ratio.is_some()) * 4)
                    .saturating_add(usize::from(img.max_height_dp.is_some()) * 4)
                    .saturating_add(img.caption.as_deref().map_or(0, str::len));
                img.annotations
                    .iter()
                    .fold(head, |acc, a| acc.saturating_add(a.measured_bytes()))
            }
        }
    }

    pub fn image_resource_id(&self) -> Option<ResourceId> {
        match self {
            Self::Image(img) => Some(img.resource_id),
            _ => None,
        }
    }
}

/// Standalone declarative block card payload (used on `zone:pip`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BlockCardPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub blocks: Vec<CardBlock>,
}

impl BlockCardPayload {
    /// Deterministic byte weight for card budget enforcement.
    pub fn measured_bytes(&self) -> usize {
        self.title
            .as_deref()
            .map_or(0, str::len)
            .saturating_add(blocks_measured_bytes(&self.blocks))
    }

    /// The single resident image resource referenced by this card, if any.
    pub fn image_resource_id(&self) -> Option<ResourceId> {
        blocks_image_resource_id(&self.blocks)
    }

    /// Validate title, block count, per-block constraints, image count, and byte cap.
    pub fn validate(&self) -> Result<(), BlockValidationError> {
        if let Some(title) = &self.title {
            validate_single_line(title, MAX_BLOCK_TITLE_BYTES, false, "title")?;
        }
        validate_blocks(
            &self.blocks,
            false,
            self.title.as_deref().map_or(0, str::len),
        )
    }
}

/// Validation refusal for block cards, distinguishing schema errors
/// (`INVALID_ARGUMENT`) from cap/policy overflows (`CONTENT_REJECTED`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockValidationError {
    InvalidArgument(String),
    ContentRejected(String),
}

impl BlockValidationError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidArgument(_) => "INVALID_ARGUMENT",
            Self::ContentRejected(_) => "CONTENT_REJECTED",
        }
    }

    pub fn hint(&self) -> &str {
        match self {
            Self::InvalidArgument(s) | Self::ContentRejected(s) => s.as_str(),
        }
    }
}

impl fmt::Display for BlockValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.hint())
    }
}

impl std::error::Error for BlockValidationError {}

/// Deterministic byte weight across a slice of card blocks.
pub fn blocks_measured_bytes(blocks: &[CardBlock]) -> usize {
    blocks
        .iter()
        .fold(0usize, |acc, b| acc.saturating_add(b.measured_bytes()))
}

/// First image `ResourceId` referenced in `blocks`, if any.
pub fn blocks_image_resource_id(blocks: &[CardBlock]) -> Option<ResourceId> {
    blocks.iter().find_map(CardBlock::image_resource_id)
}

/// Validate a card's block slice against schema bounds and hard caps.
pub fn validate_blocks(
    blocks: &[CardBlock],
    allow_empty: bool,
    extra_bytes: usize,
) -> Result<(), BlockValidationError> {
    if !allow_empty && blocks.is_empty() {
        return Err(BlockValidationError::InvalidArgument(
            "block_card requires 1..=8 blocks".into(),
        ));
    }
    if blocks.len() > MAX_CARD_BLOCKS {
        return Err(BlockValidationError::ContentRejected(format!(
            "block card allows at most {MAX_CARD_BLOCKS} blocks (got {})",
            blocks.len()
        )));
    }
    let mut image_count = 0usize;
    for (idx, block) in blocks.iter().enumerate() {
        if matches!(block, CardBlock::Image(_)) {
            image_count += 1;
            if image_count > MAX_IMAGE_BLOCKS_PER_CARD {
                return Err(BlockValidationError::ContentRejected(format!(
                    "block card allows at most {MAX_IMAGE_BLOCKS_PER_CARD} image block"
                )));
            }
        }
        validate_block(block, idx)?;
    }
    let bytes = extra_bytes.saturating_add(blocks_measured_bytes(blocks));
    if bytes > MAX_BLOCK_CARD_BYTES {
        return Err(BlockValidationError::ContentRejected(format!(
            "block card exceeds {MAX_BLOCK_CARD_BYTES} measured bytes (got {bytes})"
        )));
    }
    Ok(())
}

fn validate_block(block: &CardBlock, idx: usize) -> Result<(), BlockValidationError> {
    match block {
        CardBlock::Text {
            text, max_lines, ..
        } => {
            if text.trim().is_empty() {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].text must not be empty"
                )));
            }
            if text.len() > MAX_BLOCK_TEXT_BYTES {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].text exceeds {MAX_BLOCK_TEXT_BYTES} UTF-8 bytes"
                )));
            }
            if text.chars().any(|c| c.is_ascii_control() && c != '\n') {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].text must not contain control characters other than newline"
                )));
            }
            if let Some(lines) = max_lines
                && !(1..=MAX_BLOCK_TEXT_LINES).contains(lines)
            {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].max_lines must be in 1..={MAX_BLOCK_TEXT_LINES}"
                )));
            }
            Ok(())
        }
        CardBlock::Kv { rows } => {
            if rows.is_empty() || rows.len() > MAX_KV_ROWS {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].rows must have 1..={MAX_KV_ROWS} entries"
                )));
            }
            for (r_idx, row) in rows.iter().enumerate() {
                validate_single_line(
                    &row.k,
                    MAX_KV_KEY_BYTES,
                    true,
                    &format!("blocks[{idx}].rows[{r_idx}].k"),
                )?;
                validate_single_line(
                    &row.v,
                    MAX_KV_VALUE_BYTES,
                    true,
                    &format!("blocks[{idx}].rows[{r_idx}].v"),
                )?;
            }
            Ok(())
        }
        CardBlock::Sparkline {
            values,
            label,
            unit,
            y_min,
            y_max,
            ..
        } => {
            if values.is_empty() || values.len() > MAX_SPARKLINE_VALUES {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].values must have 1..={MAX_SPARKLINE_VALUES} finite numbers"
                )));
            }
            for (v_idx, &v) in values.iter().enumerate() {
                if !v.is_finite() {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "blocks[{idx}].values[{v_idx}] must be finite"
                    )));
                }
            }
            if let Some(label) = label {
                validate_single_line(
                    label,
                    MAX_BLOCK_LABEL_BYTES,
                    false,
                    &format!("blocks[{idx}].label"),
                )?;
            }
            if let Some(unit) = unit {
                validate_single_line(
                    unit,
                    MAX_SPARKLINE_UNIT_BYTES,
                    false,
                    &format!("blocks[{idx}].unit"),
                )?;
            }
            if let Some(lo) = y_min
                && !lo.is_finite()
            {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].y_min must be finite"
                )));
            }
            if let Some(hi) = y_max
                && !hi.is_finite()
            {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].y_max must be finite"
                )));
            }
            if let (Some(lo), Some(hi)) = (*y_min, *y_max) {
                let span = f64::from(hi) - f64::from(lo);
                if !(hi > lo && span.is_finite()) {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "blocks[{idx}] requires finite y_max > y_min"
                    )));
                }
            }
            Ok(())
        }
        CardBlock::Bar { segments, label } => {
            if segments.is_empty() || segments.len() > MAX_BAR_SEGMENTS {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].segments must have 1..={MAX_BAR_SEGMENTS} entries"
                )));
            }
            if let Some(label) = label {
                validate_single_line(
                    label,
                    MAX_BLOCK_LABEL_BYTES,
                    false,
                    &format!("blocks[{idx}].label"),
                )?;
            }
            let mut total = 0.0f64;
            for (s_idx, seg) in segments.iter().enumerate() {
                if !seg.value.is_finite() || seg.value <= 0.0 {
                    return Err(BlockValidationError::InvalidArgument(format!(
                        "blocks[{idx}].segments[{s_idx}].value must be finite and > 0"
                    )));
                }
                total += f64::from(seg.value);
                if let Some(lbl) = &seg.label {
                    validate_single_line(
                        lbl,
                        MAX_BAR_SEGMENT_LABEL_BYTES,
                        false,
                        &format!("blocks[{idx}].segments[{s_idx}].label"),
                    )?;
                }
            }
            if !total.is_finite() || total <= 0.0 {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].segments sum must be finite and > 0"
                )));
            }
            Ok(())
        }
        CardBlock::Image(img) => {
            if let Some(ar) = img.aspect_ratio
                && (!ar.is_finite()
                    || !(MIN_IMAGE_ASPECT_RATIO..=MAX_IMAGE_ASPECT_RATIO).contains(&ar))
            {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].aspect_ratio must be finite in {MIN_IMAGE_ASPECT_RATIO}..={MAX_IMAGE_ASPECT_RATIO}"
                )));
            }
            if let Some(h) = img.max_height_dp
                && (!h.is_finite()
                    || !(MIN_IMAGE_MAX_HEIGHT_DP..=MAX_IMAGE_MAX_HEIGHT_DP).contains(&h))
            {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}].max_height_dp must be finite in {MIN_IMAGE_MAX_HEIGHT_DP}..={MAX_IMAGE_MAX_HEIGHT_DP}"
                )));
            }
            if let Some(caption) = &img.caption {
                validate_single_line(
                    caption,
                    MAX_IMAGE_CAPTION_BYTES,
                    false,
                    &format!("blocks[{idx}].caption"),
                )?;
            }
            if img.annotations.len() > MAX_IMAGE_ANNOTATIONS {
                return Err(BlockValidationError::InvalidArgument(format!(
                    "blocks[{idx}] allows at most {MAX_IMAGE_ANNOTATIONS} annotations (got {})",
                    img.annotations.len()
                )));
            }
            for (a_idx, ann) in img.annotations.iter().enumerate() {
                ann.validate(a_idx)?;
            }
            Ok(())
        }
    }
}

fn validate_single_line(
    value: &str,
    max_bytes: usize,
    require_non_empty: bool,
    field: &str,
) -> Result<(), BlockValidationError> {
    if require_non_empty && value.trim().is_empty() {
        return Err(BlockValidationError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    if value.len() > max_bytes {
        return Err(BlockValidationError::InvalidArgument(format!(
            "{field} exceeds {max_bytes} UTF-8 bytes"
        )));
    }
    if value.chars().any(|c| c.is_ascii_control()) {
        return Err(BlockValidationError::InvalidArgument(format!(
            "{field} must be single-line without control characters"
        )));
    }
    Ok(())
}

#[inline]
fn in_unit_range(v: f32) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

/// Read-only pairing-verified raster lookup supplied by the runtime to MCP
/// `hud_publish` without introducing a `tze_hud_resource` dependency on
/// `tze_hud_mcp`.
pub trait RasterLookup: Send + Sync + fmt::Debug {
    fn lookup_validated_raster(
        &self,
        id: &ResourceId,
        auth: PairingAuthorization,
    ) -> Option<ResidentRasterSource>;
}

mod resource_id_hex {
    use super::*;

    pub(super) fn serialize<S: Serializer>(id: &ResourceId, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&id.to_hex())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ResourceId, D::Error> {
        let hex = String::deserialize(d)?;
        ResourceId::from_hex(&hex).ok_or_else(|| {
            serde::de::Error::custom("resource_id must be a 64-character hex string")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_id() -> ResourceId {
        ResourceId::of(b"sample-block-image")
    }

    #[test]
    fn valid_five_block_card_round_trips_and_validates() {
        let card = BlockCardPayload {
            title: Some("Deploy Summary".into()),
            blocks: vec![
                CardBlock::Text {
                    text: "Line 1\nLine 2".into(),
                    tone: BlockTone::Neutral,
                    max_lines: Some(3),
                },
                CardBlock::Kv {
                    rows: vec![KvRow {
                        k: "env".into(),
                        v: "prod".into(),
                        tone: BlockTone::Ok,
                    }],
                },
                CardBlock::Sparkline {
                    values: vec![1.0, 2.0, 3.0],
                    label: Some("latency".into()),
                    unit: Some("ms".into()),
                    tone: BlockTone::Primary,
                    y_min: Some(0.0),
                    y_max: Some(10.0),
                },
                CardBlock::Bar {
                    segments: vec![
                        BarSegment {
                            value: 70.0,
                            tone: BlockTone::Ok,
                            label: Some("pass".into()),
                        },
                        BarSegment {
                            value: 30.0,
                            tone: BlockTone::Error,
                            label: Some("fail".into()),
                        },
                    ],
                    label: Some("tests".into()),
                },
                CardBlock::Image(ImageBlock {
                    resource_id: sample_id(),
                    aspect_ratio: Some(16.0 / 9.0),
                    max_height_dp: Some(160.0),
                    caption: Some("Annotated screenshot".into()),
                    annotations: vec![
                        ImageAnnotation::Box {
                            rect: [0.1, 0.2, 0.3, 0.4],
                            label: Some("pane".into()),
                            tone: BlockTone::Primary,
                        },
                        ImageAnnotation::Ring {
                            point: [0.5, 0.5],
                            r: 0.1,
                            label: None,
                            tone: BlockTone::Warn,
                        },
                        ImageAnnotation::Spot {
                            point: [0.9, 0.1],
                            label: Some("dot".into()),
                            tone: BlockTone::Error,
                        },
                        ImageAnnotation::Arrow {
                            from: [0.1, 0.1],
                            to: [0.8, 0.8],
                            label: Some("flow".into()),
                            tone: BlockTone::Ok,
                        },
                    ],
                }),
            ],
        };
        assert!(card.validate().is_ok());
        assert_eq!(card.image_resource_id(), Some(sample_id()));
        let json = serde_json::to_string(&card).unwrap();
        let decoded: BlockCardPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(card, decoded);
    }

    #[test]
    fn enforces_content_rejected_caps_and_invalid_argument_schema() {
        let nine: Vec<CardBlock> = (0..9)
            .map(|i| CardBlock::Text {
                text: format!("b{i}"),
                tone: BlockTone::Neutral,
                max_lines: None,
            })
            .collect();
        let err = validate_blocks(&nine, false, 0).unwrap_err();
        assert_eq!(err.code(), "CONTENT_REJECTED");

        let two_images = vec![
            CardBlock::Image(ImageBlock {
                resource_id: sample_id(),
                aspect_ratio: None,
                max_height_dp: None,
                caption: None,
                annotations: vec![],
            }),
            CardBlock::Image(ImageBlock {
                resource_id: sample_id(),
                aspect_ratio: None,
                max_height_dp: None,
                caption: None,
                annotations: vec![],
            }),
        ];
        assert_eq!(
            validate_blocks(&two_images, false, 0).unwrap_err().code(),
            "CONTENT_REJECTED"
        );

        let oversized: Vec<CardBlock> = (0..8)
            .map(|_| CardBlock::Text {
                text: "a".repeat(512),
                tone: BlockTone::Neutral,
                max_lines: None,
            })
            .collect();
        assert!(blocks_measured_bytes(&oversized) > MAX_BLOCK_CARD_BYTES);
        assert_eq!(
            validate_blocks(&oversized, false, 0).unwrap_err().code(),
            "CONTENT_REJECTED"
        );

        // Cut block types fail deserialization (INVALID_ARGUMENT at MCP boundary).
        for cut in [
            r#"{"t":"diff","text":"x"}"#,
            r#"{"t":"checklist","items":[]}"#,
            r#"{"t":"h","text":"x"}"#,
            r#"{"t":"text","text":"x","extra":1}"#,
        ] {
            assert!(serde_json::from_str::<CardBlock>(cut).is_err(), "{cut}");
        }

        // Annotation bounds & count return INVALID_ARGUMENT.
        let bad_box = ImageAnnotation::Box {
            rect: [0.8, 0.1, 0.3, 0.2],
            label: None,
            tone: BlockTone::Neutral,
        };
        assert_eq!(bad_box.validate(0).unwrap_err().code(), "INVALID_ARGUMENT");

        let bad_arrow = ImageAnnotation::Arrow {
            from: [0.5, 0.5],
            to: [0.5, 0.5],
            label: None,
            tone: BlockTone::Neutral,
        };
        assert_eq!(
            bad_arrow.validate(0).unwrap_err().code(),
            "INVALID_ARGUMENT"
        );

        let too_many_anns = vec![CardBlock::Image(ImageBlock {
            resource_id: sample_id(),
            aspect_ratio: None,
            max_height_dp: None,
            caption: None,
            annotations: (0..17)
                .map(|_| ImageAnnotation::Spot {
                    point: [0.5, 0.5],
                    label: None,
                    tone: BlockTone::Neutral,
                })
                .collect(),
        })];
        assert_eq!(
            validate_blocks(&too_many_anns, false, 0)
                .unwrap_err()
                .code(),
            "INVALID_ARGUMENT"
        );

        // Extreme f32 sparkline y_min/y_max span overflow and bar f64 sum safety.
        let extreme_spark = vec![CardBlock::Sparkline {
            values: vec![0.0, 1.0],
            label: None,
            unit: None,
            tone: BlockTone::Neutral,
            y_min: Some(-f32::MAX),
            y_max: Some(f32::MAX),
        }];
        assert!(validate_blocks(&extreme_spark, false, 0).is_ok());

        let zero_bar = vec![CardBlock::Bar {
            segments: vec![BarSegment {
                value: 0.0,
                tone: BlockTone::Ok,
                label: None,
            }],
            label: None,
        }];
        assert_eq!(
            validate_blocks(&zero_bar, false, 0).unwrap_err().code(),
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn zone_admission_revocation_and_handoff_preserve_block_cards() {
        use crate::config::agents::{AgentDirectory, PairingAuthorization};
        use crate::graph::{
            NotificationGone, NotificationOutcome, Publication, Publisher, SceneGraph,
        };
        use crate::render_wake::RenderWakeNotifier;
        use crate::types::{NotificationAction, NotificationPayload, ZoneContent, ZoneRegistry};
        use std::collections::HashSet;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let mut scene = SceneGraph::new(1920.0, 1080.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        let lease_id = scene.grant_lease("agent-a", 60_000);

        // zone:pip accepts BlockCard.
        let pip_card = BlockCardPayload {
            title: Some("PIP".into()),
            blocks: vec![CardBlock::Text {
                text: "Hello PIP".into(),
                tone: BlockTone::Primary,
                max_lines: Some(2),
            }],
        };
        scene
            .publish_to_zone_with_lease(
                "pip",
                ZoneContent::BlockCard(pip_card),
                "agent-a",
                lease_id,
                None,
                Some(10_000_000),
            )
            .expect("pip must accept BlockCard");

        // zone:alert-banner rejects non-empty notification blocks with ZoneMediaTypeMismatch (CONTENT_REJECTED).
        let alert_blocks = NotificationPayload {
            title: "Alert".into(),
            blocks: vec![CardBlock::Text {
                text: "Not allowed on alert-banner".into(),
                tone: BlockTone::Warn,
                max_lines: None,
            }],
            ..Default::default()
        };
        let err = scene
            .publish_to_zone_with_lease(
                "alert-banner",
                ZoneContent::Notification(alert_blocks.clone()),
                "agent-a",
                lease_id,
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(
            crate::error_codes::validation_error_code(&err),
            "CONTENT_REJECTED"
        );

        // Resident raster authorization, wait cleanup on revocation, and restart handoff.
        let dir = AgentDirectory::unrestricted("secret-a").shared();
        let auth: PairingAuthorization = dir.load().resolve("secret-a", "").unwrap().authorization;
        let img_id = sample_id();
        auth.with_live_grants(|g| g.insert(*img_id.as_bytes()));
        let pixels: Arc<[u8]> = Arc::from(vec![255u8; 4 * 4 * 4]);
        let raster = Arc::new(ResidentRasterSource::new(
            img_id,
            4,
            4,
            Arc::clone(&pixels),
            auth.clone(),
        ));

        let question_id = crate::types::SceneId::new();
        let active = Arc::new(AtomicBool::new(true));
        scene.arm_notification_wait(
            question_id,
            "agent-a",
            active,
            scene.now_monotonic_us() + 60_000_000,
            RenderWakeNotifier::default(),
        );
        let notif_with_img = NotificationPayload {
            title: "Review".into(),
            actions: vec![NotificationAction {
                label: "Approve".into(),
                callback_id: Some("cb-approve".into()),
                url: None,
                copy: None,
                reply: None,
                role: None,
            }],
            blocks: vec![CardBlock::Image(ImageBlock {
                resource_id: img_id,
                aspect_ratio: None,
                max_height_dp: Some(120.0),
                caption: Some("Shot".into()),
                annotations: vec![ImageAnnotation::Spot {
                    point: [0.5, 0.5],
                    label: Some("here".into()),
                    tone: BlockTone::Ok,
                }],
            })],
            ..Default::default()
        };

        // Missing raster fails closed on publish_to_zone_with_measurement.
        let mut noop_measure = |_: &SceneGraph,
                                _: &ZoneContent,
                                _: Option<&str>,
                                _: Option<&str>,
                                _: Option<(u32, u32)>| {};
        let missing = scene.publish_to_zone_with_measurement(
            "notification-area",
            ZoneContent::Notification(notif_with_img.clone()),
            "agent-a",
            lease_id,
            Some("q1".into()),
            Some(30_000_000),
            Some(question_id),
            true,
            None,
            &mut noop_measure,
        );
        assert!(missing.is_err());

        // Authorized raster succeeds and forwards exact natural dimensions to measurement.
        let mut seen_dims = None;
        let mut capture_measure = |_: &SceneGraph,
                                   _: &ZoneContent,
                                   _: Option<&str>,
                                   _: Option<&str>,
                                   dims: Option<(u32, u32)>| {
            seen_dims = dims;
        };
        scene
            .publish_to_zone_with_measurement(
                "notification-area",
                ZoneContent::Notification(notif_with_img.clone()),
                "agent-a",
                lease_id,
                Some("q1".into()),
                Some(30_000_000),
                Some(question_id),
                true,
                Some(Arc::clone(&raster)),
                &mut capture_measure,
            )
            .expect("authorized image block must admit");
        assert_eq!(seen_dims, Some((4, 4)));

        // Restart handoff round-trips blocks and restores cleanly with resident_raster: None.
        let owners = HashSet::from(["agent-a".to_string()]);
        let snap = scene.handoff(&owners);
        let mut restored = SceneGraph::new(1920.0, 1080.0);
        restored.zone_registry = ZoneRegistry::with_defaults();
        assert!(restored.restore_handoff(&owners, snap));
        let restored_cards = restored.zone_registry.active_for_zone("notification-area");
        assert_eq!(restored_cards.len(), 1);
        assert!(restored_cards[0].resident_raster.is_none());
        match &restored_cards[0].content {
            ZoneContent::Notification(n) => assert_eq!(n.blocks, notif_with_img.blocks),
            other => panic!("expected restored notification, got {other:?}"),
        }

        // Delayed resident notification with wait_ms preserves notification_publication
        // and is purged immediately when its pairing grant is revoked.
        let delayed_id = crate::types::SceneId::new();
        let delayed_active = Arc::new(AtomicBool::new(true));
        scene.arm_notification_wait(
            delayed_id,
            "agent-a",
            delayed_active,
            scene.now_monotonic_us() + 60_000_000,
            RenderWakeNotifier::default(),
        );
        let publisher = Publisher {
            namespace: "agent-a".into(),
            lease_id: Some(lease_id),
            origin: None,
            resident_authorization: None,
            resident_raster: Some(Arc::clone(&raster)),
        };
        let pub_obj = Publication::Zone {
            zone_name: "notification-area".into(),
            content: ZoneContent::Notification(notif_with_img),
            merge_key: Some("q2".into()),
            expires_at_wall_us: Some(scene.now_wall_us() + 60_000_000),
            content_classification: None,
            breakpoints: Vec::new(),
            held: false,
            answer_window: true,
        };
        scene
            .schedule_resident_notification(
                scene.now_wall_us() + 5_000_000,
                publisher,
                pub_obj,
                delayed_id,
            )
            .expect("authorized delayed notification must schedule");
        assert!(
            scene
                .scheduled_publications
                .iter()
                .any(|s| s.notification_publication == Some(delayed_id))
        );

        // Revoking the pairing grant drains both the active raster card and the
        // scheduled raster publication and closes both armed waits.
        auth.with_live_grants(|g| g.clear());
        let drained = scene.drain_revoked_resident_rasters();
        assert_eq!(drained, 2);
        assert!(scene.scheduled_publications.is_empty());
        assert_eq!(
            scene.notification_wait_outcome(question_id),
            Some(NotificationOutcome::Gone(NotificationGone::Cleared))
        );
        assert_eq!(
            scene.notification_wait_outcome(delayed_id),
            Some(NotificationOutcome::Gone(NotificationGone::Cleared))
        );
    }
}
