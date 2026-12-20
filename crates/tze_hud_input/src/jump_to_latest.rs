//! Token-styled "jump to latest" pill for scrolled-back portal tiles.

use serde::{Deserialize, Serialize};

/// sRGB transfer: straight-sRGB component → linear, for one channel in [0.0, 1.0].
///
/// The compositor's `parse_hex_color` applies this same function, so the
/// `color_*` DEFAULT below lands in the LINEAR space the token-set path produces.
#[inline]
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Token-resolved visual properties for the "jump to latest" pill.
/// `color_*` are linear RGB; `text_*` are straight sRGB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JumpToLatestTokens {
    pub color_r: f32,
    pub color_g: f32,
    pub color_b: f32,
    pub color_a: f32,
    pub text_r: f32,
    pub text_g: f32,
    pub text_b: f32,
    pub text_a: f32,
    pub text_size_px: f32,
    pub width_px: f32,
    pub height_px: f32,
    pub margin_px: f32,
}

impl Default for JumpToLatestTokens {
    fn default() -> Self {
        Self {
            color_r: srgb_to_linear(0x4A as f32 / 255.0),
            color_g: srgb_to_linear(0x55 as f32 / 255.0),
            color_b: srgb_to_linear(0x68 as f32 / 255.0),
            color_a: 1.0,
            text_r: 0xCB as f32 / 255.0,
            text_g: 0xD5 as f32 / 255.0,
            text_b: 0xE0 as f32 / 255.0,
            text_a: 1.0,
            text_size_px: 13.0,
            width_px: 96.0,
            height_px: 24.0,
            margin_px: 8.0,
        }
    }
}

/// Label of a portal's jump pill when nothing is unread.
pub const JUMP_TO_LATEST_LABEL: &str = "↓ Latest";

/// Format the ambient unread-count badge label for the jump-to-latest pill (`None` when 0 or redacted).
pub fn jump_to_latest_badge_label(unread_count: Option<usize>) -> Option<String> {
    match unread_count {
        Some(count) if count > 999 => Some("↓ 999+ unread".to_string()),
        Some(count) if count > 0 => Some(format!("↓ {count} unread")),
        _ => None,
    }
}

/// Computed geometry for the "jump to latest" pill, in tile-local pixels
/// (origin = tile top-left, matching [`crate::ScrollIndicatorGeometry`]'s
/// convention).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct JumpToLatestGeometry {
    /// X offset of the pill's left edge within the tile.
    pub x_px: f32,
    /// Y offset of the pill's top edge within the tile.
    pub y_px: f32,
    /// Pill width.
    pub width_px: f32,
    /// Pill height.
    pub height_px: f32,
}

/// Compute "jump to latest" pill geometry for a scrolled-back tile (`None` when at tail or non-positive viewport).
pub fn compute_jump_to_latest_pill(
    viewport_w_px: f32,
    viewport_h_px: f32,
    scrolled_back: bool,
    tokens: &JumpToLatestTokens,
) -> Option<JumpToLatestGeometry> {
    if !scrolled_back {
        return None;
    }
    // Reject non-finite inputs before any comparison (NaN comparisons are
    // always false, so a `<= 0.0` check alone would silently pass for NaN).
    if !viewport_w_px.is_finite() || !viewport_h_px.is_finite() {
        return None;
    }
    if viewport_w_px <= 0.0 || viewport_h_px <= 0.0 {
        return None;
    }

    let width = tokens.width_px.min(viewport_w_px).max(0.0);
    let height = tokens.height_px.min(viewport_h_px).max(0.0);
    // Bottom-center: ambient, and out of the way of the scroll indicator
    // thumb (which tracks the tile's right edge).
    let x = ((viewport_w_px - width) / 2.0).max(0.0);
    let y = (viewport_h_px - height - tokens.margin_px).max(0.0);

    Some(JumpToLatestGeometry {
        x_px: x,
        y_px: y,
        width_px: width,
        height_px: height,
    })
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn default_tokens() -> JumpToLatestTokens {
        JumpToLatestTokens::default()
    }

    // ─── Color-space convention ───────────────────────────────

    /// The pill FILL default is stored LINEAR — the space `gpu_color_raw`
    /// consumes and the space the token-set path (`parse_hex_color`) produces —
    /// so default and token-set render the same intended color. It must equal
    /// the straight-sRGB #4A5568 channels passed through `srgb_to_linear`, and be
    /// strictly below those straight values (a plain literal would be the bug).
    #[test]
    fn pill_fill_default_is_linear() {
        let d = default_tokens();
        let (sr, sg, sb) = (
            0x4A as f32 / 255.0,
            0x55 as f32 / 255.0,
            0x68 as f32 / 255.0,
        );
        let eps = 1e-6;
        assert!((d.color_r - srgb_to_linear(sr)).abs() < eps);
        assert!((d.color_g - srgb_to_linear(sg)).abs() < eps);
        assert!((d.color_b - srgb_to_linear(sb)).abs() < eps);
        // Linear is strictly darker than the straight-sRGB literal for these mid
        // tones — the regression lock against reintroducing the raw literal.
        assert!(d.color_r < sr - eps && d.color_g < sg - eps && d.color_b < sb - eps);
        // `text_*`, by contrast, remain STRAIGHT sRGB (different consumer path).
        assert_eq!(d.text_r, 0xCB as f32 / 255.0);
    }

    // ─── Visibility gates on scrolled-back state ──────────────────────────

    #[test]
    fn hidden_when_at_tail() {
        let tokens = default_tokens();
        let result = compute_jump_to_latest_pill(400.0, 300.0, false, &tokens);
        assert!(
            result.is_none(),
            "pill must be hidden when the tile is at the tail (not scrolled back)"
        );
    }

    #[test]
    fn shown_when_scrolled_back() {
        let tokens = default_tokens();
        let result = compute_jump_to_latest_pill(400.0, 300.0, true, &tokens);
        assert!(
            result.is_some(),
            "pill must appear when the tile is scrolled back"
        );
    }

    // ─── Geometry ──────────────────────────────────────────────────────────

    #[test]
    fn pill_anchored_bottom_center() {
        let tokens = default_tokens();
        let geom = compute_jump_to_latest_pill(400.0, 300.0, true, &tokens).unwrap();
        let expected_x = (400.0 - geom.width_px) / 2.0;
        let expected_y = 300.0 - geom.height_px - tokens.margin_px;
        assert!(
            (geom.x_px - expected_x).abs() < f32::EPSILON,
            "pill must be horizontally centered"
        );
        assert!(
            (geom.y_px - expected_y).abs() < f32::EPSILON,
            "pill must sit `margin_px` above the tile's bottom edge"
        );
    }

    #[test]
    fn pill_size_matches_tokens() {
        let mut tokens = default_tokens();
        tokens.width_px = 50.0;
        tokens.height_px = 20.0;
        let geom = compute_jump_to_latest_pill(400.0, 300.0, true, &tokens).unwrap();
        assert!((geom.width_px - 50.0).abs() < f32::EPSILON);
        assert!((geom.height_px - 20.0).abs() < f32::EPSILON);
    }

    #[test]
    fn pill_clamped_to_tiny_viewport() {
        let tokens = default_tokens(); // width=96, height=24
        let geom = compute_jump_to_latest_pill(40.0, 10.0, true, &tokens).unwrap();
        assert!(geom.width_px <= 40.0, "pill width must not exceed viewport");
        assert!(
            geom.height_px <= 10.0,
            "pill height must not exceed viewport"
        );
        assert!(geom.x_px >= 0.0);
        assert!(geom.y_px >= 0.0);
    }

    #[test]
    fn non_finite_viewport_rejected() {
        let tokens = default_tokens();
        assert!(compute_jump_to_latest_pill(f32::NAN, 300.0, true, &tokens).is_none());
        assert!(compute_jump_to_latest_pill(400.0, f32::INFINITY, true, &tokens).is_none());
    }

    #[test]
    fn non_positive_viewport_rejected() {
        let tokens = default_tokens();
        assert!(compute_jump_to_latest_pill(0.0, 300.0, true, &tokens).is_none());
        assert!(compute_jump_to_latest_pill(400.0, -1.0, true, &tokens).is_none());
    }

    // ─── Ambient unread-count badge ─────────────────────────

    #[test]
    fn badge_hidden_when_redacted_or_zero() {
        // `None` = the authority's reveal_unread policy withheld the count.
        assert_eq!(jump_to_latest_badge_label(None), None);
        // A presence engine renders nothing rather than a "0 unread" marker,
        // matching the ambient in-transcript indicator's gating.
        assert_eq!(jump_to_latest_badge_label(Some(0)), None);
    }

    #[test]
    fn badge_shows_count_when_unread() {
        assert_eq!(
            jump_to_latest_badge_label(Some(1)).as_deref(),
            Some("↓ 1 unread")
        );
        assert_eq!(
            jump_to_latest_badge_label(Some(42)).as_deref(),
            Some("↓ 42 unread")
        );
        assert_eq!(
            jump_to_latest_badge_label(Some(999)).as_deref(),
            Some("↓ 999 unread")
        );
    }

    #[test]
    fn badge_clamps_large_counts() {
        // Beyond 999 the label caps so it never overflows the compact pill.
        assert_eq!(
            jump_to_latest_badge_label(Some(1000)).as_deref(),
            Some("↓ 999+ unread")
        );
        assert_eq!(
            jump_to_latest_badge_label(Some(1_000_000)).as_deref(),
            Some("↓ 999+ unread")
        );
    }

    #[test]
    fn tokens_carry_badge_text_style() {
        // The badge text color/size travel on the same token struct as the pill
        // fill so the compositor resolves both from `portal.jump_to_latest.*`.
        let tokens = default_tokens();
        assert!(tokens.text_a > 0.0, "badge text must be visible by default");
        assert!(
            tokens.text_size_px > 0.0,
            "badge font size must be positive"
        );
    }
}
