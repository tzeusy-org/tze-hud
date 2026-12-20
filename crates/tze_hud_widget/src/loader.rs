//! Widget asset bundle directory scanner and loader.
//!
//! # Bundle Layout
//!
//! A valid bundle is a directory with:
//! - `widget.toml` — the manifest (required)
//! - One or more `.svg` files referenced by the manifest (required for each layer)
//!
//! # Bundle Scan Algorithm
//!
//! 1. For each configured bundle path, enumerate immediate subdirectories.
//! 2. For each subdirectory, attempt to load a bundle.
//! 3. If loading fails, log the structured error and continue (do not abort).
//! 4. If loading succeeds but the widget type name duplicates an already-loaded
//!    bundle, reject the new bundle with `WIDGET_BUNDLE_DUPLICATE_TYPE`.
//!
//!: SVG Layer Parameter Bindings.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tze_hud_resource::validation::parse_svg_dimensions;
use tze_hud_scene::dock::WidgetBundleOrigin;
use tze_hud_scene::types::{
    ContentionPolicy, GeometryPolicy, RenderingPolicy, WidgetBinding, WidgetBindingMapping,
    WidgetDefinition, WidgetHoverBehavior, WidgetNormalizedRect, WidgetParamConstraints,
    WidgetParamType, WidgetParameterDeclaration, WidgetParameterValue, WidgetSvgLayer,
};

use crate::error::BundleError;
use crate::manifest::{
    RawBinding, RawHoverBehavior, RawManifest, RawNormalizedRect, RawNumber,
    RawParameterDeclaration,
};
use crate::svg_ids::collect_svg_element_ids;

// ─── Bundle loader ─────────────────────────────────────────────────────────────

/// Result of loading a single widget asset bundle.
#[derive(Clone, Debug)]
pub struct LoadedBundle {
    /// The widget type definition, ready to register into WidgetRegistry.
    pub definition: WidgetDefinition,
    /// Raw SVG bytes keyed by filename within the bundle directory.
    /// These can be uploaded to the resource store as IMAGE_SVG resources.
    pub svg_contents: HashMap<String, Vec<u8>>,
    /// Optional owner-authored dock layout, sharing `definition`'s schema.
    /// Default layers and runtime-registered agent asset targets stay unchanged.
    pub dock: Option<LoadedDockPresentation>,
    /// Opaque comparison identity for restyling the live bundle.
    pub origin: WidgetBundleOrigin,
}

impl LoadedBundle {
    /// Common natural SVG viewBox aspect ratio (`width / height`) across all
    /// default layers of this bundle, falling back to `view_box` for GPU-only bundles.
    pub fn natural_aspect_ratio(&self) -> Option<f32> {
        if self.definition.layers.is_empty() {
            return self
                .definition
                .view_box
                .filter(|(w, h)| *w > 0.0 && *h > 0.0)
                .map(|(w, h)| w / h);
        }
        crate::geometry::layers_natural_aspect_ratio(
            &self.definition.layers,
            &self.svg_contents,
            None,
        )
    }

    /// Authored viewport for the dock presentation of this selected bundle.
    /// A standalone bundle can load even if its default layers have no common extent.
    pub fn dock_authored_extent(&self) -> Option<(f32, f32)> {
        if let Some(dock) = &self.dock {
            return Some((dock.width, dock.height));
        }
        if self.definition.layers.is_empty() {
            return self.definition.view_box;
        }

        let mut extents = self
            .definition
            .layers
            .iter()
            .map(|layer| authored_svg_extent(self.svg_contents.get(&layer.svg_file)?));
        let extent = extents.next()??;
        extents.all(|other| other == Some(extent)).then_some(extent)
    }
}

/// Loaded dock sources and their authored extent, before any display scaling.
#[derive(Clone, Debug)]
pub struct LoadedDockPresentation {
    pub layers: Vec<WidgetSvgLayer>,
    pub gpu_layers: Vec<tze_hud_scene::WidgetGpuLayer>,
    pub width: f32,
    pub height: f32,
    pub hover_behavior: Option<WidgetHoverBehavior>,
}

/// Outcome of scanning a bundle directory: either a successful load or a
/// structured error (the error is logged but does not abort scanning).
///
/// `LoadedBundle` is intentionally large — it holds in-memory SVG bytes keyed
/// by filename. Bundle scanning is a startup-time, non-hot-path operation, so
/// the extra stack size is acceptable here. Boxing would require call-site
/// updates across the workspace.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum BundleScanResult {
    Ok(LoadedBundle),
    Err(BundleError),
}

/// Scan one or more bundle root directories and load all valid widget bundles.
///
/// For each root path, every immediate subdirectory is treated as a potential
/// bundle.  Failed bundles are returned as `BundleScanResult::Err` entries and
/// logged at `WARN` level; they do not prevent other bundles from loading.
///
/// Duplicate widget type names across bundles produce a
/// `WIDGET_BUNDLE_DUPLICATE_TYPE` error for the second bundle.
///
/// # Arguments
///
/// - `bundle_roots`: directories to scan; each immediate subdirectory is a
///   potential bundle.
/// - `tokens`: design-token map used to resolve `{{key}}` / `{{token.key}}`
///   placeholders in SVG files.  Pass an empty map when no token substitution
///   is needed.
///
pub fn scan_bundle_dirs(
    bundle_roots: &[PathBuf],
    tokens: &HashMap<String, String>,
) -> Vec<BundleScanResult> {
    scan_bundle_dirs_with_diagnostics(bundle_roots, tokens).0
}

/// The same scan, retaining bounded safe metadata for the operator diagnostic.
/// No second filesystem pass or parsing of log output is involved.
pub fn scan_bundle_dirs_with_diagnostics(
    bundle_roots: &[PathBuf],
    tokens: &HashMap<String, String>,
) -> (
    Vec<BundleScanResult>,
    tze_hud_scene::startup_diagnostics::StartupWarnings,
) {
    let mut warnings = tze_hud_scene::startup_diagnostics::StartupWarnings::default();
    let mut results: Vec<BundleScanResult> = Vec::new();
    // Track registered names to detect duplicates.
    let mut registered: HashMap<String, PathBuf> = HashMap::new();

    for (root_index, root) in bundle_roots.iter().enumerate() {
        let read_dir = match std::fs::read_dir(root) {
            Ok(rd) => rd,
            Err(e) => {
                tracing::warn!(
                    path = %root.display(),
                    error = %e,
                    "widget bundle root not readable, skipping"
                );
                warnings.widget(
                    "WIDGET_BUNDLE_ROOT_UNREADABLE",
                    format!("root:{root_index}"),
                );
                continue;
            }
        };

        let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
        entries.sort();
        let mut root_bundles = 0usize;
        for (bundle_index, path) in entries.into_iter().enumerate() {
            if !path.is_dir() {
                continue; // skip non-directory entries
            }
            if root_bundles >= crate::MAX_BUNDLES_PER_ROOT {
                tracing::warn!(
                    path = %root.display(),
                    limit = crate::MAX_BUNDLES_PER_ROOT,
                    "widget bundle root exceeded max bundles per root; skipping remainder"
                );
                break;
            }
            root_bundles += 1;

            let result = load_bundle_dir_with_tokens(&path, tokens);
            match &result {
                BundleScanResult::Ok(bundle) => {
                    let name = bundle.definition.id.clone();
                    if let Some(existing) = registered.get(&name) {
                        let err = BundleError::DuplicateType {
                            name: name.clone(),
                            existing_path: existing.display().to_string(),
                            new_path: path.display().to_string(),
                        };
                        tracing::warn!(wire_code = err.wire_code(), "{}", err);
                        warnings.widget(
                            err.wire_code(),
                            format!("root:{root_index}/bundle:{bundle_index}"),
                        );
                        results.push(BundleScanResult::Err(err));
                        continue;
                    }
                    registered.insert(name, path.clone());
                    tracing::info!(
                        widget_name = bundle.definition.id,
                        path = %path.display(),
                        "loaded widget bundle"
                    );
                }
                BundleScanResult::Err(err) => {
                    warnings.widget(
                        err.wire_code(),
                        format!("root:{root_index}/bundle:{bundle_index}"),
                    );
                    tracing::warn!(
                        wire_code = err.wire_code(),
                        path = %path.display(),
                        "{}",
                        err
                    );
                }
            }
            results.push(result);
        }
    }

    (results, warnings)
}

/// Load a single bundle directory with no token substitution.
///
/// Returns `BundleScanResult::Ok` on success, or `BundleScanResult::Err` with
/// the first structural error encountered.  A rejected bundle does not prevent
/// other bundles from loading.
pub fn load_bundle_dir(dir: &Path) -> BundleScanResult {
    load_bundle_dir_with_tokens(dir, &HashMap::new())
}

/// Load a single bundle directory, substituting design-token placeholders in
/// SVG files using the supplied `tokens` map.
///
/// Returns `BundleScanResult::Ok` on success, or `BundleScanResult::Err` with
/// the first structural error encountered.  A rejected bundle does not prevent
/// other bundles from loading.
pub fn load_bundle_dir_with_tokens(
    dir: &Path,
    tokens: &HashMap<String, String>,
) -> BundleScanResult {
    let path_str = dir.display().to_string();
    match load_bundle_dir_inner(dir, &path_str, tokens) {
        Ok(bundle) => BundleScanResult::Ok(bundle),
        Err(e) => BundleScanResult::Err(e),
    }
}

/// Validate a runtime-registered SVG layer against an existing widget type definition.
///
/// This enforces the same structural checks used by startup bundle loading:
/// token substitution, SVG parse validation, and binding target resolution.
///
/// Returns the resolved SVG bytes (post token substitution) on success.
///
///: Runtime Widget SVG Registration.
pub fn validate_runtime_svg_registration(
    definition: &WidgetDefinition,
    widget_type_id: &str,
    svg_filename: &str,
    svg_bytes: &[u8],
    tokens: &HashMap<String, String>,
) -> Result<Vec<u8>, BundleError> {
    let path_str = format!("runtime:{widget_type_id}");
    if definition.id != widget_type_id {
        return Err(BundleError::BindingUnresolvable {
            path: path_str,
            detail: format!(
                "runtime registration widget_type_id '{widget_type_id}' does not match definition id '{}'",
                definition.id
            ),
        });
    }

    let layer = definition
        .layers
        .iter()
        .find(|l| l.svg_file == svg_filename)
        .ok_or_else(|| BundleError::BindingUnresolvable {
            path: format!("runtime:{widget_type_id}"),
            detail: format!(
                "runtime registration references unknown svg_filename '{svg_filename}' for widget type '{widget_type_id}'"
            ),
        })?;

    validate_svg_layer(&path_str, svg_filename, svg_bytes, tokens, &layer.bindings)
}

/// Load a bundle from in-memory files (`(filename, bytes)`), e.g. bundles
/// embedded in the executable. Same validation as [`load_bundle_dir_with_tokens`];
/// `label` stands in for the directory path in error messages.
pub fn load_bundle_from_files(
    label: &str,
    files: &[(&str, &[u8])],
    tokens: &HashMap<String, String>,
) -> BundleScanResult {
    let read = |name: &str| {
        files
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, b)| b.to_vec())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
    };
    match load_bundle_inner(&read, label, tokens, WidgetBundleOrigin::embedded(label)) {
        Ok(bundle) => BundleScanResult::Ok(bundle),
        Err(e) => BundleScanResult::Err(e),
    }
}

fn load_bundle_dir_inner(
    dir: &Path,
    path_str: &str,
    tokens: &HashMap<String, String>,
) -> Result<LoadedBundle, BundleError> {
    let read = |name: &str| {
        let limit = if name == "widget.toml" {
            crate::MAX_BUNDLE_MANIFEST_BYTES
        } else {
            crate::MAX_BUNDLE_SVG_BYTES
        };
        crate::v2_loader::read_bundle_file_checked(dir, name, limit)
    };
    load_bundle_inner(&read, path_str, tokens, WidgetBundleOrigin::directory(dir))
}

fn load_bundle_inner(
    read: &dyn Fn(&str) -> std::io::Result<Vec<u8>>,
    path_str: &str,
    tokens: &HashMap<String, String>,
    origin: WidgetBundleOrigin,
) -> Result<LoadedBundle, BundleError> {
    // Steps 1-2: Read and parse widget.toml.
    let manifest_bytes = read("widget.toml").map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BundleError::NoManifest {
                path: path_str.to_string(),
            }
        } else {
            BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!("cannot read widget.toml: {e}"),
            }
        }
    })?;
    let toml_str = String::from_utf8(manifest_bytes).map_err(|e| BundleError::InvalidManifest {
        path: path_str.to_string(),
        detail: format!("cannot read widget.toml: {e}"),
    })?;

    let raw: RawManifest = toml::from_str(&toml_str).map_err(|e| BundleError::InvalidManifest {
        path: path_str.to_string(),
        detail: format!("TOML parse error: {e}"),
    })?;

    // Step 3: Validate required manifest fields.
    let name = raw
        .name
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "missing required field 'name'".to_string(),
        })?;

    // Step 3a: Validate widget type id format: [a-z][a-z0-9-]*
    if !is_valid_widget_type_id(name) {
        return Err(BundleError::InvalidName {
            path: path_str.to_string(),
            name: name.to_string(),
        });
    }

    let version = raw
        .version
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "missing required field 'version'".to_string(),
        })?;

    let description = raw.description.as_deref().unwrap_or("").to_string();

    // Step 4: Parse parameter schema (bounded).
    if raw.parameter_schema.len() > crate::MAX_BUNDLE_PARAMS {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: format!(
                "parameter_schema has {} entries, exceeding limit {}",
                raw.parameter_schema.len(),
                crate::MAX_BUNDLE_PARAMS
            ),
        });
    }
    let parameter_schema = parse_parameter_schema(&raw.parameter_schema, tokens, path_str, name)?;

    // Build a set of parameter names for binding validation.
    let param_names: HashSet<&str> = parameter_schema.iter().map(|p| p.name.as_str()).collect();
    // Build a map from param name to type for mapping validation.
    let param_types: HashMap<&str, WidgetParamType> = parameter_schema
        .iter()
        .map(|p| (p.name.as_str(), p.param_type))
        .collect();
    // Build a map from param name to enum_allowed_values for discrete binding validation.
    let param_enum_values: HashMap<&str, &[String]> = parameter_schema
        .iter()
        .map(|p| {
            let allowed: &[String] = p
                .constraints
                .as_ref()
                .map(|c| c.enum_allowed_values.as_slice())
                .unwrap_or(&[]);
            (p.name.as_str(), allowed)
        })
        .collect();
    let binding_validation_context = BindingValidationContext {
        param_names: &param_names,
        param_types: &param_types,
        param_enum_values: &param_enum_values,
        tokens,
    };

    // Step 5: Parse optional runtime hover behavior.
    let hover_behavior = parse_hover_behavior(
        raw.hover_behavior.as_ref(),
        &parameter_schema,
        tokens,
        path_str,
    )?;

    // Step 6: Validate layer counts, view_box, SVG files, and GPU layers.
    // Note: v1 manifests without `view_box` may omit layers (schema-only test manifests);
    // v2 bundles declaring `view_box` must declare at least one SVG or GPU layer.
    let total_layers = raw.layers.len() + raw.gpu_layers.len();
    if total_layers == 0 && raw.view_box.is_some() {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "bundle with view_box must declare at least one SVG or GPU layer".into(),
        });
    }
    if total_layers > crate::MAX_BUNDLE_LAYERS {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: format!(
                "bundle declares {total_layers} layers, exceeding limit {}",
                crate::MAX_BUNDLE_LAYERS
            ),
        });
    }
    let view_box = crate::v2_loader::parse_view_box(raw.view_box, path_str, "bundle")?;
    if raw.layers.is_empty() && !raw.gpu_layers.is_empty() && view_box.is_none() {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "GPU-only bundle (layers = []) requires view_box = [width, height]".into(),
        });
    }
    let mut svg_contents: HashMap<String, Vec<u8>> = HashMap::new();
    let layers = load_layers(
        &raw.layers,
        read,
        path_str,
        &binding_validation_context,
        &mut svg_contents,
    )?;
    if let Some((vw, vh)) = view_box
        && !layers.is_empty()
    {
        for layer in &layers {
            let Some((sw, sh)) = authored_svg_extent(&svg_contents[&layer.svg_file]) else {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!(
                        "hybrid view_box requires finite SVG extent on layer '{}'",
                        layer.svg_file
                    ),
                });
            };
            if (sw - vw).abs() > 1e-3 || (sh - vh).abs() > 1e-3 {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!(
                        "view_box [{vw}, {vh}] does not match SVG '{}' extent [{sw}, {sh}]",
                        layer.svg_file
                    ),
                });
            }
        }
    }
    let gpu_layers = crate::v2_loader::parse_gpu_layers(
        &raw.gpu_layers,
        &param_types,
        tokens,
        path_str,
        "gpu_layers",
    )?;
    let dock = raw
        .dock
        .as_ref()
        .map(|dock| {
            let dock_total = dock.layers.len() + dock.gpu_layers.len();
            if dock_total == 0 {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: "dock needs at least one SVG or GPU layer".into(),
                });
            }
            if dock_total > crate::MAX_BUNDLE_LAYERS {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!(
                        "dock declares {dock_total} layers, exceeding limit {}",
                        crate::MAX_BUNDLE_LAYERS
                    ),
                });
            }
            let default_files: HashSet<_> = layers.iter().map(|l| l.svg_file.as_str()).collect();
            if dock.layers.iter().any(|layer| {
                layer
                    .svg_file
                    .as_deref()
                    .is_some_and(|file| default_files.contains(file))
            }) {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: "dock SVG filenames must differ from the default layers".into(),
                });
            }
            let dock_view_box =
                crate::v2_loader::parse_view_box(dock.view_box, path_str, "dock")?;
            let dock_layers = load_layers(
                &dock.layers,
                read,
                path_str,
                &binding_validation_context,
                &mut svg_contents,
            )?;
            let dock_gpu_layers = crate::v2_loader::parse_gpu_layers(
                &dock.gpu_layers,
                &param_types,
                tokens,
                path_str,
                "dock.gpu_layers",
            )?;
            let mut extent = None;
            for layer in &dock_layers {
                let Some(size) = authored_svg_extent(&svg_contents[&layer.svg_file]) else {
                    return Err(BundleError::SvgParseError {
                        path: path_str.into(),
                        svg_file: layer.svg_file.clone(),
                        detail:
                            "dock SVG needs a finite positive viewBox or explicit width and height"
                                .into(),
                    });
                };
                if extent.is_some_and(|previous| previous != size) {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.to_string(),
                        detail: "dock SVG layers must have the same authored extent".into(),
                    });
                }
                extent = Some(size);
            }
            let (width, height) = match (extent, dock_view_box) {
                (Some((sw, sh)), Some((vw, vh))) => {
                    if (sw - vw).abs() > 1e-3 || (sh - vh).abs() > 1e-3 {
                        return Err(BundleError::InvalidManifest {
                            path: path_str.to_string(),
                            detail: format!(
                                "dock view_box [{vw}, {vh}] does not match dock SVG extent [{sw}, {sh}]"
                            ),
                        });
                    }
                    (sw, sh)
                }
                (Some(s), None) | (None, Some(s)) => s,
                (None, None) => {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.to_string(),
                        detail: "GPU-only dock presentation requires dock.view_box = [width, height]"
                            .into(),
                    });
                }
            };
            Ok(LoadedDockPresentation {
                layers: dock_layers,
                gpu_layers: dock_gpu_layers,
                width,
                height,
                hover_behavior: parse_hover_behavior(
                    dock.hover_behavior.as_ref(),
                    &parameter_schema,
                    tokens,
                    path_str,
                )?,
            })
        })
        .transpose()?;

    // Step 7: Build the unchanged default WidgetDefinition. Dock metadata is
    // a loading catalog entry, not another widget or an agent-upload target.
    let contention_policy =
        parse_contention_policy(raw.default_contention_policy.as_deref(), path_str)?;
    let rendering_policy =
        parse_rendering_policy(raw.default_rendering_policy.as_deref(), path_str)?;

    let default_geometry = GeometryPolicy::Relative {
        x_pct: 0.0,
        y_pct: 0.0,
        width_pct: 1.0,
        height_pct: 1.0,
    };

    let definition = WidgetDefinition {
        id: name.to_string(),
        name: name.to_string(),
        description,
        parameter_schema,
        layers,
        gpu_layers,
        view_box,
        default_geometry_policy: default_geometry,
        default_rendering_policy: rendering_policy,
        default_contention_policy: contention_policy,
        max_publishers: WidgetDefinition::default_max_publishers(),
        ephemeral: false,
        hover_behavior,
    };

    tracing::debug!(
        widget_name = definition.id,
        version = version,
        svg_files = svg_contents.len(),
        "widget bundle loaded successfully"
    );

    Ok(LoadedBundle {
        definition,
        svg_contents,
        dock,
        origin,
    })
}

fn load_layers(
    raw_layers: &[crate::manifest::RawLayer],
    read: &dyn Fn(&str) -> std::io::Result<Vec<u8>>,
    path_str: &str,
    context: &BindingValidationContext<'_>,
    svg_contents: &mut HashMap<String, Vec<u8>>,
) -> Result<Vec<WidgetSvgLayer>, BundleError> {
    let mut layers = Vec::with_capacity(raw_layers.len());
    for raw_layer in raw_layers {
        let svg_file = raw_layer
            .svg_file
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: "a layer entry is missing required field 'svg_file'".to_string(),
            })?;

        // Step 5a/5b: Read the SVG (missing file is a distinct error).
        let svg_bytes = read(svg_file).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => BundleError::MissingSvg {
                path: path_str.to_string(),
                svg_file: svg_file.to_string(),
            },
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput => {
                BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!("invalid svg_file '{svg_file}': {e}"),
                }
            }
            _ => BundleError::SvgParseError {
                path: path_str.to_string(),
                svg_file: svg_file.to_string(),
                detail: format!("cannot read file: {e}"),
            },
        })?;
        // Step 5b-post/5c/5d: validate SVG + binding targets.
        let (resolved_svg, bindings) = validate_svg_layer_and_manifest_bindings(
            path_str,
            svg_file,
            &svg_bytes,
            context.tokens,
            &raw_layer.bindings,
            context,
        )?;

        // Store the resolved SVG text (post-substitution) as bytes.
        svg_contents.insert(svg_file.to_string(), resolved_svg);
        layers.push(WidgetSvgLayer {
            svg_file: svg_file.to_string(),
            bindings,
        });
    }

    Ok(layers)
}

/// Unlike the resource parser's clamped raster estimate, eligibility needs
/// explicit, finite authored dimensions; never default an unknown height.
pub fn authored_svg_extent(bytes: &[u8]) -> Option<(f32, f32)> {
    use quick_xml::{Reader, XmlVersion, events::Event};
    let number = |text: &str| {
        text.trim()
            .strip_suffix("px")
            .unwrap_or(text.trim())
            .parse::<f32>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.0)
    };
    let mut reader = Reader::from_reader(bytes);
    let mut version = XmlVersion::Implicit1_0;
    loop {
        match reader.read_event().ok()? {
            Event::Decl(declaration) => version = declaration.xml_version().ok()?,
            Event::Start(root) | Event::Empty(root) => {
                let mut width = None;
                let mut height = None;
                let mut view_box = None;
                for attribute in root.attributes() {
                    let attribute = attribute.ok()?;
                    let value = attribute
                        .decoded_and_normalized_value(version, reader.decoder())
                        .ok()?;
                    match attribute.key.as_ref() {
                        b"viewBox" => view_box = Some(value.into_owned()),
                        b"width" => width = number(&value),
                        b"height" => height = number(&value),
                        _ => {}
                    }
                }
                return if let Some(view_box) = view_box {
                    let values: Vec<_> = view_box
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .filter(|s| !s.is_empty())
                        .map(str::parse::<f32>)
                        .collect::<Result<_, _>>()
                        .ok()?;
                    if values.len() == 4
                        && values.iter().all(|n| n.is_finite())
                        && values[2] > 0.0
                        && values[3] > 0.0
                    {
                        Some((values[2], values[3]))
                    } else {
                        None
                    }
                } else {
                    width.zip(height)
                };
            }
            Event::Eof => return None,
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_svg_layer_and_manifest_bindings(
    path_str: &str,
    svg_file: &str,
    svg_bytes: &[u8],
    tokens: &HashMap<String, String>,
    raw_bindings: &[RawBinding],
    binding_validation_context: &BindingValidationContext<'_>,
) -> Result<(Vec<u8>, Vec<WidgetBinding>), BundleError> {
    let resolved_svg = validate_svg_layer(path_str, svg_file, svg_bytes, tokens, &[])?;

    let svg_text = std::str::from_utf8(&resolved_svg).map_err(|e| BundleError::SvgParseError {
        path: path_str.to_string(),
        svg_file: svg_file.to_string(),
        detail: format!("file is not valid UTF-8: {e}"),
    })?;

    let element_ids =
        collect_svg_element_ids(svg_text).map_err(|e| BundleError::SvgParseError {
            path: path_str.to_string(),
            svg_file: svg_file.to_string(),
            detail: e,
        })?;

    let bindings = resolve_bindings(
        raw_bindings,
        svg_file,
        &element_ids,
        binding_validation_context,
        path_str,
    )?;

    Ok((resolved_svg, bindings))
}

struct BindingValidationContext<'a> {
    param_names: &'a HashSet<&'a str>,
    param_types: &'a HashMap<&'a str, WidgetParamType>,
    param_enum_values: &'a HashMap<&'a str, &'a [String]>,
    tokens: &'a HashMap<String, String>,
}

fn validate_svg_layer(
    path_str: &str,
    svg_file: &str,
    svg_bytes: &[u8],
    tokens: &HashMap<String, String>,
    expected_bindings: &[WidgetBinding],
) -> Result<Vec<u8>, BundleError> {
    let svg_text = std::str::from_utf8(svg_bytes).map_err(|e| BundleError::SvgParseError {
        path: path_str.to_string(),
        svg_file: svg_file.to_string(),
        detail: format!("file is not valid UTF-8: {e}"),
    })?;

    let svg_text_resolved = resolve_token_placeholders(svg_text, tokens).map_err(|key| {
        BundleError::UnresolvedToken {
            path: path_str.to_string(),
            svg_file: svg_file.to_string(),
            token_key: key,
        }
    })?;
    let svg_text = svg_text_resolved.as_str();

    parse_svg_dimensions(svg_text).map_err(|e| BundleError::SvgParseError {
        path: path_str.to_string(),
        svg_file: svg_file.to_string(),
        detail: e.to_string(),
    })?;

    if !expected_bindings.is_empty() {
        let element_ids =
            collect_svg_element_ids(svg_text).map_err(|e| BundleError::SvgParseError {
                path: path_str.to_string(),
                svg_file: svg_file.to_string(),
                detail: e,
            })?;
        for binding in expected_bindings {
            if !element_ids.contains(&binding.target_element) {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': runtime SVG missing bound target element id '{}'",
                        binding.target_element
                    ),
                });
            }
        }
    }

    Ok(svg_text.as_bytes().to_vec())
}

// ─── Parameter schema parsing ─────────────────────────────────────────────────

fn parse_parameter_schema(
    raw: &[RawParameterDeclaration],
    tokens: &HashMap<String, String>,
    path_str: &str,
    bundle_name: &str,
) -> Result<Vec<WidgetParameterDeclaration>, BundleError> {
    let mut params = Vec::new();
    for raw_param in raw {
        let name = raw_param
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: "parameter_schema entry missing required field 'name'".to_string(),
            })?;

        let type_str = raw_param
            .param_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!("parameter '{name}' missing required field 'type'"),
            })?;

        let param_type = parse_param_type(type_str).ok_or_else(|| {
            BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!(
                    "parameter '{name}': unknown type '{type_str}' (must be f32, string, color, enum, deadline, f32_series, or items)"
                ),
            }
        })?;

        let mut default_value = parse_default_value(
            raw_param.default.as_ref(),
            param_type,
            name,
            tokens,
            path_str,
        )?;

        if let Some(c) = raw_param.constraints.as_ref() {
            crate::v2_loader::validate_v2_constraints(param_type, c, name, path_str)?;
        }
        let constraints = raw_param.constraints.as_ref().map(|c| {
            let mut wc = WidgetParamConstraints::default();
            if let Some(v) = c.f32_min {
                wc.f32_min = Some(v as f32);
            }
            if let Some(v) = c.f32_max {
                wc.f32_max = Some(v as f32);
            }
            if let Some(v) = c.string_max_bytes {
                wc.string_max_bytes = Some(v);
            }
            if !c.enum_allowed_values.is_empty() {
                wc.enum_allowed_values = c.enum_allowed_values.clone();
            }
            wc.f32_integer = c.f32_integer;
            wc.deadline_counts_up = c.deadline_counts.as_deref() == Some("up");
            wc.series_max_len = c.series_max_len;
            wc.items_max_len = c.items_max_len;
            wc.item_label_max_bytes = c.item_label_max_bytes;
            wc.item_value_min = c.item_value_min.map(|v| v as f32);
            wc.item_value_max = c.item_value_max.map(|v| v as f32);
            wc.item_allowed_states = c.item_allowed_states.clone();
            wc
        });
        if let Some(counts) = raw_param
            .constraints
            .as_ref()
            .and_then(|c| c.deadline_counts.as_deref())
            && (param_type != WidgetParamType::Deadline || !matches!(counts, "up" | "down"))
        {
            return Err(BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!(
                    "bundle '{bundle_name}', parameter '{name}': deadline_counts must be \"up\" or \"down\" on a deadline"
                ),
            });
        }
        if let Some(c) = raw_param.constraints.as_ref().filter(|c| c.f32_integer) {
            let default = match &default_value {
                tze_hud_scene::WidgetParameterValue::F32(v) => Some(f64::from(*v)),
                _ => None,
            };
            let whole = |v: Option<f64>| v.is_none_or(|v| v.is_finite() && v.fract() == 0.0);
            if param_type != WidgetParamType::F32
                || !whole(c.f32_min)
                || !whole(c.f32_max)
                || !whole(default)
            {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!(
                        "bundle '{bundle_name}', parameter '{name}': f32_integer needs an f32 with whole bounds and default"
                    ),
                });
            }
        }

        let audience = match raw_param.audience.as_deref().unwrap_or("model") {
            "model" => tze_hud_scene::WidgetParamAudience::Model,
            "owner" => tze_hud_scene::WidgetParamAudience::Owner,
            "runtime" => tze_hud_scene::WidgetParamAudience::Runtime,
            value => {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!(
                        "bundle '{bundle_name}', parameter '{name}': unknown audience '{value}' (must be model, owner, or runtime)"
                    ),
                });
            }
        };
        let decl = WidgetParameterDeclaration {
            name: name.to_string(),
            audience,
            param_type,
            default_value: default_value.clone(),
            constraints,
        };
        if matches!(
            param_type,
            WidgetParamType::F32Series | WidgetParamType::Items
        ) && let Err(e) = tze_hud_scene::SceneGraph::validate_widget_param_value(
            bundle_name,
            name,
            &decl,
            &mut default_value,
        ) {
            return Err(BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!("bundle '{bundle_name}', parameter '{name}' default invalid: {e}"),
            });
        }
        params.push(decl);
    }
    Ok(params)
}

fn parse_param_type(s: &str) -> Option<WidgetParamType> {
    match s {
        "deadline" => Some(WidgetParamType::Deadline),
        "f32" => Some(WidgetParamType::F32),
        "string" => Some(WidgetParamType::String),
        "color" => Some(WidgetParamType::Color),
        "enum" => Some(WidgetParamType::Enum),
        "f32_series" => Some(WidgetParamType::F32Series),
        "items" => Some(WidgetParamType::Items),
        _ => None,
    }
}

fn parse_default_value(
    raw: Option<&toml::Value>,
    param_type: WidgetParamType,
    name: &str,
    tokens: &HashMap<String, String>,
    path_str: &str,
) -> Result<WidgetParameterValue, BundleError> {
    let raw = raw.ok_or_else(|| BundleError::InvalidManifest {
        path: path_str.to_string(),
        detail: format!("parameter '{name}' missing required field 'default'"),
    })?;

    let type_err = || BundleError::InvalidManifest {
        path: path_str.to_string(),
        detail: format!(
            "parameter '{name}': 'default' value type mismatch for type {param_type:?}"
        ),
    };

    match param_type {
        WidgetParamType::Deadline => {
            let ms = raw.as_integer().filter(|ms| (0..=tze_hud_scene::WidgetDeadline::MAX_MS).contains(ms))
                .ok_or_else(|| BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!("parameter '{name}': default must be deadline<=24h (integer milliseconds 0..86400000)"),
                })?;
            Ok(WidgetParameterValue::Deadline(
                tze_hud_scene::WidgetDeadline::relative(ms),
            ))
        }
        WidgetParamType::F32 => {
            let v = match raw {
                toml::Value::Float(f) => *f as f32,
                toml::Value::Integer(i) => *i as f32,
                _ => return Err(type_err()),
            };
            Ok(WidgetParameterValue::F32(v))
        }
        WidgetParamType::String => {
            let s = raw.as_str().ok_or_else(type_err)?;
            Ok(WidgetParameterValue::String(s.to_string()))
        }
        WidgetParamType::Color => {
            // A string default is a `#RRGGBB[AA]` literal or a design-token
            // placeholder, so the default follows the theme.
            if let Some(text) = raw.as_str() {
                let resolved = resolve_manifest_tokens(text, tokens, path_str)?;
                return parse_hex_color(&resolved)
                    .map(WidgetParameterValue::Color)
                    .ok_or_else(|| BundleError::InvalidManifest {
                        path: path_str.to_string(),
                        detail: format!(
                            "parameter '{name}': color default {text:?} resolved to {resolved:?}, not #RRGGBB or #RRGGBBAA"
                        ),
                    });
            }
            // Otherwise expect an array of 4 integers [r, g, b, a].
            let arr = raw.as_array().ok_or_else(type_err)?;
            if arr.len() != 4 {
                return Err(BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!(
                        "parameter '{name}': color default must be [r, g, b, a] (4 integers)"
                    ),
                });
            }
            let mut components = [0u8; 4];
            for (i, v) in arr.iter().enumerate() {
                let int = v.as_integer().ok_or_else(|| BundleError::InvalidManifest {
                    path: path_str.to_string(),
                    detail: format!("parameter '{name}': color component {i} must be an integer"),
                })?;
                if !(0..=255).contains(&int) {
                    return Err(BundleError::InvalidManifest {
                        path: path_str.to_string(),
                        detail: format!(
                            "parameter '{name}': color component {i} value {int} out of range [0, 255]"
                        ),
                    });
                }
                components[i] = int as u8;
            }
            // WidgetParameterValue::Color uses Rgba with f32 [0.0, 1.0] components.
            use tze_hud_scene::types::Rgba;
            Ok(WidgetParameterValue::Color(Rgba::new(
                components[0] as f32 / 255.0,
                components[1] as f32 / 255.0,
                components[2] as f32 / 255.0,
                components[3] as f32 / 255.0,
            )))
        }
        WidgetParamType::Enum => {
            let s = raw.as_str().ok_or_else(type_err)?;
            Ok(WidgetParameterValue::Enum(s.to_string()))
        }
        WidgetParamType::F32Series => {
            crate::v2_loader::parse_f32_series_default(raw, name, path_str)
        }
        WidgetParamType::Items => crate::v2_loader::parse_items_default(raw, name, path_str),
    }
}

fn parse_hover_behavior(
    raw: Option<&RawHoverBehavior>,
    parameter_schema: &[WidgetParameterDeclaration],
    tokens: &HashMap<String, String>,
    path_str: &str,
) -> Result<Option<WidgetHoverBehavior>, BundleError> {
    let Some(raw) = raw else {
        return Ok(None);
    };

    let trigger_rect_raw =
        raw.trigger_rect
            .as_ref()
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: "hover_behavior is missing required table 'trigger_rect'".to_string(),
            })?;
    let trigger_rect = parse_normalized_rect(trigger_rect_raw, tokens, path_str)?;

    let visibility_param = raw
        .visibility_param
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "hover_behavior is missing required field 'visibility_param'".to_string(),
        })?;

    let decl = parameter_schema
        .iter()
        .find(|p| p.name == visibility_param)
        .ok_or_else(|| BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: format!(
                "hover_behavior.visibility_param '{visibility_param}' is not in parameter_schema"
            ),
        })?;
    if decl.param_type != WidgetParamType::F32 {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: format!(
                "hover_behavior.visibility_param '{visibility_param}' must be type 'f32', got {:?}",
                decl.param_type
            ),
        });
    }

    let delay = resolve_number(raw.delay_ms.as_ref(), 3_000.0, tokens, path_str)?;
    if !(0.0..=f64::from(u32::MAX)).contains(&delay) || delay.fract() != 0.0 {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "hover_behavior.delay_ms must be a nonnegative u32".to_string(),
        });
    }
    let delay_ms = delay as u32;
    let hidden_value = raw.hidden_value.unwrap_or(0.0);
    let visible_value = raw.visible_value.unwrap_or(1.0);
    if !hidden_value.is_finite() || !visible_value.is_finite() {
        return Err(BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "hover_behavior hidden_value/visible_value must be finite f32".to_string(),
        });
    }

    Ok(Some(WidgetHoverBehavior {
        trigger_rect,
        delay_ms,
        visibility_param: visibility_param.to_string(),
        hidden_value,
        visible_value,
    }))
}

pub(crate) fn parse_normalized_rect(
    raw: &RawNormalizedRect,
    tokens: &HashMap<String, String>,
    path_str: &str,
) -> Result<WidgetNormalizedRect, BundleError> {
    let component = |value: &Option<RawNumber>, name: &str| {
        let value = value
            .as_ref()
            .ok_or_else(|| invalid_hover_rect(path_str, &format!("{name} missing")))?;
        resolve_number(Some(value), 0.0, tokens, path_str).map(|v| v as f32)
    };
    let x_pct = component(&raw.x_pct, "x_pct")?;
    let y_pct = component(&raw.y_pct, "y_pct")?;
    let width_pct = component(&raw.width_pct, "width_pct")?;
    let height_pct = component(&raw.height_pct, "height_pct")?;

    let all = [x_pct, y_pct, width_pct, height_pct];
    if all.iter().any(|v| !v.is_finite()) {
        return Err(invalid_hover_rect(
            path_str,
            "all values must be finite f32",
        ));
    }
    if x_pct < 0.0 || y_pct < 0.0 || width_pct <= 0.0 || height_pct <= 0.0 {
        return Err(invalid_hover_rect(
            path_str,
            "x_pct/y_pct must be >= 0 and width_pct/height_pct must be > 0",
        ));
    }
    if x_pct + width_pct > 1.0 || y_pct + height_pct > 1.0 {
        return Err(invalid_hover_rect(
            path_str,
            "trigger_rect must stay within normalized [0,1] bounds",
        ));
    }

    Ok(WidgetNormalizedRect {
        x_pct,
        y_pct,
        width_pct,
        height_pct,
    })
}

fn invalid_hover_rect(path_str: &str, detail: &str) -> BundleError {
    BundleError::InvalidManifest {
        path: path_str.to_string(),
        detail: format!("hover_behavior.trigger_rect invalid: {detail}"),
    }
}

// ─── Binding resolution ────────────────────────────────────────────────────────

/// Resolve and validate all bindings for a single layer.
///
fn resolve_bindings(
    raw_bindings: &[RawBinding],
    svg_file: &str,
    element_ids: &HashSet<String>,
    context: &BindingValidationContext<'_>,
    path_str: &str,
) -> Result<Vec<WidgetBinding>, BundleError> {
    let BindingValidationContext {
        param_names,
        param_types,
        tokens,
        ..
    } = context;
    let mut bindings = Vec::new();

    for raw_b in raw_bindings {
        let param = raw_b
            .param
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!("layer '{svg_file}': binding missing required field 'param'"),
            })?;

        let target_element = raw_b
            .target_element
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': binding for param '{param}' missing 'target_element'"
                ),
            })?;

        let target_attribute = raw_b
            .target_attribute
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': binding for param '{param}' missing 'target_attribute'"
                ),
            })?;

        let mapping_str = raw_b
            .mapping
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BundleError::InvalidManifest {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': binding for param '{param}' missing 'mapping'"
                ),
            })?;

        // Validate: param name must exist in the parameter schema.
        if !param_names.contains(param) {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': binding references nonexistent parameter '{param}'"
                ),
            });
        }

        // Validate: target_element must exist in the SVG (except for text-content,
        // where any element with an id is valid — we still require the element exists).
        if !element_ids.contains(target_element) {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': binding references nonexistent SVG element id '{target_element}'"
                ),
            });
        }

        let param_type = *param_types.get(param).unwrap(); // checked above
        if param_type == WidgetParamType::Deadline && target_attribute != "text-content" {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': deadline param '{param}' must target text-content"
                ),
            });
        }
        if mapping_str == "threshold" && raw_b.stops.is_empty() && target_attribute != "opacity" {
            return Err(BundleError::BindingUnresolvable {
                path: path_str.to_string(),
                detail: format!(
                    "layer '{svg_file}': threshold binding '{param}' must target opacity"
                ),
            });
        }

        // Validate and parse the mapping.
        let mut mapping =
            parse_binding_mapping(mapping_str, raw_b, param, svg_file, path_str, context)?;
        // Discrete values may name design tokens (e.g. a status color),
        // resolved once here, like SVG placeholders.
        if let WidgetBindingMapping::Discrete { value_map } = &mut mapping {
            for value in value_map.values_mut() {
                *value = resolve_manifest_tokens(value, tokens, path_str)?;
            }
        }

        bindings.push(WidgetBinding {
            param: param.to_string(),
            target_element: target_element.to_string(),
            target_attribute: target_attribute.to_string(),
            mapping,
        });
    }

    Ok(bindings)
}

/// Parse and validate a binding mapping.
///
/// Validates that the mapping type is compatible with the parameter type:
/// - `linear` is only valid for f32 parameters.
/// - `direct` is valid for string and color parameters.
/// - `discrete` is only valid for enum parameters.
///
/// For `discrete` mappings, also validates that `value_map` exactly covers
/// `enum_allowed_values`: every allowed enum value must have an entry, and no
/// extra entries beyond the allowed values may be present.
fn parse_binding_mapping(
    mapping_str: &str,
    raw_b: &RawBinding,
    param: &str,
    svg_file: &str,
    path_str: &str,
    context: &BindingValidationContext<'_>,
) -> Result<WidgetBindingMapping, BundleError> {
    let param_type = context.param_types[param];
    let enum_allowed = context.param_enum_values[param];
    let tokens = context.tokens;
    match mapping_str {
        "threshold" => {
            if !raw_b.stops.is_empty() || raw_b.below.is_some() {
                let raw_below = raw_b.below.as_ref().ok_or_else(|| {
                    BundleError::BindingUnresolvable {
                        path: path_str.to_string(),
                        detail: format!(
                            "layer '{svg_file}': multi-stop threshold '{param}' requires 'below'"
                        ),
                    }
                })?;
                let series_reduce = match (param_type, raw_b.series_reduce.as_deref()) {
                    (WidgetParamType::F32, None) => None,
                    (WidgetParamType::F32Series, Some(r)) => Some(
                        crate::v2_loader::parse_series_reduce(r, path_str, svg_file)?,
                    ),
                    _ => {
                        return Err(BundleError::BindingUnresolvable {
                            path: path_str.to_string(),
                            detail: format!(
                                "layer '{svg_file}': multi-stop threshold '{param}' needs f32 or f32_series with series_reduce"
                            ),
                        });
                    }
                };
                let (below, stops) = crate::v2_loader::parse_threshold_stops(
                    &raw_b.stops,
                    raw_below,
                    tokens,
                    path_str,
                    svg_file,
                )?;
                return Ok(WidgetBindingMapping::ThresholdStops {
                    below,
                    stops,
                    series_reduce,
                });
            }
            let threshold = raw_b
                .threshold
                .filter(|n| n.is_finite() && n.abs() <= f64::from(f32::MAX));
            let below = resolve_number(raw_b.attr_min.as_ref(), 0.0, tokens, path_str)?;
            let at_or_above = resolve_number(raw_b.attr_max.as_ref(), 1.0, tokens, path_str)?;
            if param_type != WidgetParamType::F32
                || threshold.is_none()
                || ![below, at_or_above]
                    .iter()
                    .all(|n| n.is_finite() && (0.0..=1.0).contains(n))
            {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': threshold binding '{param}' needs an f32 param, finite threshold, and opacity outputs in 0..1"
                    ),
                });
            }
            Ok(WidgetBindingMapping::Threshold {
                threshold: threshold.unwrap() as f32,
                below: below as f32,
                at_or_above: at_or_above as f32,
            })
        }
        "format" => {
            if !matches!(
                param_type,
                WidgetParamType::F32 | WidgetParamType::F32Series
            ) {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': format binding '{param}' requires f32 or f32_series"
                    ),
                });
            }
            let spec = crate::v2_loader::parse_format_spec(
                param_type,
                raw_b.scale,
                raw_b.offset,
                raw_b.series_reduce.as_deref(),
                raw_b.format.as_deref(),
                raw_b.prefix.as_deref(),
                raw_b.suffix.as_deref(),
                raw_b.empty_text.as_deref(),
                path_str,
                svg_file,
            )?;
            Ok(WidgetBindingMapping::Formatted(spec))
        }
        "linear" => {
            if param_type != WidgetParamType::F32 {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': binding param '{param}' uses 'linear' mapping but type is {param_type:?} (linear is only valid for f32)"
                    ),
                });
            }
            let attr_min = resolve_number(raw_b.attr_min.as_ref(), 0.0, tokens, path_str)? as f32;
            let attr_max = resolve_number(raw_b.attr_max.as_ref(), 1.0, tokens, path_str)? as f32;
            Ok(WidgetBindingMapping::Linear { attr_min, attr_max })
        }
        "direct" => {
            if !matches!(
                param_type,
                WidgetParamType::String | WidgetParamType::Color | WidgetParamType::Deadline
            ) {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': binding param '{param}' uses 'direct' mapping but type is {param_type:?} (direct needs string, color, or deadline)"
                    ),
                });
            }
            Ok(WidgetBindingMapping::Direct)
        }
        "discrete" => {
            if param_type != WidgetParamType::Enum {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': binding param '{param}' uses 'discrete' mapping but type is {param_type:?} (discrete is only valid for enum)"
                    ),
                });
            }

            // Validate that value_map covers all enum_allowed_values (no missing entries).
            let missing: Vec<&str> = enum_allowed
                .iter()
                .filter(|v| !raw_b.value_map.contains_key(v.as_str()))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': discrete binding for param '{param}' is missing value_map entries for enum values: {missing:?}"
                    ),
                });
            }

            // Validate that value_map has no extra entries beyond enum_allowed_values.
            let extra: Vec<&str> = raw_b
                .value_map
                .keys()
                .filter(|k| !enum_allowed.contains(*k))
                .map(String::as_str)
                .collect();
            if !extra.is_empty() {
                return Err(BundleError::BindingUnresolvable {
                    path: path_str.to_string(),
                    detail: format!(
                        "layer '{svg_file}': discrete binding for param '{param}' has value_map entries not in enum_allowed_values: {extra:?}"
                    ),
                });
            }

            Ok(WidgetBindingMapping::Discrete {
                value_map: raw_b.value_map.clone(),
            })
        }
        other => Err(BundleError::BindingUnresolvable {
            path: path_str.to_string(),
            detail: format!(
                "layer '{svg_file}': binding param '{param}' has unknown mapping type '{other}'"
            ),
        }),
    }
}

/// Resolve `{{token.key}}` placeholders in a `widget.toml` value.
/// Numeric manifest fields keep their existing numeric form and also accept
/// token placeholders. Resolve after TOML parsing so token values cannot inject
/// manifest syntax; reject non-finite or nonnumeric results before rendering.
fn resolve_number(
    raw: Option<&RawNumber>,
    default: f64,
    tokens: &HashMap<String, String>,
    path_str: &str,
) -> Result<f64, BundleError> {
    let value = match raw {
        None => Some(default),
        Some(RawNumber::Number(number)) => Some(*number),
        Some(RawNumber::Token(text)) if text.contains("{{") => {
            resolve_manifest_tokens(text, tokens, path_str)?
                .parse::<f64>()
                .ok()
        }
        Some(RawNumber::Token(_)) => None,
    };
    value
        .filter(|n| n.is_finite() && n.abs() <= f64::from(f32::MAX))
        .ok_or_else(|| BundleError::InvalidManifest {
            path: path_str.to_string(),
            detail: "numeric binding/hover field needs a finite number or numeric token"
                .to_string(),
        })
}

pub(crate) fn resolve_manifest_tokens(
    text: &str,
    tokens: &HashMap<String, String>,
    path_str: &str,
) -> Result<String, BundleError> {
    resolve_token_placeholders(text, tokens).map_err(|key| BundleError::UnresolvedToken {
        path: path_str.to_string(),
        svg_file: "widget.toml".to_string(),
        token_key: key,
    })
}

/// Parse `#RRGGBB` or `#RRGGBBAA` into a normalized color.
pub(crate) fn parse_hex_color(text: &str) -> Option<tze_hud_scene::types::Rgba> {
    let hex = text.strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    let alpha = if hex.len() == 8 { channel(6)? } else { 255 };
    Some(tze_hud_scene::types::Rgba::new(
        f32::from(channel(0)?) / 255.0,
        f32::from(channel(2)?) / 255.0,
        f32::from(channel(4)?) / 255.0,
        f32::from(alpha) / 255.0,
    ))
}

// ─── Widget type id validation ────────────────────────────────────────────────

/// Returns `true` if `id` conforms to the widget type id format: `[a-z][a-z0-9-]*`.
///
/// The id must:
/// - start with a lowercase ASCII letter (`a`–`z`),
/// - contain only lowercase ASCII letters, ASCII digits, or hyphens (`-`).
///
pub(crate) fn is_valid_widget_type_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        // Must start with a lowercase letter.
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    // Remaining characters must be lowercase letters, digits, or hyphens.
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

// ─── Policy helpers ────────────────────────────────────────────────────────────

fn parse_contention_policy(
    s: Option<&str>,
    _path_str: &str,
) -> Result<ContentionPolicy, BundleError> {
    Ok(match s {
        None | Some("LatestWins") | Some("latest_wins") => ContentionPolicy::LatestWins,
        Some("Stack") | Some("stack") => ContentionPolicy::Stack { max_depth: 8 },
        Some("Replace") | Some("replace") => ContentionPolicy::Replace,
        _ => ContentionPolicy::LatestWins,
    })
}

fn parse_rendering_policy(
    s: Option<&str>,
    _path_str: &str,
) -> Result<RenderingPolicy, BundleError> {
    // Default rendering policy when not specified.
    let _ = s;
    Ok(RenderingPolicy::default())
}

// ─── Token placeholder resolution ────────────────────────────────────────────
// Delegated to `tze_hud_scene::svg_tokens` so the compositor can share the
// same implementation without a circular dependency.

pub(crate) use tze_hud_scene::resolve_token_placeholders;

// ─── Unit tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        is_valid_widget_type_id, resolve_token_placeholders, validate_runtime_svg_registration,
    };
    use std::collections::HashMap;

    #[test]
    fn widget_type_id_accepts_only_lowercase_kebab() {
        for ok in ["a", "gauge", "widget123", "my-widget", "a1b2-c3d4"] {
            assert!(is_valid_widget_type_id(ok), "{ok:?} should be valid");
        }
        for bad in [
            "", "1gauge", "-gauge", "Gauge", "my-Gauge", "my gauge", "my_gauge", "my.gauge",
            "my/gauge",
        ] {
            assert!(!is_valid_widget_type_id(bad), "{bad:?} should be invalid");
        }
    }

    fn token_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// (case, tokens, input, expected output). Covers prefixed and bare forms,
    /// escapes, XML-comment skipping, no recursive substitution, and every
    /// near-miss that must pass through verbatim instead of erroring.
    #[test]
    fn placeholder_resolution_table() {
        type Case = (
            &'static str,
            &'static [(&'static str, &'static str)],
            &'static str,
            &'static str,
        );
        let cases: &[Case] = &[
            (
                "prefixed",
                &[("color.primary", "#f00")],
                "{{token.color.primary}}",
                "#f00",
            ),
            (
                "bare",
                &[("color.primary", "#f00")],
                "{{color.primary}}",
                "#f00",
            ),
            (
                "multiple, mixed forms",
                &[("fg", "white"), ("bg", "black")],
                r#"<t fill="{{fg}}" stroke="{{token.bg}}"/>"#,
                r#"<t fill="white" stroke="black"/>"#,
            ),
            (
                "inside style block",
                &[("c.a", "blue")],
                "<style>.x { fill: {{c.a}}; }</style>",
                "<style>.x { fill: blue; }</style>",
            ),
            (
                "no recursive substitution",
                &[("a", "{{token.b}}"), ("b", "BAD")],
                "{{token.a}}",
                "{{token.b}}",
            ),
            (
                "underscore allowed after first segment",
                &[("color.text_primary", "#0f0")],
                "{{token.color.text_primary}}",
                "#0f0",
            ),
            (
                "non-ascii preserved",
                &[("c", "red")],
                "<!-- caf\u{e9} -->{{c}}",
                "<!-- caf\u{e9} -->red",
            ),
            (
                "escaped braces become literals",
                &[],
                r"\{\{ x \}\}",
                "{{ x }}",
            ),
            (
                "whitespace inside braces",
                &[("k", "BAD")],
                "{{ token.k }}",
                "{{ token.k }}",
            ),
            ("empty braces", &[], "{{}}", "{{}}"),
            ("unclosed braces", &[], "{{ no close", "{{ no close"),
            (
                "underscore in first segment",
                &[("my_key", "BAD")],
                "{{my_key}}",
                "{{my_key}}",
            ),
            (
                "prefixed invalid key does not fall back to bare",
                &[("token.foo_bar", "BAD")],
                "{{token.foo_bar}}",
                "{{token.foo_bar}}",
            ),
            (
                "comment skipped, live tokens around it resolved",
                &[("fg", "white"), ("bg", "black")],
                "{{fg}}<!-- {{bg}} -->{{bg}}",
                "white<!-- {{bg}} -->black",
            ),
            (
                "multi-line comment verbatim",
                &[("k", "BAD")],
                "<!--\n {{token.k}}\n--><r/>",
                "<!--\n {{token.k}}\n--><r/>",
            ),
            (
                "unclosed comment swallows rest",
                &[("k", "BAD")],
                "<!-- {{k}}",
                "<!-- {{k}}",
            ),
            (
                "sequential comments",
                &[("a", "A"), ("b", "B")],
                "<!-- {{a}} --><!-- {{b}} -->",
                "<!-- {{a}} --><!-- {{b}} -->",
            ),
        ];
        for (name, tokens, input, want) in cases {
            let got = resolve_token_placeholders(input, &token_map(tokens))
                .unwrap_or_else(|k| panic!("{name}: unexpected unresolved token {k:?}"));
            assert_eq!(&got, want, "{name}");
        }
    }

    /// A syntactically valid placeholder whose key is absent reports that key
    /// (prefixed or bare form), so authors see which token is missing.
    #[test]
    fn unresolved_placeholder_reports_the_missing_key() {
        for (input, key) in [
            (r#"<rect fill="{{token.missing.key}}"/>"#, "missing.key"),
            ("{{other.key}} stays put", "other.key"),
        ] {
            let err = resolve_token_placeholders(input, &HashMap::new()).unwrap_err();
            assert_eq!(err, key, "{input}");
        }
    }

    #[test]
    fn runtime_registration_validates_same_binding_targets_as_startup() {
        use tze_hud_scene::types::{
            ContentionPolicy, GeometryPolicy, RenderingPolicy, WidgetBinding, WidgetBindingMapping,
            WidgetDefinition, WidgetParamType, WidgetParameterDeclaration, WidgetParameterValue,
            WidgetSvgLayer,
        };

        let def = WidgetDefinition {
            id: "gauge".to_string(),
            name: "Gauge".to_string(),
            description: "runtime test".to_string(),
            parameter_schema: vec![WidgetParameterDeclaration {
                audience: Default::default(),
                name: "level".to_string(),
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: None,
            }],
            layers: vec![WidgetSvgLayer {
                svg_file: "fill.svg".to_string(),
                bindings: vec![WidgetBinding {
                    param: "level".to_string(),
                    target_element: "bar".to_string(),
                    target_attribute: "height".to_string(),
                    mapping: WidgetBindingMapping::Linear {
                        attr_min: 0.0,
                        attr_max: 100.0,
                    },
                }],
            }],
            gpu_layers: vec![],
            view_box: None,
            default_geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.0,
                y_pct: 0.0,
                width_pct: 1.0,
                height_pct: 1.0,
            },
            default_rendering_policy: RenderingPolicy::default(),
            default_contention_policy: ContentionPolicy::LatestWins,
            max_publishers: WidgetDefinition::default_max_publishers(),
            ephemeral: false,
            hover_behavior: None,
        };

        let bad_svg =
            br#"<svg viewBox="0 0 100 100"><rect id="missing-bar" width="10" height="20"/></svg>"#;
        let err =
            validate_runtime_svg_registration(&def, "gauge", "fill.svg", bad_svg, &HashMap::new())
                .expect_err("runtime registration must reject unresolved binding targets");
        assert_eq!(err.wire_code(), "WIDGET_BINDING_UNRESOLVABLE");
    }

    #[test]
    fn runtime_registration_accepts_valid_svg_and_resolves_tokens() {
        use tze_hud_scene::types::{
            ContentionPolicy, GeometryPolicy, RenderingPolicy, WidgetBinding, WidgetBindingMapping,
            WidgetDefinition, WidgetParamType, WidgetParameterDeclaration, WidgetParameterValue,
            WidgetSvgLayer,
        };

        let def = WidgetDefinition {
            id: "status".to_string(),
            name: "Status".to_string(),
            description: "runtime test".to_string(),
            parameter_schema: vec![WidgetParameterDeclaration {
                audience: Default::default(),
                name: "level".to_string(),
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: None,
            }],
            layers: vec![WidgetSvgLayer {
                svg_file: "layer.svg".to_string(),
                bindings: vec![WidgetBinding {
                    param: "level".to_string(),
                    target_element: "bar".to_string(),
                    target_attribute: "height".to_string(),
                    mapping: WidgetBindingMapping::Linear {
                        attr_min: 0.0,
                        attr_max: 100.0,
                    },
                }],
            }],
            gpu_layers: vec![],
            view_box: None,
            default_geometry_policy: GeometryPolicy::Relative {
                x_pct: 0.0,
                y_pct: 0.0,
                width_pct: 1.0,
                height_pct: 1.0,
            },
            default_rendering_policy: RenderingPolicy::default(),
            default_contention_policy: ContentionPolicy::LatestWins,
            max_publishers: WidgetDefinition::default_max_publishers(),
            ephemeral: false,
            hover_behavior: None,
        };

        let svg = br#"<svg viewBox="0 0 100 100"><rect id="bar" fill="{{color.on_surface}}" width="10" height="20"/></svg>"#;
        let tokens = token_map(&[("color.on_surface", "#ffffff")]);
        let resolved = validate_runtime_svg_registration(&def, "status", "layer.svg", svg, &tokens)
            .expect("runtime registration should accept valid compatible SVG");
        let resolved_text = String::from_utf8(resolved).expect("resolved svg must be utf-8");
        assert!(resolved_text.contains("fill=\"#ffffff\""));
    }
}
