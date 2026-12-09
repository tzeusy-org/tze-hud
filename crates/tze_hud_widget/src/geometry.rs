//! Shared aspect-ratio geometry helpers for owner-placed widgets.
//!
//! Single authority for resolving a standalone widget's drawn display-pixel
//! rectangle so SVG rasterization, quad compositing, `/admin/status` `rect`,
//! hover targets, drag handles, resize grips, and aspect-locked corner resize
//! all share one tight box matching the bundle's natural SVG viewBox ratio.

use std::collections::HashMap;

use tze_hud_scene::Rect;
use tze_hud_scene::types::{WidgetInstance, WidgetRegistry, WidgetSvgLayer};

use crate::loader::authored_svg_extent;

/// Relative tolerance within which a configured box is treated as already
/// matching the natural aspect ratio (absorbs f32 rounding in TOML fractions
/// such as `0.1833333` for `396 / 2160` and `0.0861111` for `186 / 2160`).
const ASPECT_MATCH_TOLERANCE: f32 = 1e-4;

/// Fit `rect` inside itself at `natural_aspect_ratio` (`width / height`),
/// centered along the excess axis.
///
/// Returns `rect` unchanged when `natural_aspect_ratio` is `None` or not
/// positive/finite, when `rect` has non-positive/non-finite dimensions, or when
/// `rect`'s aspect ratio already matches within [`ASPECT_MATCH_TOLERANCE`].
pub fn fit_rect_to_aspect(rect: Rect, natural_aspect_ratio: Option<f32>) -> Rect {
    let Some(aspect) = natural_aspect_ratio.filter(|a| a.is_finite() && *a > 0.0) else {
        return rect;
    };
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.width.is_finite()
        || !rect.height.is_finite()
        || rect.width <= 0.0
        || rect.height <= 0.0
    {
        return rect;
    }
    let width_from_height = rect.height * aspect;
    if (width_from_height - rect.width).abs() <= ASPECT_MATCH_TOLERANCE * rect.width {
        return rect;
    }
    if width_from_height < rect.width {
        let fit_w = width_from_height;
        let fit_x = rect.x + (rect.width - fit_w) * 0.5;
        Rect::new(fit_x, rect.y, fit_w, rect.height)
    } else {
        let fit_h = rect.width / aspect;
        let fit_y = rect.y + (rect.height - fit_h) * 0.5;
        Rect::new(rect.x, fit_y, rect.width, fit_h)
    }
}

/// Resolve a standalone (owner-placed) widget's drawn display-pixel rectangle.
///
/// Applies `registry.drawn_geometry(instance)` (instance override or type
/// default, at `registry.zoom`), resolves it against `(surf_w, surf_h)`, and
/// fits the box to `registry.natural_aspect_ratios` when known.
pub fn resolve_widget_drawn_rect(
    registry: &WidgetRegistry,
    instance: &WidgetInstance,
    surf_w: f32,
    surf_h: f32,
) -> Option<Rect> {
    let policy = registry.drawn_geometry(instance)?;
    let (x, y, w, h) = tze_hud_scene::resolve_zone_geometry(&policy, surf_w, surf_h);
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return None;
    }
    let aspect = registry
        .natural_aspect_ratios
        .get(&instance.widget_type_name)
        .copied();
    Some(fit_rect_to_aspect(Rect::new(x, y, w, h), aspect))
}

/// Physical pixel raster dimensions `(width, height)` for a standalone widget,
/// derived from [`resolve_widget_drawn_rect`].
pub fn resolve_widget_pixel_size(
    registry: &WidgetRegistry,
    instance: &WidgetInstance,
    surf_w: u32,
    surf_h: u32,
) -> Option<(u32, u32)> {
    let rect = resolve_widget_drawn_rect(registry, instance, surf_w as f32, surf_h as f32)?;
    let w = (rect.width.round().max(1.0) as u32).min(surf_w.max(1));
    let h = (rect.height.round().max(1.0) as u32).min(surf_h.max(1));
    Some((w, h))
}

/// Common natural SVG viewBox aspect ratio (`width / height`) across `layers`.
///
/// Returns `Some(ratio)` when `layers` is non-empty and every layer resolves to
/// a finite positive aspect ratio matching the first within
/// [`ASPECT_MATCH_TOLERANCE`]. Layers absent from `svg_contents` inherit
/// `fallback` (used during partial restyles).
pub fn layers_natural_aspect_ratio(
    layers: &[WidgetSvgLayer],
    svg_contents: &HashMap<String, Vec<u8>>,
    fallback: Option<f32>,
) -> Option<f32> {
    let mut ratios = layers.iter().map(|layer| {
        svg_contents.get(&layer.svg_file).map_or(fallback, |bytes| {
            authored_svg_extent(bytes)
                .map(|(w, h)| w / h)
                .filter(|r| r.is_finite() && *r > 0.0)
        })
    });
    let first = ratios.next()??;
    ratios
        .all(|other| other.is_some_and(|r| (r - first).abs() <= ASPECT_MATCH_TOLERANCE * first))
        .then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tze_hud_scene::types::{
        ContentionPolicy, GeometryPolicy, RenderingPolicy, SceneId, WidgetDefinition,
    };

    fn rel(x: f32, y: f32, w: f32, h: f32) -> GeometryPolicy {
        GeometryPolicy::Relative {
            x_pct: x,
            y_pct: y,
            width_pct: w,
            height_pct: h,
        }
    }

    fn registry_with(
        widget_type: &str,
        aspect: Option<f32>,
        geometry: GeometryPolicy,
    ) -> (WidgetRegistry, WidgetInstance) {
        let mut registry = WidgetRegistry::new();
        registry.register_definition(WidgetDefinition {
            id: widget_type.into(),
            name: widget_type.into(),
            description: String::new(),
            parameter_schema: Vec::new(),
            layers: Vec::new(),
            default_geometry_policy: rel(0.0, 0.0, 1.0, 1.0),
            default_rendering_policy: RenderingPolicy::default(),
            default_contention_policy: ContentionPolicy::LatestWins,
            max_publishers: WidgetDefinition::default_max_publishers(),
            ephemeral: false,
            hover_behavior: None,
        });
        if let Some(ratio) = aspect {
            registry
                .natural_aspect_ratios
                .insert(widget_type.into(), ratio);
        }
        let instance = WidgetInstance {
            id: SceneId::new(),
            widget_type_name: widget_type.into(),
            tab_id: SceneId::new(),
            geometry_override: Some(geometry),
            contention_override: None,
            instance_name: "inst".into(),
            current_params: HashMap::new(),
            auto_clear_ms: None,
        };
        (registry, instance)
    }

    #[test]
    fn stale_tall_gauge_config_fits_tightly_to_circular_dial_aspect() {
        // Owner's legacy vertical-bar gauge config on 4K: 108x336 at (48, 882).
        let raw = Rect::new(48.0, 882.0, 108.0, 336.0);
        let fitted = fit_rect_to_aspect(raw, Some(128.0 / 132.0));
        assert!((fitted.x - 48.0).abs() < 1e-4);
        assert!((fitted.width - 108.0).abs() < 1e-4);
        assert!((fitted.height - 111.375).abs() < 1e-3);
        assert!((fitted.y - (882.0 + (336.0 - 111.375) * 0.5)).abs() < 1e-3);
        assert!((fitted.width / fitted.height - 128.0 / 132.0).abs() < 1e-5);
    }

    #[test]
    fn wide_pillarboxed_box_fits_horizontally_centered() {
        // Production gauge fractions on a 21:9 ultrawide (3440x1440): 344x264.
        let raw = Rect::new(43.0, 588.0, 344.0, 264.0);
        let fitted = fit_rect_to_aspect(raw, Some(128.0 / 132.0));
        assert!((fitted.height - 264.0).abs() < 1e-4);
        assert!((fitted.width - 256.0).abs() < 1e-3);
        assert!((fitted.x - (43.0 + (344.0 - 256.0) * 0.5)).abs() < 1e-3);
        assert!((fitted.y - 588.0).abs() < 1e-4);
    }

    #[test]
    fn well_proportioned_production_configs_remain_unchanged() {
        // production.toml main-gauge on 3840x2160: 384x396 (128:132).
        let (reg_g, inst_g) = registry_with(
            "gauge",
            Some(128.0 / 132.0),
            rel(0.0125, 0.4083333, 0.10, 0.1833333),
        );
        let g = resolve_widget_drawn_rect(&reg_g, &inst_g, 3840.0, 2160.0).unwrap();
        assert!((g.width - 384.0).abs() < 1e-2);
        assert!((g.height - 396.0).abs() < 1e-2);
        assert_eq!(
            resolve_widget_pixel_size(&reg_g, &inst_g, 3840, 2160),
            Some((384, 396))
        );

        // production.toml main-status on 3840x2160 (480x186) and 1920x1080 (240x93).
        let (reg_s, inst_s) = registry_with(
            "status-indicator",
            Some(320.0 / 124.0),
            rel(0.4375, 0.09, 0.125, 0.0861111),
        );
        assert_eq!(
            resolve_widget_pixel_size(&reg_s, &inst_s, 3840, 2160),
            Some((480, 186))
        );
        assert_eq!(
            resolve_widget_pixel_size(&reg_s, &inst_s, 1920, 1080),
            Some((240, 93))
        );
    }

    #[test]
    fn missing_or_invalid_aspect_preserves_configured_rect_and_zoom_fits_cleanly() {
        let raw = Rect::new(10.0, 20.0, 108.0, 336.0);
        assert_eq!(fit_rect_to_aspect(raw, None), raw);
        assert_eq!(fit_rect_to_aspect(raw, Some(0.0)), raw);
        assert_eq!(fit_rect_to_aspect(raw, Some(f32::NAN)), raw);

        let (mut reg, inst) = registry_with(
            "gauge",
            Some(128.0 / 132.0),
            rel(
                48.0 / 3840.0,
                882.0 / 2160.0,
                108.0 / 3840.0,
                336.0 / 2160.0,
            ),
        );
        reg.zoom = 1.25;
        let zoomed = resolve_widget_drawn_rect(&reg, &inst, 3840.0, 2160.0).unwrap();
        assert!((zoomed.width - 135.0).abs() < 0.1);
        assert!((zoomed.width / zoomed.height - 128.0 / 132.0).abs() < 1e-4);
    }

    #[test]
    fn layers_natural_aspect_ratio_handles_matching_scaled_and_mismatched_layers() {
        let layer = |file: &str| WidgetSvgLayer {
            svg_file: file.into(),
            bindings: Vec::new(),
        };
        let mut svgs = HashMap::new();
        svgs.insert(
            "bg.svg".into(),
            br#"<svg viewBox="0 0 128 132"></svg>"#.to_vec(),
        );
        svgs.insert(
            "fg.svg".into(),
            br#"<svg viewBox="0 0 256 264"></svg>"#.to_vec(),
        );
        svgs.insert(
            "wide.svg".into(),
            br#"<svg viewBox="0 0 320 50"></svg>"#.to_vec(),
        );

        let same = layers_natural_aspect_ratio(&[layer("bg.svg"), layer("fg.svg")], &svgs, None);
        assert!((same.unwrap() - 128.0 / 132.0).abs() < 1e-5);
        assert_eq!(
            layers_natural_aspect_ratio(&[layer("bg.svg"), layer("wide.svg")], &svgs, None),
            None
        );
        assert_eq!(layers_natural_aspect_ratio(&[], &svgs, None), None);
        let partial = layers_natural_aspect_ratio(
            &[layer("bg.svg"), layer("missing.svg")],
            &svgs,
            Some(128.0 / 132.0),
        );
        assert!((partial.unwrap() - 128.0 / 132.0).abs() < 1e-5);
    }
}
