//! Input: the HUD's global chords and whether Windows registered them (the
//! same facts as `/admin/status`). A chord is typed in place: Windows takes
//! the new one before letting the old one go, so a refused chord leaves the
//! old one working; it is then saved to `[runtime]`.

use tze_hud_compositor::{PanelBadge, PanelTone};
use tze_hud_config::RuntimeUpdate;
use tze_hud_scene::config::{ChordRole, Hotkey, HudChords};

use super::super::chords::ChordControl;
use super::super::row::{BoxFuture, Control, Edit, Row, Section};
use super::super::runtime::ConfigWriter;
use crate::operator::status::{HotkeyStatus, hotkey};

pub(crate) struct InputSection {
    chords: ChordControl,
    /// Pairing is available (the MCP port is on); without it the pairing
    /// chord is not registered and not listed.
    pairing: bool,
    /// Saves a changed chord; `None`: no config file, it lasts the session.
    save: Option<ConfigWriter>,
}

impl InputSection {
    pub(crate) fn new(chords: ChordControl, pairing: bool, save: Option<ConfigWriter>) -> Self {
        Self {
            chords,
            pairing,
            save,
        }
    }

    fn role_of(row: &str) -> Option<ChordRole> {
        Some(match row {
            "input.pause_chord" => ChordRole::Pause,
            "input.panel_chord" => ChordRole::Panel,
            "input.pairing_chord" => ChordRole::Pairing,
            "input.answer_chord" => ChordRole::Answer,
            "input.hide_chord" => ChordRole::Hide,
            _ => return None,
        })
    }
}

fn registration_badge(status: &HotkeyStatus) -> Option<PanelBadge> {
    let (text, tone) = match status {
        HotkeyStatus::NotApplicable | HotkeyStatus::Registered { .. } => return None,
        HotkeyStatus::Pending { .. } => ("Pending", PanelTone::Caution),
        HotkeyStatus::Failed { .. } => ("Not registered", PanelTone::Danger),
    };
    Some(super::badge(text, tone))
}

impl Section for InputSection {
    fn id(&self) -> &'static str {
        "input"
    }

    fn title(&self) -> &'static str {
        "Input"
    }

    fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
        Box::pin(async move {
            ChordRole::ALL
                .into_iter()
                .filter(|role| self.pairing || *role != ChordRole::Pairing)
                .map(|role| {
                    let (id, label, does, keywords): (_, _, _, &'static [&'static str]) = match role
                    {
                        ChordRole::Pause => (
                            "input.pause_chord",
                            "Pause chord",
                            "Pauses agents and opens this panel",
                            &["hotkey", "shortcut", "safe_mode_hotkey", "safe mode"],
                        ),
                        ChordRole::Panel => (
                            "input.panel_chord",
                            "Panel chord",
                            "Opens this panel; agents keep running",
                            &["hotkey", "shortcut", "panel_hotkey", "settings"],
                        ),
                        ChordRole::Pairing => (
                            "input.pairing_chord",
                            "Pairing chord",
                            "Opens Connect an agent with a one-time code",
                            &["hotkey", "shortcut", "pairing_hotkey", "pair", "connect"],
                        ),
                        ChordRole::Answer => (
                            "input.answer_chord",
                            "Answer chord",
                            "Focuses the newest question or waiting portal",
                            &[
                                "hotkey",
                                "shortcut",
                                "answer_hotkey",
                                "question",
                                "notification",
                                "portal",
                                "reply",
                            ],
                        ),
                        ChordRole::Hide => (
                            "input.hide_chord",
                            "Hide chord",
                            "Hides or shows every agent surface from any app",
                            &[
                                "hotkey",
                                "shortcut",
                                "hide_hotkey",
                                "hide all",
                                "presenting",
                                "screen share",
                                "visitor",
                            ],
                        ),
                    };
                    let status = hotkey(role);
                    let chord = self.chords.get().get(role);
                    let changed = chord != HudChords::default().get(role);
                    // Inferred, not read from the file: a changed chord with
                    // a writer was saved (a failed save says so on the row).
                    let source = match (changed, &self.save) {
                        (false, _) => "Default",
                        (true, Some(_)) => "Saved to config",
                        (true, None) => "Lasts until restart",
                    };
                    let detail = match status.failure_detail(role) {
                        Some(reason) => format!("{does} · {source} · {reason}"),
                        None => format!("{does} · {source}"),
                    };
                    // Unbound: an empty field to type one into; the
                    // detail says which chord took its default.
                    let bound = self.chords.get().is_bound(role);
                    let text = if bound {
                        chord.to_string()
                    } else {
                        String::new()
                    };
                    let control = if self.chords.rebind.is_some() {
                        Control::field(text, None)
                    } else {
                        Control::read_only(text, true)
                    };
                    let row = Row::new(id, label, control)
                        .detail(detail)
                        .keywords(keywords)
                        .badge(registration_badge(&status))
                        .resettable(changed && self.chords.rebind.is_some());
                    if !bound {
                        row.placeholder("Unbound")
                    } else {
                        row
                    }
                })
                .collect()
        })
    }

    fn apply<'a>(&'a self, row: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let Some(role) = Self::role_of(row) else {
                return Err(format!("{row} does not support {edit:?}"));
            };
            let new = match &edit {
                Edit::Text(text) => Hotkey::parse(text.trim())
                    .map_err(|e| format!("Type a chord like Ctrl+Shift+F7: {e}"))?,
                Edit::Reset => HudChords::default().get(role),
                // Enter without typing: nothing to change.
                Edit::Activate => return Ok(()),
                _ => return Err(format!("{row} does not support {edit:?}")),
            };
            // A reset clears the config key, so the default follows releases.
            let saved = (edit != Edit::Reset).then(|| new.to_string());
            let chords = self.chords.clone();
            tokio::task::spawn_blocking(move || chords.rebind(role, new))
                .await
                .map_err(|e| e.to_string())??;
            tracing::info!(?role, chord = %new, "control panel: chord changed");
            let Some(save) = &self.save else {
                return Ok(());
            };
            save(&[RuntimeUpdate::Hotkey(role, saved)])
                .map_err(|e| format!("Works until restart; not saved: {e}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Chord rows name their source; a changed chord offers Reset, which
    /// rebinds the default and clears the config key.
    #[tokio::test]
    async fn chord_rows_name_their_source_and_reset_to_the_default() {
        let saved: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&saved);
        let save: ConfigWriter = Arc::new(move |updates: &[RuntimeUpdate]| {
            log.lock().unwrap().push(format!("{updates:?}"));
            Ok(())
        });
        let chords = ChordControl::new(HudChords::default(), Some(Arc::new(|_, _| Ok(()))));
        let section = InputSection::new(chords.clone(), false, Some(save));
        for (role, id) in [
            (ChordRole::Panel, "input.panel_chord"),
            (ChordRole::Answer, "input.answer_chord"),
        ] {
            let row_for = |rows: Vec<Row>| rows.into_iter().find(|r| r.id == id).unwrap();
            let row = row_for(section.rows().await);
            assert!(row.detail.unwrap().ends_with("· Default"));
            assert!(!row.reset);

            section
                .apply(id, Edit::Text("Ctrl+Shift+F7".into()))
                .await
                .unwrap();
            let row = row_for(section.rows().await);
            assert!(row.detail.unwrap().ends_with("· Saved to config"));
            assert!(row.reset);
            section.apply(id, Edit::Reset).await.unwrap();
            assert_eq!(chords.get().get(role), HudChords::default().get(role));
            assert_eq!(
                saved.lock().unwrap().last().unwrap(),
                &format!("{:?}", [RuntimeUpdate::Hotkey(role, None)])
            );
            assert!(!row_for(section.rows().await).reset);

            // Without a config file a change lasts the session.
            let unsaved = InputSection::new(chords.clone(), false, None);
            unsaved
                .apply(id, Edit::Text("Ctrl+Shift+F7".into()))
                .await
                .unwrap();
            let row = row_for(unsaved.rows().await);
            assert!(row.detail.unwrap().ends_with("· Lasts until restart"));
            unsaved.apply(id, Edit::Reset).await.unwrap();
        }
        let rows = section.rows().await;
        assert!(!rows.iter().any(|r| r.id == "input.pairing_chord"));
        let mut unbound = HudChords::default();
        unbound.unbind(ChordRole::Hide);
        let ub = InputSection::new(ChordControl::new(unbound, None), false, None)
            .rows()
            .await;
        let hide = ub.iter().find(|r| r.id == "input.hide_chord").unwrap();
        assert_eq!(hide.placeholder.as_deref(), Some("Unbound"));
        let b = |s| registration_badge(&s).map(|b| b.text);
        let c = || "Ctrl+Shift+F12".to_owned();
        assert_eq!(b(HotkeyStatus::Registered { chord: c() }), None);
        assert_eq!(
            b(HotkeyStatus::Pending { chord: c() }).as_deref(),
            Some("Pending")
        );
        let fail = HotkeyStatus::Failed {
            chord: c(),
            reason: "busy".into(),
        };
        assert_eq!(b(fail).as_deref(), Some("Not registered"));
    }
}
