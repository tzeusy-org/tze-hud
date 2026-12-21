//! Zero-dependency Rust microbenchmark suite for tze_hud hot paths.
//!
//! Covers pure-CPU hot paths across `tze_hud_scene`, `tze_hud_widget`,
//! `tze_hud_compositor`, `tze_hud_portal`, `tze_hud_mcp`, and `tze_hud_runtime`,
//! plus opt-in headless frame/signature benchmarks (`--include-gpu`, requires
//! `--features headless`).
//!
//! # Usage
//!
//! ```sh
//! # Pure-CPU suite (default — never touches Vulkan/GPU):
//! cargo bench --profile release-dev -p benchmark --bench microbench -- --json /tmp/cpu.json
//!
//! # Compare against a saved baseline:
//! cargo bench --profile release-dev -p benchmark --bench microbench -- --compare /tmp/cpu.json
//!
//! # Opt-in headless frame/signature benchmarks (pin Mesa llvmpipe):
//! VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json HEADLESS_FORCE_SOFTWARE=1 \
//!   cargo bench --profile release-dev -p benchmark --features headless --bench microbench -- \
//!   --include-gpu --filter frame/ --json /tmp/gpu.json
//! ```

use std::collections::HashMap;
use std::hint::black_box;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use tze_hud_compositor::fonts::bundled_font_system;
use tze_hud_compositor::markdown::{MarkdownCache, MarkdownTokens, ParsedMarkdown};
use tze_hud_compositor::vertical_flow::resolve_tile_flow_offsets;
use tze_hud_compositor::widget::{
    WidgetRenderPlan, clear_widget_raster_caches, rasterize_widget_render_plan,
};
use tze_hud_config::TimestampGranularity;
use tze_hud_mcp::{CallerContext, McpConfig, McpServer};
use tze_hud_portal::hub::{
    ComposerStatus, OutputKind, PortalHub, PortalKey, PortalView, ProjectedPortalPresentation,
    ProjectionLifecycleState, Publish as PortalPublish, TranscriptUnit,
};
use tze_hud_portal::render::{Size as PortalSize, render as render_portal};
use tze_hud_portal::tokens::PortalVisualTokens;
use tze_hud_runtime::HitTestSnapshot;
use tze_hud_scene::dock::{
    DockBlockedReason, DockLayout, DockMetrics, DockReportedState, DockRosterMode,
};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::scope::{SessionLabel, scoped_namespace};
use tze_hud_scene::types::{
    ContentionPolicy, FontFamily, GeometryPolicy, HitRegionNode, Node, NodeData, NodeLayout,
    NotificationAction, NotificationPayload, Rect, RenderingPolicy, Rgba, SceneId, SolidColorNode,
    StatusBarPayload, TextAlign, TextMarkdownNode, TextOverflow, WidgetBinding,
    WidgetBindingMapping, WidgetDefinition, WidgetInstance, WidgetParamConstraints,
    WidgetParamType, WidgetParameterDeclaration, WidgetParameterValue, WidgetRegistry,
    WidgetSvgLayer, ZoneContent, ZoneRegistry,
};
use tze_hud_widget::geometry::resolve_widget_drawn_rect;
use tze_hud_widget::svg_ids::collect_svg_element_ids;

#[cfg(feature = "headless")]
use tze_hud_compositor::{Compositor, DisplayLayout, DisplayRect, FrameTarget, HeadlessSurface};

const SCHEMA_VERSION: &str = "tze_hud.microbench.v1";
const DEFAULT_SAMPLES: usize = 25;
const DEFAULT_WARMUP_MS: u64 = 100;
const DEFAULT_SAMPLE_MS: u64 = 15;
const MAX_ITERS_PER_SAMPLE: u64 = 1_000_000;
const BENCH_PSK: &str = "microbench-local-psk";

// ─── CLI configuration ───────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliConfig {
    filter: Option<String>,
    json_path: Option<PathBuf>,
    compare_path: Option<PathBuf>,
    include_gpu: bool,
    samples: usize,
    warmup_ms: u64,
    sample_ms: u64,
    list: bool,
    list_terse: bool,
    self_test: bool,
    help: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            filter: None,
            json_path: None,
            compare_path: None,
            include_gpu: false,
            samples: DEFAULT_SAMPLES,
            warmup_ms: DEFAULT_WARMUP_MS,
            sample_ms: DEFAULT_SAMPLE_MS,
            list: false,
            list_terse: false,
            self_test: false,
            help: false,
        }
    }
}

fn parse_args<I, S>(args: I) -> Result<CliConfig, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cfg = CliConfig::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_owned()).peekable();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--bench" | "--nocapture" | "--test" | "--ignored" | "--exact" => {}
            "--format" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--format requires an argument".to_owned())?;
                if value == "terse" {
                    cfg.list_terse = true;
                }
            }
            "--help" | "-h" => cfg.help = true,
            "--list" => cfg.list = true,
            "--self-test" => cfg.self_test = true,
            "--include-gpu" => cfg.include_gpu = true,
            "--filter" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--filter requires a substring argument".to_owned())?;
                cfg.filter = Some(value);
            }
            "--json" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--json requires a file path".to_owned())?;
                cfg.json_path = Some(PathBuf::from(value));
            }
            "--compare" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--compare requires a baseline JSON path".to_owned())?;
                cfg.compare_path = Some(PathBuf::from(value));
            }
            "--samples" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--samples requires a positive integer".to_owned())?;
                let parsed: usize = raw
                    .parse()
                    .map_err(|_| format!("invalid --samples value: {raw}"))?;
                if parsed == 0 {
                    return Err("--samples must be >= 1".to_owned());
                }
                cfg.samples = parsed;
            }
            "--warmup-ms" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--warmup-ms requires a non-negative integer".to_owned())?;
                cfg.warmup_ms = raw
                    .parse()
                    .map_err(|_| format!("invalid --warmup-ms value: {raw}"))?;
            }
            "--sample-ms" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| "--sample-ms requires a positive integer".to_owned())?;
                let parsed: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --sample-ms value: {raw}"))?;
                if parsed == 0 {
                    return Err("--sample-ms must be >= 1".to_owned());
                }
                cfg.sample_ms = parsed;
            }
            other => {
                return Err(format!(
                    "unrecognized argument: {other} (run with --help for usage)"
                ));
            }
        }
    }
    Ok(cfg)
}

fn print_help() {
    println!(
        "\
tze_hud microbenchmark harness (zero external dependencies)

USAGE:
  cargo bench --profile release-dev -p benchmark [--features headless] --bench microbench -- [OPTIONS]

OPTIONS:
  --filter <substr>       Run only benchmarks whose name contains <substr>
  --samples <N>           Timed samples per benchmark (default: {DEFAULT_SAMPLES})
  --warmup-ms <MS>        Warmup window per benchmark in ms (default: {DEFAULT_WARMUP_MS})
  --sample-ms <MS>        Target duration per timed sample in ms (default: {DEFAULT_SAMPLE_MS})
  --json <path>           Write JSON report ({SCHEMA_VERSION}) to <path>
  --compare <file.json>   Compare current medians against a prior JSON report
  --include-gpu           Include headless compositor frame/signature benchmarks
                          (requires --features headless; pin llvmpipe via VK_ICD_FILENAMES)
  --list                  List matching benchmark names and exit
  --self-test             Run internal harness math/CLI verification and exit
  -h, --help              Print this help text

Note: --bench, --nocapture, and --test (passed by cargo) are ignored gracefully."
    );
}

// ─── Statistics & JSON report ────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BenchStats {
    name: String,
    samples: usize,
    iters_per_sample: u64,
    min_ns: f64,
    mean_ns: f64,
    median_ns: f64,
    p95_ns: f64,
    p99_ns: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BenchConfigMeta {
    samples: usize,
    warmup_ms: u64,
    sample_ms: u64,
    include_gpu: bool,
    filter: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BenchReport {
    schema: String,
    config: BenchConfigMeta,
    benchmarks: Vec<BenchStats>,
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    assert!(!sorted.is_empty(), "percentile requires non-empty samples");
    if sorted.len() == 1 {
        return sorted[0];
    }
    let clamped = p.clamp(0.0, 1.0);
    let rank = clamped * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

fn summarize_samples(name: &str, mut sample_ns: Vec<f64>, iters_per_sample: u64) -> BenchStats {
    sample_ns.sort_by(|a, b| a.total_cmp(b));
    let sum: f64 = sample_ns.iter().copied().sum();
    let mean_ns = sum / sample_ns.len() as f64;
    BenchStats {
        name: name.to_owned(),
        samples: sample_ns.len(),
        iters_per_sample,
        min_ns: sample_ns[0],
        mean_ns,
        median_ns: percentile_sorted(&sample_ns, 0.50),
        p95_ns: percentile_sorted(&sample_ns, 0.95),
        p99_ns: percentile_sorted(&sample_ns, 0.99),
    }
}

fn format_duration_ns(ns: f64) -> String {
    if ns >= 1_000_000.0 {
        format!("{:.3} ms", ns / 1_000_000.0)
    } else if ns >= 1_000.0 {
        format!("{:.2} µs", ns / 1_000.0)
    } else {
        format!("{ns:.1} ns")
    }
}

fn run_bench<F>(name: &str, cfg: &CliConfig, mut body: F) -> BenchStats
where
    F: FnMut(),
{
    let warmup_target = Duration::from_millis(cfg.warmup_ms);
    let mut warmup_iters: u64 = 0;
    let mut warmup_elapsed = Duration::ZERO;
    let mut batch: u64 = 1;

    loop {
        let t0 = Instant::now();
        for _ in 0..batch {
            body();
        }
        let dt = t0.elapsed();
        warmup_iters = warmup_iters.saturating_add(batch);
        warmup_elapsed = warmup_elapsed.saturating_add(dt);
        if warmup_elapsed >= warmup_target {
            break;
        }
        // Double batch size so very fast benchmarks warm up quickly without
        // excessive Instant::now() overhead, while slow benchmarks exit promptly.
        let remaining = warmup_target.saturating_sub(warmup_elapsed);
        if dt > remaining {
            batch = 1;
        } else {
            batch = batch.saturating_mul(2).min(MAX_ITERS_PER_SAMPLE);
        }
    }

    let est_ns_per_iter =
        (warmup_elapsed.as_secs_f64() * 1e9 / warmup_iters.max(1) as f64).max(1.0);
    let target_sample_ns = (cfg.sample_ms as f64) * 1_000_000.0;
    let iters_per_sample =
        ((target_sample_ns / est_ns_per_iter).round() as u64).clamp(1, MAX_ITERS_PER_SAMPLE);

    let mut samples = Vec::with_capacity(cfg.samples);
    for _ in 0..cfg.samples {
        let t0 = Instant::now();
        for _ in 0..iters_per_sample {
            body();
        }
        let dt = t0.elapsed();
        samples.push(dt.as_secs_f64() * 1e9 / iters_per_sample as f64);
    }

    summarize_samples(name, samples, iters_per_sample)
}

fn print_results_table(results: &[BenchStats]) {
    let name_w = results
        .iter()
        .map(|r| r.name.len())
        .max()
        .unwrap_or(10)
        .max(9);
    println!(
        "{:<name_w$}  {:>11}  {:>11}  {:>11}  {:>11}  {:>11}  {:>9}",
        "benchmark", "median", "p95", "p99", "min", "mean", "iters/smp"
    );
    println!("{}", "-".repeat(name_w + 76));
    for r in results {
        println!(
            "{:<name_w$}  {:>11}  {:>11}  {:>11}  {:>11}  {:>11}  {:>9}",
            r.name,
            format_duration_ns(r.median_ns),
            format_duration_ns(r.p95_ns),
            format_duration_ns(r.p99_ns),
            format_duration_ns(r.min_ns),
            format_duration_ns(r.mean_ns),
            r.iters_per_sample,
        );
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ComparisonRow {
    name: String,
    baseline_median_ns: f64,
    current_median_ns: f64,
    pct_change: f64,
    speedup: f64,
}

fn compute_comparisons(baseline: &BenchReport, current: &[BenchStats]) -> Vec<ComparisonRow> {
    let base_map: HashMap<&str, f64> = baseline
        .benchmarks
        .iter()
        .map(|b| (b.name.as_str(), b.median_ns))
        .collect();
    let mut rows = Vec::new();
    for cur in current {
        if let Some(&base_med) = base_map.get(cur.name.as_str()) {
            let pct_change = if base_med > 0.0 {
                ((cur.median_ns - base_med) / base_med) * 100.0
            } else {
                0.0
            };
            let speedup = if cur.median_ns > 0.0 {
                base_med / cur.median_ns
            } else {
                0.0
            };
            rows.push(ComparisonRow {
                name: cur.name.clone(),
                baseline_median_ns: base_med,
                current_median_ns: cur.median_ns,
                pct_change,
                speedup,
            });
        }
    }
    rows
}

fn print_comparison_table(baseline_path: &Path, rows: &[ComparisonRow]) {
    println!("\nComparison vs {}:", baseline_path.display());
    if rows.is_empty() {
        println!("  (no matching benchmark names in baseline)");
        return;
    }
    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(10).max(9);
    println!(
        "{:<name_w$}  {:>11}  {:>11}  {:>9}  {:>8}",
        "benchmark", "baseline", "current", "% change", "speedup"
    );
    println!("{}", "-".repeat(name_w + 47));
    for r in rows {
        println!(
            "{:<name_w$}  {:>11}  {:>11}  {:>+8.2}%  {:>7.2}x",
            r.name,
            format_duration_ns(r.baseline_median_ns),
            format_duration_ns(r.current_median_ns),
            r.pct_change,
            r.speedup,
        );
    }
}

// ─── Shared benchmark fixtures ───────────────────────────────────────────────

const MULTI_LAYER_GAUGE_BASE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 96">
  <rect id="card-bg" x="2" y="2" width="316" height="92" rx="12" fill="#18202c" fill-opacity="0.92" stroke="#334155" stroke-width="2" />
  <rect id="track-bg" x="20" y="54" width="280" height="18" rx="9" fill="#0f172a" />
  <circle id="status-dot" cx="28" cy="28" r="7" fill="#38bdf8" />
</svg>"##;

const MULTI_LAYER_GAUGE_OVERLAY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 96">
  <g id="bar-group" opacity="1.0">
    <rect id="fill-bar" x="20" y="54" width="180" height="18" rx="9" fill="#22c55e" />
  </g>
  <text id="title-label" x="46" y="33" font-family="sans-serif" font-weight="600" font-size="16" fill="#e2e8f0">Worker Throughput</text>
  <text id="value-label" x="300" y="33" text-anchor="end" font-family="monospace" font-weight="600" font-size="16" fill="#f8fafc">64%</text>
</svg>"##;

const REALISTIC_WIDGET_INSPECT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 360 120">
  <defs>
    <linearGradient id="bg-grad" x1="0" y1="0" x2="1" y2="1">
      <stop id="stop-0" offset="0%" stop-color="#0f172a" />
      <stop id="stop-1" offset="100%" stop-color="#1e293b" />
    </linearGradient>
    <clipPath id="bar-clip">
      <rect id="clip-rect" x="20" y="72" width="320" height="20" rx="10" />
    </clipPath>
  </defs>
  <g id="frame-layer">
    <rect id="card-bg" x="2" y="2" width="356" height="116" rx="14" fill="url(#bg-grad)" stroke="#334155" stroke-width="2" />
    <circle id="led-ring" cx="28" cy="30" r="10" fill="none" stroke="#38bdf8" stroke-width="2" />
    <circle id="led-core" cx="28" cy="30" r="5" fill="#38bdf8" />
  </g>
  <g id="metrics-layer" clip-path="url(#bar-clip)">
    <rect id="track-bar" x="20" y="72" width="320" height="20" rx="10" fill="#0b1120" />
    <rect id="fill-bar" x="20" y="72" width="216" height="20" rx="10" fill="#22c55e" />
    <path id="sparkline" d="M20 56 L72 48 L124 52 L176 42 L228 46 L280 38 L340 41" fill="none" stroke="#38bdf8" stroke-width="2" />
  </g>
  <g id="labels-layer">
    <text id="header-title" x="48" y="35" font-size="16" fill="#f8fafc">GPU Pipeline</text>
    <text id="value-label" x="340" y="35" text-anchor="end" font-size="16" fill="#38bdf8">67.5%</text>
    <text id="sub-label" x="20" y="108" font-size="12" fill="#94a3b8">frame p95 1.8 ms</text>
  </g>
</svg>"##;

fn multi_layer_gauge_definition(type_id: &str) -> WidgetDefinition {
    WidgetDefinition {
        id: type_id.to_owned(),
        name: "Multi-layer Gauge".to_owned(),
        description: "Microbenchmark multi-layer progress gauge".to_owned(),
        parameter_schema: vec![
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "level".to_owned(),
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.5),
                constraints: Some(WidgetParamConstraints {
                    f32_min: Some(0.0),
                    f32_max: Some(1.0),
                    ..Default::default()
                }),
            },
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "label".to_owned(),
                param_type: WidgetParamType::String,
                default_value: WidgetParameterValue::String("50%".to_owned()),
                constraints: None,
            },
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "accent".to_owned(),
                param_type: WidgetParamType::Color,
                default_value: WidgetParameterValue::Color(Rgba::new(0.133, 0.773, 0.369, 1.0)),
                constraints: None,
            },
            WidgetParameterDeclaration {
                audience: Default::default(),
                name: "hover_alpha".to_owned(),
                param_type: WidgetParamType::F32,
                default_value: WidgetParameterValue::F32(0.0),
                constraints: Some(WidgetParamConstraints {
                    f32_min: Some(0.0),
                    f32_max: Some(1.0),
                    ..Default::default()
                }),
            },
        ],
        layers: vec![
            WidgetSvgLayer {
                svg_file: "base.svg".to_owned(),
                bindings: vec![],
            },
            WidgetSvgLayer {
                svg_file: "overlay.svg".to_owned(),
                bindings: vec![
                    WidgetBinding {
                        param: "level".to_owned(),
                        target_element: "fill-bar".to_owned(),
                        target_attribute: "width".to_owned(),
                        mapping: WidgetBindingMapping::Linear {
                            attr_min: 0.0,
                            attr_max: 280.0,
                        },
                    },
                    WidgetBinding {
                        param: "accent".to_owned(),
                        target_element: "fill-bar".to_owned(),
                        target_attribute: "fill".to_owned(),
                        mapping: WidgetBindingMapping::Direct,
                    },
                    WidgetBinding {
                        param: "label".to_owned(),
                        target_element: "value-label".to_owned(),
                        target_attribute: "text-content".to_owned(),
                        mapping: WidgetBindingMapping::Direct,
                    },
                    WidgetBinding {
                        param: "hover_alpha".to_owned(),
                        target_element: "bar-group".to_owned(),
                        target_attribute: "opacity".to_owned(),
                        mapping: WidgetBindingMapping::Linear {
                            attr_min: 0.75,
                            attr_max: 1.0,
                        },
                    },
                ],
            },
        ],
        gpu_layers: Vec::new(),
        view_box: None,
        default_geometry_policy: GeometryPolicy::Relative {
            x_pct: 0.78,
            y_pct: 0.06,
            width_pct: 0.18,
            height_pct: 0.10,
        },
        default_rendering_policy: RenderingPolicy::default(),
        default_contention_policy: ContentionPolicy::LatestWins,
        max_publishers: WidgetDefinition::default_max_publishers(),
        ephemeral: false,
        hover_behavior: None,
    }
}

fn build_populated_20_tile_scene() -> (SceneGraph, Vec<(f32, f32)>) {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    let tab_id = scene.create_tab("bench-tiles", 0).expect("create_tab");
    let lease_id = scene.grant_lease("agent-tiles", 3_600_000);
    let mut probes = Vec::with_capacity(24);

    for i in 0..20usize {
        let col = (i % 5) as f32;
        let row = (i / 5) as f32;
        // Slight overlap between neighbors to exercise z-order traversal.
        let x = 40.0 + col * 350.0;
        let y = 40.0 + row * 240.0;
        let bounds = Rect::new(x, y, 370.0, 250.0);
        let tile_id = scene
            .create_tile(tab_id, "agent-tiles", lease_id, bounds, (i as u32) + 1)
            .expect("create_tile");

        let root_id = SceneId::new();
        let hit_a = SceneId::new();
        let hit_b = SceneId::new();
        let hit_c = SceneId::new();

        let root = Node {
            id: root_id,
            children: vec![hit_a, hit_b, hit_c],
            layout: NodeLayout::Absolute,
            data: NodeData::SolidColor(SolidColorNode {
                color: Rgba::new(0.1, 0.12, 0.16, 0.9),
                bounds: Rect::new(0.0, 0.0, bounds.width, bounds.height),
                radius: Some(8.0),
            }),
        };
        let make_hit = |id: SceneId, local: Rect, name: &str| Node {
            id,
            children: vec![],
            layout: NodeLayout::Absolute,
            data: NodeData::HitRegion(HitRegionNode {
                bounds: local,
                interaction_id: format!("tile-{i}-{name}"),
                accepts_focus: true,
                accepts_pointer: true,
                ..Default::default()
            }),
        };
        let children = vec![
            make_hit(hit_a, Rect::new(12.0, 12.0, 340.0, 48.0), "header"),
            make_hit(hit_b, Rect::new(12.0, 72.0, 160.0, 140.0), "left"),
            make_hit(hit_c, Rect::new(184.0, 72.0, 168.0, 140.0), "right"),
        ];
        scene
            .set_tile_root_tree(tile_id, root, children)
            .expect("set_tile_root_tree");

        if i % 4 == 0 {
            probes.push((x + 40.0, y + 30.0));
            probes.push((x + 220.0, y + 120.0));
        }
    }
    // Include miss coordinates outside every tile.
    probes.push((10.0, 10.0));
    probes.push((1905.0, 1065.0));
    (scene, probes)
}

fn build_dock_roster_12_sessions_scene() -> (SceneGraph, SceneId) {
    let mut scene = SceneGraph::new(1920.0, 1080.0);
    scene.zone_registry = ZoneRegistry::with_defaults();
    let tab_id = scene.create_tab("dock-bench", 0).expect("create_tab");
    let dock_layout = DockLayout::new(
        Rect::new(0.0, 0.0, 1920.0, 1080.0),
        12,
        DockMetrics {
            row_height: 52.0,
            caption_width: 240.0,
            gap: 8.0,
        },
        [2.4],
    );
    scene.configure_dock(
        vec!["progress-bar".to_owned()],
        dock_layout,
        NonZeroU64::new(600_000).expect("nonzero"),
    );
    scene.set_dock_roster_mode(DockRosterMode::Expanded);
    scene.set_dock_session_hue(true);

    let now_ms = scene.now_wall_us() / 1_000;
    for i in 0..12usize {
        let ns = scoped_namespace("claude", &format!("sess-{i:02}"));
        scene.register_scope(
            &ns,
            None,
            Some(SessionLabel {
                caption: format!("worker-{i:02}"),
                window_token: Some(format!("win-{i:02}")),
            }),
            None,
        );
        match i % 4 {
            0 => {
                scene.set_scope_presence(&ns, DockReportedState::Working, now_ms);
                scene.set_scope_progress(&ns, Some([(i as u16) + 1, 12]));
            }
            1 => {
                scene.set_scope_presence(
                    &ns,
                    DockReportedState::Blocked(DockBlockedReason::Permission),
                    now_ms,
                );
            }
            2 => {
                scene.set_scope_presence(&ns, DockReportedState::Done, now_ms);
            }
            _ => {}
        }

        // Active waiting question notifications for 4 of the 12 sessions.
        if i % 3 == 0 {
            let notif = ZoneContent::Notification(NotificationPayload {
                title: format!("Confirm step {i}"),
                text: "Proceed with release artifact upload?".to_owned(),
                urgency: 2,
                actions: vec![
                    NotificationAction {
                        label: "Approve".to_owned(),
                        callback_id: Some(format!("approve-{i}")),
                        ..Default::default()
                    },
                    NotificationAction {
                        label: "Later".to_owned(),
                        callback_id: Some(format!("later-{i}")),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            });
            scene
                .publish_to_zone(
                    "notification-area",
                    notif,
                    &ns,
                    Some(format!("q-{i}")),
                    None,
                    None,
                )
                .expect("publish waiting notification");
        }

        // Portal surface with unread counts for half the sessions.
        if i % 2 == 0 {
            let lease_id = scene.grant_lease(&ns, 3_600_000);
            let tile_id = scene
                .create_tile(
                    tab_id,
                    &ns,
                    lease_id,
                    Rect::new(40.0 + (i as f32) * 24.0, 80.0, 640.0, 480.0),
                    10 + i as u32,
                )
                .expect("create portal tile");
            let view = make_portal_view(&format!("portal-{i:02}"), 3, (i % 5) + 1);
            let rendered = render_portal(
                &view,
                &PortalVisualTokens::default(),
                PortalSize {
                    width: 640.0,
                    height: 480.0,
                },
                scene.now_wall_us(),
            );
            scene
                .set_tile_root_tree(tile_id, rendered.root, rendered.children)
                .expect("set portal tree");
            scene
                .set_portal_surface(tile_id, rendered.surface, &ns)
                .expect("set_portal_surface");
            scene.set_tile_unread_count(tile_id, (i % 5) + 1);
        }
    }

    let view = scene.dock_roster_view().expect("roster view enabled");
    assert_eq!(view.rows.len(), 12, "expected 12 roster rows");
    (scene, tab_id)
}

fn make_plain_text_64k() -> String {
    let mut out = String::with_capacity(66 * 1024);
    for i in 0..608usize {
        out.push_str(&format!(
            "2026-12-18T18:00:{:02}.{:03}Z INFO worker::pipeline frame={:05} stage=commit nodes=48 dirty=true latency-us={}\n",
            i % 60,
            (i * 17) % 1000,
            i,
            120 + (i * 13) % 340
        ));
    }
    assert!(
        (62 * 1024..=68 * 1024).contains(&out.len()),
        "expected ~64 KiB plain text fixture, got {} bytes",
        out.len()
    );
    assert!(
        !out.contains('_') && !out.contains('*') && !out.contains('`'),
        "plain text fixture must not contain markdown delimiter characters"
    );
    out
}

fn resolved_theme_token_map() -> HashMap<String, String> {
    let tokens = tze_hud_config::themes::resolve_config_tokens(&HashMap::new());
    for required in [
        "portal.transcript.code_background",
        "portal.transcript.code_text",
        "portal.transcript.link_color",
        "portal.divider.color",
        "color.primary",
        "color.success",
        "color.caution",
        "color.on_surface.variant",
        "color.on_primary.container",
    ] {
        assert!(
            tokens.contains_key(required),
            "resolved theme token map missing required key {required}"
        );
    }
    tokens
}

fn make_rich_markdown_doc() -> String {
    let mut out = String::with_capacity(12 * 1024);
    for section in 0..6usize {
        out.push_str(&format!(
            "## Section {section}: Compositor Frame Pipeline & Caching\n\n\
             The **windowed renderer** tracks `scene.version` and primes *commit-time* caches \
             before calling `build_windowed_frame`. See [architecture docs](https://example.com/docs/arch#{section}) \
             for invariants and `display_frame_signature` rules.\n\n\
             - Validate `NodeLayout::VerticalFlow` child heights using cached `ParsedMarkdown`.\n\
             - Reuse `WidgetRenderPlan` pixmaps via `composed_widget_cache` when parameters match.\n\
             - Route `hud_publish` calls through `McpServer::dispatch` with `CallerContext`.\n\
             - Keep `HitTestSnapshot::from_scene` lock-free for main-thread pointer feedback.\n\n\
             > Note: `compute_inline_backdrop_quads` shapes inline `code_spans` alongside fenced blocks.\n\n\
             ```rust\n\
             fn sample_frame_budget(frame_index: usize, nodes: usize) -> f32 {{\n\
                 let base_ms = 0.42 + (nodes as f32) * 0.008;\n\
                 let jitter = ((frame_index % 7) as f32) * 0.015;\n\
                 base_ms + jitter\n\
             }}\n\
             ```\n\n\
             1. Parse markdown once at scene commit.\n\
             2. Encode background SDF quads and inline code backdrops.\n\
             3. Hash visible draw commands per `FrameTarget`.\n\n"
        ));
    }
    out
}

fn make_portal_view(portal_id: &str, turns: usize, unread: usize) -> PortalView {
    let base_us: u64 = 1_766_000_000_000_000;
    let mut visible_transcript = Vec::with_capacity(turns);
    for i in 0..turns {
        let body = format!(
            "### Turn {i}: Pipeline Audit\n\
             Checked **hot path** in `crates/tze_hud_compositor/src/renderer/frame.rs` \
             and confirmed `encode_windowed_passes` reuses `shape_key_for_item`.\n\n\
             - Measured `widget_plan_rasterize_cold` vs `widget_plan_rasterize_warm`\n\
             - Verified `compute_inline_backdrop_quads` alignment across scrolled lines\n\
             - Link: [report #{i}](https://example.com/reports/{i})\n\n\
             ```rust\n\
             let delta_us = (end_us - start_us).max(1);\n\
             let throughput = (batch_size as f64) * 1e6 / (delta_us as f64);\n\
             ```\n\
             Summary line {i}: all invariants held with zero allocations on steady frames."
        );
        visible_transcript.push(TranscriptUnit {
            sequence: (i + 1) as u64,
            output_text: body,
            output_kind: if i % 4 == 3 {
                OutputKind::Viewer
            } else {
                OutputKind::Assistant
            },
            expects_reply: i + 1 == turns,
            appended_at_wall_us: base_us + (i as u64) * 45_000_000,
        });
    }

    PortalView {
        portal_id: portal_id.to_owned(),
        presentation: ProjectedPortalPresentation::Expanded,
        connection_degraded: false,
        has_ever_connected: true,
        interaction_enabled: true,
        composer: ComposerStatus::Ready,
        display_name: Some("Microbench Portal".to_owned()),
        lifecycle_state: Some(ProjectionLifecycleState::Active),
        status_text: Some("Streaming benchmark transcript".to_owned()),
        visible_transcript,
        input_history: vec![],
        latest_assistant_turn: None,
        latest_viewer_turn: None,
        scrolled_up: false,
        unread_output_count: Some(unread),
        visible_unread_output_count: Some(unread),
        pending_input_count: Some(0),
        latest_viewer_delivery_state: None,
        last_input_feedback: None,
    }
}

struct CompiledWidgetPlan {
    plan: WidgetRenderPlan,
    constraints: HashMap<String, (f32, f32)>,
    params: HashMap<String, WidgetParameterValue>,
}

fn compile_text_bound_widget_plan() -> CompiledWidgetPlan {
    let def = multi_layer_gauge_definition("bench-gauge");
    let base_bindings: &[WidgetBinding] = &[];
    let overlay_bindings = &def.layers[1].bindings;
    let plan = WidgetRenderPlan::compile(&[
        (MULTI_LAYER_GAUGE_BASE_SVG, base_bindings),
        (MULTI_LAYER_GAUGE_OVERLAY_SVG, overlay_bindings.as_slice()),
    ]);
    let constraints = HashMap::from([
        ("level".to_owned(), (0.0_f32, 1.0_f32)),
        ("hover_alpha".to_owned(), (0.0_f32, 1.0_f32)),
    ]);
    let params = HashMap::from([
        ("level".to_owned(), WidgetParameterValue::F32(0.73)),
        (
            "label".to_owned(),
            WidgetParameterValue::String("73%".to_owned()),
        ),
        (
            "accent".to_owned(),
            WidgetParameterValue::Color(Rgba::new(0.133, 0.773, 0.369, 1.0)),
        ),
        ("hover_alpha".to_owned(), WidgetParameterValue::F32(0.5)),
    ]);
    CompiledWidgetPlan {
        plan,
        constraints,
        params,
    }
}

// ─── Pure-CPU benchmark catalog ──────────────────────────────────────────────

struct BenchEntry {
    name: &'static str,
    gpu: bool,
}

const ALL_BENCHMARKS: &[BenchEntry] = &[
    // Scene
    BenchEntry {
        name: "scene/publish_notification",
        gpu: false,
    },
    BenchEntry {
        name: "scene/publish_widget_param",
        gpu: false,
    },
    BenchEntry {
        name: "scene/set_widget_param_local",
        gpu: false,
    },
    BenchEntry {
        name: "scene/hit_test_20_tiles",
        gpu: false,
    },
    BenchEntry {
        name: "scene/drain_expired_no_expiry",
        gpu: false,
    },
    BenchEntry {
        name: "scene/dock_roster_12_sessions",
        gpu: false,
    },
    // Widget
    BenchEntry {
        name: "widget/svg_collect_ids_and_geometry",
        gpu: false,
    },
    // Compositor pure-CPU
    BenchEntry {
        name: "compositor/markdown_parse_plain_64k",
        gpu: false,
    },
    BenchEntry {
        name: "compositor/markdown_parse_rich_code",
        gpu: false,
    },
    BenchEntry {
        name: "compositor/widget_plan_rasterize_cold",
        gpu: false,
    },
    BenchEntry {
        name: "compositor/widget_plan_rasterize_warm",
        gpu: false,
    },
    BenchEntry {
        name: "compositor/widget_plan_cache_hit",
        gpu: false,
    },
    BenchEntry {
        name: "compositor/vertical_flow_12_tiles",
        gpu: false,
    },
    // Portal
    BenchEntry {
        name: "portal/publish_append_200",
        gpu: false,
    },
    BenchEntry {
        name: "portal/render_transcript_16k",
        gpu: false,
    },
    // MCP & Runtime
    BenchEntry {
        name: "mcp/dispatch_publish_notification",
        gpu: false,
    },
    BenchEntry {
        name: "mcp/dispatch_publish_widget",
        gpu: false,
    },
    BenchEntry {
        name: "runtime/hit_test_snapshot_build",
        gpu: false,
    },
    BenchEntry {
        name: "runtime/hit_test_snapshot_query",
        gpu: false,
    },
    // Compositor headless frame/signature (opt-in via --include-gpu)
    BenchEntry {
        name: "frame/build_windowed_portal_and_zones",
        gpu: true,
    },
    BenchEntry {
        name: "frame/display_signature_primary",
        gpu: true,
    },
    BenchEntry {
        name: "frame/display_signature_secondary",
        gpu: true,
    },
    BenchEntry {
        name: "frame/render_headless_portal_code",
        gpu: true,
    },
];

fn matches_filter(name: &str, cfg: &CliConfig) -> bool {
    cfg.filter.as_deref().is_none_or(|f| name.contains(f))
}

fn run_cpu_benchmark(name: &str, cfg: &CliConfig) -> BenchStats {
    match name {
        "scene/publish_notification" => {
            let mut scene = SceneGraph::new(1920.0, 1080.0);
            scene.zone_registry = ZoneRegistry::with_defaults();
            let _tab_id = scene.create_tab("main", 0).expect("create_tab");
            let keys = ["notif-0", "notif-1", "notif-2", "notif-3"];
            let mut step = 0usize;
            run_bench(name, cfg, || {
                let slot = step % keys.len();
                let payload = ZoneContent::Notification(NotificationPayload {
                    title: "Build verification".to_owned(),
                    text: format!("Pipeline step {step} completed with 0 warnings."),
                    urgency: 1,
                    actions: vec![
                        NotificationAction {
                            label: "Approve".to_owned(),
                            callback_id: Some(format!("cb-approve-{slot}")),
                            ..Default::default()
                        },
                        NotificationAction {
                            label: "Dismiss".to_owned(),
                            callback_id: Some(format!("cb-dismiss-{slot}")),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                });
                let res = scene.publish_to_zone(
                    "notification-area",
                    payload,
                    "agent-a",
                    Some(keys[slot].to_owned()),
                    None,
                    None,
                );
                assert!(res.is_ok(), "publish_to_zone failed: {res:?}");
                black_box(scene.version);
                step = step.wrapping_add(1);
            })
        }

        "scene/publish_widget_param" => {
            let mut scene = SceneGraph::new(1920.0, 1080.0);
            scene.zone_registry = ZoneRegistry::with_defaults();
            let tab_id = scene.create_tab("main", 0).expect("create_tab");
            scene
                .widget_registry
                .register_definition(multi_layer_gauge_definition("bench-gauge"));
            scene.widget_registry.register_instance(WidgetInstance {
                id: SceneId::new(),
                widget_type_name: "bench-gauge".to_owned(),
                tab_id,
                geometry_override: None,
                contention_override: None,
                instance_name: "bench-gauge".to_owned(),
                current_params: HashMap::new(),
                auto_clear_ms: None,
            });
            let mut tick = 0u32;
            run_bench(name, cfg, || {
                let pct = tick % 101;
                let params = HashMap::from([
                    (
                        "level".to_owned(),
                        WidgetParameterValue::F32(pct as f32 / 100.0),
                    ),
                    (
                        "label".to_owned(),
                        WidgetParameterValue::String(format!("{pct}%")),
                    ),
                ]);
                let changed = scene
                    .publish_to_widget_for_lease(
                        "bench-gauge",
                        params,
                        "agent-a",
                        None,
                        0,
                        None,
                        None,
                    )
                    .expect("publish_to_widget_for_lease");
                black_box(changed);
                tick = tick.wrapping_add(1);
            })
        }

        "scene/set_widget_param_local" => {
            let mut scene = SceneGraph::new(1920.0, 1080.0);
            scene.zone_registry = ZoneRegistry::with_defaults();
            let tab_id = scene.create_tab("main", 0).expect("create_tab");
            scene
                .widget_registry
                .register_definition(multi_layer_gauge_definition("bench-gauge"));
            scene.widget_registry.register_instance(WidgetInstance {
                id: SceneId::new(),
                widget_type_name: "bench-gauge".to_owned(),
                tab_id,
                geometry_override: None,
                contention_override: None,
                instance_name: "bench-gauge".to_owned(),
                current_params: HashMap::new(),
                auto_clear_ms: None,
            });
            let mut toggle = false;
            run_bench(name, cfg, || {
                let alpha = if toggle { 1.0 } else { 0.25 };
                scene
                    .set_widget_param_local(
                        "bench-gauge",
                        "hover_alpha",
                        WidgetParameterValue::F32(alpha),
                    )
                    .expect("set_widget_param_local");
                black_box(scene.version);
                toggle = !toggle;
            })
        }

        "scene/hit_test_20_tiles" => {
            let (scene, probes) = build_populated_20_tile_scene();
            let mut idx = 0usize;
            run_bench(name, cfg, || {
                let (x, y) = probes[idx % probes.len()];
                let hit = scene.hit_test(black_box(x), black_box(y));
                black_box(hit);
                idx = idx.wrapping_add(1);
            })
        }

        "scene/drain_expired_no_expiry" => {
            let mut scene = SceneGraph::new(1920.0, 1080.0);
            scene.zone_registry = ZoneRegistry::with_defaults();
            let _tab_id = scene.create_tab("main", 0).expect("create_tab");
            let future_expiry = scene.now_wall_us().saturating_add(3_600_000_000);
            for i in 0..6usize {
                scene
                    .publish_to_zone(
                        "notification-area",
                        ZoneContent::Notification(NotificationPayload {
                            title: format!("Active card {i}"),
                            text: "Still alive well into the future.".to_owned(),
                            urgency: 1,
                            ..Default::default()
                        }),
                        &format!("agent-{i}"),
                        Some(format!("card-{i}")),
                        Some(future_expiry),
                        None,
                    )
                    .expect("publish notification");
            }
            scene
                .publish_to_zone(
                    "status-bar",
                    ZoneContent::StatusBar(StatusBarPayload {
                        entries: HashMap::from([
                            ("branch".to_owned(), "main".to_owned()),
                            ("tests".to_owned(), "green".to_owned()),
                        ]),
                    }),
                    "agent-status",
                    None,
                    Some(future_expiry),
                    None,
                )
                .expect("publish status-bar");
            scene
                .publish_to_zone(
                    "subtitle",
                    ZoneContent::StreamText("Steady-state caption line".to_owned()),
                    "agent-sub",
                    None,
                    Some(future_expiry),
                    None,
                )
                .expect("publish subtitle");
            run_bench(name, cfg, || {
                let drained = scene.drain_expired_zone_publications();
                debug_assert_eq!(drained, 0);
                black_box(drained);
            })
        }

        "scene/dock_roster_12_sessions" => {
            let (scene, _tab_id) = build_dock_roster_12_sessions_scene();
            run_bench(name, cfg, || {
                let view = scene.dock_roster_view();
                black_box(view);
            })
        }

        "widget/svg_collect_ids_and_geometry" => {
            let mut registry = WidgetRegistry::default();
            registry.register_definition(multi_layer_gauge_definition("bench-gauge"));
            registry
                .natural_aspect_ratios
                .insert("bench-gauge".to_owned(), 360.0 / 120.0);
            let instance = WidgetInstance {
                id: SceneId::new(),
                widget_type_name: "bench-gauge".to_owned(),
                tab_id: SceneId::new(),
                geometry_override: None,
                contention_override: None,
                instance_name: "bench-gauge".to_owned(),
                current_params: HashMap::new(),
                auto_clear_ms: None,
            };
            run_bench(name, cfg, || {
                let ids = collect_svg_element_ids(black_box(REALISTIC_WIDGET_INSPECT_SVG))
                    .expect("valid SVG");
                let rect = resolve_widget_drawn_rect(
                    black_box(&registry),
                    black_box(&instance),
                    1920.0,
                    1080.0,
                );
                black_box((ids.len(), rect));
            })
        }

        "compositor/markdown_parse_plain_64k" => {
            let plain_text = make_plain_text_64k();
            let tokens = MarkdownTokens::default();
            run_bench(name, cfg, || {
                let mut cache = MarkdownCache::new();
                let parsed = cache.prime(black_box(&plain_text), black_box(&tokens));
                black_box(parsed.plain_text.len());
            })
        }

        "compositor/markdown_parse_rich_code" => {
            let rich_md = make_rich_markdown_doc();
            let token_map = resolved_theme_token_map();
            let tokens = MarkdownTokens::from_token_map(&token_map);
            let mut verify_cache = MarkdownCache::new();
            let sample = verify_cache.prime(&rich_md, &tokens);
            assert!(
                sample
                    .spans
                    .iter()
                    .any(|s| s.attr.background_color.is_some()),
                "expected rich markdown parse to emit code spans with background_color"
            );
            assert!(
                sample.spans.iter().any(|s| s.attr.monospace
                    && s.attr.color.is_some()
                    && s.attr.color != tokens.code_color),
                "expected rich markdown parse to emit syntax-highlighted code spans"
            );
            run_bench(name, cfg, || {
                let mut cache = MarkdownCache::new();
                let parsed = cache.prime(black_box(&rich_md), black_box(&tokens));
                black_box((parsed.plain_text.len(), parsed.spans.len()));
            })
        }

        "compositor/widget_plan_rasterize_cold" => {
            let compiled = compile_text_bound_widget_plan();
            run_bench(name, cfg, || {
                clear_widget_raster_caches();
                let pixmap = rasterize_widget_render_plan(
                    black_box(&compiled.plan),
                    black_box(&compiled.constraints),
                    black_box(&compiled.params),
                    320,
                    96,
                )
                .expect("cold widget rasterization");
                black_box(pixmap.data().len());
            })
        }

        "compositor/widget_plan_rasterize_warm" => {
            let compiled = compile_text_bound_widget_plan();
            clear_widget_raster_caches();
            // Pre-prime twice so 2-hit admission populates the static base layer
            // cache and text-mask caches for the constant labels.
            for _ in 0..2 {
                let primed = rasterize_widget_render_plan(
                    &compiled.plan,
                    &compiled.constraints,
                    &compiled.params,
                    320,
                    96,
                )
                .expect("warm prime");
                black_box(primed.data().len());
            }
            // Cycle across 512 distinct `level` values (> RASTER_CACHE_ADMISSION_MAX_KEYS
            // = 256 and > COMPOSED_WIDGET_CACHE_MAX_ENTRIES = 64) with constant `label`
            // so every timed iteration misses composed/bound caches and runs warm
            // retained-plan rasterization + cached text-mask blitting.
            let param_variants: Vec<HashMap<String, WidgetParameterValue>> = (0..512usize)
                .map(|i| {
                    let mut p = compiled.params.clone();
                    let level = 0.001 + (i as f32) * (0.998 / 511.0);
                    p.insert("level".to_owned(), WidgetParameterValue::F32(level));
                    p
                })
                .collect();
            let mut step = 0usize;
            run_bench(name, cfg, || {
                let params = &param_variants[step % param_variants.len()];
                let pixmap = rasterize_widget_render_plan(
                    black_box(&compiled.plan),
                    black_box(&compiled.constraints),
                    black_box(params),
                    320,
                    96,
                )
                .expect("warm retained-plan rasterization");
                black_box(pixmap.data().len());
                step = step.wrapping_add(1);
            })
        }

        "compositor/widget_plan_cache_hit" => {
            let compiled = compile_text_bound_widget_plan();
            clear_widget_raster_caches();
            // Pre-prime twice so 2-hit admission inserts the composed widget into
            // `composed_widget_cache`; timed iterations measure the cache-hit clone.
            for _ in 0..2 {
                let primed = rasterize_widget_render_plan(
                    &compiled.plan,
                    &compiled.constraints,
                    &compiled.params,
                    320,
                    96,
                )
                .expect("cache-hit prime");
                black_box(primed.data().len());
            }
            run_bench(name, cfg, || {
                let pixmap = rasterize_widget_render_plan(
                    black_box(&compiled.plan),
                    black_box(&compiled.constraints),
                    black_box(&compiled.params),
                    320,
                    96,
                )
                .expect("composed cache hit");
                black_box(pixmap.data().len());
            })
        }

        "compositor/vertical_flow_12_tiles" => {
            let mut font_system = bundled_font_system();
            let tokens = MarkdownTokens::default();
            let mut md_cache = MarkdownCache::new();
            let mut nodes: HashMap<SceneId, Node> = HashMap::new();
            let mut child_keys: Vec<(SceneId, [u8; 32])> = Vec::new();

            for tile_idx in 0..12usize {
                let parent_id = SceneId::new();
                let mut children = Vec::with_capacity(4);
                for child_idx in 0..3usize {
                    let cid = SceneId::new();
                    let content = format!(
                        "**Tile {tile_idx} item {child_idx}**: measuring wrapped markdown text \
                         across `resolve_tile_flow_offsets` with realistic prose length and \
                         inline code segments for vertical stacking."
                    );
                    let key = MarkdownCache::compute_key(&content, &tokens);
                    md_cache.prime(&content, &tokens);
                    child_keys.push((cid, key));
                    nodes.insert(
                        cid,
                        Node {
                            id: cid,
                            children: vec![],
                            layout: NodeLayout::Absolute,
                            data: NodeData::TextMarkdown(TextMarkdownNode {
                                content,
                                bounds: Rect::new(12.0, 0.0, 420.0, 64.0),
                                font_size_px: 15.0,
                                font_family: FontFamily::SystemSansSerif,
                                color: Rgba::new(0.92, 0.94, 0.98, 1.0),
                                background: None,
                                alignment: TextAlign::Start,
                                overflow: TextOverflow::Clip,
                                color_runs: Box::new([]),
                            }),
                        },
                    );
                    children.push(cid);
                }
                let sep_id = SceneId::new();
                nodes.insert(
                    sep_id,
                    Node {
                        id: sep_id,
                        children: vec![],
                        layout: NodeLayout::Absolute,
                        data: NodeData::SolidColor(SolidColorNode {
                            color: Rgba::new(0.25, 0.3, 0.38, 0.6),
                            bounds: Rect::new(12.0, 0.0, 420.0, 2.0),
                            radius: None,
                        }),
                    },
                );
                children.push(sep_id);

                nodes.insert(
                    parent_id,
                    Node {
                        id: parent_id,
                        children,
                        layout: NodeLayout::VerticalFlow,
                        data: NodeData::SolidColor(SolidColorNode {
                            color: Rgba::new(0.08, 0.10, 0.14, 0.9),
                            bounds: Rect::new(0.0, 0.0, 444.0, 320.0),
                            radius: Some(8.0),
                        }),
                    },
                );
            }

            let parsed_by_id: HashMap<SceneId, &ParsedMarkdown> = child_keys
                .iter()
                .filter_map(|(id, key)| md_cache.get_by_key(key).map(|p| (*id, p)))
                .collect();

            run_bench(name, cfg, || {
                let offsets = resolve_tile_flow_offsets(
                    &mut font_system,
                    black_box(&nodes),
                    8.0,
                    black_box(&tokens),
                    black_box(&parsed_by_id),
                );
                black_box(offsets.len());
            })
        }

        "portal/publish_append_200" => {
            // 200 chunks x ~1.5 KiB = ~300 KiB > default 256 KiB retained_bytes,
            // exercising ring-buffer eviction across the full append burst.
            let key = PortalKey::new("agent-portal", "stream");
            let chunks: Vec<String> = (0..200usize)
                .map(|i| {
                    let mut s = format!("### Chunk {i:03}\n");
                    for line in 0..18usize {
                        s.push_str(&format!(
                            "- line {line:02} chunk {i:03}: streaming output payload with `token_{i}_{line}` and status ok\n"
                        ));
                    }
                    s
                })
                .collect();
            let base_us: u64 = 1_766_000_000_000_000;
            run_bench(name, cfg, || {
                let mut hub = PortalHub::default();
                for (i, chunk) in chunks.iter().enumerate() {
                    let outcome = hub
                        .publish_in_project(
                            &key,
                            "tze-hud",
                            PortalPublish {
                                text: Some(chunk.clone()),
                                ..Default::default()
                            },
                            None,
                            base_us + (i as u64) * 50_000,
                        )
                        .expect("publish_in_project");
                    black_box(outcome.unread);
                }
                black_box(hub.get(&key).map(|p| p.transcript.len()));
            })
        }

        "portal/render_transcript_16k" => {
            // ~34 turns yields ~20 KiB of rich markdown transcript + timestamps.
            let view = make_portal_view("portal-transcript", 34, 4);
            let tokens = PortalVisualTokens {
                timestamp_granularity: TimestampGranularity::PerTurn,
                ..Default::default()
            };
            let viewport = PortalSize {
                width: 1440.0,
                height: 1080.0,
            };
            let now_us = 1_766_002_000_000_000;
            run_bench(name, cfg, || {
                let rendered = render_portal(
                    black_box(&view),
                    black_box(&tokens),
                    black_box(viewport),
                    now_us,
                );
                black_box(rendered.children.len());
            })
        }

        "mcp/dispatch_publish_notification" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            let mut scene = SceneGraph::new(1920.0, 1080.0);
            scene.zone_registry = ZoneRegistry::with_defaults();
            let _tab_id = scene.create_tab("mcp", 0).expect("create_tab");
            let server = McpServer::new(scene).with_config(McpConfig::with_psk(BENCH_PSK));
            let ctx = CallerContext::with_bearer(BENCH_PSK);
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "hud_publish",
                    "arguments": {
                        "surface": "zone:notification-area",
                        "key": "bench-mcp-notif",
                        "content": {
                            "title": "CI Pipeline",
                            "body": "All workspace checks passed.",
                            "actions": [
                                { "label": "View", "callback_id": "view-ci" },
                                { "label": "Dismiss", "callback_id": "dismiss-ci" }
                            ]
                        }
                    }
                }
            })
            .to_string();
            let sanity = rt.block_on(server.dispatch(&req, &ctx));
            assert!(
                !sanity.contains("\"isError\":true") && !sanity.contains("\"error\""),
                "unexpected MCP notification error: {sanity}"
            );
            run_bench(name, cfg, || {
                let resp = rt.block_on(server.dispatch(black_box(&req), &ctx));
                black_box(resp.len());
            })
        }

        "mcp/dispatch_publish_widget" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            let mut scene = SceneGraph::new(1920.0, 1080.0);
            scene.zone_registry = ZoneRegistry::with_defaults();
            let tab_id = scene.create_tab("mcp", 0).expect("create_tab");
            scene
                .widget_registry
                .register_definition(multi_layer_gauge_definition("bench-gauge"));
            scene.widget_registry.register_instance(WidgetInstance {
                id: SceneId::new(),
                widget_type_name: "bench-gauge".to_owned(),
                tab_id,
                geometry_override: None,
                contention_override: None,
                instance_name: "bench-gauge".to_owned(),
                current_params: HashMap::new(),
                auto_clear_ms: None,
            });
            let server = McpServer::new(scene).with_config(McpConfig::with_psk(BENCH_PSK));
            let ctx = CallerContext::with_bearer(BENCH_PSK);
            let requests: Vec<String> = (0..16usize)
                .map(|i| {
                    let pct = (i * 6) % 101;
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": i + 1,
                        "method": "tools/call",
                        "params": {
                            "name": "hud_publish",
                            "arguments": {
                                "surface": "widget:bench-gauge",
                                "params": {
                                    "level": (pct as f64) / 100.0,
                                    "label": format!("{pct}%")
                                }
                            }
                        }
                    })
                    .to_string()
                })
                .collect();
            let sanity = rt.block_on(server.dispatch(&requests[0], &ctx));
            assert!(
                !sanity.contains("\"isError\":true") && !sanity.contains("\"error\""),
                "unexpected MCP widget error: {sanity}"
            );
            let mut idx = 0usize;
            run_bench(name, cfg, || {
                let body = &requests[idx % requests.len()];
                let resp = rt.block_on(server.dispatch(black_box(body), &ctx));
                black_box(resp.len());
                idx = idx.wrapping_add(1);
            })
        }

        "runtime/hit_test_snapshot_build" => {
            let (scene, _probes) = build_populated_20_tile_scene();
            run_bench(name, cfg, || {
                let snap = HitTestSnapshot::from_scene(black_box(&scene));
                black_box(snap);
            })
        }

        "runtime/hit_test_snapshot_query" => {
            let (scene, probes) = build_populated_20_tile_scene();
            let snap = HitTestSnapshot::from_scene(&scene);
            let mut idx = 0usize;
            run_bench(name, cfg, || {
                let (x, y) = probes[idx % probes.len()];
                let hit = snap.hit_test(black_box(x), black_box(y));
                black_box(hit.is_some());
                idx = idx.wrapping_add(1);
            })
        }

        other => panic!("unknown CPU benchmark: {other}"),
    }
}

// ─── Headless frame/signature benchmarks (--include-gpu, feature = headless) ─

#[cfg(feature = "headless")]
fn run_gpu_benchmarks(names: &[&str], cfg: &CliConfig) -> Vec<BenchStats> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for headless compositor");

    let mut compositor = rt
        .block_on(Compositor::new_headless(1920, 1080))
        .expect("Compositor::new_headless (pin llvmpipe via VK_ICD_FILENAMES)");

    // Realistic 2-display desktop layout: primary 1920x1080 + secondary 1920x1080.
    let zone_displays = HashMap::from([("subtitle".to_owned(), "DISPLAY2".to_owned())]);
    let layout = DisplayLayout::new(
        vec![
            DisplayRect {
                name: "DISPLAY1".to_owned(),
                rect: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                primary: true,
            },
            DisplayRect {
                name: "DISPLAY2".to_owned(),
                rect: Rect::new(1920.0, 0.0, 1920.0, 1080.0),
                primary: false,
            },
        ],
        &zone_displays,
    );
    compositor.set_display_layout(layout);

    // Scene with 12-row dock, active notifications, secondary subtitle, and a
    // scrolled markdown portal containing inline and fenced code blocks.
    let (mut scene, tab_id) = build_dock_roster_12_sessions_scene();
    let portal_ns = scoped_namespace("claude", "portal-code");
    let lease_id = scene.grant_lease(&portal_ns, 3_600_000);
    let portal_tile_id = scene
        .create_tile(
            tab_id,
            &portal_ns,
            lease_id,
            Rect::new(260.0, 40.0, 1180.0, 960.0),
            50,
        )
        .expect("create scrolled portal tile");
    let portal_view = make_portal_view("portal-code", 18, 2);
    let portal_tokens = PortalVisualTokens {
        timestamp_granularity: TimestampGranularity::PerTurn,
        ..Default::default()
    };
    let rendered = render_portal(
        &portal_view,
        &portal_tokens,
        PortalSize {
            width: 1180.0,
            height: 960.0,
        },
        scene.now_wall_us(),
    );
    scene
        .set_tile_root_tree(portal_tile_id, rendered.root, rendered.children)
        .expect("set scrolled portal tree");
    scene
        .set_portal_surface(portal_tile_id, rendered.surface, &portal_ns)
        .expect("set scrolled portal surface");
    scene
        .set_tile_scroll_offset_local(portal_tile_id, 0.0, 420.0)
        .expect("scroll portal tile");
    scene
        .publish_to_zone(
            "subtitle",
            ZoneContent::StreamText("Secondary display subtitle caption".to_owned()),
            "agent-sub",
            None,
            None,
            None,
        )
        .expect("publish secondary subtitle");

    let token_map = resolved_theme_token_map();
    let md_tokens = MarkdownTokens::from_token_map(&token_map);
    let mut verify_cache = MarkdownCache::new();
    let sample_md = make_rich_markdown_doc();
    let parsed_sample = verify_cache.prime(&sample_md, &md_tokens);
    assert!(
        parsed_sample
            .spans
            .iter()
            .any(|s| s.attr.background_color.is_some()),
        "expected GPU portal theme tokens to populate code background_color"
    );
    assert!(
        parsed_sample.spans.iter().any(|s| s.attr.monospace
            && s.attr.color.is_some()
            && s.attr.color != md_tokens.code_color),
        "expected GPU portal theme tokens to populate syntax colors"
    );
    compositor.set_token_map(token_map);
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);

    let surface = HeadlessSurface::new(&compositor.device, 1920, 1080);
    let primary_target = FrameTarget::primary(1920, 1080);
    let secondary_target = FrameTarget {
        x: 1920.0,
        y: 0.0,
        width: 1920,
        height: 1080,
        primary: false,
    };
    let sig_build = compositor.build_windowed_frame(&mut scene, 1920, 1080);

    let mut out = Vec::with_capacity(names.len());
    for &name in names {
        let stats = match name {
            "frame/build_windowed_portal_and_zones" => run_bench(name, cfg, || {
                let build = compositor.build_windowed_frame(&mut scene, 1920, 1080);
                black_box(build);
            }),
            "frame/display_signature_primary" => run_bench(name, cfg, || {
                let sig = compositor.display_frame_signature(
                    black_box(&sig_build),
                    black_box(&primary_target),
                    Some("DISPLAY1"),
                );
                black_box(sig);
            }),
            "frame/display_signature_secondary" => run_bench(name, cfg, || {
                let sig = compositor.display_frame_signature(
                    black_box(&sig_build),
                    black_box(&secondary_target),
                    Some("DISPLAY2"),
                );
                black_box(sig);
            }),
            "frame/render_headless_portal_code" => run_bench(name, cfg, || {
                let telemetry = compositor.render_frame_headless(&mut scene, &surface);
                black_box(telemetry.frame_number);
            }),
            other => panic!("unknown GPU/frame benchmark: {other}"),
        };
        out.push(stats);
    }
    out
}

// ─── Lightweight self-test (--self-test) ─────────────────────────────────────

fn run_self_test() -> Result<(), String> {
    // 1. CLI parsing including cargo-injected flags.
    let parsed = parse_args([
        "--bench",
        "--nocapture",
        "--filter",
        "scene/",
        "--samples",
        "12",
        "--warmup-ms",
        "25",
        "--sample-ms",
        "5",
        "--include-gpu",
        "--json",
        "/tmp/out.json",
        "--compare",
        "/tmp/base.json",
    ])?;
    assert_eq!(parsed.filter.as_deref(), Some("scene/"));
    assert_eq!(parsed.samples, 12);
    assert_eq!(parsed.warmup_ms, 25);
    assert_eq!(parsed.sample_ms, 5);
    assert!(parsed.include_gpu);
    assert_eq!(parsed.json_path, Some(PathBuf::from("/tmp/out.json")));
    assert_eq!(parsed.compare_path, Some(PathBuf::from("/tmp/base.json")));
    assert!(parse_args(["--samples", "0"]).is_err());
    assert!(parse_args(["--unknown-flag"]).is_err());

    // 2. Percentile and summary statistics math.
    let stats = summarize_samples("test/math", vec![50.0, 10.0, 40.0, 20.0, 30.0], 100);
    assert!((stats.min_ns - 10.0).abs() < 1e-9);
    assert!((stats.mean_ns - 30.0).abs() < 1e-9);
    assert!((stats.median_ns - 30.0).abs() < 1e-9);
    assert!((stats.p95_ns - 48.0).abs() < 1e-9);
    assert!((stats.p99_ns - 49.6).abs() < 1e-9);

    // 3. Auto unit formatting.
    assert_eq!(format_duration_ns(42.5), "42.5 ns");
    assert_eq!(format_duration_ns(12_345.0), "12.35 µs");
    assert_eq!(format_duration_ns(2_500_000.0), "2.500 ms");

    // 4. JSON round-trip and comparison calculation.
    let report = BenchReport {
        schema: SCHEMA_VERSION.to_owned(),
        config: BenchConfigMeta {
            samples: 5,
            warmup_ms: 10,
            sample_ms: 5,
            include_gpu: false,
            filter: None,
        },
        benchmarks: vec![stats],
    };
    let encoded = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    let decoded: BenchReport = serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
    assert_eq!(decoded.schema, SCHEMA_VERSION);
    let faster = summarize_samples("test/math", vec![15.0, 15.0, 15.0], 100);
    let cmp = compute_comparisons(&decoded, &[faster]);
    assert_eq!(cmp.len(), 1);
    assert!((cmp[0].pct_change - (-50.0)).abs() < 1e-9);
    assert!((cmp[0].speedup - 2.0).abs() < 1e-9);

    println!("microbench self-test: ok");
    Ok(())
}

// ─── Main entry point ────────────────────────────────────────────────────────

fn main() {
    let cfg = match parse_args(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    if cfg.help {
        print_help();
        return;
    }

    if cfg.self_test {
        if let Err(err) = run_self_test() {
            eprintln!("self-test failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    if cfg.list {
        // `cargo nextest --all-targets` probes custom bench binaries with
        // `--list --format terse` (and `--ignored`). Emit an empty test list
        // so nextest treats this benchmark harness as having zero unit tests.
        if cfg.list_terse {
            return;
        }
        for entry in ALL_BENCHMARKS {
            if entry.gpu && !cfg.include_gpu {
                continue;
            }
            if matches_filter(entry.name, &cfg) {
                let tag = if entry.gpu { " [gpu]" } else { "" };
                println!("{}{}", entry.name, tag);
            }
        }
        return;
    }

    #[cfg(not(feature = "headless"))]
    if cfg.include_gpu {
        eprintln!(
            "error: --include-gpu requires building with `--features headless` \
             (cannot run {} GPU/frame benchmarks without it).",
            ALL_BENCHMARKS.iter().filter(|e| e.gpu).count()
        );
        std::process::exit(2);
    }

    let cpu_names: Vec<&str> = ALL_BENCHMARKS
        .iter()
        .filter(|e| !e.gpu && matches_filter(e.name, &cfg))
        .map(|e| e.name)
        .collect();
    #[cfg(feature = "headless")]
    let gpu_names: Vec<&str> = ALL_BENCHMARKS
        .iter()
        .filter(|e| e.gpu && matches_filter(e.name, &cfg))
        .map(|e| e.name)
        .collect();

    let mut results = Vec::with_capacity(cpu_names.len() + 4);
    for &name in &cpu_names {
        results.push(run_cpu_benchmark(name, &cfg));
    }

    if cfg.include_gpu {
        #[cfg(feature = "headless")]
        if !gpu_names.is_empty() {
            results.extend(run_gpu_benchmarks(&gpu_names, &cfg));
        }
    } else {
        eprintln!(
            "note: skipped {} headless GPU/frame benchmarks (pass --include-gpu with \
             `--features headless` and VK_ICD_FILENAMES pinned to llvmpipe to run them).",
            ALL_BENCHMARKS.iter().filter(|e| e.gpu).count()
        );
    }

    if results.is_empty() {
        eprintln!(
            "warning: no benchmarks matched filter {:?}",
            cfg.filter.as_deref().unwrap_or("")
        );
    } else {
        print_results_table(&results);
    }

    if let Some(ref baseline_path) = cfg.compare_path {
        match std::fs::read_to_string(baseline_path)
            .map_err(|e| format!("failed to read {}: {e}", baseline_path.display()))
            .and_then(|raw| {
                serde_json::from_str::<BenchReport>(&raw)
                    .map_err(|e| format!("failed to parse {}: {e}", baseline_path.display()))
            }) {
            Ok(baseline) => {
                if baseline.schema != SCHEMA_VERSION {
                    eprintln!(
                        "warning: baseline schema {:?} differs from current {:?}",
                        baseline.schema, SCHEMA_VERSION
                    );
                }
                let rows = compute_comparisons(&baseline, &results);
                print_comparison_table(baseline_path, &rows);
            }
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
    }

    if let Some(ref json_path) = cfg.json_path {
        let report = BenchReport {
            schema: SCHEMA_VERSION.to_owned(),
            config: BenchConfigMeta {
                samples: cfg.samples,
                warmup_ms: cfg.warmup_ms,
                sample_ms: cfg.sample_ms,
                include_gpu: cfg.include_gpu,
                filter: cfg.filter.clone(),
            },
            benchmarks: results,
        };
        if let Some(parent) = json_path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            eprintln!("error: failed to create {}: {err}", parent.display());
            std::process::exit(1);
        }
        match serde_json::to_string_pretty(&report) {
            Ok(payload) => {
                if let Err(err) = std::fs::write(json_path, format!("{payload}\n")) {
                    eprintln!("error: failed to write {}: {err}", json_path.display());
                    std::process::exit(1);
                }
                println!("\nWrote JSON report to {}", json_path.display());
            }
            Err(err) => {
                eprintln!("error: failed to serialize JSON report: {err}");
                std::process::exit(1);
            }
        }
    }
}
