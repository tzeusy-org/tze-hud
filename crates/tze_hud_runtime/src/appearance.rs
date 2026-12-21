//! Live appearance: the design tokens the HUD draws with,
//! changed while it runs by the control panel or by editing
//! `[design_tokens]` in the config file.
//!
//! [`Appearance::apply`] takes a new `[design_tokens]` table, checks it as
//! config loading would, resolves it (canonical defaults → theme →
//! overrides), restyles the scene (zone policies, widget SVGs re-resolved
//! from their bundles) and publishes the result in [`LiveTokens`]. The
//! compositor thread and the main thread pick it up on their next turn
//! through [`LiveTokens::if_changed`], an atomic load when nothing changed.
//!
//! What still needs a restart: tile placement and the MCP widget transition
//! time, both read once at startup, and widget text fonts (widgets render
//! with the bundled faces).

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::Mutex;
use tze_hud_config::policy_builder::build_effective_policy;
use tze_hud_config::themes::{check_design_tokens, resolve_config_tokens};
use tze_hud_config::tokens::{DesignTokenMap, OsPreferences};
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::render_wake::RenderWakeNotifier;
use tze_hud_scene::types::ZoneRegistry;

use crate::scene_startup::{DockDisplay, DockPolicy};

/// The resolved tokens now, and the `[design_tokens]` table they came from.
pub(crate) struct LiveTokens {
    current: RwLock<(DesignTokenMap, Arc<DesignTokenMap>)>,
    generation: AtomicU64,
    compositor_wake: RenderWakeNotifier,
    main_wake: RenderWakeNotifier,
}

impl LiveTokens {
    pub(crate) fn new(
        table: DesignTokenMap,
        resolved: DesignTokenMap,
        compositor_wake: RenderWakeNotifier,
        main_wake: RenderWakeNotifier,
    ) -> Self {
        Self {
            current: RwLock::new((table, Arc::new(resolved))),
            generation: AtomicU64::new(0),
            compositor_wake,
            main_wake,
        }
    }

    /// The `[design_tokens]` table in effect.
    pub(crate) fn table(&self) -> DesignTokenMap {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }

    /// The resolved token map in effect.
    pub(crate) fn resolved(&self) -> Arc<DesignTokenMap> {
        Arc::clone(&self.current.read().unwrap_or_else(|e| e.into_inner()).1)
    }

    /// The resolved map when it changed since `seen`, updating `seen`.
    pub(crate) fn if_changed(&self, seen: &mut u64) -> Option<Arc<DesignTokenMap>> {
        let now = self.generation.load(Ordering::Acquire);
        (now != *seen).then(|| {
            *seen = now;
            self.resolved()
        })
    }

    /// Replace the table with one that resolves the same; nobody repaints.
    fn respell(&self, table: DesignTokenMap) {
        self.current.write().unwrap_or_else(|e| e.into_inner()).0 = table;
    }

    fn publish(&self, table: DesignTokenMap, resolved: DesignTokenMap) {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = (table, Arc::new(resolved));
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.compositor_wake.notify();
        self.main_wake.notify();
    }
}

/// The last reload of `[design_tokens]` from the config file, for
/// `/admin/status`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ReloadStatus {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unix time of the reload, in ms.
    pub at_ms: u64,
}

#[cfg(test)]
type ReloadEvent = (String, Result<bool, String>);

/// Applies `[design_tokens]` tables to the running HUD. Public only so
/// [`crate::mcp::McpServerConfig`] can name it; it is built inside the
/// runtime, and other crates pass `None`.
pub struct Appearance {
    pub(crate) live: Arc<LiveTokens>,
    scene: Arc<Mutex<SceneGraph>>,
    /// Where `runtime.fonts_dir` points (`<config dir>/fonts`).
    config_parent: Option<PathBuf>,
    /// The on-disk widget bundles, re-read to re-resolve their SVGs.
    bundle_roots: Vec<PathBuf>,
    /// One apply at a time, so the newest table always wins.
    applying: Mutex<AppliedAppearance>,
    has_dock: bool,
    reload: std::sync::Mutex<Option<ReloadStatus>>,
    widget_reload: std::sync::Mutex<Option<ReloadStatus>>,
    /// The `[design_tokens]` the config file holds, as far as this process
    /// knows: a reload that finds the same table is not an edit, so it never
    /// reverts a change the panel could not save.
    file_table: std::sync::Mutex<DesignTokenMap>,
    #[cfg(test)]
    reloaded: Option<std::sync::mpsc::Sender<ReloadEvent>>,
    /// Latest ordered report from the window thread, awaiting application.
    newest_display: std::sync::Mutex<Option<DisplayReport>>,
    /// Reads the Windows preferences on each restyle ("Show animations",
    /// hud-ljhku.13; text size and caret blink):
    /// `os_prefs::read` in the HUD, a pinned value in harnesses and tests.
    read_os: fn() -> OsPreferences,
}

/// The Windows scale factor of each monitor the HUD draws on: the primary's
/// sizes every surface but the zones placed on another monitor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisplayScales {
    pub primary: f64,
    /// Zones placed on a secondary monitor → that monitor's scale.
    pub zones: HashMap<String, f64>,
}

impl Default for DisplayScales {
    fn default() -> Self {
        Self {
            primary: 1.0,
            zones: HashMap::new(),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct DisplayReport {
    pub(crate) scales: DisplayScales,
    pub(crate) dock: Option<DockDisplay>,
}

#[derive(Default)]
struct AppliedAppearance {
    displays: DisplayReport,
    dock: Option<DockPolicy>,
}

impl std::fmt::Debug for Appearance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Appearance")
            .field("table", &self.live.table())
            .finish_non_exhaustive()
    }
}

impl Appearance {
    pub(crate) fn new(
        live: Arc<LiveTokens>,
        scene: Arc<Mutex<SceneGraph>>,
        config_parent: Option<PathBuf>,
        bundle_roots: Vec<PathBuf>,
        read_os: fn() -> OsPreferences,
    ) -> Self {
        Self {
            read_os,
            file_table: std::sync::Mutex::new(live.table()),
            live,
            scene,
            config_parent,
            bundle_roots,
            applying: Mutex::new(AppliedAppearance::default()),
            has_dock: false,
            reload: std::sync::Mutex::new(None),
            widget_reload: std::sync::Mutex::new(None),
            #[cfg(test)]
            reloaded: None,
            newest_display: std::sync::Mutex::new(None),
        }
    }

    /// The HUD's appearance as it started: `raw`'s `[design_tokens]`,
    /// already resolved into `resolved`, with fonts and widget bundles found
    /// beside `config_file`.
    pub(crate) fn for_startup(
        raw: Option<&tze_hud_config::raw::RawConfig>,
        config_file: Option<&std::path::Path>,
        resolved: DesignTokenMap,
        scene: Arc<Mutex<SceneGraph>>,
        compositor_wake: RenderWakeNotifier,
        main_wake: RenderWakeNotifier,
        read_os: fn() -> OsPreferences,
    ) -> Self {
        let table = raw
            .and_then(|r| r.design_tokens.as_ref())
            .map(|t| t.0.clone())
            .unwrap_or_default();
        let config_parent = config_file.and_then(|p| p.parent()).map(PathBuf::from);
        let bundle_roots = raw
            .map(|r| crate::widget_startup::bundle_roots(r, config_parent.as_deref()))
            .unwrap_or_default();
        Self::new(
            Arc::new(LiveTokens::new(table, resolved, compositor_wake, main_wake)),
            scene,
            config_parent,
            bundle_roots,
            read_os,
        )
    }

    pub(crate) fn with_dock_policy(mut self, dock: Option<DockPolicy>) -> Self {
        self.has_dock = dock.is_some();
        self.applying.get_mut().dock = dock;
        self
    }

    pub(crate) fn has_dock(&self) -> bool {
        self.has_dock
    }

    /// Keep the next publication's cap through subsequent display and appearance changes.
    pub(crate) async fn set_dock_auto_clear_ms(&self, cap: NonZeroU64) -> Result<(), String> {
        let mut applied = self.applying.lock().await;
        let dock = applied.dock.as_mut().ok_or("Dock is not configured")?;
        let mut scene = self.scene.lock().await;
        if !scene.set_dock_auto_clear_ms(cap) {
            return Err("Dock is not configured".into());
        }
        dock.config.auto_clear_ms = cap.get();
        Ok(())
    }

    /// Apply a live `[dock] roster` mode change and keep it across future display/token updates.
    pub(crate) async fn set_dock_roster_mode(
        &self,
        mode: tze_hud_config::dock::DockRosterMode,
    ) -> Result<(), String> {
        let mut applied = self.applying.lock().await;
        let dock = applied.dock.as_mut().ok_or("Dock is not configured")?;
        let scene_mode = match mode {
            tze_hud_config::dock::DockRosterMode::Off => tze_hud_scene::dock::DockRosterMode::Off,
            tze_hud_config::dock::DockRosterMode::Collapsed => {
                tze_hud_scene::dock::DockRosterMode::Collapsed
            }
            tze_hud_config::dock::DockRosterMode::Expanded => {
                tze_hud_scene::dock::DockRosterMode::Expanded
            }
        };
        let changed = {
            let mut scene = self.scene.lock().await;
            if scene.dock_roster_mode().is_none() {
                return Err("Dock is not configured".into());
            }
            scene.set_dock_roster_mode(scene_mode)
        };
        dock.config.roster = mode;
        if changed {
            self.live.compositor_wake.notify();
        }
        Ok(())
    }

    /// Restyle the HUD with `table` as its `[design_tokens]`. Refuses invalid
    /// proposals before changing the committed tokens or artwork.
    pub(crate) async fn apply(&self, table: DesignTokenMap) -> Result<bool, String> {
        check_design_tokens(&table)?;
        let mut applied = self.applying.lock().await;
        if table == self.live.table() {
            return Ok(false);
        }
        self.restyle(table, &mut applied).await
    }

    /// The main thread records reports in publication order before spawning a
    /// worker. Whichever worker applies first takes the newest report.
    pub(crate) fn queue_display_report(&self, report: DisplayReport) {
        *self
            .newest_display
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(report);
    }

    pub(crate) async fn apply_display_report(&self) -> bool {
        let mut applied = self.applying.lock().await;
        let mut scene = self.scene.lock().await;
        self.apply_pending_display(&mut applied, &mut scene)
    }

    /// Display changes apply to the last valid appearance, independently of
    /// any proposed file or preference restyle.
    fn apply_pending_display(
        &self,
        applied: &mut AppliedAppearance,
        scene: &mut SceneGraph,
    ) -> bool {
        let Some(report) = self
            .newest_display
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return false;
        };
        if report == applied.displays {
            return false;
        }
        let previous = self.live.resolved();
        let mut tokens = (*previous).clone();
        scale_tokens(&mut tokens, &report.scales);
        let dock_changed = applied
            .dock
            .as_ref()
            .is_some_and(|dock| dock.project(scene, &tokens, report.dock.as_ref()));
        applied.displays = report;
        let tokens_changed = tokens != *previous;
        if tokens_changed {
            restyle_zones(&mut scene.zone_registry, &tokens);
            scene.version += 1;
            self.live.publish(self.live.table(), tokens);
        } else if dock_changed {
            self.live.compositor_wake.notify();
            self.live.main_wake.notify();
        }
        dock_changed || tokens_changed
    }

    #[cfg(test)]
    async fn set_display_scales(&self, scales: DisplayScales) -> Result<bool, String> {
        self.queue_display_report(DisplayReport {
            scales,
            ..Default::default()
        });
        Ok(self.apply_display_report().await)
    }

    /// `table` resolved for drawing: tokens, the fonts directory, the
    /// primary monitor's px per dp and that of each zone placed on a
    /// secondary monitor.
    fn resolve(&self, table: &DesignTokenMap, scales: &DisplayScales) -> DesignTokenMap {
        let mut resolved = resolve_config_tokens(table);
        // The Windows preferences are re-read on each reload (hud-ljhku.13);
        // there is no live OS watch.
        tze_hud_config::tokens::apply_os_preferences(&mut resolved, table, &(self.read_os)());
        crate::scene_startup::resolve_font_dir(&mut resolved, self.config_parent.as_deref());
        scale_tokens(&mut resolved, scales);
        resolved
    }

    /// Restyle with `table` under the current display scales.
    async fn restyle(
        &self,
        table: DesignTokenMap,
        applied: &mut AppliedAppearance,
    ) -> Result<bool, String> {
        let mut resolved = self.resolve(&table, &applied.displays.scales);
        let previous = self.live.resolved();
        if resolved == *previous {
            // Only the table's spelling changed (e.g. an override equal to
            // the theme's value): nothing to repaint.
            self.live.respell(table);
            return Ok(true);
        }
        // Widget SVGs take tokens as viewBox units, never px: a change of
        // scale alone leaves them as they are.
        let svgs_changed = without_scales(&resolved) != without_scales(&previous);
        drop(previous);
        // Bundles are files: read them off the async workers.
        let widget_bundles = if svgs_changed {
            let roots = self.bundle_roots.clone();
            let tokens = resolved.clone();
            tokio::task::spawn_blocking(move || {
                crate::widget_startup::reload_widget_bundles(&roots, &tokens)
            })
            .await
            .map_err(|e| format!("Widget bundles could not be re-read: {e}"))?
        } else {
            Vec::new()
        };
        {
            let mut scene = self.scene.lock().await;
            // A newer target may have arrived while assets were being read.
            // Apply it even if the proposed row shape will be refused.
            self.apply_pending_display(applied, &mut scene);
            scale_tokens(&mut resolved, &applied.displays.scales);
            let extents = applied.dock.as_ref().map(|dock| dock.extents.clone());
            let widgets = crate::widget_startup::prepare_widget_restyle(
                &scene,
                widget_bundles,
                extents.unwrap_or_default(),
                false,
            );
            if let Some(dock) = &mut applied.dock {
                dock.config
                    .validate_bundles(
                        resolved
                            .get(tze_hud_config::dock::ROW_HEIGHT_TOKEN)
                            .map(String::as_str),
                        &widgets.dock_extents,
                    )
                    .and_then(|()| dock.config.validate_row_text(&widgets.row_misfits))
                    .map_err(|error| error.to_string())?;
                dock.extents.clone_from(&widgets.dock_extents);
                dock.project(&mut scene, &resolved, applied.displays.dock.as_ref());
            }
            restyle_zones(&mut scene.zone_registry, &resolved);
            // Widget boxes are display fractions: zoom (Windows text size ×
            // `ui.scale`) alone resizes them.
            scene.widget_registry.zoom = tze_hud_config::tokens::effective_scale(&resolved);
            scene.widget_registry.reduce_motion =
                tze_hud_config::tokens::os_reduce_motion(&resolved);
            widgets.apply(&mut scene);
            scene.version += 1;
            tracing::info!(
                theme = tze_hud_config::themes::selected_theme_name(&table),
                overrides = table.len(),
                "appearance: design tokens applied"
            );
            // Under the scene lock: no frame sees new zone styles with old
            // tokens.
            self.live.publish(table, resolved);
        }
        Ok(true)
    }

    /// Apply the `[design_tokens]` of config text `src` (a file reload),
    /// recording the outcome for `/admin/status`. A file that does not parse
    /// or a table that is refused keeps the current tokens.
    pub(crate) async fn reload_from(&self, src: &str) -> Result<bool, String> {
        let outcome = match toml::from_str::<tze_hud_config::raw::RawConfig>(src) {
            Ok(raw) => {
                let table = raw.design_tokens.map(|t| t.0).unwrap_or_default();
                let edited = {
                    let mut file = self.file_table.lock().unwrap_or_else(|e| e.into_inner());
                    (*file != table).then(|| *file = table.clone()).is_some()
                };
                if edited {
                    match self.apply(table).await {
                        // The table already in effect: still re-read the
                        // Windows preferences.
                        Ok(false) => self.refresh_os_preferences().await,
                        outcome => outcome,
                    }
                } else {
                    // The same table: still re-read the Windows preferences.
                    self.refresh_os_preferences().await
                }
            }
            Err(e) => Err(format!("The config file is not valid TOML: {e}")),
        };
        if let Err(error) = &outcome {
            tracing::warn!(%error, "appearance: config reload refused; keeping current tokens");
        }
        {
            let mut status = self.reload.lock().unwrap_or_else(|e| e.into_inner());
            // Record changes and failures, and clear a failure once the file
            // reads cleanly again (even back to the tokens in effect).
            let was_failing = status.as_ref().is_some_and(|s| !s.ok);
            if !matches!(outcome, Ok(false)) || was_failing {
                *status = Some(ReloadStatus {
                    ok: outcome.is_ok(),
                    error: outcome.as_ref().err().cloned(),
                    at_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64),
                });
            }
        }
        #[cfg(test)]
        if let Some(done) = &self.reloaded {
            let _ = done.send((src.to_owned(), outcome.clone()));
        }
        outcome
    }

    /// The last visual-only widget bundle reload outcome, for `/admin/status`.
    pub(crate) fn widget_reload_status(&self) -> Option<ReloadStatus> {
        self.widget_reload
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Hot-reload visual assets/layers from on-disk bundle roots while
    /// enforcing unchanged type list, origins, and `parameter_schema`.
    pub(crate) async fn reload_widgets(&self) -> Result<bool, String> {
        let mut applied = self.applying.lock().await;
        let resolved = (*self.live.resolved()).clone();
        let roots = self.bundle_roots.clone();
        let outcome: Result<bool, String> = async {
            let bundles = tokio::task::spawn_blocking(move || {
                crate::widget_startup::reload_widget_bundles_strict(&roots, &resolved)
            })
            .await
            .map_err(|e| format!("Widget bundles could not be re-read: {e}"))??;
            let mut scene = self.scene.lock().await;
            crate::widget_startup::validate_live_widget_reload(&scene, &bundles)?;
            let extents = applied.dock.as_ref().map(|d| d.extents.clone());
            let widgets = crate::widget_startup::prepare_widget_restyle(
                &scene,
                bundles,
                extents.unwrap_or_default(),
                true,
            );
            let live_resolved = self.live.resolved();
            let dock_display = applied.displays.dock.clone();
            if let Some(dock) = &mut applied.dock {
                dock.config
                    .validate_bundles(
                        live_resolved
                            .get(tze_hud_config::dock::ROW_HEIGHT_TOKEN)
                            .map(String::as_str),
                        &widgets.dock_extents,
                    )
                    .and_then(|()| dock.config.validate_row_text(&widgets.row_misfits))
                    .map_err(|error| error.to_string())?;
                dock.extents.clone_from(&widgets.dock_extents);
                dock.project(&mut scene, &live_resolved, dock_display.as_ref());
            }
            widgets.apply(&mut scene);
            scene.version += 1;
            self.live.compositor_wake.notify();
            self.live.main_wake.notify();
            Ok(true)
        }
        .await;
        if let Err(error) = &outcome {
            tracing::warn!(%error, "appearance: widget bundle reload refused; keeping last-good bundles");
        }
        *self.widget_reload.lock().unwrap_or_else(|e| e.into_inner()) = Some(ReloadStatus {
            ok: outcome.is_ok(),
            error: outcome.as_ref().err().cloned(),
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        });
        outcome
    }

    /// Re-read the Windows preferences under the tokens in effect, restyling
    /// only when one changed. Returns whether anything changed.
    async fn refresh_os_preferences(&self) -> Result<bool, String> {
        let mut applied = self.applying.lock().await;
        let table = self.live.table();
        if self.resolve(&table, &applied.displays.scales) == *self.live.resolved() {
            return Ok(false);
        }
        tracing::info!("appearance: Windows preferences changed");
        self.restyle(table, &mut applied).await
    }

    /// The Windows preferences in effect, for `/admin/status` `os_prefs`.
    pub(crate) fn os_prefs_json(&self) -> serde_json::Value {
        let resolved = self.live.resolved();
        serde_json::json!({
            "text_scale": tze_hud_config::tokens::text_scale(&resolved),
            "caret_blink_ms": tze_hud_config::tokens::caret_blink_ms(&resolved),
            "caret_timeout_ms": tze_hud_config::tokens::caret_timeout_ms(&resolved),
        })
    }

    /// The panel saved `updates` to the config file.
    pub(crate) fn saved(&self, updates: &[(&str, tze_hud_config::TokenUpdate)]) {
        let mut file = self.file_table.lock().unwrap_or_else(|e| e.into_inner());
        for (key, update) in updates {
            match update {
                tze_hud_config::TokenUpdate::Set(value) => {
                    file.insert((*key).to_owned(), value.clone());
                }
                tze_hud_config::TokenUpdate::Remove => {
                    file.remove(*key);
                }
            }
        }
    }

    /// The last file reload that changed something or failed; `None` until
    /// one has.
    pub(crate) fn reload_status(&self) -> Option<ReloadStatus> {
        self.reload
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Re-derive every built-in zone's rendering policy from `tokens`, sized
/// for the monitor it is placed on ([`tze_hud_config::tokens::for_zone`]).
pub(crate) fn restyle_zones(registry: &mut ZoneRegistry, tokens: &DesignTokenMap) {
    for (zone, def) in ZoneRegistry::with_defaults().zones {
        let Some(target) = registry.zones.get_mut(&zone) else {
            continue;
        };
        let on_its_monitor = tze_hud_config::tokens::for_zone(tokens, &zone);
        target.rendering_policy =
            build_effective_policy(&zone, &def.rendering_policy, &on_its_monitor);
        if zone == "subtitle"
            && let tze_hud_scene::types::GeometryPolicy::EdgeAnchored { margin_px, .. } =
                &mut target.geometry_policy
        {
            // Registry geometry is physical px; local owner placement remains
            // a separate SceneGraph override.
            let bottom = on_its_monitor
                .get("space.subtitle.bottom")
                .and_then(|v| tze_hud_config::tokens::parse_numeric(v))
                .filter(|v| *v >= 0.0)
                .unwrap_or_else(|| {
                    tze_hud_config::tokens::CANONICAL_TOKENS
                        .iter()
                        .find(|t| t.key == "space.subtitle.bottom")
                        .unwrap()
                        .default_value
                        .parse()
                        .unwrap()
                });
            *margin_px = bottom * tze_hud_config::tokens::px_scale(&on_its_monitor);
        }
    }
}

fn scale_tokens(tokens: &mut DesignTokenMap, scales: &DisplayScales) {
    use tze_hud_config::tokens::{PX_SCALE_KEY, set_px_scale, set_zone_px_scale};
    tokens.retain(|key, _| !key.starts_with(PX_SCALE_KEY));
    set_px_scale(tokens, scales.primary);
    for (zone, scale) in &scales.zones {
        set_zone_px_scale(tokens, zone, *scale);
    }
}

/// `tokens` without the runtime's px-per-dp keys, the Windows text size
/// that feeds them, and the caret blink/timeout keys: keys no widget SVG reads.
fn without_scales(tokens: &DesignTokenMap) -> DesignTokenMap {
    tokens
        .iter()
        .filter(|(k, _)| {
            !k.starts_with(tze_hud_config::tokens::PX_SCALE_KEY)
                && *k != tze_hud_config::tokens::TEXT_SCALE_KEY
                && *k != tze_hud_config::tokens::CARET_BLINK_MS_KEY
                && *k != tze_hud_config::tokens::CARET_TIMEOUT_MS_KEY
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Watches the config file and applies `[design_tokens]` edits.
///
/// The watcher reports the config's directory (editors replace files by
/// rename), filtered to the file, on a thread that blocks between events,
/// so an idle HUD gets no wakes. A burst of events applies once, after
/// [`DEBOUNCE`] of quiet. A table equal to the one in effect (the panel's
/// own saves) changes nothing.
pub(crate) mod watch {
    use super::Appearance;
    use notify::{RecursiveMode, Watcher};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Quiet time after the last event before the file is read.
    pub(crate) const DEBOUNCE: Duration = Duration::from_millis(250);
    /// The longest a steady stream of events can delay the read.
    const MAX_DELAY: Duration = Duration::from_secs(2);
    /// Reads of a file caught mid-replace before waiting for the next event.
    const READ_TRIES: u32 = 3;

    /// Keeps the watch alive; dropping it stops watching.
    pub(crate) struct ConfigWatch {
        _watcher: notify::RecommendedWatcher,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WatchEvent {
        Config,
        Widgets,
    }

    /// Start watching `config` (and `<config_dir>/widgets/` when present at startup)
    /// for `appearance` on `rt`. `None` (logged) when the OS refuses.
    pub(crate) fn spawn(
        config: PathBuf,
        appearance: Arc<Appearance>,
        rt: tokio::runtime::Handle,
    ) -> Option<ConfigWatch> {
        let dir = config.parent()?.to_path_buf();
        let name = config.file_name()?.to_owned();
        let widgets_dir = dir.join("widgets");
        let watch_widgets = widgets_dir.is_dir();
        let widgets_dir_raw = widgets_dir.clone();
        let widgets_dir_canon = watch_widgets
            .then(|| std::fs::canonicalize(&widgets_dir).ok())
            .flatten();
        let (tx, rx) = mpsc::channel::<WatchEvent>();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if let Ok(event) = event {
                    if event.paths.iter().any(|p| p.file_name() == Some(&name)) {
                        let _ = tx.send(WatchEvent::Config);
                    }
                    if watch_widgets
                        && event.paths.iter().any(|p| {
                            p.starts_with(&widgets_dir_raw)
                                || widgets_dir_canon.as_ref().is_some_and(|c| p.starts_with(c))
                        })
                    {
                        let _ = tx.send(WatchEvent::Widgets);
                    }
                }
            })
            .inspect_err(|error| tracing::warn!(%error, "appearance: cannot watch the config"))
            .ok()?;
        if let Err(error) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
            tracing::warn!(%error, dir = %dir.display(), "appearance: cannot watch the config");
            return None;
        }
        if watch_widgets {
            if let Err(error) = watcher.watch(&widgets_dir, RecursiveMode::Recursive) {
                tracing::warn!(%error, dir = %widgets_dir.display(), "appearance: cannot watch user widgets dir");
            } else {
                tracing::info!(dir = %widgets_dir.display(), "appearance: watching user widgets dir for visual edits");
            }
        }
        std::thread::Builder::new()
            .name("hud-config-watch".into())
            .spawn(move || run(&config, &rx, &appearance, &rt))
            .inspect_err(|error| tracing::warn!(%error, "appearance: no watch thread"))
            .ok()?;
        tracing::info!(config = %dir.display(), "appearance: watching the config for [design_tokens] edits");
        Some(ConfigWatch { _watcher: watcher })
    }

    /// Block until the file changes, wait out the burst, apply; until the
    /// watcher is dropped.
    fn run(
        config: &Path,
        events: &mpsc::Receiver<WatchEvent>,
        appearance: &Appearance,
        rt: &tokio::runtime::Handle,
    ) {
        while let Ok(first_ev) = events.recv() {
            let mut saw_config = first_ev == WatchEvent::Config;
            let mut saw_widgets = first_ev == WatchEvent::Widgets;
            let first = std::time::Instant::now();
            while first.elapsed() < MAX_DELAY {
                match events.recv_timeout(DEBOUNCE) {
                    Ok(WatchEvent::Config) => saw_config = true,
                    Ok(WatchEvent::Widgets) => saw_widgets = true,
                    Err(_) => break,
                }
            }
            if saw_config {
                for attempt in 1..=READ_TRIES {
                    match std::fs::read_to_string(config) {
                        Ok(src) => {
                            let _ = rt.block_on(appearance.reload_from(&src));
                            break;
                        }
                        Err(error) => {
                            tracing::debug!(%error, attempt, "appearance: config not readable");
                            if attempt < READ_TRIES {
                                std::thread::sleep(DEBOUNCE);
                            }
                        }
                    }
                }
            }
            if saw_widgets {
                let _ = rt.block_on(appearance.reload_widgets());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn appearance(scene: SceneGraph) -> Appearance {
        appearance_with(scene, OsPreferences::default)
    }

    /// As the HUD starts: the live map is what scene startup resolved.
    fn appearance_with(scene: SceneGraph, read_os: fn() -> OsPreferences) -> Appearance {
        let table = DesignTokenMap::new();
        let mut resolved = resolve_config_tokens(&table);
        tze_hud_config::tokens::apply_os_preferences(&mut resolved, &table, &read_os());
        tze_hud_config::tokens::set_px_scale(&mut resolved, 1.0);
        Appearance::new(
            Arc::new(LiveTokens::new(
                table,
                resolved,
                RenderWakeNotifier::default(),
                RenderWakeNotifier::default(),
            )),
            Arc::new(Mutex::new(scene)),
            None,
            Vec::new(),
            read_os,
        )
    }

    fn table(pairs: &[(&str, &str)]) -> DesignTokenMap {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A new theme reaches the live map once, restyles zones and queues the
    /// widget SVGs re-resolved; the same table again changes nothing; a
    /// refused table keeps the current one.
    /// hud-ljhku.13 R13.4 S1: a reload re-reads the (here pinned) animation
    /// preference. Off, it zeroes the five durations under the theme and
    /// marks reduced motion; an explicit override still wins.
    #[tokio::test]
    async fn a_reload_with_animations_off_zeroes_motion_below_config() {
        let empty = DesignTokenMap::new();
        let appearance = Appearance::new(
            Arc::new(LiveTokens::new(
                empty.clone(),
                resolve_config_tokens(&empty),
                RenderWakeNotifier::default(),
                RenderWakeNotifier::default(),
            )),
            Arc::new(Mutex::new(SceneGraph::new(800.0, 600.0))),
            None,
            Vec::new(),
            || OsPreferences {
                animations_enabled: false,
                ..OsPreferences::default()
            },
        );
        let edited = table(&[("theme", "blueprint"), ("motion.exit.ms", "90")]);
        assert_eq!(appearance.apply(edited).await, Ok(true));
        let resolved = appearance.live.resolved();
        for key in [
            "motion.enter.ms",
            "motion.state.ms",
            "portal.transition.in_ms",
            "portal.transition.out_ms",
        ] {
            assert_eq!(resolved.get(key).map(String::as_str), Some("0"), "{key}");
        }
        assert_eq!(
            resolved.get("motion.exit.ms").map(String::as_str),
            Some("90")
        );
        assert!(tze_hud_config::tokens::os_reduce_motion(&resolved));
        assert!(appearance.scene.lock().await.widget_registry.reduce_motion);
    }

    #[tokio::test]
    async fn a_new_table_restyles_once_and_a_refused_one_changes_nothing() {
        let mut scene = SceneGraph::new(800.0, 600.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        restyle_zones(
            &mut scene.zone_registry,
            &resolve_config_tokens(&DesignTokenMap::new()),
        );
        let appearance = appearance(scene);
        let mut seen = 0;
        assert!(appearance.live.if_changed(&mut seen).is_none());
        let policies = |registry: &ZoneRegistry| {
            let mut all: Vec<(String, String)> = registry
                .zones
                .iter()
                .map(|(name, def)| (name.clone(), format!("{:?}", def.rendering_policy)))
                .collect();
            all.sort();
            all
        };
        let before = policies(&appearance.scene.lock().await.zone_registry);
        let version = appearance.scene.lock().await.version;

        let blueprint = table(&[("theme", "blueprint")]);
        assert_eq!(appearance.apply(blueprint.clone()).await, Ok(true));
        let map = appearance.live.if_changed(&mut seen).expect("changed");
        let mut expected = resolve_config_tokens(&blueprint);
        tze_hud_config::tokens::set_px_scale(&mut expected, 1.0);
        assert_eq!(*map, expected);
        assert!(appearance.live.if_changed(&mut seen).is_none(), "once");
        {
            let mut scene = appearance.scene.lock().await;
            assert_ne!(policies(&scene.zone_registry), before, "zones restyled");
            assert!(scene.version > version);
            let svgs = scene.drain_pending_widget_svg_assets();
            assert!(!svgs.is_empty(), "built-in widget SVGs re-resolved");
        }

        assert_eq!(appearance.apply(blueprint.clone()).await, Ok(false));
        assert!(appearance.live.if_changed(&mut seen).is_none());

        let err = appearance
            .apply(table(&[("theme", "nope")]))
            .await
            .unwrap_err();
        assert!(err.contains("unknown theme"), "{err}");
        let err = appearance
            .apply(table(&[("runtime.fonts_dir", "/x")]))
            .await
            .unwrap_err();
        assert!(err.contains("set by the runtime"), "{err}");
        assert_eq!(appearance.live.table(), blueprint, "kept");
    }

    /// Sizes are dp: a 150% primary makes zone text 1.5x, `ui.scale`
    /// multiplies on top, and a zone on a secondary monitor takes that
    /// monitor's scale (AC2).
    #[tokio::test]
    async fn sizes_follow_each_monitors_scale_and_ui_scale() {
        let on_secondary_again = || DisplayScales {
            primary: 1.5,
            zones: HashMap::from([("subtitle".to_owned(), 1.0)]),
        };
        let mut scene = SceneGraph::new(800.0, 600.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        let appearance = appearance(scene);
        let font = |a: &Appearance, zone: &str| {
            let scene = a.scene.try_lock().expect("idle");
            scene.zone_registry.zones[zone]
                .rendering_policy
                .font_size_px
                .expect("font")
        };
        let base = table(&[]);
        appearance
            .apply(table(&[("theme", "classic")]))
            .await
            .unwrap();
        appearance.apply(base.clone()).await.unwrap();
        let (subtitle, notes) = (
            font(&appearance, "subtitle"),
            font(&appearance, "notification-area"),
        );

        let on_secondary = DisplayScales {
            primary: 1.5,
            zones: HashMap::from([("subtitle".to_owned(), 1.0)]),
        };
        assert_eq!(
            appearance.set_display_scales(on_secondary.clone()).await,
            Ok(true)
        );
        assert_eq!(font(&appearance, "notification-area"), notes * 1.5);
        assert_eq!(
            font(&appearance, "subtitle"),
            subtitle,
            "its own monitor's scale"
        );
        assert_eq!(
            tze_hud_config::tokens::px_scale(&appearance.live.resolved()),
            1.5
        );
        assert_eq!(
            appearance.set_display_scales(on_secondary).await,
            Ok(false),
            "unchanged"
        );

        // Only the secondary's scale moves: the new map is published (which
        // wakes the compositor) without re-reading widget bundles, whose
        // SVGs never see px.
        let mut seen = 0;
        appearance.live.if_changed(&mut seen);
        appearance
            .scene
            .lock()
            .await
            .drain_pending_widget_svg_assets();
        let secondary_dpi = DisplayScales {
            primary: 1.5,
            zones: HashMap::from([("subtitle".to_owned(), 2.0)]),
        };
        assert_eq!(appearance.set_display_scales(secondary_dpi).await, Ok(true));
        let map = appearance.live.if_changed(&mut seen).expect("published");
        assert_eq!(
            tze_hud_config::tokens::px_scale(&tze_hud_config::tokens::for_zone(&map, "subtitle")),
            2.0
        );
        assert_eq!(font(&appearance, "subtitle"), subtitle * 2.0);
        let bottom = |a: &Appearance| {
            let scene = a.scene.try_lock().expect("idle");
            match scene.zone_registry.zones["subtitle"].geometry_policy {
                tze_hud_scene::types::GeometryPolicy::EdgeAnchored { margin_px, .. } => margin_px,
                _ => panic!("subtitle remains edge anchored"),
            }
        };
        assert_eq!(
            bottom(&appearance),
            48.0 * 2.0,
            "bottom inset uses its own monitor"
        );
        assert!(
            appearance
                .scene
                .lock()
                .await
                .drain_pending_widget_svg_assets()
                .is_empty(),
            "no widget re-raster for a scale change"
        );
        appearance
            .set_display_scales(on_secondary_again())
            .await
            .unwrap();

        appearance
            .apply(table(&[("ui.scale", "1.25")]))
            .await
            .unwrap();
        assert_eq!(font(&appearance, "notification-area"), notes * 1.875);
        assert_eq!(font(&appearance, "subtitle"), subtitle * 1.25);
        assert_eq!(
            bottom(&appearance),
            48.0 * 1.25,
            "bottom inset follows UI scale"
        );
        // Widget boxes (display fractions) follow zoom, not the monitor.
        assert_eq!(appearance.scene.lock().await.widget_registry.zoom, 1.25);
    }

    /// Overlapping monitor reports apply the newest one, once.
    #[tokio::test]
    async fn overlapping_display_reports_apply_the_newest() {
        let appearance = appearance(SceneGraph::new(800.0, 600.0));
        let older = DisplayScales {
            primary: 1.25,
            ..DisplayScales::default()
        };
        let newer = DisplayScales {
            primary: 2.0,
            ..DisplayScales::default()
        };
        let busy = appearance.applying.lock().await;
        let (first, second, ()) = tokio::join!(
            appearance.set_display_scales(older),
            appearance.set_display_scales(newer.clone()),
            async { drop(busy) },
        );
        assert_eq!((first, second), (Ok(true), Ok(false)));
        assert_eq!(appearance.applying.lock().await.displays.scales, newer);
        assert_eq!(
            tze_hud_config::tokens::px_scale(&appearance.live.resolved()),
            2.0
        );
    }

    /// A Windows text-size or caret-blink
    /// change applies at the next config reload, even one whose table is
    /// unchanged, and not before; `/admin/status` reports what is in effect.
    #[tokio::test]
    async fn windows_text_size_and_caret_apply_at_the_next_reload() {
        use std::sync::atomic::AtomicU32;
        static TEXT_PCT: AtomicU32 = AtomicU32::new(100);
        static CARET_MS: AtomicU32 = AtomicU32::new(530);
        fn read() -> OsPreferences {
            OsPreferences {
                text_scale: TEXT_PCT.load(Ordering::Relaxed) as f32 / 100.0,
                caret_blink_ms: CARET_MS.load(Ordering::Relaxed),
                ..OsPreferences::default()
            }
        }
        let mut scene = SceneGraph::new(800.0, 600.0);
        scene.zone_registry = ZoneRegistry::with_defaults();
        let appearance = appearance_with(scene, read);
        restyle_zones(
            &mut appearance.scene.lock().await.zone_registry,
            &appearance.live.resolved(),
        );
        assert_eq!(appearance.reload_from("").await, Ok(false));
        let font = |a: &Appearance| {
            a.scene.try_lock().expect("idle").zone_registry.zones["notification-area"]
                .rendering_policy
                .font_size_px
                .expect("font")
        };
        let notes = font(&appearance);
        assert_eq!(
            appearance.os_prefs_json(),
            serde_json::json!({"text_scale": 1.0, "caret_blink_ms": 530, "caret_timeout_ms": 5000})
        );

        TEXT_PCT.store(125, Ordering::Relaxed);
        CARET_MS.store(0, Ordering::Relaxed);
        let resolved = appearance.live.resolved();
        assert_eq!(
            tze_hud_config::tokens::px_scale(&resolved),
            1.0,
            "not before"
        );
        assert_eq!(tze_hud_config::tokens::caret_blink_ms(&resolved), 530);
        drop(resolved);

        assert_eq!(appearance.reload_from("").await, Ok(true), "same table");
        let resolved = appearance.live.resolved();
        assert_eq!(tze_hud_config::tokens::px_scale(&resolved), 1.25);
        assert_eq!(tze_hud_config::tokens::caret_blink_ms(&resolved), 0);
        assert_eq!(font(&appearance), notes * 1.25);
        assert_eq!(appearance.scene.lock().await.widget_registry.zoom, 1.25);
        assert_eq!(
            appearance.os_prefs_json(),
            serde_json::json!({"text_scale": 1.25, "caret_blink_ms": 0, "caret_timeout_ms": 5000})
        );
        assert_eq!(appearance.reload_from("").await, Ok(false), "settled");
        assert_eq!(
            appearance
                .scene
                .lock()
                .await
                .drain_pending_widget_svg_assets()
                .len(),
            0,
            "a size or caret change re-reads no widget bundles"
        );
    }

    /// A reload whose table differs from the file's last one but equals the
    /// one in effect (a panel change that could not be saved) still re-reads
    /// the Windows preferences.
    #[tokio::test]
    async fn a_reload_matching_the_live_table_still_reads_windows_prefs() {
        use std::sync::atomic::AtomicU32;
        static TEXT_PCT: AtomicU32 = AtomicU32::new(100);
        fn read() -> OsPreferences {
            OsPreferences {
                text_scale: TEXT_PCT.load(Ordering::Relaxed) as f32 / 100.0,
                ..OsPreferences::default()
            }
        }
        let appearance = appearance_with(SceneGraph::new(800.0, 600.0), read);
        let classic = table(&[("theme", "classic")]);
        // The panel shows it, but the file never got it.
        assert_eq!(appearance.apply(classic).await, Ok(true));
        TEXT_PCT.store(125, Ordering::Relaxed);
        assert_eq!(
            appearance
                .reload_from("[design_tokens]\ntheme = \"classic\"\n")
                .await,
            Ok(true)
        );
        assert_eq!(
            tze_hud_config::tokens::px_scale(&appearance.live.resolved()),
            1.25
        );
    }

    /// A reload reports refusals and real changes in status; an unchanged
    /// table (the panel's own save) leaves status alone.
    #[tokio::test]
    async fn file_reloads_report_their_outcome() {
        let appearance = appearance(SceneGraph::new(800.0, 600.0));
        assert_eq!(appearance.reload_status(), None);
        assert_eq!(
            appearance.reload_from("[runtime]\nfps = 60\n").await,
            Ok(false)
        );
        assert_eq!(appearance.reload_status(), None, "nothing changed");

        let err = appearance
            .reload_from("[design_tokens\n")
            .await
            .unwrap_err();
        assert!(err.contains("not valid TOML"), "{err}");
        let status = appearance.reload_status().unwrap();
        assert!(!status.ok);
        assert_eq!(status.error.as_deref(), Some(err.as_str()));

        let src = "[design_tokens]\ntheme = \"classic\"\n";
        assert_eq!(appearance.reload_from(src).await, Ok(true));
        assert!(appearance.reload_status().unwrap().ok);

        // A failure fixed back to the tokens in effect clears the error,
        // for bad TOML and for a refused table alike.
        for broken in ["[design_tokens\n", "[design_tokens]\ntheme = \"nope\"\n"] {
            assert!(appearance.reload_from(broken).await.is_err(), "{broken}");
            assert!(!appearance.reload_status().unwrap().ok);
            assert_eq!(appearance.reload_from(src).await, Ok(false), "{broken}");
            assert!(appearance.reload_status().unwrap().ok, "{broken}");
        }
        assert_eq!(appearance.live.table(), table(&[("theme", "classic")]));

        // A change the panel could not save survives a reload of the
        // unchanged file (e.g. after an unrelated edit), and a save is not
        // re-applied when the watcher reads it back.
        let session = table(&[("theme", "blueprint")]);
        assert_eq!(appearance.apply(session.clone()).await, Ok(true));
        let unrelated = "[runtime]\nfps = 30\n[design_tokens]\ntheme = \"classic\"\n";
        assert_eq!(appearance.reload_from(unrelated).await, Ok(false));
        assert_eq!(appearance.live.table(), session);
        appearance.saved(&[(
            "theme",
            tze_hud_config::TokenUpdate::Set("blueprint".into()),
        )]);
        let saved = "[design_tokens]\ntheme = \"blueprint\"\n";
        assert_eq!(appearance.reload_from(saved).await, Ok(false));
        assert_eq!(
            appearance.reload_from(src).await,
            Ok(true),
            "a real edit applies"
        );
    }

    /// Editing the watched file applies it after the debounce; writing the
    /// same table again applies nothing.
    #[test]
    fn the_watched_file_applies_edits() {
        use std::io::Write;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("tze_hud.toml");
        std::fs::write(&config, "# mine\n[runtime]\nfps = 60\n").unwrap();
        let (done, reloads) = std::sync::mpsc::channel();
        let mut appearance = appearance(SceneGraph::new(800.0, 600.0));
        appearance.reloaded = Some(done);
        let appearance = Arc::new(appearance);
        let _watch = watch::spawn(config.clone(), Arc::clone(&appearance), rt.handle().clone())
            .expect("watch");
        let applied = |expected: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let remaining = deadline
                    .checked_duration_since(std::time::Instant::now())
                    .expect("missing file edit");
                let (src, result) = reloads
                    .recv_timeout(remaining)
                    .expect("config not reloaded");
                if src == expected {
                    return result;
                }
                // A duplicate notification for the previous contents cannot
                // prove that the watcher has processed this edit.
                assert_eq!(result, Ok(false), "unexpected change for {src:?}");
            }
        };

        let first = "# mine\n[runtime]\nfps = 60\n[design_tokens]\ntheme = \"blueprint\"\n";
        std::fs::write(&config, first).unwrap();
        assert_eq!(applied(first), Ok(true));
        let mut seen = 0;
        assert!(appearance.live.if_changed(&mut seen).is_some());
        assert_eq!(seen, 1);
        assert_eq!(appearance.live.table(), table(&[("theme", "blueprint")]));

        // A runtime-only edit via rename leaves the live tokens untouched.
        let second = first.replace("fps = 60", "fps = 30");
        let mut replacement = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        replacement.write_all(second.as_bytes()).unwrap();
        replacement.persist(&config).unwrap();
        assert_eq!(applied(&second), Ok(false));
        assert!(appearance.live.if_changed(&mut seen).is_none());
    }

    /// Visual-only edits under `<config_dir>/widgets/` hot-reload cleanly, update
    /// `visual_epoch` while preserving active params, and refuse schema/origin/broken edits
    /// while recording path-redacted `widget_reload_status`.
    #[tokio::test]
    async fn visual_only_widget_reload_updates_live_and_refuses_schema_or_origin_changes() {
        let dir = tempfile::tempdir().unwrap();
        let widgets_dir = dir.path().join("widgets");
        let custom_dir = widgets_dir.join("my-spark");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let base_toml = r#"
name = "my-spark"
version = "1.0.0"
description = "v1 visual"
view_box = [240.0, 72.0]
[[parameter_schema]]
name = "series"
type = "f32_series"
default = []
[[gpu_layers]]
kind = "sparkline"
param = "series"
stroke_width = 2.0
color = "{{color.primary}}"
[gpu_layers.bounds]
x_pct = 0.04
y_pct = 0.1
width_pct = 0.92
height_pct = 0.8
"#;
        std::fs::write(custom_dir.join("widget.toml"), base_toml).unwrap();

        let raw: tze_hud_config::raw::RawConfig = toml::from_str(
            r#"
            [[tabs]]
            name = "Main"
            [[tabs.widgets]]
            widget_type = "my-spark"
            instance_id = "s1"
        "#,
        )
        .unwrap();
        let mut scene = SceneGraph::new(1920.0, 1080.0);
        let _startup = crate::scene_startup::run_scene_startup(
            &raw,
            Some(dir.path()),
            &mut scene,
            Default::default(),
        )
        .unwrap();
        let lease = scene.grant_lease("agent-1", 60_000);
        let published = tze_hud_scene::WidgetParameterValue::F32Series(vec![1.0, 2.0, 3.0]);
        scene
            .publish_to_widget_for_lease(
                "s1",
                HashMap::from([("series".into(), published.clone())]),
                "agent-1",
                None,
                0,
                None,
                Some(lease),
            )
            .unwrap();
        let initial_epoch = scene.widget_registry.visual_epoch;

        let roots = crate::widget_startup::bundle_roots(&raw, Some(dir.path()));
        let scene_arc = Arc::new(Mutex::new(scene));
        let empty = DesignTokenMap::new();
        let appearance = Appearance::new(
            Arc::new(LiveTokens::new(
                empty.clone(),
                resolve_config_tokens(&empty),
                RenderWakeNotifier::default(),
                RenderWakeNotifier::default(),
            )),
            Arc::clone(&scene_arc),
            Some(dir.path().to_path_buf()),
            roots,
            OsPreferences::default,
        );

        // 1. Visual-only edit (stroke_width 2.0 -> 4.0) succeeds and preserves published series.
        std::fs::write(
            custom_dir.join("widget.toml"),
            base_toml.replace("stroke_width = 2.0", "stroke_width = 4.0"),
        )
        .unwrap();
        assert_eq!(appearance.reload_widgets().await, Ok(true));
        assert!(appearance.widget_reload_status().unwrap().ok);
        {
            let s = scene_arc.lock().await;
            assert!(s.widget_registry.visual_epoch > initial_epoch);
            let def = s.widget_registry.get_definition("my-spark").unwrap();
            assert!(matches!(
                def.gpu_layers[0].kind,
                tze_hud_scene::WidgetGpuLayerKind::Sparkline { stroke_width, .. }
                if (stroke_width - 4.0).abs() < 1e-4
            ));
            assert_eq!(
                s.widget_registry.instances["s1"].current_params["series"],
                published
            );
        }

        // 2. Schema mutation (adding a param) is refused, keeping last-good stroke_width = 4.0.
        let schema_edit = format!(
            "{base_toml}\n[[parameter_schema]]\nname = \"extra\"\ntype = \"f32\"\ndefault = 0.0\n"
        );
        std::fs::write(custom_dir.join("widget.toml"), schema_edit).unwrap();
        assert!(appearance.reload_widgets().await.is_err());
        let st = appearance.widget_reload_status().unwrap();
        assert!(!st.ok);
        assert!(st.error.as_deref().is_some_and(
            |e| e.contains("parameter_schema") && !e.contains(dir.path().to_str().unwrap())
        ));
        {
            let s = scene_arc.lock().await;
            let def = s.widget_registry.get_definition("my-spark").unwrap();
            assert!(matches!(
                def.gpu_layers[0].kind,
                tze_hud_scene::WidgetGpuLayerKind::Sparkline { stroke_width, .. }
                if (stroke_width - 4.0).abs() < 1e-4
            ));
        }

        // 3. Adding a live override for a built-in type (origin switch) is refused.
        std::fs::write(
            custom_dir.join("widget.toml"),
            base_toml.replace("stroke_width = 2.0", "stroke_width = 4.0"),
        )
        .unwrap();
        let override_spark = widgets_dir.join("sparkline");
        std::fs::create_dir_all(&override_spark).unwrap();
        std::fs::write(
            override_spark.join("widget.toml"),
            include_bytes!("../../../assets/widget_bundles/sparkline/widget.toml"),
        )
        .unwrap();
        let err = appearance.reload_widgets().await.unwrap_err();
        assert!(
            err.contains("origin"),
            "expected origin refusal, got: {err}"
        );
    }

    /// Watching a config directory whose `widgets/` subdir is absent triggers zero
    /// idle widget reloads, and a live edit under a watched `widgets/` subdir triggers
    /// one debounced reload even when the config path traverses a symlink.
    #[test]
    fn watched_widgets_dir_delivers_live_edits_and_stays_silent_when_idle() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let idle_dir = tempfile::tempdir().unwrap();
        let idle_cfg = idle_dir.path().join("tze_hud.toml");
        std::fs::write(&idle_cfg, "[runtime]\nfps = 60\n").unwrap();
        let idle_app = Arc::new(appearance(SceneGraph::new(800.0, 600.0)));
        let _idle_watch =
            watch::spawn(idle_cfg, Arc::clone(&idle_app), rt.handle().clone()).expect("watch");
        std::thread::sleep(std::time::Duration::from_millis(350));
        assert!(idle_app.widget_reload_status().is_none());

        let real_dir = tempfile::tempdir().unwrap();
        let widgets_dir = real_dir.path().join("widgets/my-watch");
        std::fs::create_dir_all(&widgets_dir).unwrap();
        let cfg_real = real_dir.path().join("tze_hud.toml");
        std::fs::write(&cfg_real, "[runtime]\nfps = 60\n").unwrap();
        let base_toml = r#"
name = "my-watch"
version = "1.0.0"
view_box = [200.0, 60.0]
[[parameter_schema]]
name = "series"
type = "f32_series"
default = []
[[gpu_layers]]
kind = "sparkline"
param = "series"
stroke_width = 2.0
color = "{{color.primary}}"
[gpu_layers.bounds]
x_pct = 0.04
y_pct = 0.1
width_pct = 0.92
height_pct = 0.8
"#;
        std::fs::write(widgets_dir.join("widget.toml"), base_toml).unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let watched_cfg = {
            let link = link_parent.path().join("cfg-link");
            std::os::unix::fs::symlink(real_dir.path(), &link).unwrap();
            link.join("tze_hud.toml")
        };
        #[cfg(not(unix))]
        let watched_cfg = cfg_real.clone();

        let raw = tze_hud_config::raw::RawConfig::default();
        let mut scene = SceneGraph::new(800.0, 600.0);
        crate::scene_startup::run_scene_startup(
            &raw,
            watched_cfg.parent(),
            &mut scene,
            Default::default(),
        )
        .unwrap();
        let roots = crate::widget_startup::bundle_roots(&raw, watched_cfg.parent());
        let scene_arc = Arc::new(Mutex::new(scene));
        let empty = DesignTokenMap::new();
        let app = Arc::new(Appearance::new(
            Arc::new(LiveTokens::new(
                empty.clone(),
                resolve_config_tokens(&empty),
                RenderWakeNotifier::default(),
                RenderWakeNotifier::default(),
            )),
            Arc::clone(&scene_arc),
            watched_cfg.parent().map(std::path::Path::to_path_buf),
            roots,
            OsPreferences::default,
        ));
        let _w = watch::spawn(watched_cfg, Arc::clone(&app), rt.handle().clone()).expect("watch");
        std::fs::write(
            widgets_dir.join("widget.toml"),
            base_toml.replace("stroke_width = 2.0", "stroke_width = 5.0"),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(st) = app.widget_reload_status() {
                assert!(st.ok, "live watch reload failed: {:?}", st.error);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for widgets/ live watcher reload"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}
