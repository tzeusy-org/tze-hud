//! System: restart (applying saved restart-only settings), install an
//! update, start with Windows, open the config file and the log folder, and
//! which build is running. Version and the restart/update outcomes are the
//! facts `/admin/status` reports.

use std::sync::{Arc, Mutex};

use tze_hud_compositor::PanelTone;

use super::super::row::{BoxFuture, Control, Edit, Row, Section};
use super::super::runtime::RuntimeControl;
use super::lock;
use crate::launch::Source;
use crate::operator::handoff::RestartError;
use crate::operator::status::build_label;
use crate::operator::update::{Outcome, UpdateError};

#[derive(Default)]
pub(crate) struct SystemSection {
    /// `None`: only the version shows (no runtime to act on).
    control: Option<RuntimeControl>,
    /// What the last Install update did, until the panel closes.
    note: Mutex<Option<String>>,
    /// Start-at-sign-in as last read (`refresh`).
    autostart: Arc<Mutex<Option<Result<bool, String>>>>,
    /// When the panel last read it.
    checked: Mutex<Option<std::time::Instant>>,
}

/// What this instance was launched with and cannot change while it runs: the
/// display profile (`[runtime].profile`, which config must set) and the
/// window. Each names where its value came from; change them in the config
/// file or the launch arguments, then restart.
fn launch_rows(control: &RuntimeControl) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(profile) = &control.profile {
        rows.push(
            Row::new(
                SystemSection::PROFILE,
                "Display profile",
                Control::read_only(profile, true),
            )
            .detail(Source::Config.describe())
            .keywords(&["profile", "runtime.profile", "budget"]),
        );
    }
    let sources = control.sources();
    let size = if control.window_sized {
        [sources.window_width, sources.window_height]
    } else {
        [Source::Default; 2]
    };
    let pinned: Vec<&str> = [sources.window_mode]
        .into_iter()
        .chain(size)
        .filter_map(|s| match s {
            Source::Flag(name) | Source::Env(name) => Some(name),
            _ => None,
        })
        .collect();
    let source = if pinned.is_empty() {
        Source::Default.describe()
    } else {
        format!("Set by {}", pinned.join(", "))
    };
    rows.push(
        Row::new(
            SystemSection::WINDOW,
            "Window",
            Control::read_only(&control.window, false),
        )
        .detail(source)
        .keywords(&[
            "window",
            "mode",
            "overlay",
            "fullscreen",
            "size",
            "width",
            "height",
        ]),
    );
    rows
}

impl SystemSection {
    pub(crate) const RESTART: &'static str = "system.restart";
    pub(crate) const UPDATE: &'static str = "system.update";
    pub(crate) const AUTOSTART: &'static str = "system.autostart";
    pub(crate) const OPEN_CONFIG: &'static str = "system.open_config";
    pub(crate) const OPEN_LOGS: &'static str = "system.open_logs";
    pub(crate) const PROFILE: &'static str = "system.profile";
    pub(crate) const WINDOW: &'static str = "system.window";

    pub(crate) fn new(control: Option<RuntimeControl>) -> Self {
        Self {
            control,
            ..Self::default()
        }
    }

    fn restart_detail(last: &serde_json::Value, pending: usize) -> String {
        match (last["error"].as_str(), pending) {
            (Some(error), _) => format!("Last restart failed: {error}"),
            (None, 0) => "Agent content clears; agents reconnect".to_owned(),
            (None, 1) => "Applies 1 change · agent content clears".to_owned(),
            (None, n) => format!("Applies {n} changes · agent content clears"),
        }
    }

    fn rows_for(&self, control: &RuntimeControl, lag: bool) -> Vec<Row> {
        let mut rows = Vec::new();
        let action = |id, label, confirm| Row::new(id, label, Control::action(confirm));
        if let Some(restart) = &control.restart {
            let row = if restart.in_flight() {
                Row::new(
                    Self::RESTART,
                    "Restart now",
                    Control::read_only("Restarting…", false),
                )
                .detail("Restarting…")
                .waiting(true)
            } else {
                let pending = control.pending();
                let detail = Self::restart_detail(&restart.last_json(), pending.len());
                let prompt = "Restart the HUD now? Agents' content clears and they reconnect.";
                action(Self::RESTART, "Restart now", Some(prompt.into()))
                    .detail(detail)
                    .badge(
                        (!pending.is_empty())
                            .then(|| super::badge(pending.join(", "), PanelTone::Caution)),
                    )
            };
            rows.push(row.keywords(&["restart", "relaunch", "apply", "reload"]));
        }
        if let Some(update) = &control.update {
            let note = lock(&self.note);
            let channel = &control.channel;
            let prompt = format!("Install the latest signed {channel} build? The HUD restarts.");
            rows.push(
                action(Self::UPDATE, "Install update", Some(prompt))
                    .badge(lag.then(|| super::badge("Dev update available", PanelTone::Caution)))
                    .detail(update.panel_detail(note.as_deref(), channel))
                    .keywords(&["update", "upgrade", "release", "channel"]),
            );
        }
        if control.autostart.is_some() {
            let state = lock(&self.autostart).clone();
            let row = |value| Row::new(Self::AUTOSTART, "Start with Windows", value);
            let row = match state {
                Some(Ok(on)) => row(Control::Toggle(on)).detail("Launches at sign-in"),
                Some(Err(error)) => row(Control::read_only("Unknown", false)).detail(error),
                None => row(Control::read_only("Checking…", false)),
            };
            rows.push(row.keywords(&["autostart", "startup", "login", "sign in", "boot"]));
        }
        if let Some(path) = &control.config_path {
            rows.push(
                action(Self::OPEN_CONFIG, "Open config file", None)
                    .detail(short_path(path))
                    .keywords(&["config", "toml", "settings", "file", "edit"]),
            );
        }
        rows.push(
            action(Self::OPEN_LOGS, "Open log folder", None)
                .detail(short_path(&control.log_dir))
                .keywords(&["logs", "log", "folder", "diagnostics"]),
        );
        rows.extend(launch_rows(control));
        rows
    }

    async fn install_update(&self, control: &RuntimeControl) -> Result<(), String> {
        let update = control.update.clone().ok_or("No updater in this build")?;
        let channel = control.channel.clone();
        let request = move || {
            update.request(&channel).map_err(|e| match e {
                UpdateError::Failed => update.panel_detail(None, &channel),
                _ => e.hint().to_owned(),
            })
        };
        let outcome = tokio::task::spawn_blocking(request)
            .await
            .map_err(|e| e.to_string())??;
        let note = match outcome {
            Outcome::UpToDate => "Last manual check matched this build".to_owned(),
            Outcome::Started { sha } => {
                format!("Installing {}…", sha.get(..7).unwrap_or(&sha))
            }
        };
        tracing::info!(%note, "control panel: update requested");
        *lock(&self.note) = Some(note);
        Ok(())
    }

    async fn set_autostart(&self, control: &RuntimeControl, on: bool) -> Result<(), String> {
        let autostart = control.autostart.clone().ok_or("Not installed")?;
        let state = tokio::task::spawn_blocking(move || autostart(Some(on)))
            .await
            .map_err(|e| e.to_string())?;
        tracing::info!(on, ok = state.is_ok(), "control panel: autostart changed");
        *lock(&self.autostart) = Some(state.clone());
        state.map(drop)
    }
}

impl Section for SystemSection {
    fn id(&self) -> &'static str {
        "system"
    }

    fn summary(&self) -> Option<String> {
        let control = self.control.as_ref()?;
        // Also without Restart now: the owner must then restart by hand.
        (!control.pending().is_empty()).then(|| "restart pending".to_owned())
    }

    fn title(&self) -> &'static str {
        "System"
    }

    fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
        Box::pin(async move {
            let lag = *crate::operator::status::DEV_LAG.borrow();
            let mut rows = self
                .control
                .as_ref()
                .map_or_else(Vec::new, |c| self.rows_for(c, lag));
            rows.push(
                Row::new(
                    "system.version",
                    "Version",
                    Control::read_only(build_label(), true),
                )
                .keywords(&["build", "channel", "sha", "release"]),
            );
            rows
        })
    }

    fn apply<'a>(&'a self, row: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let control = self.control.as_ref().ok_or("Read-only")?;
            match (row, edit) {
                (Self::RESTART, Edit::Activate) => {
                    let restart = control.restart.as_ref().ok_or("Restart is unavailable")?;
                    tracing::info!(pending = ?control.pending(), "control panel: restart requested");
                    restart.request().map_err(|e| match e {
                        RestartError::Busy => "A restart or update is already running".to_owned(),
                        RestartError::Unavailable => "Could not start the restart".to_owned(),
                    })
                }
                (Self::UPDATE, Edit::Activate) => self.install_update(control).await,
                (Self::AUTOSTART, Edit::Set(on)) => self.set_autostart(control, on).await,
                (Self::OPEN_CONFIG, Edit::Activate) => {
                    let path = control.config_path.as_ref().ok_or("No config file")?;
                    (control.open)(path)
                }
                (Self::OPEN_LOGS, Edit::Activate) => {
                    std::fs::create_dir_all(&control.log_dir).map_err(|e| e.to_string())?;
                    (control.open)(&control.log_dir)
                }
                (_, edit) => Err(format!("{row} does not support {edit:?}")),
            }
        })
    }

    fn opened(&self) {
        *lock(&self.checked) = None;
        *lock(&self.note) = None;
    }

    fn refresh(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Some(autostart) = self.control.as_ref().and_then(|c| c.autostart.clone()) else {
                return;
            };
            if !super::due(&self.checked) {
                return;
            }
            let state = tokio::task::spawn_blocking(move || autostart(None))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            *lock(&self.autostart) = Some(state);
        })
    }
}

fn short_path(path: &std::path::Path) -> String {
    let full = path.display().to_string();
    if full.len() <= 42 {
        return full;
    }
    let sep = if full.contains('\\') { '\\' } else { '/' };
    let parts: Vec<&str> = full.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [.., parent, leaf] => format!("…{sep}{parent}{sep}{leaf}"),
        _ => full,
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::shell::control_panel::runtime::tests::fake;

    #[tokio::test]
    async fn failed_panel_update_shows_the_same_recovery_as_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut control = fake(&dir.path().join("hud.toml"), Default::default(), None);
        let update = crate::operator::update::tests::missing_downloader();
        control.update = Some(update.clone());
        control.channel = "dev".into();
        let section = SystemSection::new(Some(control.clone()));
        let error = section
            .apply(SystemSection::UPDATE, Edit::Activate)
            .await
            .unwrap_err();
        assert!(error.starts_with("Download failed"));
        assert_eq!(update.last_json()["error"], error);
        for lag in [false, true] {
            let row = section
                .rows_for(&control, lag)
                .into_iter()
                .find(|row| row.id == SystemSection::UPDATE)
                .unwrap();
            assert_eq!(row.detail.as_deref(), Some(error.as_str()));
            assert_eq!(
                row.badge.map(|b| b.text),
                lag.then(|| "Dev update available".to_owned())
            );
        }
        *section.note.lock().unwrap() = Some("Last manual check matched this build".into());
        section.opened();
        assert!(section.note.lock().unwrap().is_none());
        assert!(
            short_path(std::path::Path::new(
                r"C:\Users\owner\AppData\Local\tze_hud\config\tze_hud.toml"
            ))
            .ends_with(r"config\tze_hud.toml")
        );
        // Restarting… persists across reopen and shows again on retry after a failed restart.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = Arc::new(Mutex::new(rx));
        let restart = crate::operator::handoff::RestartHandle::with_spawner(
            Box::new(move |_| {
                let _ = rx.lock().unwrap().recv();
                Err(std::io::Error::other("bad config"))
            }),
            Arc::new(|| {}),
            std::time::Duration::from_secs(1),
            Default::default(),
        );
        control.restart = Some(restart.clone());
        let sec = SystemSection::new(Some(control.clone()));
        let rrow = || {
            sec.rows_for(&control, false)
                .into_iter()
                .find(|r| r.id == SystemSection::RESTART)
                .unwrap()
        };
        let wait_done = async |r: &crate::operator::handoff::RestartHandle| {
            while r.in_flight() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        sec.apply(SystemSection::RESTART, Edit::Activate)
            .await
            .unwrap();
        assert!(rrow().detail.as_deref() == Some("Restarting…") && rrow().waiting);
        sec.opened();
        assert_eq!(rrow().detail.as_deref(), Some("Restarting…"));
        tx.send(()).unwrap();
        wait_done(&restart).await;
        assert!(
            rrow()
                .detail
                .as_deref()
                .unwrap()
                .starts_with("Last restart failed:")
        );
        sec.apply(SystemSection::RESTART, Edit::Activate)
            .await
            .unwrap();
        assert_eq!(rrow().detail.as_deref(), Some("Restarting…"));
        tx.send(()).unwrap();
        wait_done(&restart).await;
    }

    fn launch(control: &RuntimeControl) -> Vec<(String, String, Option<String>)> {
        launch_rows(control)
            .into_iter()
            .map(|row| {
                let Control::ReadOnly { text, .. } = row.control else {
                    panic!("{} is read-only", row.id)
                };
                (row.id.to_string(), text, row.detail)
            })
            .collect()
    }

    /// The profile and the window show read-only, each with where its value
    /// came from (CP: every launch tunable is visible).
    #[test]
    fn launch_rows_show_profile_and_window_with_their_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut control = fake(&dir.path().join("tze_hud.toml"), Default::default(), None);
        let r = |id: &str, v: &str, d: &str| (id.to_owned(), v.to_owned(), Some(d.to_owned()));
        assert_eq!(
            launch(&control),
            [
                r("system.profile", "full-display", "Saved to config"),
                r("system.window", "Fullscreen", "Default"),
            ]
        );

        {
            let mut sources = control.sources.lock().unwrap();
            sources.window_mode = Source::Flag("--window-mode");
            sources.window_width = Source::Env("TZE_HUD_WINDOW_WIDTH");
            sources.window_height = Source::Flag("--height");
        }
        assert_eq!(
            launch(&control)[1].2.as_deref(),
            Some("Set by --window-mode")
        );
        control.window = "Overlay · 1280×720".into();
        control.window_sized = true;
        control.profile = None;
        assert_eq!(
            launch(&control),
            [r(
                "system.window",
                "Overlay · 1280×720",
                "Set by --window-mode, TZE_HUD_WINDOW_WIDTH, --height"
            )],
            "no profile in config: no row rather than a guess"
        );
    }

    #[test]
    fn restart_failure_takes_precedence_over_pending_changes() {
        let error = crate::operator::handoff::HandoffError::ConfigAt(67, 19);
        let last = serde_json::json!({"ok":false, "error":error.to_string()});
        assert_eq!(
            SystemSection::restart_detail(&last, 2),
            "Last restart failed: Fix the configuration at line 67, column 19 and retry"
        );
    }

    /// The header says "restart pending" while a saved port differs from
    /// the running one, also when this copy has no Restart now (the owner
    /// then restarts by hand).
    #[test]
    fn summary_flags_a_pending_restart_without_restart_now() {
        let dir = tempfile::tempdir().unwrap();
        let control = fake(&dir.path().join("tze_hud.toml"), Default::default(), None);
        assert!(control.restart.is_none());
        let section = SystemSection::new(Some(control.clone()));
        assert_eq!(section.summary(), None);
        control.saved.lock().unwrap().grpc = 50061;
        assert_eq!(section.summary().as_deref(), Some("restart pending"));
    }
}
