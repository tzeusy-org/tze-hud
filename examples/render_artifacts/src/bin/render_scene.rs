//! Offline scene authoring through the windowed build/capture seam.
//! No listener, configured credential, runtime process, or desktop capture.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tze_hud_compositor::widget::{WidgetRenderPlan, rasterize_widget_render_plan};
use tze_hud_compositor::{
    CapturedFrame, Compositor, FrameTarget, SystemCardControl, SystemCardControlState,
    SystemCardKind, SystemCardModel,
};
use tze_hud_config::loader::TzeHudConfig;
use tze_hud_config::raw::{RawConfig, RawDesignTokens};
use tze_hud_config::themes::{DEFAULT_THEME, selected_theme_name};
use tze_hud_config::tokens::{CANONICAL_TOKENS, parse_color_hex};
use tze_hud_mcp::{CallerContext, McpConfig, McpServer};
use tze_hud_runtime::operator::screenshot::encode_png;
use tze_hud_runtime::run_scene_startup;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::types::WidgetInstance;
use tze_hud_widget::loader::{BundleScanResult, LoadedBundle, load_bundle_dir_with_tokens};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MAX_INPUT: usize = 1024 * 1024;
const DEFAULT_SCENE_CAPTURE_MS: u64 = 250;
const LOCAL_IDENTITY: &str = "offline-render-scene-not-a-paired-credential";
const HELP: &str = "Usage: render-scene (--fixture FILE | --system-card JSON | --widget BUNDLE --params JSON) --output PNG\n\
    [--config TOML (scene/card mode)] [--theme tonal-glass|classic|blueprint] [--tokens TOML]\n\
    [--width PX] [--height PX]\n\
    [--capture-at-ms MS] [--drag-hover-at X,Y (fixture only)]\n\
Scene defaults: 1920x1080, tonal-glass, fixture checkpoint at 250ms (explicit 0ms is the first frame).\n\
Capture bounds: 1..8192 per axis, <=16M pixels; scenes also require device texture support; checkpoint <=5000ms.\n\
Output must not exist. JSON manifest is printed to stdout; compile time is separate.";

#[derive(Clone, Debug)]
struct Args {
    fixture: Option<PathBuf>,
    system_card: Option<PathBuf>,
    widget: Option<PathBuf>,
    config: Option<PathBuf>,
    params: Value,
    theme: Option<String>,
    tokens: Option<PathBuf>,
    width: u32,
    height: u32,
    capture_at_ms: u64,
    drag_hover_at: Option<[f32; 2]>,
    output: PathBuf,
}

fn error(message: impl Into<String>) -> Box<dyn std::error::Error> {
    std::io::Error::other(message.into()).into()
}

fn parse_args(values: impl IntoIterator<Item = String>) -> Result<Option<Args>> {
    let mut values = values.into_iter();
    let mut args = Args {
        fixture: None,
        system_card: None,
        widget: None,
        config: None,
        params: json!({}),
        theme: None,
        tokens: None,
        width: 1920,
        height: 1080,
        capture_at_ms: DEFAULT_SCENE_CAPTURE_MS,
        drag_hover_at: None,
        output: PathBuf::new(),
    };
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = values.next() {
        if matches!(flag.as_str(), "--help" | "-h") {
            return Ok(None);
        }
        if !seen.insert(flag.clone()) {
            return Err(error(format!("duplicate argument {flag}")));
        }
        let value = values
            .next()
            .ok_or_else(|| error(format!("{flag} needs a value")))?;
        match flag.as_str() {
            "--fixture" => args.fixture = Some(value.into()),
            "--system-card" => args.system_card = Some(value.into()),
            "--widget" => args.widget = Some(value.into()),
            "--config" => args.config = Some(value.into()),
            "--params" => {
                if value.len() > MAX_INPUT {
                    return Err(error("params exceed 1MiB"));
                }
                args.params = serde_json::from_str(&value)?;
                if !args.params.is_object() {
                    return Err(error("params must be a JSON object"));
                }
            }
            "--theme" => args.theme = Some(value),
            "--tokens" => args.tokens = Some(value.into()),
            "--width" => args.width = value.parse()?,
            "--height" => args.height = value.parse()?,
            "--capture-at-ms" => args.capture_at_ms = value.parse()?,
            "--drag-hover-at" => {
                let (x, y) = value
                    .split_once(',')
                    .ok_or_else(|| error("drag hover needs X,Y"))?;
                args.drag_hover_at = Some([x.parse()?, y.parse()?]);
            }
            "--output" => args.output = value.into(),
            _ => return Err(error(format!("unknown argument {flag}; use --help"))),
        }
    }
    if [
        args.fixture.is_some(),
        args.system_card.is_some(),
        args.widget.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count()
        != 1
    {
        return Err(error(
            "choose exactly one of --fixture, --system-card and --widget",
        ));
    }
    if args.widget.is_none() && seen.contains("--params") {
        return Err(error("--params belongs to --widget"));
    }
    if args.widget.is_some() && !seen.contains("--capture-at-ms") {
        args.capture_at_ms = 0;
    }
    validate_args(&args)?;
    Ok(Some(args))
}

fn validate_args(args: &Args) -> Result<()> {
    if args.config.is_some() && args.widget.is_some() {
        return Err(error("--config belongs to --fixture or --system-card"));
    }
    if args.width == 0
        || args.height == 0
        || args.width > 8192
        || args.height > 8192
        || u64::from(args.width) * u64::from(args.height) > 16 * 1024 * 1024
    {
        return Err(error(
            "dimensions must be positive, <=8192 per axis and <=16M pixels",
        ));
    }
    if let Some([x, y]) = args.drag_hover_at {
        if args.fixture.is_none()
            || !x.is_finite()
            || !y.is_finite()
            || x < 0.0
            || y < 0.0
            || x >= args.width as f32
            || y >= args.height as f32
        {
            return Err(error(
                "drag hover belongs to fixture mode and must be inside the viewport",
            ));
        }
    }
    if args.capture_at_ms > 5000 {
        return Err(error("capture checkpoint exceeds 5000ms"));
    }
    if args.output.as_os_str().is_empty() {
        return Err(error("--output is required"));
    }
    if args.output.exists() {
        return Err(error("output already exists; choose a fresh PNG path"));
    }
    Ok(())
}

fn bounded_read(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_INPUT {
        return Err(error("input exceeds 1MiB"));
    }
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenFile {
    design_tokens: RawDesignTokens,
}

fn raw_config(args: &Args) -> Result<(RawConfig, String)> {
    // Capture owner settings through the same validated startup as production.
    // The supplied file is offline input; no configured listener or agent starts.
    let bytes = match &args.config {
        Some(path) => bounded_read(path)?,
        None => include_bytes!("../../../../app/tze_hud_app/config/production.toml").to_vec(),
    };
    let mut raw: RawConfig = toml::from_str(std::str::from_utf8(&bytes)?)?;
    let mut tokens = match &args.tokens {
        Some(path) => {
            toml::from_str::<TokenFile>(std::str::from_utf8(&bounded_read(path)?)?)?.design_tokens
        }
        None => raw.design_tokens.take().unwrap_or_default(),
    };
    for token in CANONICAL_TOKENS {
        if parse_color_hex(token.default_value).is_some()
            && tokens
                .0
                .get(token.key)
                .is_some_and(|value| parse_color_hex(value).is_none())
        {
            return Err(error(format!(
                "invalid color override for {}: expected #RRGGBB or #RRGGBBAA",
                token.key
            )));
        }
    }
    if let Some(theme) = &args.theme {
        tokens.0.insert("theme".into(), theme.clone());
    }
    raw.design_tokens = Some(tokens);
    let text = toml::to_string(&raw)?;
    let mut config = TzeHudConfig::parse(&text).map_err(|e| {
        error(format!(
            "config parse at {}:{}: {}",
            e.line, e.column, e.message
        ))
    })?;
    config.normalize();
    let errors = config.validate();
    if !errors.is_empty() {
        return Err(error(format!("invalid config/theme/tokens: {errors:?}")));
    }
    Ok((raw, hash(&bytes)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    #[serde(default = "publish_action")]
    action: String,
    zone: Option<String>,
    widget: Option<String>,
    content: Option<Value>,
    params: Option<Value>,
    key: Option<String>,
    ttl_ms: Option<u64>,
    delay_ms: Option<u64>,
}

fn publish_action() -> String {
    "publish".into()
}

impl Message {
    fn request(&self, id: usize) -> Result<Value> {
        let surface = match (&self.zone, &self.widget) {
            (Some(zone), None) => format!("zone:{zone}"),
            (None, Some(widget)) => format!("widget:{widget}"),
            _ => return Err(error("each message needs exactly one zone or widget")),
        };
        let mut args = serde_json::Map::new();
        args.insert("surface".into(), surface.into());
        let name = match self.action.as_str() {
            "publish" => {
                match (&self.zone, &self.content, &self.params) {
                    (Some(_), Some(content), None) => {
                        args.insert("content".into(), content.clone());
                    }
                    (None, None, Some(params)) if params.is_object() => {
                        args.insert("params".into(), params.clone());
                    }
                    _ => {
                        return Err(error(
                            "publish needs zone content or widget params, never both",
                        ));
                    }
                }
                args.insert("ttl_ms".into(), self.ttl_ms.unwrap_or(60_000).into());
                if let Some(value) = &self.key {
                    args.insert("key".into(), value.clone().into());
                }
                if let Some(value) = self.delay_ms {
                    args.insert("delay_ms".into(), value.into());
                }
                "hud_publish"
            }
            "clear" | "hold" => {
                if self.content.is_some()
                    || self.params.is_some()
                    || self.key.is_some()
                    || self.delay_ms.is_some()
                {
                    return Err(error("clear/hold do not accept publish fields"));
                }
                if self.action == "clear" {
                    if self.ttl_ms.is_some() {
                        return Err(error("clear does not take ttl_ms"));
                    }
                    "hud_clear"
                } else {
                    args.insert("ttl_ms".into(), self.ttl_ms.unwrap_or(0).into());
                    "hud_hold"
                }
            }
            _ => {
                return Err(error(
                    "unsupported fixture action; use publish, clear or hold",
                ));
            }
        };
        Ok(
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}),
        )
    }
}

fn server(scene: SceneGraph, tokens: &HashMap<String, String>) -> McpServer {
    let mut config = McpConfig::with_psk(LOCAL_IDENTITY);
    config.widget_transition_ms =
        tze_hud_config::tokens::resolve_motion_duration_ms(tokens, "motion.state.ms");
    McpServer::new(scene).with_config(config)
}

async fn dispatch(server: &McpServer, request: &Value) -> Result<()> {
    let response: Value = serde_json::from_str(
        &server
            .dispatch(
                &request.to_string(),
                &CallerContext::with_bearer(LOCAL_IDENTITY),
            )
            .await,
    )?;
    if let Some(err) = response.get("error") {
        return Err(error(format!("fixture request rejected: {err}")));
    }
    let result = response
        .get("result")
        .ok_or_else(|| error("missing MCP result"))?;
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("typed fixture rejected");
        return Err(error(format!(
            "fixture rejected: {}",
            text.chars().take(512).collect::<String>()
        )));
    }
    Ok(())
}

async fn settle(server: &McpServer, at_ms: u64) -> Result<()> {
    tokio::time::sleep(Duration::from_millis(at_ms)).await;
    let handle = server.scene_handle();
    let mut scene = handle.lock().await;
    for due in scene.apply_due_publications() {
        if let Err(rejected) = due.result {
            return Err(error(format!("scheduled fixture rejected: {rejected:?}")));
        }
    }
    scene.drain_expired_zone_publications();
    scene.drain_expired_widget_publications();
    Ok(())
}

#[derive(Clone, Copy)]
enum AlphaDomain {
    SrgbBytes,
    LinearFramebuffer,
}

fn straight_alpha(mut frame: CapturedFrame, domain: AlphaDomain) -> Result<CapturedFrame> {
    if frame.rgba.len() != frame.width as usize * frame.height as usize * 4 {
        return Err(error("invalid RGBA buffer length"));
    }
    for pixel in frame.rgba.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = if alpha == 0 {
                0
            } else {
                match domain {
                    AlphaDomain::SrgbBytes => {
                        ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8
                    }
                    AlphaDomain::LinearFramebuffer => {
                        // An sRGB render attachment encodes the premultiplied
                        // linear result. Undo that transfer before dividing.
                        let encoded = f64::from(*channel) / 255.0;
                        let linear = if encoded <= 0.04045 {
                            encoded / 12.92
                        } else {
                            ((encoded + 0.055) / 1.055).powf(2.4)
                        };
                        let straight = (linear * 255.0 / f64::from(alpha)).min(1.0);
                        let encoded = if straight <= 0.0031308 {
                            12.92 * straight
                        } else {
                            1.055 * straight.powf(1.0 / 2.4) - 0.055
                        };
                        (encoded * 255.0).round() as u8
                    }
                }
            };
        }
    }
    Ok(frame)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardFixture {
    kind: String,
    title: String,
    lines: Vec<String>,
    host: Option<String>,
    /// The pairing chord hint line.
    #[serde(default)]
    hint: Option<String>,
    /// Pairing controls to draw (`code`, `mcp`, `close`) and their state.
    #[serde(default)]
    controls: Vec<ControlFixture>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlFixture {
    id: String,
    #[serde(default)]
    hovered: bool,
    #[serde(default)]
    pressed: bool,
    #[serde(default)]
    copied: Option<bool>,
}

async fn render_fixture(args: &Args, raw: &RawConfig) -> Result<(CapturedFrame, Value)> {
    let path = args
        .fixture
        .as_ref()
        .or(args.system_card.as_ref())
        .ok_or_else(|| error("missing scene/card fixture"))?;
    let bytes = bounded_read(path)?;
    // Direct owner-only model injection is offline only: no listener, pairing
    // state, issued code, or agent surface is created by this authoring tool.
    let (messages, card) = if args.system_card.is_some() {
        let card: CardFixture = serde_json::from_slice(&bytes)?;
        let kind = match card.kind.as_str() {
            "pairing" => SystemCardKind::Pairing,
            "toast" => SystemCardKind::Toast,
            _ => return Err(error("system-card kind must be pairing or toast")),
        };
        if kind == SystemCardKind::Pairing && card.lines.is_empty() {
            return Err(error("pairing fixture needs its synthetic code line"));
        }
        (
            Vec::new(),
            Some(SystemCardModel {
                kind,
                title: card.title,
                lines: card.lines,
                host: card.host,
                hint: card.hint,
                controls: card
                    .controls
                    .into_iter()
                    .map(|c| {
                        let control = match c.id.as_str() {
                            "code" => SystemCardControl::Code,
                            "mcp" => SystemCardControl::Mcp,
                            "close" => SystemCardControl::Close,
                            _ => {
                                return Err(error(
                                    "system-card control must be code, mcp or close",
                                ));
                            }
                        };
                        Ok(SystemCardControlState {
                            control,
                            hovered: c.hovered,
                            pressed: c.pressed,
                            copied: c.copied,
                        })
                    })
                    .collect::<Result<_>>()?,
            }),
        )
    } else {
        let messages: Vec<Message> = serde_json::from_slice(&bytes)?;
        if messages.is_empty() || messages.len() > 1024 {
            return Err(error("fixture must contain 1..1024 messages"));
        }
        (messages, None)
    };
    let requests = messages
        .iter()
        .enumerate()
        .map(|(i, m)| m.request(i + 1))
        .collect::<Result<Vec<_>>>()?;
    // Allocate the device before the scene/publications: GPU initialization
    // must not consume their TTL or move a requested delayed checkpoint.
    // Typed dispatch still completes before frame construction or output.
    let mut compositor = Compositor::new_headless(args.width, args.height).await?;
    let adapter = compositor.adapter_info();
    if adapter.device_type != "Cpu"
        || !(adapter.name.to_lowercase().contains("llvmpipe")
            || adapter.driver.to_lowercase().contains("llvmpipe"))
    {
        return Err(error(
            "scene capture requires Mesa llvmpipe; use just render-scene on Linux/WSL",
        ));
    }
    let adapter = json!({"name":adapter.name,"backend":adapter.backend,"device_type":adapter.device_type,"driver":adapter.driver,"driver_info":adapter.driver_info});
    let device_limits =
        json!({"max_texture_dimension_2d":compositor.device.limits().max_texture_dimension_2d});
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    compositor.init_text_renderer(format);
    compositor.init_widget_renderer(format);
    compositor.overlay_mode =
        raw.runtime.as_ref().and_then(|r| r.profile.as_deref()) == Some("overlay");
    let mut scene = SceneGraph::new(args.width as f32, args.height as f32);
    let config_parent = args.config.as_deref().and_then(Path::parent);
    let startup = run_scene_startup(
        raw,
        config_parent,
        &mut scene,
        tze_hud_config::tokens::OsPreferences::default(),
    )?;
    let server = server(scene, &startup.global_tokens);
    compositor.set_token_map(startup.global_tokens);
    compositor.set_system_card(card);
    let renderer = compositor
        .widget_renderer_mut()
        .ok_or_else(|| error("widget renderer unavailable"))?;
    for (kind, file, bytes) in startup.widget_svg_assets {
        renderer.register_svg(&kind, &file, bytes);
    }
    for request in &requests {
        dispatch(&server, request).await?;
    }
    // The first real frame starts the compositor's publication transitions.
    // Sleeping before that build would capture their first instant at any delay.
    // Explicit zero remains the initial frame; positive checkpoints begin from
    // the immediate, due-batch/TTL-consistent scene without holding its lock
    // across the wait. Scheduled publications still enter when their owner
    // applies them at the requested checkpoint.
    if args.capture_at_ms > 0 {
        settle(&server, 0).await?;
        let handle = server.scene_handle();
        let mut scene = handle.lock().await;
        compositor.prime_markdown_cache(&scene);
        compositor.prime_truncation_cache(&scene);
        let _initial = compositor.build_windowed_frame(&mut scene, args.width, args.height);
    }
    settle(&server, args.capture_at_ms).await?;
    let handle = server.scene_handle();
    let mut scene = handle.lock().await;
    compositor.prime_markdown_cache(&scene);
    compositor.prime_truncation_cache(&scene);
    let mut build = compositor.build_windowed_frame(&mut scene, args.width, args.height);
    let mut drag_handle_hovered = false;
    if let Some([x, y]) = args.drag_hover_at {
        // Authoring intent only: resolve against the actual frame snapshot,
        // using the same hover mirror as the runtime. No OS input is injected.
        compositor.populate_zone_hit_regions(&mut scene, args.width as f32, args.height as f32);
        let target =
            tze_hud_runtime::HitTestSnapshot::from_scene(&scene).drag_handle_hover_target(x, y);
        drag_handle_hovered = target.is_some();
        *compositor.drag_handle_hover_state.lock().unwrap() = target;
        compositor.drain_local_composer_and_needs_render();
        build = compositor.build_windowed_frame(&mut scene, args.width, args.height);
    }
    let frame = compositor.capture_windowed_frame(
        &build,
        &FrameTarget::primary(args.width, args.height),
        format,
    )?;
    Ok((
        frame,
        json!({"pipeline":"windowed build/capture","fixture":path,"fixture_sha256":hash(&bytes),"messages_applied":messages.len(),"owner_only_system_card":args.system_card.is_some(),"checkpoint":"after all ordered messages; latest-wins per surface","capture_at_ms":args.capture_at_ms,"drag_hover_at":args.drag_hover_at,"drag_handle_hovered":drag_handle_hovered,"adapter":adapter,"device_limits":device_limits}),
    ))
}

fn widget_instance(bundle: &LoadedBundle, scene: &SceneGraph) -> Result<WidgetInstance> {
    Ok(WidgetInstance {
        id: tze_hud_scene::types::SceneId::new(),
        widget_type_name: bundle.definition.id.clone(),
        tab_id: scene.active_tab.ok_or_else(|| error("no startup tab"))?,
        geometry_override: None,
        contention_override: None,
        instance_name: "render-widget".into(),
        current_params: bundle
            .definition
            .parameter_schema
            .iter()
            .map(|p| (p.name.clone(), p.default_value.clone()))
            .collect(),
        auto_clear_ms: None,
    })
}

async fn render_widget(args: &Args, raw: &RawConfig) -> Result<(CapturedFrame, Value)> {
    let path = args
        .widget
        .as_ref()
        .ok_or_else(|| error("missing bundle"))?;
    let mut scene = SceneGraph::new(args.width as f32, args.height as f32);
    let startup = run_scene_startup(
        raw,
        None,
        &mut scene,
        tze_hud_config::tokens::OsPreferences::default(),
    )?;
    let bundle = match load_bundle_dir_with_tokens(path, &startup.global_tokens) {
        BundleScanResult::Ok(bundle) => bundle,
        BundleScanResult::Err(err) => return Err(error(format!("invalid widget bundle: {err}"))),
    };
    scene
        .widget_registry
        .register_definition(bundle.definition.clone());
    let instance = widget_instance(&bundle, &scene)?;
    scene.widget_registry.register_instance(instance);
    let server = server(scene, &startup.global_tokens);
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"widget:render-widget","params":args.params,"ttl_ms":0}}});
    dispatch(&server, &request).await?;
    settle(&server, args.capture_at_ms).await?;
    let handle = server.scene_handle();
    let scene = handle.lock().await;
    let params = &scene.widget_registry.instances["render-widget"].current_params;
    let layers = bundle
        .definition
        .layers
        .iter()
        .map(|layer| {
            let bytes = bundle
                .svg_contents
                .get(&layer.svg_file)
                .ok_or_else(|| error("bundle layer missing"))?;
            Ok((std::str::from_utf8(bytes)?, layer.bindings.as_slice()))
        })
        .collect::<Result<Vec<_>>>()?;
    let plan = WidgetRenderPlan::compile(&layers);
    let constraints = bundle
        .definition
        .parameter_schema
        .iter()
        .filter_map(|p| {
            p.constraints.as_ref().map(|c| {
                (
                    p.name.clone(),
                    (c.f32_min.unwrap_or(0.0), c.f32_max.unwrap_or(1.0)),
                )
            })
        })
        .collect();
    let pixmap = rasterize_widget_render_plan(&plan, &constraints, params, args.width, args.height)
        .ok_or_else(|| error("widget layers failed to rasterize"))?;
    let layer_hashes = bundle
        .definition
        .layers
        .iter()
        .map(|l| json!({"file":l.svg_file,"sha256":hash(&bundle.svg_contents[&l.svg_file])}))
        .collect::<Vec<_>>();
    Ok((
        CapturedFrame {
            width: args.width,
            height: args.height,
            rgba: pixmap.data().to_vec(),
        },
        json!({"pipeline":"WidgetRenderPlan primitive/resvg CPU","bundle":path,"manifest_sha256":hash(&bounded_read(&path.join("widget.toml"))?),"resolved_layer_hashes":layer_hashes,"params_sha256":hash(&serde_json::to_vec(&args.params)?),"capture_at_ms":args.capture_at_ms,"adapter":null}),
    ))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_png(path: &Path, bytes: &[u8]) -> Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".render-scene-{}-{}.tmp",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        // Same-filesystem link is atomic and refuses an existing destination.
        fs::hard_link(&temporary, path)?;
        Ok(())
    })();
    drop(file);
    fs::remove_file(&temporary)?;
    result
}

async fn execute(args: &Args) -> Result<Value> {
    validate_args(args)?;
    let start = Instant::now();
    let (raw, config_sha256) = raw_config(args)?;
    let (frame, mut manifest) = if args.widget.is_none() {
        render_fixture(args, &raw).await?
    } else {
        render_widget(args, &raw).await?
    };
    let domain = if args.widget.is_none() {
        AlphaDomain::LinearFramebuffer
    } else {
        AlphaDomain::SrgbBytes
    };
    let png = encode_png(&straight_alpha(frame, domain)?)
        .map_err(|e| error(format!("PNG encoding failed: {e:?}")))?;
    write_png(&args.output, &png)?;
    let git = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned());
    // The binary's own build provenance: a run from a stale build (a shared
    // target dir, another checkout's binary) reports the head it was built
    // from, so a manifest never vouches for pixels from other source.
    let built_from = env!("RENDER_SCENE_BUILD_HEAD");
    let built_dirty = env!("RENDER_SCENE_BUILD_DIRTY");
    let provenance_consistent = git.as_deref() == Some(built_from) && built_dirty == "false";
    if !provenance_consistent {
        eprintln!(
            "render-scene: provenance mismatch: built from {built_from} (dirty: {built_dirty}), \
             checkout HEAD {}; commit and rebuild before using these pixels as evidence",
            git.as_deref().unwrap_or("unknown")
        );
    }
    manifest["checkout_head_at_invocation"] = json!(git);
    manifest["compiled_head"] = json!(built_from);
    // "unknown" (no git at build time) stays a string, never a false clean.
    manifest["compiled_tree_dirty"] = match built_dirty {
        "true" => json!(true),
        "false" => json!(false),
        other => json!(other),
    };
    manifest["provenance_consistent"] = json!(provenance_consistent);
    manifest["config_source"] = json!(args.config);
    manifest["config_sha256"] = json!(config_sha256);
    manifest["compiled_example_source_sha256"] = json!(hash(include_bytes!("render_scene.rs")));
    manifest["theme"] = json!(
        raw.design_tokens
            .as_ref()
            .map(|t| selected_theme_name(&t.0))
            .unwrap_or(DEFAULT_THEME)
    );
    let tokens = tze_hud_config::themes::resolve_config_tokens(
        &raw.design_tokens
            .as_ref()
            .ok_or_else(|| error("missing tokens"))?
            .0,
    )
    .into_iter()
    .collect::<BTreeMap<_, _>>();
    manifest["resolved_tokens_sha256"] = json!(hash(&serde_json::to_vec(&tokens)?));
    manifest["dimensions"] = json!([args.width, args.height]);
    manifest["output"] = json!(args.output);
    manifest["png_sha256"] = json!(hash(&png));
    manifest["png_bytes"] = json!(png.len());
    manifest["alpha"] = json!(if args.widget.is_none() {
        "straight sRGB RGBA: decode GPU sRGB attachment, unpremultiply linear RGB, encode sRGB; alpha0 transparent black"
    } else {
        "straight sRGB RGBA: unpremultiply tiny-skia sRGB bytes; alpha0 transparent black"
    });
    manifest["elapsed_ms"] = json!(start.elapsed().as_secs_f64() * 1000.0);
    manifest["timing_scope"] = json!(
        "inside execute including validation/startup/raster/capture/encode/write; use external wall time for full invocation, exclude compilation"
    );
    Ok(manifest)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let Some(args) = parse_args(std::env::args().skip(1))? else {
        println!("{HELP}");
        return Ok(());
    };
    println!("{}", serde_json::to_string_pretty(&execute(&args).await?)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn scene_args(dir: &Path) -> Args {
        Args {
            fixture: Some(dir.join("scene.json")),
            system_card: None,
            widget: None,
            config: None,
            params: json!({}),
            theme: Some("tonal-glass".into()),
            tokens: None,
            width: 1920,
            height: 1080,
            capture_at_ms: DEFAULT_SCENE_CAPTURE_MS,
            drag_hover_at: None,
            output: dir.join("scene.png"),
        }
    }

    fn widget_args(dir: &Path) -> Args {
        let bundle = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/widget_bundles/status-indicator");
        Args {
            fixture: None,
            widget: Some(bundle),
            params: json!({"status":"online","label":"PNG","reason":"offline authoring"}),
            width: 252,
            height: 96,
            capture_at_ms: 0,
            ..scene_args(dir)
        }
    }

    fn card_args(dir: &Path) -> Args {
        Args {
            fixture: None,
            system_card: Some(dir.join("pairing.json")),
            width: 800,
            height: 600,
            capture_at_ms: 0,
            ..scene_args(dir)
        }
    }

    #[tokio::test]
    async fn render_scene_rejects_invalid_dimensions_without_writing() {
        let dir = tempdir().unwrap();
        let args = widget_args(dir.path());
        for (width, height) in [(0, 1), (1, 0), (8193, 1), (8192, 8192)] {
            let bad = Args {
                width,
                height,
                ..args.clone()
            };
            let err = execute(&bad).await.unwrap_err();
            assert!(
                err.to_string().starts_with("dimensions"),
                "{width}x{height} failed with {err}"
            );
            assert!(!bad.output.exists());
        }
    }

    #[tokio::test]
    async fn render_scene_rejects_invalid_themes_and_color_overrides() {
        let dir = tempdir().unwrap();
        let args = widget_args(dir.path());
        let bad = Args {
            theme: Some("missing-theme".into()),
            ..args.clone()
        };
        assert!(execute(&bad).await.is_err());
        assert!(!bad.output.exists());
        let tokens = dir.path().join("bad-tokens.toml");
        fs::write(
            &tokens,
            "[design_tokens]\n\"color.primary\" = \"not-a-color\"\n",
        )
        .unwrap();
        let bad = Args {
            tokens: Some(tokens),
            ..args
        };
        assert!(execute(&bad).await.is_err());
        assert!(!bad.output.exists());
    }

    #[tokio::test]
    async fn render_scene_validates_typed_input_and_writes_a_real_png() {
        let dir = tempdir().unwrap();
        let args = widget_args(dir.path());
        let bad = Args {
            params: json!({"status":"not-a-status"}),
            ..args.clone()
        };
        assert!(execute(&bad).await.is_err());
        assert!(!bad.output.exists());
        let manifest = execute(&args).await.expect("typed widget must rasterize");
        let bytes = fs::read(&args.output).unwrap();
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (252, 96));
        assert!(decoded.pixels().any(|p| p[3] > 0));
        assert_eq!(manifest["png_sha256"], hash(&bytes));
        assert!(execute(&args).await.is_err());
        assert_eq!(
            fs::read(&args.output).unwrap(),
            bytes,
            "collision must retain original bytes"
        );
    }

    #[tokio::test]
    async fn render_scene_rasterizes_wide_widgets_on_the_cpu() {
        let dir = tempdir().unwrap();
        let wide_widget = Args {
            width: 4096,
            height: 1,
            ..widget_args(dir.path())
        };
        execute(&wide_widget).await.unwrap();
        assert_eq!(
            image::open(&wide_widget.output)
                .unwrap()
                .to_rgba8()
                .dimensions(),
            (4096, 1)
        );
    }

    #[test]
    fn render_scene_converts_widget_and_framebuffer_alpha_to_straight_rgba() {
        let alpha = straight_alpha(
            CapturedFrame {
                width: 2,
                height: 1,
                rgba: vec![17, 19, 23, 0, 0, 128, 0, 128],
            },
            AlphaDomain::SrgbBytes,
        )
        .unwrap();
        assert_eq!(alpha.rgba, [0, 0, 0, 0, 0, 255, 0, 128]);
        // The red pixel saturates with either transfer function. The midtone
        // distinguishes unpremultiplication in linear light from sRGB bytes.
        let alpha = straight_alpha(
            CapturedFrame {
                width: 2,
                height: 1,
                rgba: vec![188, 0, 0, 128, 128, 0, 0, 128],
            },
            AlphaDomain::LinearFramebuffer,
        )
        .unwrap();
        assert_eq!(alpha.rgba, [255, 0, 0, 128, 175, 0, 0, 128]);
    }

    #[test]
    fn render_scene_rejects_incompatible_input_modes() {
        let dir = tempdir().unwrap();
        let output = dir.path().join("scene.png");
        let output = output.to_str().unwrap();
        assert!(
            parse_args(["--fixture", "a", "--widget", "b", "--output", output].map(str::to_owned))
                .is_err()
        );
        assert!(
            parse_args(["--widget", "a", "--config", "b", "--output", output].map(str::to_owned))
                .is_err()
        );
    }

    #[tokio::test]
    async fn render_scene_rejects_invalid_fixtures_before_gpu_startup() {
        let dir = tempdir().unwrap();
        let args = scene_args(dir.path());
        let fixture = args.fixture.as_ref().unwrap();
        for body in ["{", r#"[{"zone":"subtitle","content":"x","unknown":true}]"#] {
            fs::write(fixture, body).unwrap();
            let err = execute(&args).await.unwrap_err();
            assert!(err.is::<serde_json::Error>(), "{err}");
            assert!(!args.output.exists());
        }
        fs::write(fixture, r#"[{"widget":"main-status","action":"launch"}]"#).unwrap();
        let err = execute(&args).await.unwrap_err();
        assert!(
            err.to_string().contains("unsupported fixture action"),
            "{err}"
        );
        assert!(!args.output.exists());
    }

    #[tokio::test]
    async fn render_scene_rejects_invalid_system_cards_before_gpu_startup() {
        let dir = tempdir().unwrap();
        let args = card_args(dir.path());
        for (invalid, reason) in [
            (
                r#"{"kind":"unknown","title":"Pair","lines":["482913"]}"#,
                "system-card kind",
            ),
            (
                r#"{"kind":"pairing","title":"Pair","lines":[]}"#,
                "synthetic code line",
            ),
        ] {
            fs::write(args.system_card.as_ref().unwrap(), invalid).unwrap();
            let err = execute(&args).await.unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            assert!(!args.output.exists());
        }
    }

    #[test]
    fn render_scene_rejects_nonfinite_and_out_of_bounds_hover_points() {
        let dir = tempdir().unwrap();
        let hover_args = Args {
            drag_hover_at: Some([1500.0, 100.0]),
            ..scene_args(dir.path())
        };
        validate_args(&hover_args).unwrap();
        for point in [[f32::NAN, 0.0], [-1.0, 0.0], [1920.0, 100.0]] {
            assert!(
                validate_args(&Args {
                    drag_hover_at: Some(point),
                    ..hover_args.clone()
                })
                .is_err()
            );
        }
    }

    fn owner_status_args(dir: &Path, style: &str) -> (Args, String) {
        let args = scene_args(dir);
        // Owner-only initial parameters must enter through config startup,
        // while agent fixture publications keep their existing typed surface.
        let config_path = dir.join("owner.toml");
        let (mut owner_config, _) = raw_config(&args).unwrap();
        owner_config
            .design_tokens
            .as_mut()
            .unwrap()
            .0
            .insert("theme".into(), "blueprint".into());
        let status = owner_config
            .tabs
            .iter_mut()
            .flat_map(|tab| &mut tab.widgets)
            .find(|widget| widget.instance_id.as_deref() == Some("main-status"))
            .unwrap();
        status
            .initial_params
            .insert("theme".into(), tze_hud_config::raw::AnyValue(style.into()));
        let owner_text = toml::to_string(&owner_config).unwrap();
        fs::write(&config_path, &owner_text).unwrap();
        let owner_args = Args {
            config: Some(config_path),
            theme: None,
            output: dir.join(format!("owner-{style}.png")),
            ..args
        };
        (owner_args, owner_text)
    }

    #[test]
    fn render_scene_applies_config_then_token_file_then_cli_theme() {
        let dir = tempdir().unwrap();
        let (owner_args, owner_text) = owner_status_args(dir.path(), "minimal");
        let (loaded, digest) = raw_config(&owner_args).unwrap();
        assert_eq!(digest, hash(owner_text.as_bytes()));
        assert_eq!(
            selected_theme_name(&loaded.design_tokens.unwrap().0),
            "blueprint"
        );
        let token_override = dir.path().join("override.toml");
        fs::write(&token_override, "[design_tokens]\ntheme = 'classic'\n").unwrap();
        let override_args = Args {
            tokens: Some(token_override),
            ..owner_args
        };
        let (loaded, _) = raw_config(&override_args).unwrap();
        assert_eq!(
            selected_theme_name(&loaded.design_tokens.unwrap().0),
            "classic"
        );
        let (loaded, _) = raw_config(&Args {
            theme: Some("tonal-glass".into()),
            ..override_args
        })
        .unwrap();
        assert_eq!(
            selected_theme_name(&loaded.design_tokens.unwrap().0),
            "tonal-glass"
        );
    }

    #[test]
    fn render_scene_rejects_invalid_or_oversized_owner_config() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("owner.toml");
        let owner_args = Args {
            config: Some(config_path.clone()),
            theme: None,
            ..scene_args(dir.path())
        };
        fs::write(&config_path, "[runtime]\nprofile = 'missing'\n").unwrap();
        assert!(raw_config(&owner_args).is_err());
        fs::write(&config_path, "x".repeat(MAX_INPUT + 1)).unwrap();
        let err = raw_config(&owner_args).unwrap_err();
        assert!(err.to_string().contains("input exceeds 1MiB"));
    }

    fn notification_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.claude/skills/user-test/scripts/notification-full-gamut.json")
    }

    const TITLES: [&str; 4] = [
        "Critical / Red-Black",
        "Urgent / Amber-Black",
        "Normal / Blue-Black",
        "Low / Smoke Black",
    ];

    #[test]
    fn render_scene_notification_fixture_has_four_titled_messages() {
        let payloads: Vec<Value> =
            serde_json::from_slice(&fs::read(notification_fixture()).unwrap()).unwrap();
        assert_eq!(payloads.len(), 4);
        for (payload, title) in payloads.iter().rev().zip(TITLES) {
            assert_eq!(payload["zone"], "notification-area");
            assert_eq!(payload["content"]["title"], title);
            assert!(!payload["content"]["body"].as_str().unwrap().is_empty());
        }
    }

    // Nextest serializes the render_scene_gpu_ cases with other GPU users.
    #[tokio::test]
    async fn render_scene_gpu_captures_owner_only_pairing_card() {
        let dir = tempdir().unwrap();
        let args = card_args(dir.path());
        fs::write(
            args.system_card.as_ref().unwrap(),
            r#"{"kind":"pairing","title":"Pair an agent","lines":["482913","http://192.0.2.10:9090/pair","valid for 5 minutes"],"host":"hud-example"}"#,
        ).unwrap();
        let card_manifest = execute(&args)
            .await
            .expect("owner-only card uses actual windowed GPU capture");
        assert_eq!(card_manifest["owner_only_system_card"], true);
        assert_eq!(card_manifest["messages_applied"], 0);
        let card_png = image::open(&args.output).unwrap().to_rgba8();
        assert_eq!(card_png.dimensions(), (800, 600));
        assert!(card_png.pixels().any(|p| p[3] > 0));
    }

    #[tokio::test]
    async fn render_scene_gpu_applies_owner_status_style_at_startup() {
        let dir = tempdir().unwrap();
        let (owner_args, owner_text) = owner_status_args(dir.path(), "minimal");
        let digest = hash(owner_text.as_bytes());
        fs::write(
            owner_args.fixture.as_ref().unwrap(),
            r#"[{"widget":"main-status","params":{"status":"online","label":"PNG","reason":"owner config"}}]"#,
        ).unwrap();
        let minimal_manifest = execute(&owner_args).await.unwrap();
        assert_eq!(minimal_manifest["config_sha256"], digest);
        assert_eq!(minimal_manifest["theme"], "blueprint");
        let minimal = image::open(&owner_args.output).unwrap().to_rgba8();
        let (system_args, _) = owner_status_args(dir.path(), "system");
        let system_manifest = execute(&system_args).await.unwrap();
        assert_ne!(
            minimal_manifest["config_sha256"],
            system_manifest["config_sha256"]
        );
        let system = image::open(&system_args.output).unwrap().to_rgba8();
        let changed = (97..127)
            .flat_map(|y| (840..1080).map(move |x| (x, y)))
            .filter(|&(x, y)| minimal.get_pixel(x, y) != system.get_pixel(x, y))
            .count();
        assert!(
            changed > 10,
            "owner style must change actual status pixels through startup"
        );
    }

    #[tokio::test]
    async fn render_scene_gpu_shows_notification_entrance_and_drag_hover() {
        let dir = tempdir().unwrap();
        let first_args = Args {
            fixture: Some(notification_fixture()),
            capture_at_ms: 0,
            output: dir.path().join("notification-initial.png"),
            ..scene_args(dir.path())
        };
        let first_manifest = execute(&first_args).await.unwrap();
        let first_bytes = fs::read(&first_args.output).unwrap();
        let first = image::load_from_memory(&first_bytes).unwrap().to_rgba8();
        let settled_args = Args {
            capture_at_ms: DEFAULT_SCENE_CAPTURE_MS,
            output: dir.path().join("notification-settled.png"),
            ..first_args
        };
        let settled_manifest = execute(&settled_args).await.unwrap();
        let settled_bytes = fs::read(&settled_args.output).unwrap();
        let settled = image::load_from_memory(&settled_bytes).unwrap().to_rgba8();
        assert_eq!(first_manifest["capture_at_ms"], 0);
        assert_eq!(settled_manifest["capture_at_ms"], DEFAULT_SCENE_CAPTURE_MS);
        assert_eq!(settled_manifest["messages_applied"], 4);
        assert_eq!(settled_manifest["png_sha256"], hash(&settled_bytes));
        assert_eq!(first.dimensions(), (1920, 1080));
        assert_eq!(settled.dimensions(), first.dimensions());
        assert_visible_cards(&first, &settled);

        let hover_args = Args {
            drag_hover_at: Some([1500.0, 100.0]),
            output: dir.path().join("notification-hover.png"),
            ..settled_args
        };
        let hover_manifest = execute(&hover_args).await.unwrap();
        assert_eq!(hover_manifest["drag_handle_hovered"], true);
        let hovered = image::open(&hover_args.output).unwrap().to_rgba8();
        let grip_ink = (39..52)
            .flat_map(|y| (1640..1680).map(move |x| (x, y)))
            .filter(|&(x, y)| hovered.get_pixel(x, y) != settled.get_pixel(x, y))
            .count();
        assert!(
            grip_ink > 20,
            "actual rounded hover pill changes the grip row pixels"
        );
    }

    fn assert_visible_cards(first: &image::RgbaImage, settled: &image::RgbaImage) {
        // A background or portal grip cannot establish that the full-gamut
        // payloads rendered. Pin the visible cards' title/body regions at the
        // canonical 1920x1080 layout, without a font or antialiasing golden.
        // Canonical notification area starts at (75%, 5.5%), below the
        // main-status badge, and is 30% tall (59.4..383.4 px). Tonal Glass
        // cards with a title and actions are 120px: `space.notification` (16)
        // padding, a 24px `type.notification.title` line, a 20px
        // `type.notification.body` line, a `space.m`
        // (12) gap and a 32px `space.xxl` action row, `space.s` (8) apart,
        // newest at the top. These interior regions exclude borders,
        // dismiss controls and the portal grip.
        let slot_heights = [120.0_f32, 120.0];
        let top_of =
            |slot: usize| (59.4 + slot_heights[..slot].iter().map(|h| h + 8.0).sum::<f32>()) as u32;
        // The third card (Normal / Blue-Black) would end past the
        // zone bottom, so it and the oldest are not shown at all rather than
        // drawn cut off.
        let zone_bottom = 383_u32;
        let below_second = (top_of(2)..zone_bottom)
            .flat_map(|y| (1450..1880).map(move |x| (x, y)))
            .filter(|&(x, y)| settled.get_pixel(x, y) != first.get_pixel(x, y))
            .count();
        assert_eq!(
            below_second, 0,
            "a card that does not fit the zone must not be drawn, even clipped"
        );
        for (slot, title) in TITLES[..2].iter().enumerate() {
            let top = top_of(slot);
            for (line, from, to) in [("title", top + 16, top + 40), ("body", top + 40, top + 60)] {
                let ink = |pixels: &image::RgbaImage| {
                    (from..to)
                        .flat_map(|y| (1450..1800).map(move |x| pixels.get_pixel(x, y)))
                        .filter(|p| p[0] > 128 && p[1] > 128 && p[2] > 128 && p[3] > 160)
                        .count()
                };
                assert!(
                    ink(settled) > ink(first) + 20,
                    "{title} {line} must contain visible foreground text after entrance"
                );
            }
            let card_changed = (top + 10..top + 40)
                .flat_map(|y| (1860..1880).map(move |x| (x, y)))
                .filter(|&(x, y)| settled.get_pixel(x, y) != first.get_pixel(x, y))
                .count();
            assert!(
                card_changed > 300,
                "{title} must paint its card interior, not just text or unrelated chrome"
            );
        }
    }

    #[tokio::test]
    async fn render_scene_gpu_captures_4k_beyond_downlevel_texture_limits() {
        let dir = tempdir().unwrap();
        let scene_4k = Args {
            fixture: Some(notification_fixture()),
            width: 3840,
            height: 2160,
            ..scene_args(dir.path())
        };
        let manifest_4k = execute(&scene_4k).await.expect("4K scene must capture");
        let pixels_4k = image::open(&scene_4k.output).unwrap().to_rgba8();
        assert_eq!(pixels_4k.dimensions(), (3840, 2160));
        assert!(pixels_4k.pixels().any(|pixel| pixel[3] > 0));
        assert!(
            manifest_4k["device_limits"]["max_texture_dimension_2d"]
                .as_u64()
                .unwrap()
                >= 3840
        );
    }
}
