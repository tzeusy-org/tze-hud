//! Layout: where each widget sits and how long its content stays up, both
//! live and saved to its `[[tabs.widgets]]` entry, and which zones a
//! `[displays."<key>"]` table sends to another monitor, and where new
//! questions appear (`[runtime] question_placement`). Also shows the dock
//! roster and edits its clear delay when configured.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Mutex;
use tze_hud_config::dock::DEFAULT_AUTO_CLEAR_MS;
use tze_hud_config::{RuntimeUpdate, WidgetUpdate};
use tze_hud_scene::QuestionPlacement;
use tze_hud_scene::graph::SceneGraph;
use tze_hud_scene::render_wake::RenderWakeNotifier;
use tze_hud_scene::types::GeometryPolicy;

use crate::appearance::Appearance;

use super::super::displays::DisplayControl;
use super::super::row::{BoxFuture, Control, Edit, Row, Section};
use super::super::runtime::{DisplayWriter, RuntimeControl, WidgetWriter};

/// "Clears after" choices, in ms (`None`: never).
const CLEAR_CHOICES: [Option<u64>; 8] = [
    None,
    Some(5_000),
    Some(10_000),
    Some(30_000),
    Some(60_000),
    Some(300_000),
    Some(900_000),
    Some(3_600_000),
];

pub(crate) struct LayoutSection {
    scene: Arc<Mutex<SceneGraph>>,
    render_wake: RenderWakeNotifier,
    /// Saves a widget's entry; `None`: no config file, changes last the
    /// session.
    save: Option<WidgetWriter>,
    displays: Option<DisplayControl>,
    save_display: Option<DisplayWriter>,
    main_wake: RenderWakeNotifier,
    /// Keys offered by the last rendered rows; hotplug may reorder the live
    /// list before an edit arrives, so an index must keep its original meaning.
    display_options: StdMutex<HashMap<String, Vec<Option<String>>>>,
    /// Live and saved question placement (`None`: no runtime settings).
    runtime: Option<RuntimeControl>,
    appearance: Option<Arc<Appearance>>,
}

/// One widget as the rows need it.
struct Widget {
    name: String,
    tab: String,
    geometry: Option<GeometryPolicy>,
    auto_clear_ms: Option<u64>,
}

impl LayoutSection {
    const PREFIX: &'static str = "layout.";
    const GEOMETRY: &'static str = ".geometry";
    const CLEAR: &'static str = ".clear";
    const ZONE: &'static str = "layout.zone.";
    const DOCK_ACCEPTS: &'static str = "layout.dock_accepts";
    const DOCK_CLEAR: &'static str = "layout.dock_auto_clear";
    const DOCK_ROSTER: &'static str = "layout.dock_roster";
    pub(crate) const QUESTIONS: &'static str = "layout.question_placement";

    pub(crate) fn new(
        scene: Arc<Mutex<SceneGraph>>,
        render_wake: RenderWakeNotifier,
        save: Option<WidgetWriter>,
        displays: Option<DisplayControl>,
        save_display: Option<DisplayWriter>,
        main_wake: RenderWakeNotifier,
    ) -> Self {
        Self {
            scene,
            render_wake,
            save,
            displays,
            save_display,
            main_wake,
            display_options: StdMutex::default(),
            runtime: None,
            appearance: None,
        }
    }

    pub(crate) fn with_runtime(mut self, runtime: Option<RuntimeControl>) -> Self {
        self.runtime = runtime;
        self
    }

    pub(crate) fn with_appearance(mut self, appearance: Option<Arc<Appearance>>) -> Self {
        self.appearance = appearance;
        self
    }

    fn dock_rows(&self, scene: &SceneGraph) -> Option<[Row; 3]> {
        let current = scene.dock_auto_clear_ms()?;
        let roster_mode = scene.dock_roster_mode()?;
        let accepts: Vec<_> = scene.dock_types().map(|(name, _)| name).collect();
        let options = dock_clear_options(current);
        let selected = options.iter().position(|ms| *ms == current).unwrap();
        let saved_note = super::saved_note(
            self.runtime
                .as_ref()
                .is_some_and(|r| r.config_path.is_some()),
        );
        let roster_selected = match roster_mode {
            tze_hud_scene::dock::DockRosterMode::Collapsed => 0,
            tze_hud_scene::dock::DockRosterMode::Expanded => 1,
            tze_hud_scene::dock::DockRosterMode::Off => 2,
        };
        let accepts_text = if accepts.is_empty() {
            "None configured".into()
        } else {
            accepts.join(", ")
        };
        Some([
            Row::new(
                Self::DOCK_ACCEPTS,
                "Dock accepts",
                Control::read_only(accepts_text, false),
            ),
            Row::new(
                Self::DOCK_CLEAR,
                "Dock clears after",
                Control::choice(
                    options
                        .iter()
                        .map(|ms| clear_label(Some(ms.get())))
                        .collect(),
                    selected,
                ),
            )
            .detail(format!("Applies on the next publish · {saved_note}"))
            .resettable(current.get() != DEFAULT_AUTO_CLEAR_MS),
            Row::new(
                Self::DOCK_ROSTER,
                "Dock session rows",
                Control::choice(
                    ["Collapsed", "Expanded", "Off"].map(str::to_owned).to_vec(),
                    roster_selected,
                ),
            )
            .detail(format!("Applies live · {saved_note}"))
            .keywords(&["dock", "roster", "session", "sessions", "collapse"])
            .resettable(roster_mode != tze_hud_scene::dock::DockRosterMode::Collapsed),
        ])
    }

    async fn apply_dock_roster(&self, edit: Edit) -> Result<(), String> {
        use tze_hud_config::dock::DockRosterMode;
        let appearance = self.appearance.as_ref().ok_or("No appearance settings")?;
        let mode = match edit {
            Edit::Choose(index) => *DockRosterMode::ALL
                .get(index)
                .ok_or("No such session row mode")?,
            Edit::Reset => DockRosterMode::Collapsed,
            _ => return Err("Choose Collapsed, Expanded, Off, or Reset".into()),
        };
        appearance.set_dock_roster_mode(mode).await?;
        if let Some(path) = self.runtime.as_ref().and_then(|r| r.config_path.as_ref()) {
            let saved = (mode != DockRosterMode::Collapsed).then_some(mode);
            tze_hud_config::set_dock_roster(path, saved)
                .map_err(|e| format!("Applied until restart; not saved: {e}"))?;
        }
        Ok(())
    }

    async fn apply_dock_clear(&self, edit: Edit) -> Result<(), String> {
        let appearance = self.appearance.as_ref().ok_or("No appearance settings")?;
        let current = self
            .scene
            .lock()
            .await
            .dock_auto_clear_ms()
            .ok_or("Dock is not configured")?;
        let cap = match edit {
            Edit::Choose(index) => *dock_clear_options(current)
                .get(index)
                .ok_or("No such duration")?,
            Edit::Reset => NonZeroU64::new(DEFAULT_AUTO_CLEAR_MS).unwrap(),
            _ => return Err("Choose a duration or Reset".into()),
        };
        appearance.set_dock_auto_clear_ms(cap).await?;
        if let Some(path) = self.runtime.as_ref().and_then(|r| r.config_path.as_ref()) {
            let saved = (cap.get() != DEFAULT_AUTO_CLEAR_MS).then_some(cap.get());
            tze_hud_config::set_dock_auto_clear(path, saved)
                .map_err(|e| format!("Applied until restart; not saved: {e}"))?;
        }
        Ok(())
    }

    fn question_row(&self) -> Option<Row> {
        let control = self.runtime.as_ref()?;
        let current = control.live.publication_defaults.question_placement();
        Some(
            Row::new(
                Self::QUESTIONS,
                "New questions appear on",
                Control::choice(
                    QuestionPlacement::ALL.map(|p| placement_label(p).to_owned()).to_vec(),
                    QuestionPlacement::ALL.iter().position(|p| *p == current).unwrap_or(0),
                ),
            )
            .detail(format!(
                "Notification display: primary unless moved below · Applies to the next question · {}",
                super::saved_note(control.config_path.is_some())
            ))
            .keywords(&["question", "monitor", "display", "placement", "where"])
            .resettable(current != QuestionPlacement::Focused),
        )
    }

    /// Save, then apply to the next presented question; no visible card moves.
    fn apply_question(&self, edit: Edit) -> Result<(), String> {
        let control = self.runtime.as_ref().ok_or("No runtime settings")?;
        let placement = match edit {
            Edit::Choose(index) => *QuestionPlacement::ALL
                .get(index)
                .ok_or("No such placement")?,
            Edit::Reset => QuestionPlacement::Focused,
            _ => return Err("Choose a placement or Reset".into()),
        };
        let saved = (placement != QuestionPlacement::Focused).then(|| placement.as_str().into());
        (control.write)(&[RuntimeUpdate::QuestionPlacement(saved)])?;
        control
            .live
            .publication_defaults
            .set_question_placement(placement);
        tracing::info!(
            placement = placement.as_str(),
            "control panel: question placement"
        );
        Ok(())
    }

    fn widgets(scene: &SceneGraph) -> Vec<Widget> {
        let registry = &scene.widget_registry;
        let mut widgets: Vec<Widget> = registry
            .instances
            .values()
            .filter(|i| !scene.is_dock_widget(&i.instance_name))
            .map(|i| Widget {
                name: i.instance_name.clone(),
                tab: scene
                    .tabs
                    .get(&i.tab_id)
                    .map(|t| t.name.clone())
                    .unwrap_or_default(),
                geometry: i.geometry_override.or_else(|| {
                    registry
                        .definitions
                        .get(&i.widget_type_name)
                        .map(|d| d.default_geometry_policy)
                }),
                auto_clear_ms: i.auto_clear_ms,
            })
            .collect();
        widgets.sort_by(|a, b| a.name.cmp(&b.name));
        widgets
    }

    fn saved_detail(&self) -> &'static str {
        super::saved_note(self.save.is_some())
    }

    /// Apply now, then save; a failed save keeps the change for the session.
    fn save(&self, widget: &Widget, update: &WidgetUpdate) -> Result<(), String> {
        let Some(save) = &self.save else {
            return Ok(());
        };
        save(&widget.tab, &widget.name, update)
            .map_err(|e| format!("Applied until restart; not saved: {e}"))
    }

    async fn find(&self, name: &str) -> Result<Widget, String> {
        let scene = self.scene.lock().await;
        Self::widgets(&scene)
            .into_iter()
            .find(|w| w.name == name)
            .ok_or_else(|| format!("No widget {name}"))
    }
}

/// `0.0125` → `"1.25"`: a fraction as a percentage, without trailing zeros.
fn percent(v: f32) -> String {
    let s = format!("{:.2}", v * 100.0);
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The row's value: "4%, 8% · 18×12%", or where an edge-anchored widget sits.
fn describe(geometry: Option<GeometryPolicy>) -> String {
    match geometry {
        Some(GeometryPolicy::Relative {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        }) => format!(
            "{}%, {}% · {}×{}%",
            percent(x_pct),
            percent(y_pct),
            percent(width_pct),
            percent(height_pct)
        ),
        Some(GeometryPolicy::EdgeAnchored { edge, .. }) => {
            format!("Anchored {}", format!("{edge:?}").to_lowercase())
        }
        None => "Default".to_owned(),
    }
}

/// Four numbers typed as percentages of the display (x, y, width, height),
/// separated by anything that is not part of a number: "4 8 18 12",
/// "4%, 8% · 18×12%". A number typed as the row shows it keeps the exact
/// `current` value, so editing one component never rounds the others.
fn parse_box(text: &str, current: Option<GeometryPolicy>) -> Result<WidgetUpdate, String> {
    let numbers: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|s| !s.is_empty())
        .collect();
    let [x, y, w, h] = numbers[..] else {
        return Err("Type x, y, width and height in % of the display, e.g. 4 8 18 12".into());
    };
    let shown = match current {
        Some(GeometryPolicy::Relative {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        }) => Some([x_pct, y_pct, width_pct, height_pct]),
        _ => None,
    };
    let mut fractions = [0.0; 4];
    for (i, typed) in [x, y, w, h].into_iter().enumerate() {
        fractions[i] = match shown {
            Some(shown) if percent(shown[i]) == typed => shown[i],
            _ => {
                typed
                    .parse::<f32>()
                    .map_err(|_| format!("{typed} is not a number"))?
                    / 100.0
            }
        };
    }
    let [x_pct, y_pct, width_pct, height_pct] = fractions;
    let update = WidgetUpdate::Geometry {
        x_pct,
        y_pct,
        width_pct,
        height_pct,
    };
    update
        .validate()
        .map_err(|_| "The box must fit on the display, with a size above 0".to_owned())?;
    Ok(update)
}

fn clear_label(ms: Option<u64>) -> String {
    match ms {
        None => "Never".to_owned(),
        Some(ms) if ms % 3_600_000 == 0 => format!("{} h", ms / 3_600_000),
        Some(ms) if ms % 60_000 == 0 => format!("{} min", ms / 60_000),
        Some(ms) if ms % 1_000 == 0 => format!("{} s", ms / 1_000),
        Some(ms) => format!("{ms} ms"),
    }
}

fn zone_display_meta(zone: &str) -> (String, &'static [&'static str]) {
    macro_rules! z {
        ($id:literal => $name:literal) => {
            ($id, $name, &["monitor", "display", "screen", "zones", $id])
        };
    }
    const KNOWN: &[(&str, &str, &[&str])] = &[
        z!("notification-area" => "Notifications"),
        z!("alert-banner" => "Alert banner"),
        z!("status-bar" => "Status bar"),
        z!("subtitle" => "Subtitles"),
        z!("pip" => "Picture-in-picture"),
        z!("ambient-background" => "Ambient background"),
        z!("dock" => "Dock"),
    ];
    if let Some((_, name, kw)) = KNOWN.iter().find(|(id, _, _)| *id == zone) {
        return (format!("{name} display"), kw);
    }
    let mut c: Vec<char> = zone.replace('-', " ").chars().collect();
    if let Some(f) = c.first_mut() {
        *f = f.to_ascii_uppercase();
    }
    (
        format!("{} display", c.into_iter().collect::<String>()),
        &["monitor", "display", "screen", "zones"],
    )
}

/// The choices, with `current` added when it is not one of them.
fn clear_options(current: Option<u64>) -> Vec<Option<u64>> {
    let mut options = CLEAR_CHOICES.to_vec();
    if !options.contains(&current) {
        options.push(current);
        options.sort_by_key(|ms| ms.unwrap_or(0));
    }
    options
}

/// Keep preset indexes stable, with a custom current value at the end.
fn dock_clear_options(current: NonZeroU64) -> Vec<NonZeroU64> {
    let mut options: Vec<_> = CLEAR_CHOICES
        .into_iter()
        .flatten()
        .filter_map(NonZeroU64::new)
        .collect();
    if !options.contains(&current) {
        options.push(current);
    }
    options
}

impl Section for LayoutSection {
    fn id(&self) -> &'static str {
        "layout"
    }

    fn title(&self) -> &'static str {
        "Layout"
    }

    fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
        Box::pin(async move {
            let mut rows: Vec<Row> = self.question_row().into_iter().collect();
            let (dock_rows, widgets) = {
                let scene = self.scene.lock().await;
                (self.dock_rows(&scene), Self::widgets(&scene))
            };
            rows.extend(dock_rows.into_iter().flatten());
            for widget in widgets {
                let id = format!("{}{}", Self::PREFIX, widget.name);
                rows.push(
                    Row::new(
                        format!("{id}{}", Self::GEOMETRY),
                        format!("{} position and size", widget.name),
                        Control::field(describe(widget.geometry), None),
                    )
                    .detail(format!(
                        "x, y · width×height in % of the display · {}",
                        self.saved_detail()
                    ))
                    .keywords(&["widget", "move", "resize", "position", "size", "geometry"]),
                );
                let options = clear_options(widget.auto_clear_ms);
                let sel = options
                    .iter()
                    .position(|o| *o == widget.auto_clear_ms)
                    .unwrap_or(0);
                rows.push(
                    Row::new(
                        format!("{id}{}", Self::CLEAR),
                        format!("{} clears after", widget.name),
                        Control::choice(options.into_iter().map(clear_label).collect(), sel),
                    )
                    .detail(format!(
                        "Each update stays this long unless the agent asks for less · {}",
                        self.saved_detail()
                    ))
                    .keywords(&[
                        "auto clear",
                        "timeout",
                        "ttl",
                        "expire",
                        "dismiss",
                    ]),
                );
            }
            if let Some(displays) = &self.displays {
                let (configured, monitors, topology) = displays.snapshot();
                let connected: Vec<_> = monitors
                    .iter()
                    .map(|monitor| (monitor.key.as_str(), monitor.base.as_deref()))
                    .collect();
                let mut zones: Vec<_> = self
                    .scene
                    .lock()
                    .await
                    .zone_registry
                    .zones
                    .keys()
                    .cloned()
                    .collect();
                zones.sort();
                let mut rendered = HashMap::new();
                let detail = format!(
                    "Applies live · {}",
                    super::saved_note(self.save_display.is_some())
                );
                for zone in zones {
                    let mut keys: Vec<_> = std::iter::once(None)
                        .chain(monitors.iter().map(|monitor| Some(monitor.key.clone())))
                        .collect();
                    let mut options: Vec<_> = std::iter::once("Primary (default)".to_owned())
                        .chain(
                            monitors
                                .iter()
                                .enumerate()
                                .map(|(i, monitor)| monitor.label(i)),
                        )
                        .collect();
                    let selected = configured.get(&zone).map_or(0, |key| {
                        tze_hud_config::displays::match_display_key(key, &connected)
                            .map(|index| index + 1)
                            .unwrap_or_else(|| {
                                keys.push(Some(key.clone()));
                                options.push(format!("Unavailable · {key}"));
                                options.len() - 1
                            })
                    });
                    // Bind the row's option indexes to the topology it drew.
                    // A queued edit of a replaced row then fails closed even
                    // if a refresh ran before its background apply started.
                    let id = format!("{}{zone}.{topology}", Self::ZONE);
                    let (label, kw) = zone_display_meta(&zone);
                    rendered.insert(id.clone(), keys);
                    rows.push(
                        Row::new(id, label, Control::choice(options, selected))
                            .detail(detail.clone())
                            .keywords(kw)
                            .resettable(selected != 0),
                    );
                }
                *super::lock(&self.display_options) = rendered;
            }
            rows
        })
    }

    fn apply<'a>(&'a self, row: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let described = format!("{edit:?}");
            let unsupported = || format!("{row} does not support {described}");
            if row == Self::QUESTIONS {
                return self.apply_question(edit);
            }
            if row == Self::DOCK_CLEAR {
                return self.apply_dock_clear(edit).await;
            }
            if row == Self::DOCK_ROSTER {
                return self.apply_dock_roster(edit).await;
            }
            if let Some(zone_row) = row.strip_prefix(Self::ZONE) {
                let index = match edit {
                    Edit::Choose(index) => index,
                    Edit::Reset => 0,
                    _ => return Err(unsupported()),
                };
                let key = super::lock(&self.display_options)
                    .get(row)
                    .and_then(|options| options.get(index))
                    .cloned()
                    .ok_or("Display choices changed; choose again")?;
                let (zone, topology) = zone_row
                    .rsplit_once('.')
                    .ok_or("Display choices changed; choose again")?;
                let topology = topology
                    .parse()
                    .map_err(|_| "Display choices changed; choose again")?;
                let displays = self
                    .displays
                    .as_ref()
                    .ok_or("Display choices unavailable")?;
                if displays.assign(zone, key.as_deref(), topology)? {
                    self.main_wake.notify();
                }
                if let Some(save) = &self.save_display {
                    save(zone, key.as_deref())
                        .map_err(|error| format!("Applied until restart; not saved: {error}"))?;
                }
                return Ok(());
            }
            let rest = row.strip_prefix(Self::PREFIX).ok_or_else(unsupported)?;
            if let Some(name) = rest.strip_suffix(Self::GEOMETRY) {
                let text = match &edit {
                    Edit::Text(text) => text,
                    // Enter without typing: nothing to change.
                    Edit::Activate => return Ok(()),
                    _ => return Err(unsupported()),
                };
                let widget = self.find(name).await?;
                let update = parse_box(text, widget.geometry)?;
                let WidgetUpdate::Geometry {
                    x_pct,
                    y_pct,
                    width_pct,
                    height_pct,
                } = update
                else {
                    unreachable!("parse_box returns a geometry");
                };
                self.scene.lock().await.set_widget_geometry(
                    name,
                    GeometryPolicy::Relative {
                        x_pct,
                        y_pct,
                        width_pct,
                        height_pct,
                    },
                );
                self.render_wake.notify();
                tracing::info!(widget = name, ?update, "control panel: widget moved");
                return self.save(&widget, &update);
            }
            if let Some(name) = rest.strip_suffix(Self::CLEAR) {
                let Edit::Choose(i) = edit else {
                    return Err(unsupported());
                };
                let widget = self.find(name).await?;
                let ms = *clear_options(widget.auto_clear_ms)
                    .get(i)
                    .ok_or("No such choice")?;
                self.scene.lock().await.set_widget_auto_clear(name, ms);
                self.render_wake.notify();
                tracing::info!(widget = name, ?ms, "control panel: widget auto-clear set");
                return self.save(&widget, &WidgetUpdate::AutoClearMs(ms));
            }
            Err(unsupported())
        })
    }
}

fn placement_label(placement: QuestionPlacement) -> &'static str {
    match placement {
        QuestionPlacement::Focused => "Focused window's monitor",
        QuestionPlacement::Pointer => "Under the pointer",
        QuestionPlacement::Fixed => "Notification display",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R12.1 S9: the row saves `[runtime] question_placement`, applies to
    /// the next question, and Reset restores focused (removing the key).
    #[tokio::test]
    async fn question_placement_saves_applies_and_resets() {
        use super::super::super::runtime::tests::fake;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("c.toml");
        let mut control = fake(&config, Arc::default(), None);
        let scene = Arc::new(Mutex::new(SceneGraph::new(800.0, 600.0)));
        let section = || {
            LayoutSection::new(
                Arc::clone(&scene),
                Default::default(),
                None,
                None,
                None,
                Default::default(),
            )
        };
        let layout = section().with_runtime(Some(control.clone()));
        let row = layout.question_row().unwrap();
        assert_eq!(row.label, "New questions appear on");
        assert_eq!(
            row.control,
            Control::choice(
                [
                    "Focused window's monitor",
                    "Under the pointer",
                    "Notification display"
                ]
                .map(str::to_owned)
                .to_vec(),
                0,
            )
        );
        assert_eq!(
            row.keywords,
            ["question", "monitor", "display", "placement", "where"]
        );
        assert!(row.detail.unwrap().contains("primary unless moved below") && !row.reset);
        let saved = || {
            tze_hud_config::runtime_section(&std::fs::read_to_string(&config).unwrap())
                .unwrap()
                .question_placement
        };
        for (index, expected) in [(1, "pointer"), (2, "fixed")] {
            layout
                .apply(LayoutSection::QUESTIONS, Edit::Choose(index))
                .await
                .unwrap();
            assert_eq!(saved().as_deref(), Some(expected));
            assert!(
                control.live.publication_defaults.question_placement()
                    == QuestionPlacement::ALL[index]
                    && layout.question_row().unwrap().reset
            );
        }
        layout
            .apply(LayoutSection::QUESTIONS, Edit::Reset)
            .await
            .unwrap();
        assert!(
            saved().is_none()
                && control.live.publication_defaults.question_placement()
                    == QuestionPlacement::Focused
        );
        // A failed save changes nothing live.
        control.write = Arc::new(|_| Err("no config file to save to".into()));
        let layout = section().with_runtime(Some(control.clone()));
        assert!(
            layout
                .apply(LayoutSection::QUESTIONS, Edit::Choose(1))
                .await
                .is_err()
        );
        assert!(
            control.live.publication_defaults.question_placement() == QuestionPlacement::Focused
                && section().question_row().is_none()
        );
    }

    #[tokio::test]
    async fn dock_clears_after_saves_next_publish_and_resets() {
        use super::super::super::runtime::tests::fake;
        use crate::appearance::DisplayReport;
        use crate::scene_startup::{DockDisplay, run_scene_startup};
        use tze_hud_config::raw::RawConfig;
        use tze_hud_config::tokens::OsPreferences;
        use tze_hud_scene::{Rect, TestClock};

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("tze_hud.toml");
        let control = fake(&config, Arc::default(), None);
        let src = r#"
[runtime]
profile = "full-display"
[dock]
accepts = ["progress-bar", "countdown", "progress-bar"] # keep roster
auto_clear_ms = 8000
[[tabs]]
name = "Main"
[[tabs.widgets]]
widget_type = "progress-bar"
instance_id = "dock"
"#;
        std::fs::write(&config, src).unwrap();
        let raw: RawConfig = toml::from_str(src).unwrap();
        let shared = Arc::new(Mutex::new(SceneGraph::new_with_clock(
            1920.0,
            1080.0,
            Arc::new(TestClock::new(1_000)),
        )));
        let layout = LayoutSection::new(
            shared.clone(),
            Default::default(),
            None,
            None,
            None,
            Default::default(),
        )
        .with_runtime(Some(control));
        assert!(layout.rows().await.iter().all(
            |row| row.id != LayoutSection::DOCK_ACCEPTS && row.id != LayoutSection::DOCK_CLEAR
        ));

        let startup = {
            let mut scene = shared.lock().await;
            run_scene_startup(&raw, Some(dir.path()), &mut scene, OsPreferences::default()).unwrap()
        };
        let appearance = Arc::new(
            Appearance::for_startup(
                Some(&raw),
                Some(&config),
                startup.global_tokens,
                shared.clone(),
                Default::default(),
                Default::default(),
                OsPreferences::default,
            )
            .with_dock_policy(startup.dock),
        );
        let layout = layout.with_appearance(Some(appearance.clone()));
        assert!(shared.lock().await.dock_projection().is_none());
        let rows = layout.rows().await;
        let row = |id| rows.iter().find(|row| row.id == id).unwrap();
        let (accepts, clear) = (
            row(LayoutSection::DOCK_ACCEPTS),
            row(LayoutSection::DOCK_CLEAR),
        );
        assert!(
            accepts.label == "Dock accepts"
                && accepts.control == Control::read_only("progress-bar, countdown", false)
                && layout.apply(&accepts.id, Edit::Reset).await.is_err()
        );
        assert!(
            clear.label == "Dock clears after"
                && clear.control
                    == Control::choice(
                        [
                            "5 s", "10 s", "30 s", "1 min", "5 min", "15 min", "1 h", "8 s"
                        ]
                        .map(str::to_owned)
                        .to_vec(),
                        7,
                    )
                && clear.reset
                && clear.detail.as_deref().unwrap().contains("Saved to config")
        );

        // R10.10 S5: "Dock session rows" starts at Collapsed, applies live, saves to [dock] roster,
        // and Reset restores Collapsed.
        let session_rows = row(LayoutSection::DOCK_ROSTER);
        assert!(
            session_rows.label == "Dock session rows"
                && session_rows.control
                    == Control::choice(
                        ["Collapsed", "Expanded", "Off"].map(str::to_owned).to_vec(),
                        0
                    )
                && !session_rows.reset
        );
        let roster_saved = || {
            toml::from_str::<RawConfig>(&std::fs::read_to_string(&config).unwrap())
                .unwrap()
                .dock
                .unwrap()
                .roster
        };
        layout
            .apply(LayoutSection::DOCK_ROSTER, Edit::Choose(1))
            .await
            .unwrap();
        assert!(
            shared.lock().await.dock_roster_mode()
                == Some(tze_hud_scene::dock::DockRosterMode::Expanded)
                && roster_saved() == tze_hud_config::dock::DockRosterMode::Expanded
        );
        layout
            .apply(LayoutSection::DOCK_ROSTER, Edit::Reset)
            .await
            .unwrap();
        assert!(
            shared.lock().await.dock_roster_mode()
                == Some(tze_hud_scene::dock::DockRosterMode::Collapsed)
                && roster_saved() == tze_hud_config::dock::DockRosterMode::Collapsed
        );

        let report = |target: &str, x| DisplayReport {
            dock: Some(DockDisplay {
                target: target.into(),
                rect: Rect::new(x, 0.0, 1920.0, 1080.0),
                scale: 1.0,
            }),
            ..Default::default()
        };
        appearance.queue_display_report(report("ONE", 0.0));
        assert!(appearance.apply_display_report().await);
        let publish = |scene: &mut SceneGraph| {
            scene
                .publish_to_dock("progress-bar", Default::default(), "agent", None, 0, 0)
                .unwrap()
        };
        let expiry = |scene: &SceneGraph| {
            let instance = scene.dock_instance("agent", "progress-bar").unwrap();
            let record = &scene.widget_registry.active_publishes[&instance.instance_name][0];
            scene.widget_expiry(record).unwrap() - record.published_at_wall_us
        };
        let (id, version) = {
            let mut scene = shared.lock().await;
            let id = publish(&mut scene);
            assert_eq!(expiry(&scene), 8_000_000);
            (id, scene.version)
        };
        let rows = layout.rows().await;
        assert!(rows.iter().any(|row| row.id == "layout.dock.clear"));
        assert!(!rows.iter().any(|row| row.id.starts_with("layout.dock:")));

        let saved = || std::fs::read_to_string(&config).unwrap();
        let saved_ms = || {
            toml::from_str::<RawConfig>(&saved())
                .unwrap()
                .dock
                .unwrap()
                .auto_clear_ms
        };
        layout
            .apply(LayoutSection::DOCK_CLEAR, Edit::Choose(4))
            .await
            .unwrap();
        assert!(
            saved_ms() == 300_000
                && saved().contains(
                    r#"accepts = ["progress-bar", "countdown", "progress-bar"] # keep roster"#
                )
        );
        {
            let mut scene = shared.lock().await;
            assert!(scene.version == version && expiry(&scene) == 8_000_000);
            assert!(
                scene.hold_dock_widget("agent", "progress-bar", 0) && expiry(&scene) == 8_000_000
            );
            assert!(publish(&mut scene) == id && expiry(&scene) == 300_000_000);
        }
        appearance.queue_display_report(report("TWO", -1920.0));
        assert!(
            appearance.apply_display_report().await
                && appearance
                    .apply(HashMap::from([("dock.caption.width".into(), "100".into())]))
                    .await
                    .unwrap()
                && shared.lock().await.dock_auto_clear_ms().unwrap().get() == 300_000
        );
        layout
            .apply(LayoutSection::DOCK_CLEAR, Edit::Reset)
            .await
            .unwrap();
        assert!(
            !saved().contains("auto_clear_ms")
                && saved_ms() == DEFAULT_AUTO_CLEAR_MS
                && !layout
                    .rows()
                    .await
                    .iter()
                    .find(|r| r.id == LayoutSection::DOCK_CLEAR)
                    .unwrap()
                    .reset
        );
        {
            let mut scene = shared.lock().await;
            assert!(expiry(&scene) == 300_000_000 && publish(&mut scene) == id);
            assert_eq!(expiry(&scene), DEFAULT_AUTO_CLEAR_MS * 1_000);
        }
        std::fs::write(&config, "[runtime]\nprofile = \"full-display\"\n").unwrap();
        let error = layout
            .apply(LayoutSection::DOCK_CLEAR, Edit::Choose(0))
            .await
            .unwrap_err();
        {
            let scene = shared.lock().await;
            assert!(
                error.starts_with("Applied until restart; not saved:")
                    && scene.dock_auto_clear_ms().unwrap().get() == 5_000
                    && expiry(&scene) == DEFAULT_AUTO_CLEAR_MS * 1_000
            );
        }

        // Zone display rows offer Reset when non-default and Edit::Reset restores Primary.
        let dc = DisplayControl::new(Default::default());
        let mon = |k: &str, primary| crate::shell::control_panel::displays::MonitorChoice {
            key: k.into(),
            base: None,
            primary,
        };
        dc.publish_monitors(vec![mon("M1", true), mon("M2", false)]);
        let zl = LayoutSection::new(
            shared,
            Default::default(),
            None,
            Some(dc),
            None,
            Default::default(),
        );
        let zrow = |rows: &[Row]| {
            rows.iter()
                .find(|r| r.id.starts_with("layout.zone.notification-area."))
                .unwrap()
                .clone()
        };
        let z0 = zrow(&zl.rows().await);
        assert!(!z0.reset && z0.label == "Notifications display");
        zl.apply(&z0.id, Edit::Choose(2)).await.unwrap();
        assert!(zrow(&zl.rows().await).reset);
        zl.apply(&z0.id, Edit::Reset).await.unwrap();
        assert!(!zrow(&zl.rows().await).reset);
    }

    #[test]
    fn a_box_is_typed_as_four_percentages() {
        let (label, kw) = zone_display_meta("notification-area");
        assert!(label == "Notifications display" && kw.contains(&"notification-area"));
        assert_eq!(clear_label(None), "Never");
        let expected = WidgetUpdate::Geometry {
            x_pct: 0.04,
            y_pct: 0.08,
            width_pct: 0.18,
            height_pct: 0.12,
        };
        for typed in ["4 8 18 12", "4%, 8% · 18×12%", " 4,8,18,12 "] {
            assert_eq!(parse_box(typed, None), Ok(expected.clone()), "{typed}");
        }
        assert!(
            parse_box("4 8 18", None)
                .unwrap_err()
                .starts_with("Type x, y")
        );
        assert!(parse_box("90 8 18 12", None).unwrap_err().contains("fit"));
        assert!(parse_box("4 8 0 12", None).unwrap_err().contains("fit"));
        assert!(parse_box("-4 8 18 12", None).unwrap_err().contains("fit"));
        assert!(
            parse_box("4 8-1 18 12", None)
                .unwrap_err()
                .contains("not a number")
        );

        // Unchanged components keep their exact value; the typed one moves.
        let current = GeometryPolicy::Relative {
            x_pct: 1.0 / 3.0,
            y_pct: 0.08,
            width_pct: 0.18,
            height_pct: 0.123_456,
        };
        let typed = describe(Some(current)).replace("8%", "10%");
        assert_eq!(
            parse_box(&typed, Some(current)),
            Ok(WidgetUpdate::Geometry {
                x_pct: 1.0 / 3.0,
                y_pct: 0.10,
                width_pct: 0.18,
                height_pct: 0.123_456,
            })
        );
        assert_eq!(
            describe(Some(GeometryPolicy::Relative {
                x_pct: 0.0125,
                y_pct: 0.08,
                width_pct: 0.18,
                height_pct: 0.12,
            })),
            "1.25%, 8% · 18×12%"
        );
    }

    #[test]
    fn clear_choices_name_their_duration_and_keep_a_custom_one() {
        let labels: Vec<String> = clear_options(None).into_iter().map(clear_label).collect();
        assert_eq!(
            labels,
            [
                "Never", "5 s", "10 s", "30 s", "1 min", "5 min", "15 min", "1 h"
            ]
        );
        let custom = clear_options(Some(8_000));
        assert_eq!(custom.len(), 9);
        assert_eq!(clear_label(custom[2]), "8 s");
    }
}
