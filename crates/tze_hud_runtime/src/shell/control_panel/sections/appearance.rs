//! Appearance (theme and fonts) and Advanced tokens (every design token):
//! both restyle the HUD on the next frame and save to `[design_tokens]`
//! (CP-5). The panel's own text stays legible whatever an override does:
//! its renderer clamps sizes and falls back on unreadable colors.

use std::sync::Arc;

use tze_hud_config::themes::{
    DEFAULT_THEME, THEME_KEY, builtin_theme, builtin_theme_names, selected_theme_name,
};
use tze_hud_config::tokens::{
    CANONICAL_TOKENS, DesignTokenMap, OS_MOTION_ZEROED_KEYS, UI_SCALE_KEY, UI_SCALE_RANGE,
    effective_scale, os_reduce_motion, text_scale, ui_scale,
};
use tze_hud_config::{ConfigWriteError, TokenUpdate};

use super::super::row::{BoxFuture, Control, Edit, Row, Section};
use super::super::runtime::TokenWriter;
use crate::appearance::Appearance;

/// Where the HUD's size comes from beyond the owner's Zoom:
/// empty at Windows text size 100%, else the text size and the effective
/// zoom, noting the 300% hold. Ends with a separator when not empty.
fn windows_text_size_detail(resolved: &DesignTokenMap) -> String {
    let text = text_scale(resolved);
    if (text - 1.0).abs() <= f32::EPSILON {
        return String::new();
    }
    let effective = effective_scale(resolved);
    let held = if text * ui_scale(resolved) > UI_SCALE_RANGE.1 + f32::EPSILON {
        format!(" (held at {:.0}%)", UI_SCALE_RANGE.1 * 100.0)
    } else {
        String::new()
    };
    format!(
        "Windows text size {:.0}% · effective {:.0}%{held} · ",
        text * 100.0,
        effective * 100.0
    )
}

/// The token the Subtitle backdrop toggle sets (0 or absent: no backdrop).
const SUBTITLE_BACKDROP_KEY: &str = "opacity.subtitle.backdrop";

/// The font roles the Appearance card offers: (token, label).
const FONTS: [(&str, &str); 3] = [
    ("font.sans", "Sans font"),
    ("font.mono", "Mono font"),
    ("font.serif", "Serif font"),
];

/// Applies a `[design_tokens]` change live, then saves it.
#[derive(Clone)]
struct Tokens {
    appearance: Arc<Appearance>,
    /// `None`: no config file; changes last until restart.
    save: Option<TokenWriter>,
}

impl Tokens {
    fn table(&self) -> DesignTokenMap {
        self.appearance.live.table()
    }

    fn saved_detail(&self) -> &'static str {
        super::saved_note(self.save.is_some())
    }

    /// Apply `updates` to the table in effect now, then save them. A failed
    /// save keeps the change for the session and says why.
    async fn change(&self, updates: &[(&str, TokenUpdate)]) -> Result<(), String> {
        self.change_with(updates, Save::IfChanged).await
    }

    /// Apply `updates` live only (a preview); nothing is saved.
    async fn show(&self, updates: &[(&str, TokenUpdate)]) -> Result<(), String> {
        self.change_with(updates, Save::Never).await
    }

    async fn apply_text(&self, row: &str, key: &str, edit: Edit) -> Result<(), String> {
        let text = match edit {
            Edit::Text(text) => text,
            Edit::Reset => String::new(),
            Edit::Activate => return Ok(()),
            edit => return Err(format!("{row} does not support {edit:?}")),
        };
        let v = text.trim();
        let update = if v.is_empty() {
            TokenUpdate::Remove
        } else {
            TokenUpdate::Set(v.to_owned())
        };
        self.change(&[(key, update)]).await
    }

    async fn change_with(&self, updates: &[(&str, TokenUpdate)], save: Save) -> Result<(), String> {
        let mut table = self.table();
        for (key, update) in updates {
            match update {
                TokenUpdate::Set(value) => {
                    table.insert((*key).to_owned(), value.clone());
                }
                TokenUpdate::Remove => {
                    table.remove(*key);
                }
            }
        }
        // Check each update the way the save will, before anything applies.
        for (key, update) in updates {
            tze_hud_config::check_token_update(key, update).map_err(|e| match e {
                ConfigWriteError::InvalidValue { expected, .. } => {
                    format!("{key} takes {expected}")
                }
                ConfigWriteError::UnknownKey(_) => format!("{key} can only be cleared"),
                e => e.to_string(),
            })?;
        }
        let changed = self.appearance.apply(table).await?;
        let save_it = match save {
            Save::Never => false,
            // Already in effect (e.g. Zoom held at its limit): nothing to save.
            Save::IfChanged => changed,
            Save::Always => true,
        };
        if !save_it {
            return Ok(());
        }
        tracing::info!(?updates, "control panel: design tokens changed");
        let Some(save) = &self.save else {
            return Ok(());
        };
        save(updates).map_err(|e| format!("Applied until restart; not saved: {e}"))?;
        self.appearance.saved(updates);
        Ok(())
    }
}

/// Whether [`Tokens::change_with`] saves what it applied.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Save {
    /// A preview: live only.
    Never,
    /// Only if the table changed (the usual edit).
    IfChanged,
    /// Even when already live: keeping a preview saves the shown value.
    Always,
}

/// Whether the table's override of `key` differs from the value it would
/// have unset (the theme's, else the canonical default): only then does the
/// row differ from its default and offer Reset.
fn overrides_default(table: &DesignTokenMap, key: &str) -> bool {
    let Some(set) = table.get(key) else {
        return false;
    };
    let theme = builtin_theme(selected_theme_name(table)).unwrap_or_default();
    let unset = theme.get(key).map(String::as_str).or_else(|| {
        CANONICAL_TOKENS
            .iter()
            .find(|t| t.key == key)
            .map(|t| t.default_value)
    });
    unset != Some(set.as_str())
}

/// The update that puts `key` back to `value` (`None`: unset).
fn restore(value: Option<String>) -> TokenUpdate {
    value.map_or(TokenUpdate::Remove, TokenUpdate::Set)
}

/// "tonal-glass" → "Tonal Glass".
fn theme_title(name: &str) -> String {
    name.split('-')
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ─── Appearance ──────────────────────────────────────────────────────────────

pub(crate) struct AppearanceSection {
    tokens: Tokens,
    /// While a theme previews: the `theme` value in effect before it
    /// (`Some(None)`: unset), which leaving the row restores.
    before_preview: std::sync::Mutex<Option<Option<String>>>,
}

impl AppearanceSection {
    const THEME: &'static str = "appearance.theme";
    const ZOOM: &'static str = "appearance.zoom";
    /// One Ctrl+− / Ctrl+= step of `ui.scale`.
    const ZOOM_STEP: f32 = 0.1;
    const FONT_PREFIX: &'static str = "appearance.";
    const SUBTITLE_BACKDROP: &'static str = "appearance.subtitle_backdrop";
    /// The fill opacity the Subtitle backdrop toggle sets; fine-tune it under
    /// Advanced tokens.
    const SUBTITLE_BACKDROP_ON: &'static str = "0.9";

    pub(crate) fn new(appearance: Arc<Appearance>, save: Option<TokenWriter>) -> Self {
        Self {
            tokens: Tokens { appearance, save },
            before_preview: std::sync::Mutex::new(None),
        }
    }

    /// End a preview; the theme value it replaced, if one was showing.
    fn end_preview(&self) -> Option<Option<String>> {
        super::lock(&self.before_preview).take()
    }

    async fn apply_theme(&self, edit: Edit) -> Result<(), String> {
        let theme = |i: usize| {
            builtin_theme_names()
                .nth(i)
                .map(|t| TokenUpdate::Set(t.to_owned()))
                .ok_or("No such theme")
        };
        match edit {
            Edit::Preview(step) => {
                // From the theme showing now: steps queue behind a slow
                // restyle and still walk one theme each.
                let names: Vec<&str> = builtin_theme_names().collect();
                let table = self.tokens.table();
                let showing = selected_theme_name(&table);
                let at = names.iter().position(|t| *t == showing).unwrap_or(0) as i64;
                let n = names.len() as i64;
                let update = theme((at + i64::from(step)).rem_euclid(n) as usize)?;
                super::lock(&self.before_preview)
                    .get_or_insert_with(|| self.tokens.table().get(THEME_KEY).cloned());
                self.tokens.show(&[(THEME_KEY, update)]).await
            }
            Edit::Revert => match self.end_preview() {
                Some(before) => self.tokens.show(&[(THEME_KEY, restore(before))]).await,
                None => Ok(()),
            },
            // Enter keeps the theme the preview shows: save it as it is.
            Edit::Keep => {
                if self.end_preview().is_none() {
                    return Ok(());
                }
                let showing = selected_theme_name(&self.tokens.table()).to_owned();
                self.tokens
                    .change_with(&[(THEME_KEY, TokenUpdate::Set(showing))], Save::Always)
                    .await
            }
            // A click picks a theme outright, ending any preview.
            Edit::Choose(i) => {
                let save = match self.end_preview() {
                    Some(_) => Save::Always,
                    None => Save::IfChanged,
                };
                self.tokens
                    .change_with(&[(THEME_KEY, theme(i)?)], save)
                    .await
            }
            Edit::Reset => {
                self.end_preview();
                self.tokens
                    .change_with(&[(THEME_KEY, TokenUpdate::Remove)], Save::Always)
                    .await
            }
            edit => Err(format!("{} does not support {edit:?}", Self::THEME)),
        }
    }
}

impl Section for AppearanceSection {
    fn id(&self) -> &'static str {
        "appearance"
    }

    fn title(&self) -> &'static str {
        "Appearance"
    }

    fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
        Box::pin(async move {
            let table = self.tokens.table();
            let resolved = self.tokens.appearance.live.resolved();
            let themes: Vec<&str> = builtin_theme_names().collect();
            let current = selected_theme_name(&table);
            // A preview shows on the row; Reset follows the kept theme.
            let saved_theme = match &*super::lock(&self.before_preview) {
                Some(before) => before.clone(),
                None => table.get(THEME_KEY).cloned(),
            };
            let mut rows = vec![
                Row::new(
                    Self::THEME,
                    "Theme",
                    Control::choice(
                        themes.iter().map(|t| theme_title(t)).collect(),
                        themes.iter().position(|t| *t == current).unwrap_or(0),
                    ),
                )
                .detail(format!(
                    "←→ previews · Enter keeps · {}",
                    self.tokens.saved_detail()
                ))
                .keywords(&["theme", "color", "colour", "look", "style", "dark"])
                .previews()
                .resettable(saved_theme.is_some_and(|t| t != DEFAULT_THEME)),
                Row::new(
                    Self::ZOOM,
                    "Zoom",
                    Control::Stepper {
                        text: format!("{:.0}%", ui_scale(&table) * 100.0),
                    },
                )
                .detail(format!(
                    "{}Applies now · {}",
                    windows_text_size_detail(&resolved),
                    self.tokens.saved_detail()
                ))
                .keywords(&[
                    "zoom",
                    "scale",
                    "size",
                    "bigger",
                    "smaller",
                    "dpi",
                    "ui.scale",
                    "text",
                    "accessibility",
                ])
                .resettable((ui_scale(&table) - 1.0).abs() > f32::EPSILON),
            ];
            let backdrop_on = resolved
                .get(SUBTITLE_BACKDROP_KEY)
                .and_then(|v| v.parse::<f32>().ok())
                .is_some_and(|o| o > 0.0);
            rows.push(
                Row::new(
                    Self::SUBTITLE_BACKDROP,
                    "Subtitle backdrop",
                    Control::Toggle(backdrop_on),
                )
                .detail(format!(
                    "Solid backdrop behind subtitles · {}",
                    self.tokens.saved_detail()
                ))
                .keywords(&["subtitle", "caption", "backdrop", "background", "stream"])
                .resettable(backdrop_on),
            );
            for (key, label) in FONTS {
                let set = table.get(key);
                let family = set
                    .or_else(|| resolved.get(key))
                    .cloned()
                    .unwrap_or_else(|| "Bundled".to_owned());
                let detail = match set {
                    Some(_) => format!(
                        "Applies now · {} · Reset for the theme's",
                        self.tokens.saved_detail()
                    ),
                    None => {
                        "The theme's · type a font installed on Windows or in fonts/".to_owned()
                    }
                };
                rows.push(
                    Row::new(
                        format!("{}{key}", Self::FONT_PREFIX),
                        label,
                        Control::field(family, None),
                    )
                    .detail(detail)
                    .keywords(&["font", "typeface", "family", "text"])
                    .resettable(overrides_default(&table, key)),
                );
            }
            rows
        })
    }

    fn apply<'a>(&'a self, row: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let described = format!("{edit:?}");
            let unsupported = || format!("{row} does not support {described}");
            if row == Self::ZOOM {
                let update = match edit {
                    Edit::Activate => return Ok(()),
                    Edit::Reset => TokenUpdate::Remove,
                    Edit::Step(n) => {
                        let (lo, hi) = UI_SCALE_RANGE;
                        let next = (ui_scale(&self.tokens.table()) + n as f32 * Self::ZOOM_STEP)
                            .clamp(lo, hi);
                        // Whole percents, so steps never drift (1.1, not 1.1000001).
                        let next = (next * 100.0).round() / 100.0;
                        if (next - 1.0).abs() < f32::EPSILON {
                            TokenUpdate::Remove
                        } else {
                            TokenUpdate::Set(next.to_string())
                        }
                    }
                    _ => return Err(unsupported()),
                };
                return self.tokens.change(&[(UI_SCALE_KEY, update)]).await;
            }
            if row == Self::THEME {
                return self.apply_theme(edit).await;
            }
            if row == Self::SUBTITLE_BACKDROP {
                let update = match edit {
                    Edit::Set(true) => TokenUpdate::Set(Self::SUBTITLE_BACKDROP_ON.to_owned()),
                    Edit::Set(false) | Edit::Reset => TokenUpdate::Remove,
                    _ => return Err(unsupported()),
                };
                return self.tokens.change(&[(SUBTITLE_BACKDROP_KEY, update)]).await;
            }
            let key = row
                .strip_prefix(Self::FONT_PREFIX)
                .filter(|key| FONTS.iter().any(|(k, _)| k == key))
                .ok_or_else(unsupported)?;
            self.tokens.apply_text(row, key, edit).await
        })
    }
}

// ─── Advanced tokens ─────────────────────────────────────────────────────────

fn is_canonical(key: &str) -> bool {
    CANONICAL_TOKENS.iter().any(|t| t.key == key)
}

pub(crate) struct TokensSection {
    tokens: Tokens,
    /// The "Other tokens" disclosure is open (closed by default).
    all_open: std::sync::Mutex<bool>,
}

impl TokensSection {
    const PREFIX: &'static str = "tokens.";
    const RESET_ALL: &'static str = "tokens.reset_all";
    /// Disclosure over every canonical token that is not overridden.
    const ALL: &'static str = "tokens.all";

    pub(crate) fn new(appearance: Arc<Appearance>, save: Option<TokenWriter>) -> Self {
        Self {
            tokens: Tokens { appearance, save },
            all_open: std::sync::Mutex::new(false),
        }
    }

    fn all_open(&self) -> std::sync::MutexGuard<'_, bool> {
        super::lock(&self.all_open)
    }

    /// The table's overrides: every key but the theme selector.
    fn overrides(table: &DesignTokenMap) -> Vec<String> {
        let mut keys: Vec<String> = table.keys().filter(|k| *k != THEME_KEY).cloned().collect();
        keys.sort();
        keys
    }
}

impl Section for TokensSection {
    fn id(&self) -> &'static str {
        "tokens"
    }

    fn title(&self) -> &'static str {
        "Advanced tokens"
    }

    fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
        Box::pin(async move {
            let table = self.tokens.table();
            let resolved = self.tokens.appearance.live.resolved();
            let theme_name = selected_theme_name(&table);
            let theme = builtin_theme(theme_name).unwrap_or_default();
            let overrides = Self::overrides(&table);
            let os_reduces_motion = os_reduce_motion(&resolved);
            let (reset_control, reset_detail) = match overrides.len() {
                0 => (
                    Control::read_only("None", false),
                    format!("The {} theme as shipped", theme_title(theme_name)),
                ),
                n => {
                    let w = if n == 1 { "override" } else { "overrides" };
                    (
                        Control::action(Some(format!(
                            "Reset {n} {w}? Every override returns to the theme's values."
                        ))),
                        format!("{n} {w} · back to the theme's values"),
                    )
                }
            };
            // Always drawn, so a broken override can always be undone.
            let mut rows = vec![
                Row::new(Self::RESET_ALL, "Reset all overrides", reset_control)
                    .detail(reset_detail)
                    .keywords(&["reset", "tokens", "overrides", "defaults", "undo"]),
            ];
            // Overrides first, then every other canonical token behind one
            // closed disclosure that search still reaches.
            let canonical_row = |token: &tze_hud_config::tokens::CanonicalToken| {
                let key = token.key;
                let source = if table.contains_key(key) {
                    format!("Override · {}", self.tokens.saved_detail())
                } else if os_reduces_motion && OS_MOTION_ZEROED_KEYS.contains(&key) {
                    "Windows animations off".to_owned()
                } else if theme.contains_key(key) {
                    format!("From {}", theme_title(theme_name))
                } else {
                    "Default".to_owned()
                };
                let val = resolved.get(key).cloned().unwrap_or_default();
                Row::new(
                    format!("{}{key}", Self::PREFIX),
                    key,
                    Control::field(val, None),
                )
                .detail(format!("{source} · {}", token.description))
                .keywords(&["token", "design token", "advanced"])
                .resettable(overrides_default(&table, key))
            };
            let (overridden, rest): (Vec<_>, Vec<_>) = CANONICAL_TOKENS
                .iter()
                .partition(|t| table.contains_key(t.key));
            rows.extend(overridden.into_iter().map(canonical_row));
            // Hand-written overrides of keys the panel does not set (e.g. `portal.*` colors).
            for key in overrides.iter().filter(|k| !is_canonical(k)) {
                let val = table.get(key).cloned().unwrap_or_default();
                rows.push(
                    Row::new(
                        format!("{}{key}", Self::PREFIX),
                        key.clone(),
                        Control::field(val, None),
                    )
                    .detail("Override from the config file · Reset removes it")
                    .keywords(&["token", "design token", "advanced"])
                    .resettable(true),
                );
            }
            let open = *self.all_open();
            let n = rest.len();
            rows.push(
                Row::new(
                    Self::ALL,
                    format!("Other tokens ({n})"),
                    Control::Disclosure {
                        open,
                        text: if open { "Hide" } else { "Show" }.into(),
                    },
                )
                .detail("Every design token the theme or defaults set · search finds them too")
                .keywords(&["token", "design token", "advanced", "all"]),
            );
            rows.extend(
                rest.into_iter()
                    .map(|t| canonical_row(t).indented().collapsed(!open)),
            );
            rows
        })
    }

    fn apply<'a>(&'a self, row: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let described = format!("{edit:?}");
            let unsupported = || format!("{row} does not support {described}");
            if row == Self::RESET_ALL {
                let Edit::Activate = edit else {
                    return Err(unsupported());
                };
                let table = self.tokens.table();
                let keys = Self::overrides(&table);
                let updates: Vec<(&str, TokenUpdate)> = keys
                    .iter()
                    .map(|k| (k.as_str(), TokenUpdate::Remove))
                    .collect();
                if updates.is_empty() {
                    return Ok(());
                }
                return self.tokens.change(&updates).await;
            }
            if row == Self::ALL {
                let Edit::Set(open) = edit else {
                    return Err(unsupported());
                };
                *self.all_open() = open;
                return Ok(());
            }
            let key = row
                .strip_prefix(Self::PREFIX)
                .filter(|key| is_canonical(key) || self.tokens.table().contains_key(*key))
                .ok_or_else(unsupported)?;
            self.tokens.apply_text(row, key, edit).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::LiveTokens;
    use std::sync::Mutex;
    use tze_hud_config::themes::resolve_config_tokens;
    use tze_hud_config::tokens::OsPreferences;
    use tze_hud_scene::graph::SceneGraph;
    use tze_hud_scene::render_wake::RenderWakeNotifier;

    type Saved = Arc<Mutex<Vec<String>>>;

    fn sections(saves: Option<Result<(), String>>) -> (AppearanceSection, TokensSection, Saved) {
        sections_with(saves, OsPreferences::default)
    }

    fn sections_with(
        saves: Option<Result<(), String>>,
        read_os: fn() -> OsPreferences,
    ) -> (AppearanceSection, TokensSection, Saved) {
        let table = DesignTokenMap::new();
        let appearance = Arc::new(Appearance::new(
            Arc::new(LiveTokens::new(
                table.clone(),
                resolve_config_tokens(&table),
                RenderWakeNotifier::default(),
                RenderWakeNotifier::default(),
            )),
            Arc::new(tokio::sync::Mutex::new(SceneGraph::new(800.0, 600.0))),
            None,
            Vec::new(),
            read_os,
        ));
        let saved: Saved = Arc::default();
        let save = saves.map(|outcome| {
            let saved = Arc::clone(&saved);
            Arc::new(move |updates: &[(&str, TokenUpdate)]| {
                saved.lock().unwrap().push(format!("{updates:?}"));
                outcome.clone()
            }) as TokenWriter
        });
        (
            AppearanceSection::new(Arc::clone(&appearance), save.clone()),
            TokensSection::new(appearance, save),
            saved,
        )
    }

    fn row<'a>(rows: &'a [Row], id: &str) -> &'a Row {
        rows.iter().find(|r| r.id == id).unwrap()
    }

    async fn ok(s: &impl Section, id: &str, edit: Edit) {
        s.apply(id, edit).await.unwrap();
    }

    /// hud-nyotu.15: Advanced tokens lists overrides first, then one closed
    /// "Other tokens (N)" disclosure over every other canonical token; the
    /// collapsed rows still come back for search, and Set opens/closes it.
    #[tokio::test]
    async fn advanced_tokens_collapse_behind_a_disclosure_overrides_first() {
        let (_, tokens, _) = sections(Some(Ok(())));
        let ids = |rows: &[Row]| rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
        let rows = tokens.rows().await;
        let n = CANONICAL_TOKENS.len();
        assert_eq!(rows.len(), n + 2, "every canonical token is still a row");
        assert_eq!(ids(&rows[..2]), ["tokens.reset_all", "tokens.all"]);
        assert_eq!(
            rows[1].control,
            Control::Disclosure {
                open: false,
                text: "Show".into()
            }
        );
        assert_eq!(rows[1].label, format!("Other tokens ({n})"));
        assert!(rows[2..].iter().all(|r| r.collapsed && r.indent));

        let edited: DesignTokenMap = [("theme", "classic"), ("shape.s", "4")]
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        assert_eq!(tokens.tokens.appearance.apply(edited).await, Ok(true));
        let rows = tokens.rows().await;
        assert_eq!(rows.len(), n + 2, "an override is not listed twice");
        assert_eq!(
            ids(&rows[..3]),
            ["tokens.reset_all", "tokens.shape.s", "tokens.all"]
        );
        assert!(!rows[1].collapsed && !rows[1].indent);
        assert_eq!(rows[2].label, format!("Other tokens ({})", n - 1));

        ok(&tokens, "tokens.all", Edit::Set(true)).await;
        let rows = tokens.rows().await;
        assert!(matches!(
            rows[2].control,
            Control::Disclosure { open: true, .. }
        ));
        assert!(rows[3..].iter().all(|r| !r.collapsed && r.indent));
        ok(&tokens, "tokens.all", Edit::Set(false)).await;
        assert!(tokens.rows().await[3..].iter().all(|r| r.collapsed));
        assert!(tokens.apply("tokens.all", Edit::Activate).await.is_err());
    }

    /// hud-ljhku.13 (review N2): with Windows animations off, the zeroed
    /// motion rows name that as their source, not the theme or default; an
    /// explicit override still reads as an override.
    #[tokio::test]
    async fn motion_rows_name_windows_animations_off_as_their_source() {
        let (_, tokens, _) = sections_with(Some(Ok(())), || OsPreferences {
            animations_enabled: false,
            ..OsPreferences::default()
        });
        let edited: DesignTokenMap = [("theme", "classic"), ("motion.exit.ms", "90")]
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        assert_eq!(tokens.tokens.appearance.apply(edited).await, Ok(true));
        let rows = tokens.rows().await;
        let enter = row(&rows, "tokens.motion.enter.ms");
        assert!(
            enter
                .detail
                .as_deref()
                .is_some_and(|d| d.starts_with("Windows animations off · "))
        );
        assert_eq!(enter.control, Control::field("0", None));
        assert!(
            row(&rows, "tokens.motion.exit.ms")
                .detail
                .as_deref()
                .is_some_and(|d| d.starts_with("Override"))
        );

        let (_, tokens, _) = sections(Some(Ok(())));
        let rows = tokens.rows().await;
        assert!(
            !row(&rows, "tokens.motion.enter.ms")
                .detail
                .as_deref()
                .unwrap_or_default()
                .starts_with("Windows animations off")
        );
    }

    #[test]
    fn theme_names_read_as_titles() {
        assert_eq!(theme_title("tonal-glass"), "Tonal Glass");
        assert_eq!(theme_title("classic"), "Classic");
    }

    /// The Subtitle backdrop toggle sets the backdrop opacity token live and
    /// saves it; off removes the override.
    #[tokio::test]
    async fn subtitle_backdrop_toggle_sets_its_token_and_saves() {
        let (appearance, _, saved) = sections(Some(Ok(())));
        let toggle = |rows: &[Row]| row(rows, "appearance.subtitle_backdrop").control.clone();
        let rows = appearance.rows().await;
        assert!(
            toggle(&rows) == Control::Toggle(false)
                && !row(&rows, "appearance.subtitle_backdrop").reset
        );
        ok(&appearance, "appearance.subtitle_backdrop", Edit::Set(true)).await;
        let rows = appearance.rows().await;
        assert!(
            toggle(&rows) == Control::Toggle(true)
                && row(&rows, "appearance.subtitle_backdrop").reset
        );
        assert_eq!(
            appearance
                .tokens
                .table()
                .get(SUBTITLE_BACKDROP_KEY)
                .map(String::as_str),
            Some("0.9")
        );
        ok(
            &appearance,
            "appearance.subtitle_backdrop",
            Edit::Set(false),
        )
        .await;
        assert_eq!(toggle(&appearance.rows().await), Control::Toggle(false));
        assert!(
            !appearance
                .tokens
                .table()
                .contains_key(SUBTITLE_BACKDROP_KEY)
        );
        assert_eq!(saved.lock().unwrap().len(), 2, "each change is saved");
    }

    /// Zoom steps `ui.scale` by 10% within its range, restyles at once,
    /// saves, and Reset returns to 100%.
    #[tokio::test]
    async fn zoom_steps_ui_scale_live_and_saves() {
        let (appearance, _, saved) = sections(Some(Ok(())));
        let zoom = |rows: &[Row]| row(rows, "appearance.zoom").control.clone();
        assert_eq!(
            zoom(&appearance.rows().await),
            Control::Stepper {
                text: "100%".into()
            }
        );
        for _ in 0..2 {
            ok(&appearance, "appearance.zoom", Edit::Step(1)).await;
        }
        assert_eq!(
            zoom(&appearance.rows().await),
            Control::Stepper {
                text: "120%".into()
            }
        );
        let px = tze_hud_config::tokens::px_scale(&appearance.tokens.appearance.live.resolved());
        assert!((px - 1.2).abs() < 1e-6, "every size follows: {px}");
        for _ in 0..40 {
            ok(&appearance, "appearance.zoom", Edit::Step(1)).await;
        }
        let rows = appearance.rows().await;
        assert!(
            zoom(&rows)
                == Control::Stepper {
                    text: "300%".into()
                }
                && row(&rows, "appearance.zoom").reset
        );
        ok(&appearance, "appearance.zoom", Edit::Activate).await;
        assert!(
            appearance.tokens.table().contains_key("ui.scale"),
            "Enter changes nothing"
        );
        ok(&appearance, "appearance.zoom", Edit::Reset).await;
        assert!(
            !appearance.tokens.table().contains_key("ui.scale")
                && !row(&appearance.rows().await, "appearance.zoom").reset
        );
        let saved = saved.lock().unwrap();
        assert_eq!(saved[0], r#"[("ui.scale", Set("1.1"))]"#);
        assert_eq!(saved[1], r#"[("ui.scale", Set("1.2"))]"#);
        assert_eq!(saved.last().unwrap(), r#"[("ui.scale", Remove)]"#);
        assert_eq!(saved.len(), 21, "{saved:?}");
    }

    /// The Zoom row's value is the owner's Zoom; the detail names Windows text size and effective zoom.
    #[tokio::test]
    async fn zoom_row_names_windows_text_size_and_the_effective_zoom() {
        let detail = |rows: &[Row]| row(rows, "appearance.zoom").detail.clone().unwrap();
        let (defaults, _, _) = sections(Some(Ok(())));
        let rows = defaults.rows().await;
        assert!(
            detail(&rows).starts_with("Applies now")
                && !detail(&rows).contains("Windows text size")
        );

        let (appearance, _, saved) = sections_with(Some(Ok(())), || OsPreferences {
            text_scale: 1.25,
            ..OsPreferences::default()
        });
        for _ in 0..2 {
            ok(&appearance, "appearance.zoom", Edit::Step(-1)).await;
        }
        let rows = appearance.rows().await;
        assert_eq!(
            row(&rows, "appearance.zoom").control,
            Control::Stepper { text: "80%".into() }
        );
        assert!(detail(&rows).starts_with("Windows text size 125% · effective 100% · Applies now"));
        assert_eq!(
            tze_hud_config::tokens::px_scale(&appearance.tokens.appearance.live.resolved()),
            1.0
        );
        assert!(
            crate::shell::control_panel::search::score(
                "text size",
                &crate::shell::control_panel::search::Haystack::of(
                    row(&rows, "appearance.zoom"),
                    "Appearance"
                ),
            )
            .is_some()
        );
        assert_eq!(
            saved.lock().unwrap().last().unwrap(),
            r#"[("ui.scale", Set("0.8"))]"#
        );

        let (held, _, _) = sections_with(Some(Ok(())), || OsPreferences {
            text_scale: 2.25,
            ..OsPreferences::default()
        });
        for _ in 0..10 {
            ok(&held, "appearance.zoom", Edit::Step(1)).await;
        }
        let rows = held.rows().await;
        assert_eq!(
            row(&rows, "appearance.zoom").control,
            Control::Stepper {
                text: "200%".into()
            }
        );
        assert!(
            detail(&rows).starts_with("Windows text size 225% · effective 300% (held at 300%) · ")
        );
        ok(&held, "appearance.zoom", Edit::Reset).await;
        assert!(!held.tokens.table().contains_key("ui.scale"));
        assert_eq!(
            tze_hud_config::tokens::effective_scale(&held.tokens.appearance.live.resolved()),
            2.25
        );
    }

    /// A previewed theme restyles live without saving; leaving restores the saved one.
    #[tokio::test]
    async fn a_theme_preview_restyles_without_saving_until_kept() {
        let (appearance, _, saved) = sections(Some(Ok(())));
        let themes: Vec<&str> = builtin_theme_names().collect();
        let d = themes.iter().position(|t| *t == DEFAULT_THEME).unwrap();
        let next = |k: usize| themes[(d + k) % themes.len()];
        assert!(themes.len() >= 3, "two steps land on a third theme");
        let live = |a: &AppearanceSection| a.tokens.table().get(THEME_KEY).cloned();

        ok(&appearance, "appearance.theme", Edit::Preview(1)).await;
        assert_eq!(live(&appearance).as_deref(), Some(next(1)));
        let rows = appearance.rows().await;
        let r = row(&rows, "appearance.theme");
        assert!(r.previews && !r.reset && saved.lock().unwrap().is_empty());

        ok(&appearance, "appearance.theme", Edit::Revert).await;
        assert_eq!(live(&appearance), None, "back to the unset theme");

        for _ in 0..2 {
            ok(&appearance, "appearance.theme", Edit::Preview(1)).await;
        }
        assert_eq!(live(&appearance).as_deref(), Some(next(2)));
        ok(&appearance, "appearance.theme", Edit::Keep).await;
        assert_eq!(
            saved.lock().unwrap().as_slice(),
            [format!(r#"[("theme", Set("{}"))]"#, next(2))]
        );
        assert!(row(&appearance.rows().await, "appearance.theme").reset);
        ok(&appearance, "appearance.theme", Edit::Revert).await;
        assert_eq!(live(&appearance).as_deref(), Some(next(2)));
        ok(&appearance, "appearance.theme", Edit::Keep).await;
        assert_eq!(saved.lock().unwrap().len(), 1);

        ok(&appearance, "appearance.theme", Edit::Reset).await;
        assert_eq!(live(&appearance), None);
        assert_eq!(
            saved.lock().unwrap().last().unwrap(),
            r#"[("theme", Remove)]"#
        );
        assert!(!row(&appearance.rows().await, "appearance.theme").reset);
    }

    /// The theme and a font apply live and save; clearing a font gives the theme's back.
    #[tokio::test]
    async fn theme_and_font_apply_live_and_save() {
        let (appearance, _, saved) = sections(Some(Ok(())));
        let themes: Vec<&str> = builtin_theme_names().collect();
        let blueprint = themes.iter().position(|t| *t == "blueprint").unwrap();
        ok(&appearance, "appearance.theme", Edit::Choose(blueprint)).await;
        let rows = appearance.rows().await;
        assert_eq!(
            row(&rows, "appearance.theme").control,
            Control::choice(themes.iter().map(|t| theme_title(t)).collect(), blueprint)
        );
        ok(
            &appearance,
            "appearance.font.mono",
            Edit::Text(" Consolas ".into()),
        )
        .await;
        assert_eq!(
            appearance
                .tokens
                .appearance
                .live
                .resolved()
                .get("font.mono")
                .map(String::as_str),
            Some("Consolas")
        );
        ok(
            &appearance,
            "appearance.font.mono",
            Edit::Text(String::new()),
        )
        .await;
        assert!(!appearance.tokens.table().contains_key("font.mono"));
        assert_eq!(
            *saved.lock().unwrap(),
            [
                r#"[("theme", Set("blueprint"))]"#,
                r#"[("font.mono", Set("Consolas"))]"#,
                r#"[("font.mono", Remove)]"#,
            ]
        );

        let (appearance, _, _) = sections(Some(Err("config file C:\\x.toml is read-only".into())));
        let err = appearance
            .apply("appearance.font.sans", Edit::Text("Segoe UI".into()))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            "Applied until restart; not saved: config file C:\\x.toml is read-only"
        );
        assert_eq!(
            appearance
                .tokens
                .table()
                .get("font.sans")
                .map(String::as_str),
            Some("Segoe UI")
        );
    }

    /// A token takes a value of its kind; an override shows as one and Reset all removes every override but the theme.
    #[tokio::test]
    async fn tokens_override_reset_and_refuse_wrong_kinds() {
        let (appearance, tokens, saved) = sections(Some(Ok(())));
        ok(&appearance, "appearance.theme", Edit::Choose(1)).await;
        let err = tokens
            .apply("tokens.color.on_surface", Edit::Text("blue".into()))
            .await
            .unwrap_err();
        assert!(err.contains("color"), "{err}");
        assert_eq!(
            row(&tokens.rows().await, "tokens.reset_all").control,
            Control::read_only("None", false)
        );
        ok(
            &tokens,
            "tokens.color.on_surface",
            Edit::Text("#ff0000".into()),
        )
        .await;
        let rows = tokens.rows().await;
        let primary = row(&rows, "tokens.color.on_surface");
        assert!(primary.control == Control::field("#ff0000", None) && primary.reset);
        assert!(primary.detail.as_deref().unwrap().starts_with("Override"));
        assert!(!row(&rows, "tokens.color.on_surface.variant").reset);
        let reset_all = row(&rows, "tokens.reset_all");
        assert!(
            reset_all
                .detail
                .as_deref()
                .unwrap()
                .starts_with("1 override")
        );
        assert!(
            matches!(&reset_all.control, Control::Action { confirm: Some(q) } if q.contains("1 override"))
        );

        ok(&tokens, "tokens.color.on_surface", Edit::Reset).await;
        assert!(!tokens.tokens.table().contains_key("color.on_surface"));
        ok(
            &tokens,
            "tokens.color.on_surface",
            Edit::Text("#ff0000".into()),
        )
        .await;
        ok(&tokens, "tokens.reset_all", Edit::Activate).await;
        let table = tokens.tokens.table();
        assert!(!table.contains_key("color.on_surface") && table.contains_key(THEME_KEY));
        assert_eq!(
            saved.lock().unwrap().last().unwrap(),
            r#"[("color.on_surface", Remove)]"#
        );
        assert!(
            tokens
                .apply("tokens.nope", Edit::Text("1".into()))
                .await
                .is_err()
        );
    }

    /// An override equal to the value it would have unset is not a change:
    /// no Reset. A different one is.
    #[test]
    fn only_an_override_off_its_default_offers_reset() {
        let key = "color.on_surface";
        let mut table = DesignTokenMap::new();
        assert!(!overrides_default(&table, key));
        let theme = builtin_theme(selected_theme_name(&table)).unwrap_or_default();
        let unset = theme.get(key).cloned().unwrap_or_else(|| {
            CANONICAL_TOKENS
                .iter()
                .find(|t| t.key == key)
                .unwrap()
                .default_value
                .to_owned()
        });
        table.insert(key.to_owned(), unset);
        assert!(!overrides_default(&table, key));
        table.insert(key.to_owned(), "#123456".to_owned());
        assert!(overrides_default(&table, key));
    }
}
