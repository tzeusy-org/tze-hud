//! Widget Bundles v2 (`REQ-widget-v2-001`..`009`): showcase bundles, `deny_unknown_fields`,
//! bounded `f32_series`/`items`, GPU-only & hybrid `view_box`, multi-stop thresholds,
//! closed safe formatters, and disk bundle security/size bounds.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tze_hud_scene::{
    WidgetBindingMapping, WidgetFormatSpec, WidgetNumberFormat, WidgetParameterValue,
    WidgetSeriesReduce, WidgetThresholdStop, eval_threshold_stops, format_widget_number,
    reduce_f32_series,
};
use tze_hud_widget::loader::{BundleScanResult, load_bundle_dir, load_bundle_dir_with_tokens};
use tze_hud_widget::svg_bind::bound_widget_svg;
use tze_hud_widget::{MAX_BUNDLE_MANIFEST_BYTES, MAX_BUNDLE_SVG_BYTES};

fn shipped_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/widget_bundles")
        .join(name)
}

fn shipped_tokens() -> HashMap<String, String> {
    tze_hud_config::themes::resolve_config_tokens(&Default::default())
}

fn write_bundle(dir: &Path, name: &str, toml: &str, svgs: &[(&str, &str)]) -> PathBuf {
    let bdir = dir.join(name);
    std::fs::create_dir_all(&bdir).unwrap();
    std::fs::write(bdir.join("widget.toml"), toml).unwrap();
    for (file, body) in svgs {
        std::fs::write(bdir.join(file), body).unwrap();
    }
    bdir
}

#[test]
fn showcase_bundles_load_with_canonical_tokens_and_valid_dock_alternates() {
    let tokens = shipped_tokens();
    let expected = [
        ("sparkline", 240.0 / 72.0, 3usize, 3usize),
        ("segmented-bar", 240.0 / 56.0, 2usize, 2usize),
        ("status-grid", 240.0 / 96.0, 1usize, 1usize),
    ];
    for (name, aspect, standalone_gpu_layers, dock_gpu_layers) in expected {
        // Missing tokens must fail with WIDGET_BUNDLE_UNRESOLVED_TOKEN.
        let BundleScanResult::Err(err) = load_bundle_dir(&shipped_path(name)) else {
            panic!("{name} should require theme tokens");
        };
        assert_eq!(err.wire_code(), "WIDGET_BUNDLE_UNRESOLVED_TOKEN", "{name}");

        let BundleScanResult::Ok(bundle) =
            load_bundle_dir_with_tokens(&shipped_path(name), &tokens)
        else {
            panic!("{name} failed to load with canonical tokens");
        };
        assert!(bundle.definition.layers.is_empty(), "{name} is GPU-only");
        assert_eq!(bundle.definition.gpu_layers.len(), standalone_gpu_layers);
        let got_aspect = bundle.natural_aspect_ratio().expect("aspect");
        assert!(
            (got_aspect - aspect).abs() < 1e-4,
            "{name}: aspect {got_aspect} != {aspect}"
        );
        let dock = bundle.dock.as_ref().expect("dock alternate");
        assert_eq!((dock.width, dock.height), (160.0, 52.0), "{name} dock size");
        assert!(dock.layers.is_empty(), "{name} dock is GPU-only");
        assert_eq!(dock.gpu_layers.len(), dock_gpu_layers);

        // Zero hardcoded hex literals outside comments.
        let raw = std::fs::read_to_string(shipped_path(name).join("widget.toml")).unwrap();
        for line in raw.lines().filter(|l| !l.trim_start().starts_with('#')) {
            for (i, _) in line.match_indices('#') {
                let digits = line[i + 1..]
                    .chars()
                    .take_while(char::is_ascii_hexdigit)
                    .count();
                assert!(
                    !(3..=8).contains(&digits),
                    "{name}: hardcoded hex in {line}"
                );
            }
        }
    }
}

#[test]
fn deny_unknown_fields_rejects_actions_repeater_and_typos() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = shipped_tokens();
    let cases = [
        (
            "with-actions",
            r#"
name = "with-actions"
version = "1.0.0"
view_box = [120, 40]
[[parameter_schema]]
name = "v"
type = "f32_series"
default = []
[[gpu_layers]]
kind = "sparkline"
param = "v"
bounds = { x_pct = 0.0, y_pct = 0.0, width_pct = 1.0, height_pct = 1.0 }
[[actions]]
id = "click"
label = "Click"
"#,
        ),
        (
            "with-repeater",
            r#"
name = "with-repeater"
version = "1.0.0"
view_box = [120, 40]
[[parameter_schema]]
name = "items"
type = "items"
default = []
[[gpu_layers]]
kind = "repeater"
param = "items"
bounds = { x_pct = 0.0, y_pct = 0.0, width_pct = 1.0, height_pct = 1.0 }
"#,
        ),
        (
            "typo-param-field",
            r#"
name = "typo-param-field"
version = "1.0.0"
view_box = [120, 40]
[[parameter_schema]]
name = "v"
type = "f32"
default = 0.5
bogus_key = true
[[gpu_layers]]
kind = "arc"
param = "v"
bounds = { x_pct = 0.0, y_pct = 0.0, width_pct = 1.0, height_pct = 1.0 }
"#,
        ),
    ];
    for (name, toml) in cases {
        let path = write_bundle(dir.path(), name, toml, &[]);
        let BundleScanResult::Err(err) = load_bundle_dir_with_tokens(&path, &tokens) else {
            panic!("{name} should be rejected");
        };
        assert_eq!(
            err.wire_code(),
            "WIDGET_BUNDLE_INVALID_MANIFEST",
            "{name}: {err}"
        );
    }
}

#[test]
fn view_box_rules_for_gpu_only_and_hybrid_bundles() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = shipped_tokens();
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100"><rect id="bg" width="200" height="100" fill="#112233"/></svg>"##;

    // GPU-only without view_box -> rejected.
    let no_vb = write_bundle(
        dir.path(),
        "no-vb",
        r#"
name = "no-vb"
version = "1.0.0"
[[parameter_schema]]
name = "s"
type = "f32_series"
default = []
[[gpu_layers]]
kind = "sparkline"
param = "s"
bounds = { x_pct = 0.0, y_pct = 0.0, width_pct = 1.0, height_pct = 1.0 }
"#,
        &[],
    );
    let BundleScanResult::Err(err) = load_bundle_dir_with_tokens(&no_vb, &tokens) else {
        panic!("GPU-only without view_box must fail");
    };
    assert_eq!(err.wire_code(), "WIDGET_BUNDLE_INVALID_MANIFEST");

    // Hybrid with matching view_box -> accepted.
    let hybrid_ok = write_bundle(
        dir.path(),
        "hybrid-ok",
        r#"
name = "hybrid-ok"
version = "1.0.0"
view_box = [200, 100]
[[parameter_schema]]
name = "s"
type = "f32_series"
default = [1.0, 2.0]
[[layers]]
svg_file = "bg.svg"
[[gpu_layers]]
kind = "sparkline"
param = "s"
bounds = { x_pct = 0.1, y_pct = 0.1, width_pct = 0.8, height_pct = 0.8 }
"#,
        &[("bg.svg", svg)],
    );
    let bundle = match load_bundle_dir_with_tokens(&hybrid_ok, &tokens) {
        BundleScanResult::Ok(b) => b,
        BundleScanResult::Err(e) => panic!("matching hybrid view_box must load: {e}"),
    };
    assert_eq!(bundle.definition.view_box, Some((200.0, 100.0)));

    // Hybrid with mismatched view_box -> rejected.
    let hybrid_bad = write_bundle(
        dir.path(),
        "hybrid-bad",
        r#"
name = "hybrid-bad"
version = "1.0.0"
view_box = [240, 100]
[[parameter_schema]]
name = "s"
type = "f32_series"
default = []
[[layers]]
svg_file = "bg.svg"
[[gpu_layers]]
kind = "sparkline"
param = "s"
bounds = { x_pct = 0.1, y_pct = 0.1, width_pct = 0.8, height_pct = 0.8 }
"#,
        &[("bg.svg", svg)],
    );
    let BundleScanResult::Err(err) = load_bundle_dir_with_tokens(&hybrid_bad, &tokens) else {
        panic!("mismatched hybrid view_box must fail");
    };
    assert_eq!(err.wire_code(), "WIDGET_BUNDLE_INVALID_MANIFEST");
}

#[test]
fn multi_stop_thresholds_and_closed_formatters_work_and_escape_xml() {
    // Threshold evaluation.
    let stops = vec![
        WidgetThresholdStop {
            at: 0.7,
            value: "#F2C14E".into(),
        },
        WidgetThresholdStop {
            at: 0.9,
            value: "#FF6B6B".into(),
        },
    ];
    assert_eq!(eval_threshold_stops(0.5, "#7AA2F7", &stops), "#7AA2F7");
    assert_eq!(eval_threshold_stops(0.7, "#7AA2F7", &stops), "#F2C14E");
    assert_eq!(eval_threshold_stops(0.89, "#7AA2F7", &stops), "#F2C14E");
    assert_eq!(eval_threshold_stops(0.9, "#7AA2F7", &stops), "#FF6B6B");

    // Series reducers + compact_si edge boundaries.
    assert_eq!(reduce_f32_series(&[], WidgetSeriesReduce::Count), Some(0.0));
    assert_eq!(reduce_f32_series(&[], WidgetSeriesReduce::Last), None);
    assert_eq!(
        reduce_f32_series(&[2.0, 6.0], WidgetSeriesReduce::Avg),
        Some(4.0)
    );

    let compact = |v: f32| {
        format_widget_number(
            v,
            &WidgetFormatSpec {
                format: WidgetNumberFormat::CompactSi,
                ..Default::default()
            },
        )
    };
    assert_eq!(compact(999.94), "999.9");
    assert_eq!(compact(999.96), "1K");
    assert_eq!(compact(-1250.0), "-1.2K");
    assert_eq!(compact(-1260.0), "-1.3K");
    assert_eq!(compact(1_500_000.0), "1.5M");
    assert_eq!(compact(2_000_000_000.0), "2G");

    // SVG binding substitution XML-escapes prefix/suffix and handles empty series.
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 40"><text id="val">0</text><rect id="bar" fill="#000000" width="10" height="10"/></svg>"##;
    let bindings = vec![
        tze_hud_scene::WidgetBinding {
            param: "series".into(),
            target_element: "val".into(),
            target_attribute: "text-content".into(),
            mapping: WidgetBindingMapping::Formatted(WidgetFormatSpec {
                series_reduce: Some(WidgetSeriesReduce::Last),
                format: WidgetNumberFormat::Fixed1,
                prefix: "<".into(),
                suffix: "&>".into(),
                empty_text: "N/A".into(),
                ..Default::default()
            }),
        },
        tze_hud_scene::WidgetBinding {
            param: "level".into(),
            target_element: "bar".into(),
            target_attribute: "fill".into(),
            mapping: WidgetBindingMapping::ThresholdStops {
                series_reduce: None,
                below: "#111111".into(),
                stops: stops.clone(),
            },
        },
    ];
    let empty_out = bound_widget_svg(
        svg,
        &bindings,
        &HashMap::new(),
        &HashMap::from([
            ("series".into(), WidgetParameterValue::F32Series(vec![])),
            ("level".into(), WidgetParameterValue::F32(0.8)),
        ]),
    );
    assert!(empty_out.contains(">N/A</text>"), "empty_out={empty_out}");
    assert!(
        empty_out.contains("fill=\"#F2C14E\""),
        "empty_out={empty_out}"
    );

    let nonempty_out = bound_widget_svg(
        svg,
        &bindings,
        &HashMap::new(),
        &HashMap::from([
            (
                "series".into(),
                WidgetParameterValue::F32Series(vec![1.0, 4.25]),
            ),
            ("level".into(), WidgetParameterValue::F32(0.95)),
        ]),
    );
    assert!(
        nonempty_out.contains(">&lt;4.2&amp;&gt;</text>"),
        "nonempty_out={nonempty_out}"
    );
    assert!(
        nonempty_out.contains("fill=\"#FF6B6B\""),
        "nonempty_out={nonempty_out}"
    );

    // Unsorted stops and control chars in prefix must fail manifest validation.
    let dir = tempfile::tempdir().unwrap();
    let tokens = shipped_tokens();
    let unsorted = write_bundle(
        dir.path(),
        "unsorted",
        r#"
name = "unsorted"
version = "1.0.0"
view_box = [100, 40]
[[parameter_schema]]
name = "v"
type = "f32"
default = 0.5
[[gpu_layers]]
kind = "arc"
param = "v"
bounds = { x_pct = 0.0, y_pct = 0.0, width_pct = 1.0, height_pct = 1.0 }
color_stops = { param = "v", below = "{{color.primary}}", stops = [{ at = 0.8, value = "{{color.caution}}" }, { at = 0.5, value = "{{color.error}}" }] }
"#,
        &[],
    );
    assert!(matches!(
        load_bundle_dir_with_tokens(&unsorted, &tokens),
        BundleScanResult::Err(e) if e.wire_code() == "WIDGET_BUNDLE_INVALID_MANIFEST"
    ));

    let ctrl_prefix = write_bundle(
        dir.path(),
        "ctrl-prefix",
        "name = \"ctrl-prefix\"\nversion = \"1.0.0\"\nview_box = [100, 40]\n[[parameter_schema]]\nname = \"v\"\ntype = \"f32\"\ndefault = 0.5\n[[gpu_layers]]\nkind = \"text\"\nparam = \"v\"\nprefix = \"bad\\u0007\"\nbounds = { x_pct = 0.0, y_pct = 0.0, width_pct = 1.0, height_pct = 1.0 }\n",
        &[],
    );
    assert!(matches!(
        load_bundle_dir_with_tokens(&ctrl_prefix, &tokens),
        BundleScanResult::Err(e) if e.wire_code() == "WIDGET_BUNDLE_INVALID_MANIFEST"
    ));
}

#[test]
fn security_bounds_reject_traversal_escaping_symlink_and_oversized_files() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = shipped_tokens();
    let outside = dir.path().join("outside.svg");
    std::fs::write(
        &outside,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"/>"#,
    )
    .unwrap();

    // 1. `..` path traversal in svg_file.
    let trav = write_bundle(
        dir.path(),
        "trav",
        r#"
name = "trav"
version = "1.0.0"
[[layers]]
svg_file = "../outside.svg"
"#,
        &[],
    );
    assert!(matches!(
        load_bundle_dir_with_tokens(&trav, &tokens),
        BundleScanResult::Err(e) if e.wire_code() == "WIDGET_BUNDLE_INVALID_MANIFEST"
    ));

    // 2. Oversized manifest (> 64 KiB).
    let huge_manifest = dir.path().join("huge-manifest");
    std::fs::create_dir_all(&huge_manifest).unwrap();
    let pad = "# ".to_owned() + &"a".repeat(MAX_BUNDLE_MANIFEST_BYTES + 64);
    std::fs::write(huge_manifest.join("widget.toml"), pad).unwrap();
    assert!(matches!(
        load_bundle_dir_with_tokens(&huge_manifest, &tokens),
        BundleScanResult::Err(e) if e.wire_code() == "WIDGET_BUNDLE_INVALID_MANIFEST"
    ));

    // 3. Oversized SVG (> 256 KiB).
    let huge_svg_body = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><!-- {} --></svg>"#,
        "x".repeat(MAX_BUNDLE_SVG_BYTES + 64)
    );
    let huge_svg = write_bundle(
        dir.path(),
        "huge-svg",
        r#"
name = "huge-svg"
version = "1.0.0"
[[layers]]
svg_file = "big.svg"
"#,
        &[("big.svg", &huge_svg_body)],
    );
    assert!(matches!(
        load_bundle_dir_with_tokens(&huge_svg, &tokens),
        BundleScanResult::Err(e) if e.wire_code() == "WIDGET_BUNDLE_SVG_PARSE_ERROR"
    ));

    // 4. Symlink escaping bundle directory (Unix).
    #[cfg(unix)]
    {
        let sym_bundle = write_bundle(
            dir.path(),
            "sym-escape",
            r#"
name = "sym-escape"
version = "1.0.0"
[[layers]]
svg_file = "link.svg"
"#,
            &[],
        );
        std::os::unix::fs::symlink(&outside, sym_bundle.join("link.svg")).unwrap();
        assert!(matches!(
            load_bundle_dir_with_tokens(&sym_bundle, &tokens),
            BundleScanResult::Err(e) if e.wire_code() == "WIDGET_BUNDLE_INVALID_MANIFEST"
        ));
    }
}
