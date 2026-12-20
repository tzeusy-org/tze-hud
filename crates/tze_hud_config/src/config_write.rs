//! Persist control panel choices to `tze_hud.toml`: `[design_tokens]`
//! (theme, fonts), `[runtime]` (ports, fps, log level, zone outlines,
//! chords) and `[[tabs.widgets]]` (layout, auto-clear).
//!
//! The only writer of `tze_hud.toml`. It edits just the named keys with
//! `toml_edit`, so the owner's comments, key order, quoting and every other
//! section survive byte-for-byte, and replaces the file atomically. Everything
//! is validated before anything is written.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use toml_edit::{DocumentMut, Item, Table, Value};

use tze_hud_scene::config::ChordRole;

use crate::raw::{RawConfig, RawDesignTokens};
use crate::themes::{THEME_KEY, validate_theme};

/// Whether the control panel may write `[design_tokens] key`: the theme,
/// the font roles (`font.serif` is a role without a canonical default) and
/// every canonical token.
fn is_writable_token(key: &str) -> bool {
    key == THEME_KEY || key == FONT_SERIF || crate::tokens::canonical_token(key).is_some()
}

const FONT_SERIF: &str = "font.serif";

/// What to do with one `[design_tokens]` key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenUpdate {
    /// Set the key to this string.
    Set(String),
    /// Delete the key (e.g. the "Default" font row removes `font.sans`).
    Remove,
}

#[derive(Debug)]
pub enum ConfigWriteError {
    /// The key is not one the settings card writes.
    UnknownKey(String),
    /// Unknown theme or invalid font value; nothing was written.
    InvalidValue {
        key: String,
        expected: String,
        got: String,
    },
    /// The config file does not exist (it is never created here).
    NotFound(PathBuf),
    /// The existing file is not valid TOML.
    Parse(String),
    /// The file is read-only or locked by another process.
    ReadOnlyOrLocked(PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for ConfigWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKey(k) => write!(f, "{k:?} is not a settable design token"),
            Self::InvalidValue { key, expected, got } => {
                write!(f, "invalid {key}: expected {expected}, got {got}")
            }
            Self::NotFound(p) => write!(f, "config file {} does not exist", p.display()),
            Self::Parse(e) => write!(f, "config file is not valid TOML: {e}"),
            Self::ReadOnlyOrLocked(p) => {
                write!(f, "config file {} is read-only or locked", p.display())
            }
            Self::Io(e) => write!(f, "config write failed: {e}"),
        }
    }
}

impl std::error::Error for ConfigWriteError {}

impl From<std::io::Error> for ConfigWriteError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            // The path is filled in by the caller that knows it.
            Self::ReadOnlyOrLocked(PathBuf::new())
        } else {
            Self::Io(e)
        }
    }
}

/// Check every update; no I/O.
fn validate(updates: &[(&str, TokenUpdate)]) -> Result<(), ConfigWriteError> {
    updates
        .iter()
        .try_for_each(|(key, update)| check_token_update(key, update))
}

/// Check one update without touching the file. Any key may be removed (so
/// "Reset all" also clears hand-written overrides such as `portal.*`
/// colors); only writable keys may be set, and only to a value
/// of their kind.
pub fn check_token_update(key: &str, update: &TokenUpdate) -> Result<(), ConfigWriteError> {
    let TokenUpdate::Set(value) = update else {
        return Ok(());
    };
    if !is_writable_token(key) {
        return Err(ConfigWriteError::UnknownKey(key.to_owned()));
    }
    if key == THEME_KEY {
        let raw = RawConfig {
            design_tokens: Some(RawDesignTokens(
                [(THEME_KEY.to_owned(), value.clone())].into(),
            )),
            ..RawConfig::default()
        };
        let mut errors = Vec::new();
        validate_theme(&raw, &mut errors);
        if let Some(e) = errors.into_iter().next() {
            return Err(ConfigWriteError::InvalidValue {
                key: key.to_owned(),
                expected: e.expected,
                got: e.got,
            });
        }
    } else if value.chars().any(char::is_control) {
        return Err(ConfigWriteError::InvalidValue {
            key: key.to_owned(),
            expected: "text without control characters".to_owned(),
            got: format!("{value:?}"),
        });
    } else if key == FONT_SERIF {
        if value.trim().is_empty() {
            return Err(ConfigWriteError::InvalidValue {
                key: key.to_owned(),
                expected: "a non-empty font family name".to_owned(),
                got: format!("{value:?}"),
            });
        }
    } else if let Err(expected) = crate::tokens::validate_canonical_value(key, value) {
        return Err(ConfigWriteError::InvalidValue {
            key: key.to_owned(),
            expected,
            got: format!("{value:?}"),
        });
    }
    Ok(())
}

/// Apply `updates` to `[design_tokens]` of the TOML text `src`.
fn apply(src: &str, updates: &[(&str, TokenUpdate)]) -> Result<String, ConfigWriteError> {
    let edits: Vec<(&str, Option<Value>)> = updates
        .iter()
        .map(|(key, update)| match update {
            TokenUpdate::Set(value) => (*key, Some(Value::from(value.as_str()))),
            TokenUpdate::Remove => (*key, None),
        })
        .collect();
    apply_table(src, "design_tokens", &edits)
}

/// Set (`Some`) or remove (`None`) keys of `[table]` in the TOML text `src`,
/// keeping everything else byte-for-byte.
fn apply_table(
    src: &str,
    table_name: &str,
    edits: &[(&str, Option<Value>)],
) -> Result<String, ConfigWriteError> {
    let mut doc = parse_document(src)?;
    if edits.iter().any(|(_, v)| v.is_some()) || doc.contains_key(table_name) {
        let item = doc
            .entry(table_name)
            .or_insert_with(|| Item::Table(Table::new()));
        let table = item
            .as_table_like_mut()
            .ok_or_else(|| ConfigWriteError::Parse(format!("[{table_name}] is not a table")))?;
        set_keys(table, edits);
    }
    Ok(keep_line_endings(src, doc.to_string()))
}

fn parse_document(src: &str) -> Result<DocumentMut, ConfigWriteError> {
    src.parse()
        .map_err(|e: toml_edit::TomlError| ConfigWriteError::Parse(e.to_string()))
}

/// Set (`Some`) or remove (`None`) keys of `table`, keeping the spacing and
/// trailing comment of a value that is replaced.
fn set_keys(table: &mut dyn toml_edit::TableLike, edits: &[(&str, Option<Value>)]) {
    for (key, value) in edits {
        match value {
            None => {
                table.remove(key);
            }
            Some(value) => match table.get_mut(key).and_then(Item::as_value_mut) {
                Some(existing) => {
                    let decor = existing.decor().clone();
                    *existing = value.clone();
                    *existing.decor_mut() = decor;
                }
                None => {
                    table.insert(key, Item::Value(value.clone()));
                }
            },
        }
    }
}

/// A change to one `[[tabs.widgets]]` entry.
#[derive(Clone, Debug, PartialEq)]
pub enum WidgetUpdate {
    /// Position and size as fractions of the display (0-1), written as
    /// `geometry.x_pct` etc.; any pixel form there is removed.
    Geometry {
        x_pct: f32,
        y_pct: f32,
        width_pct: f32,
        height_pct: f32,
    },
    /// `auto_clear_ms`; `None` removes it (no limit).
    AutoClearMs(Option<u64>),
}

impl WidgetUpdate {
    /// A geometry must be a box inside the display with a size above 0.
    pub fn validate(&self) -> Result<(), ConfigWriteError> {
        let Self::Geometry {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        } = *self
        else {
            return Ok(());
        };
        let in_unit = |v: f32| (0.0..=1.0).contains(&v);
        let fits = |start: f32, len: f32| len > 0.0 && start + len <= 1.0 + 1e-4;
        if [x_pct, y_pct, width_pct, height_pct]
            .into_iter()
            .all(in_unit)
            && fits(x_pct, width_pct)
            && fits(y_pct, height_pct)
        {
            Ok(())
        } else {
            Err(ConfigWriteError::InvalidValue {
                key: "tabs.widgets.geometry".into(),
                expected: "a box inside the display (fractions 0-1, size above 0)".into(),
                got: format!("{x_pct}, {y_pct}, {width_pct}x{height_pct}"),
            })
        }
    }
}

/// A fraction rounded for the file (0.0125, not 0.012500000186).
fn fraction(v: f32) -> Value {
    Value::from((f64::from(v) * 1e6).round() / 1e6)
}

/// Apply `update` to the `[[tabs.widgets]]` entry named `instance` (its
/// `instance_id`, or `widget_type` without one) on the `[[tabs]]` named
/// `tab`.
fn apply_widget(
    src: &str,
    tab: &str,
    instance: &str,
    update: &WidgetUpdate,
) -> Result<String, ConfigWriteError> {
    let mut doc = parse_document(src)?;
    let missing = || ConfigWriteError::InvalidValue {
        key: "tabs.widgets".into(),
        expected: format!("a widget {instance:?} on tab {tab:?}"),
        got: "none in the config file".into(),
    };
    let named = |t: &Table, key: &str| t.get(key).and_then(Item::as_str).map(str::to_owned);
    let entry = doc
        .get_mut("tabs")
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|tabs| {
            tabs.iter_mut()
                .find(|t| named(t, "name").as_deref() == Some(tab))
        })
        .and_then(|t| t.get_mut("widgets"))
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|widgets| {
            widgets.iter_mut().find(|w| {
                let id = named(w, "instance_id").filter(|id| !id.is_empty());
                id.or_else(|| named(w, "widget_type")).as_deref() == Some(instance)
            })
        })
        .ok_or_else(missing)?;
    match *update {
        WidgetUpdate::Geometry {
            x_pct,
            y_pct,
            width_pct,
            height_pct,
        } => {
            let geometry = entry
                .entry("geometry")
                .or_insert_with(|| Item::Value(Value::InlineTable(toml_edit::InlineTable::new())));
            let table = geometry.as_table_like_mut().ok_or_else(|| {
                ConfigWriteError::Parse("tabs.widgets.geometry is not a table".into())
            })?;
            set_keys(
                table,
                &[
                    ("x", None),
                    ("y", None),
                    ("width", None),
                    ("height", None),
                    ("x_pct", Some(fraction(x_pct))),
                    ("y_pct", Some(fraction(y_pct))),
                    ("width_pct", Some(fraction(width_pct))),
                    ("height_pct", Some(fraction(height_pct))),
                ],
            );
        }
        WidgetUpdate::AutoClearMs(ms) => {
            let value = ms
                .map(|ms| i64::try_from(ms).map(Value::from))
                .transpose()
                .map_err(|_| ConfigWriteError::InvalidValue {
                    key: "tabs.widgets.auto_clear_ms".into(),
                    expected: "a duration in ms".into(),
                    got: format!("{ms:?}"),
                })?;
            set_keys(entry, &[("auto_clear_ms", value)]);
        }
    }
    let out = doc.to_string();
    // Defensive: the edited file must still deserialize.
    toml::from_str::<RawConfig>(&out).map_err(|e| ConfigWriteError::Parse(e.to_string()))?;
    Ok(keep_line_endings(src, out))
}

/// One `[runtime]` key the control panel writes; `None` removes the key, so
/// the default applies again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeUpdate {
    McpPort(Option<u16>),
    GrpcPort(Option<u16>),
    Fps(Option<u32>),
    AnswerWindowMs(Option<u32>),
    LogLevel(Option<String>),
    QuestionPlacement(Option<String>),
    DebugZones(Option<bool>),
    ExcludeFromCapture(Option<bool>),
    RemoteAgents(Option<bool>),
    Hotkey(ChordRole, Option<String>),
}

impl RuntimeUpdate {
    /// The `[runtime]` key this writes.
    fn key(&self) -> &'static str {
        match self {
            Self::McpPort(_) => "mcp_port",
            Self::GrpcPort(_) => "grpc_port",
            Self::Fps(_) => "fps",
            Self::AnswerWindowMs(_) => "answer_window_ms",
            Self::LogLevel(_) => "log_level",
            Self::QuestionPlacement(_) => "question_placement",
            Self::DebugZones(_) => "debug_zones",
            Self::ExcludeFromCapture(_) => "exclude_from_capture",
            Self::RemoteAgents(_) => "remote_agents",
            Self::Hotkey(role, _) => role.config_key(),
        }
    }

    fn value(&self) -> Option<Value> {
        match self {
            Self::McpPort(v) | Self::GrpcPort(v) => v.map(|p| Value::from(i64::from(p))),
            Self::Fps(v) | Self::AnswerWindowMs(v) => v.map(|f| Value::from(i64::from(f))),
            Self::LogLevel(v) | Self::QuestionPlacement(v) | Self::Hotkey(_, v) => {
                v.as_deref().map(Value::from)
            }
            Self::DebugZones(v) | Self::ExcludeFromCapture(v) | Self::RemoteAgents(v) => {
                v.map(Value::from)
            }
        }
    }
}

/// Apply `updates` to `[runtime]` of `src`, then check the whole resulting
/// `[runtime]` table (a port may not equal the other port, chords stay
/// distinct, …).
fn apply_runtime(src: &str, updates: &[RuntimeUpdate]) -> Result<String, ConfigWriteError> {
    let edits: Vec<(&str, Option<Value>)> = updates.iter().map(|u| (u.key(), u.value())).collect();
    let out = apply_table(src, "runtime", &edits)?;
    let raw: RawConfig =
        toml::from_str(&out).map_err(|e| ConfigWriteError::Parse(e.to_string()))?;
    let mut errors = Vec::new();
    crate::loader::validate_runtime(&raw.runtime.unwrap_or_default(), &mut errors);
    if let Some(e) = errors.into_iter().next() {
        return Err(ConfigWriteError::InvalidValue {
            key: e.field_path,
            expected: e.expected,
            got: e.got,
        });
    }
    Ok(out)
}

/// New lines `toml_edit` adds are LF; keep a CRLF file CRLF. A file with mixed
/// endings is left as edited.
pub(crate) fn keep_line_endings(src: &str, out: String) -> String {
    if src.contains("\r\n") && !src.replace("\r\n", "").contains('\n') {
        out.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        out
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// How [`write_atomic`] sets the replacement file's permissions.
#[derive(Clone, Copy)]
pub(crate) enum FileMode {
    /// Keep the permissions of the file being replaced.
    Inherit,
    /// Owner read/write only (0600) on Unix. Windows has no mode bits; the
    /// file takes the directory's ACL.
    Private,
}

/// Write `bytes` to a unique temp file beside `path`, fsync it, then `rename`
/// it over `path`. The temp file is removed if any step fails.
pub(crate) fn write_atomic(
    path: &Path,
    bytes: &[u8],
    mode: FileMode,
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp_name = format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.map_or_else(|| PathBuf::from(&tmp_name), |d| d.join(&tmp_name));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if matches!(mode, FileMode::Private) {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        if matches!(mode, FileMode::Inherit)
            && let Ok(meta) = std::fs::metadata(path)
        {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        drop(f);
        rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn set_design_tokens_with(
    config_path: &Path,
    updates: &[(&str, TokenUpdate)],
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), ConfigWriteError> {
    validate(updates)?;
    edit_with(config_path, |src| apply(src, updates), rename)
}

/// Serializes this process's config writers. Each edit reads the file,
/// changes its text and renames a new copy over it; two at once (a slow
/// font change still saving while the next edit lands) would each start from
/// the same text and the later rename would drop the other's change.
static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_writer() -> std::sync::MutexGuard<'static, ()> {
    #[cfg(test)]
    if let Some(waiter) = tests::WAITING_FOR_WRITER.take() {
        assert!(matches!(
            WRITER.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        waiter.send(()).unwrap();
    }
    // A writer that panicked left the file whole (the rename is atomic).
    WRITER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read the config, edit its text with `edit`, and replace it atomically
/// when anything changed, holding [`WRITER`] throughout.
fn edit_with(
    config_path: &Path,
    edit: impl FnOnce(&str) -> Result<String, ConfigWriteError>,
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), ConfigWriteError> {
    let _writer = lock_writer();
    let locked = |e: ConfigWriteError| match e {
        ConfigWriteError::ReadOnlyOrLocked(_) => {
            ConfigWriteError::ReadOnlyOrLocked(config_path.to_owned())
        }
        other => other,
    };
    let src = match std::fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigWriteError::NotFound(config_path.to_owned()));
        }
        Err(e) => return Err(locked(e.into())),
    };
    let out = edit(&src)?;
    if out == src {
        return Ok(());
    }
    if std::fs::metadata(config_path).is_ok_and(|m| m.permissions().readonly()) {
        return Err(ConfigWriteError::ReadOnlyOrLocked(config_path.to_owned()));
    }
    write_atomic(config_path, out.as_bytes(), FileMode::Inherit, rename)
        .map_err(|e| locked(e.into()))
}

/// Set or remove `[design_tokens]` keys (`theme`, `font.sans`, `font.mono`,
/// `font.serif`) in the config file at `config_path`.
///
/// Validates every update first and writes nothing on error. Only the named
/// keys change; the table is created at the end of the file if missing. The
/// replacement is atomic (temp file in the same directory, fsync, rename).
/// A missing file is [`ConfigWriteError::NotFound`]; a read-only or locked
/// one is [`ConfigWriteError::ReadOnlyOrLocked`].
pub fn set_design_tokens(
    config_path: &Path,
    updates: &[(&str, TokenUpdate)],
) -> Result<(), ConfigWriteError> {
    set_design_tokens_with(config_path, updates, |from, to| std::fs::rename(from, to))
}

/// Set or remove `[runtime]` keys in the config file at `config_path`, the
/// same way [`set_design_tokens`] does: validated first (against the whole
/// resulting `[runtime]` table), nothing written on error, comments kept,
/// replaced atomically.
pub fn set_runtime(config_path: &Path, updates: &[RuntimeUpdate]) -> Result<(), ConfigWriteError> {
    edit_with(
        config_path,
        |src| apply_runtime(src, updates),
        |from, to| std::fs::rename(from, to),
    )
}

/// Change one `[[tabs.widgets]]` entry (named by its tab and instance) in
/// the config file at `config_path`, the same way [`set_runtime`] does:
/// validated first, nothing written on error, comments and layout kept,
/// replaced atomically.
pub fn set_widget(
    config_path: &Path,
    tab: &str,
    instance: &str,
    update: &WidgetUpdate,
) -> Result<(), ConfigWriteError> {
    update.validate()?;
    edit_with(
        config_path,
        |src| apply_widget(src, tab, instance, update),
        |from, to| std::fs::rename(from, to),
    )
}

/// Save a finite clear delay for the existing dock. Reset removes the override
/// so the dock uses its default delay.
pub fn set_dock_auto_clear(config_path: &Path, ms: Option<u64>) -> Result<(), ConfigWriteError> {
    edit_with(
        config_path,
        |src| apply_dock_auto_clear(src, ms),
        |from, to| std::fs::rename(from, to),
    )
}

fn apply_dock_auto_clear(src: &str, ms: Option<u64>) -> Result<String, ConfigWriteError> {
    let raw: RawConfig = toml::from_str(src).map_err(|e| ConfigWriteError::Parse(e.to_string()))?;
    if raw.dock.is_none() {
        return Err(ConfigWriteError::InvalidValue {
            key: "dock".into(),
            expected: "an existing dock table".into(),
            got: "no dock table".into(),
        });
    }
    let value = ms
        .map(|ms| {
            (1..=crate::dock::MAX_AUTO_CLEAR_MS)
                .contains(&ms)
                .then(|| Value::from(ms as i64))
                .ok_or_else(|| ConfigWriteError::InvalidValue {
                    key: "dock.auto_clear_ms".into(),
                    expected: "1–3600000 ms (at most 1 h)".into(),
                    got: ms.to_string(),
                })
        })
        .transpose()?;
    apply_table(src, "dock", &[("auto_clear_ms", value)])
}

/// Save the dock roster mode (`collapsed`, `expanded`, `off`), or remove the
/// override (`None`) so the dock uses its default (`collapsed`).
pub fn set_dock_roster(
    config_path: &Path,
    mode: Option<crate::dock::DockRosterMode>,
) -> Result<(), ConfigWriteError> {
    edit_with(
        config_path,
        |src| apply_dock_roster(src, mode),
        |from, to| std::fs::rename(from, to),
    )
}

fn apply_dock_roster(
    src: &str,
    mode: Option<crate::dock::DockRosterMode>,
) -> Result<String, ConfigWriteError> {
    let raw: RawConfig = toml::from_str(src).map_err(|e| ConfigWriteError::Parse(e.to_string()))?;
    if raw.dock.is_none() {
        return Err(ConfigWriteError::InvalidValue {
            key: "dock".into(),
            expected: "an existing dock table".into(),
            got: "no dock table".into(),
        });
    }
    let value = mode.map(|mode| Value::from(mode.as_str()));
    apply_table(src, "dock", &[("roster", value)])
}

/// Move one zone to an exact display key, or remove its assignment so it uses
/// the primary display. Other zones, tables and comments are retained; writes
/// use the same serialized atomic replacement as the other panel settings.
pub fn set_zone_display(
    config_path: &Path,
    zone: &str,
    display: Option<&str>,
) -> Result<(), ConfigWriteError> {
    edit_with(
        config_path,
        |src| apply_zone_display(src, zone, display),
        |from, to| std::fs::rename(from, to),
    )
}

fn apply_zone_display(
    src: &str,
    zone: &str,
    display: Option<&str>,
) -> Result<String, ConfigWriteError> {
    let invalid = |expected: &str, got: &str| ConfigWriteError::InvalidValue {
        key: "displays".into(),
        expected: expected.into(),
        got: got.into(),
    };
    if !tze_hud_scene::types::ZoneRegistry::with_defaults()
        .zones
        .contains_key(zone)
    {
        return Err(invalid("a known zone", zone));
    }
    if let Some(key) = display
        && (key.trim().is_empty() || crate::displays::is_legacy_display_key(key))
    {
        return Err(invalid("a current nonlegacy display key", key));
    }
    // Refuse malformed source rather than replacing a table of another kind.
    toml::from_str::<RawConfig>(src).map_err(|e| ConfigWriteError::Parse(e.to_string()))?;
    let mut doc = parse_document(src)?;
    if display.is_some() || doc.contains_key("displays") {
        let displays = doc
            .entry("displays")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| ConfigWriteError::Parse("[displays] is not a table".into()))?;
        for (key, table) in displays.iter_mut() {
            if Some(key.get()) == display {
                continue;
            }
            // An empty display table is legal and has no assignment to remove.
            if let Some(zones) = table
                .as_table_like_mut()
                .and_then(|table| table.get_mut("zones"))
                .and_then(Item::as_array_mut)
            {
                remove_zone(zones, zone);
            }
        }
        if let Some(key) = display {
            let table = displays
                .entry(key)
                .or_insert_with(|| Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or_else(|| {
                    ConfigWriteError::Parse("display assignment is not a table".into())
                })?;
            let zones = table
                .entry("zones")
                .or_insert_with(|| Item::Value(Value::Array(toml_edit::Array::new())))
                .as_array_mut()
                .ok_or_else(|| ConfigWriteError::Parse("display zones is not an array".into()))?;
            if !zones.iter().any(|value| value.as_str() == Some(zone)) {
                zones.push(zone);
            }
        }
    }
    let out = keep_line_endings(src, doc.to_string());
    let raw: RawConfig =
        toml::from_str(&out).map_err(|e| ConfigWriteError::Parse(e.to_string()))?;
    let mut errors = Vec::new();
    crate::displays::validate_displays(&raw, &mut errors);
    if let Some(error) = errors.into_iter().next() {
        return Err(invalid(&error.expected, &error.got));
    }
    Ok(out)
}

/// Comments before/after a removed array value still belong to the owner.
/// Carry its decoration to the following value, or to the array's trailing
/// space when it was last, instead of discarding it with the zone name.
fn remove_zone(zones: &mut toml_edit::Array, zone: &str) {
    let mut index = 0;
    while index < zones.len() {
        if zones.get(index).and_then(Value::as_str) != Some(zone) {
            index += 1;
            continue;
        }
        let removed = zones.remove(index);
        let decoration = format!(
            "{}{}",
            removed
                .decor()
                .prefix()
                .and_then(|s| s.as_str())
                .unwrap_or(""),
            removed
                .decor()
                .suffix()
                .and_then(|s| s.as_str())
                .unwrap_or("")
        );
        if let Some(next) = zones.get_mut(index) {
            let prefix = format!(
                "{decoration}{}",
                next.decor().prefix().and_then(|s| s.as_str()).unwrap_or("")
            );
            next.decor_mut().set_prefix(prefix);
        } else {
            zones.set_trailing(format!(
                "{decoration}{}",
                zones.trailing().as_str().unwrap_or("")
            ));
        }
        if zones.is_empty() {
            zones.set_trailing_comma(false);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dock_clear_delay_round_trips_and_resets_without_touching_other_settings() {
        let original = "[runtime]\nprofile = 'full-display'\n[dock]\naccepts = ['progress-bar'] # owner choice\n";
        let edited = apply_dock_auto_clear(original, Some(300_000)).unwrap();
        assert!(edited.contains("accepts = ['progress-bar'] # owner choice"));
        let raw: RawConfig = toml::from_str(&edited).unwrap();
        assert_eq!(raw.dock.unwrap().auto_clear_ms, 300_000);
        let reset = apply_dock_auto_clear(&edited, None).unwrap();
        assert_eq!(reset, original);
        assert!(apply_dock_auto_clear(original, Some(0)).is_err());
        assert!(apply_dock_auto_clear(original, Some(crate::dock::MAX_AUTO_CLEAR_MS)).is_ok());
        assert!(apply_dock_auto_clear(original, Some(crate::dock::MAX_AUTO_CLEAR_MS + 1)).is_err());
        assert!(apply_dock_auto_clear("[runtime]\n", Some(300_000)).is_err());

        let expanded =
            apply_dock_roster(original, Some(crate::dock::DockRosterMode::Expanded)).unwrap();
        assert!(expanded.contains("accepts = ['progress-bar'] # owner choice"));
        let raw: RawConfig = toml::from_str(&expanded).unwrap();
        assert_eq!(
            raw.dock.unwrap().roster,
            crate::dock::DockRosterMode::Expanded
        );
        let off = apply_dock_roster(&expanded, Some(crate::dock::DockRosterMode::Off)).unwrap();
        let raw: RawConfig = toml::from_str(&off).unwrap();
        assert_eq!(raw.dock.unwrap().roster, crate::dock::DockRosterMode::Off);
        let reset = apply_dock_roster(&off, None).unwrap();
        assert_eq!(reset, original);
        let raw: RawConfig = toml::from_str(&reset).unwrap();
        assert_eq!(
            raw.dock.unwrap().roster,
            crate::dock::DockRosterMode::Collapsed
        );
        assert!(
            apply_dock_roster("[runtime]\n", Some(crate::dock::DockRosterMode::Expanded)).is_err()
        );
    }

    use super::*;

    #[test]
    fn zone_display_moves_are_atomic_and_keep_comments() {
        let src = "# my HUD\n[runtime]\nfps = 60 # keep\n\n# left screen\n[displays.\"DEL1234-LEFT\"]\nzones = [\n  # keep zone note\n  \"subtitle\",\n  \"alert-banner\", # alert note\n] # routing note\n\n# right screen\n[displays.\"DEL1234-RIGHT\"]\nzones = [\"notification-area\"] # right note\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        for source in [src.to_owned(), src.replace('\n', "\r\n")] {
            std::fs::write(&path, &source).unwrap();
            set_zone_display(&path, "subtitle", Some("DEL1234-RIGHT")).unwrap();
            let moved = std::fs::read_to_string(&path).unwrap();
            let raw: RawConfig = toml::from_str(&moved).unwrap();
            let assigned = crate::displays::zone_display_assignments(&raw);
            assert_eq!(assigned["subtitle"], "DEL1234-RIGHT");
            assert_eq!(assigned["alert-banner"], "DEL1234-LEFT");
            assert_eq!(assigned["notification-area"], "DEL1234-RIGHT");
            for note in [
                "# my HUD",
                "# keep",
                "# left screen",
                "# keep zone note",
                "# alert note",
                "# routing note",
                "# right screen",
                "# right note",
            ] {
                assert!(moved.contains(note), "lost {note}: {moved}");
            }
            assert_eq!(moved.contains("\r\n"), source.contains("\r\n"));
            set_zone_display(&path, "subtitle", Some("DEL1234-RIGHT")).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                moved,
                "repeat is byte-identical"
            );
            set_zone_display(&path, "subtitle", Some("ACM5678@P0011")).unwrap();
            let created = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                crate::displays::zone_display_assignments(&toml::from_str(&created).unwrap())["subtitle"],
                "ACM5678@P0011"
            );
            set_zone_display(&path, "subtitle", None).unwrap();
            let primary = std::fs::read_to_string(&path).unwrap();
            assert!(
                !crate::displays::zone_display_assignments(&toml::from_str(&primary).unwrap())
                    .contains_key("subtitle")
            );
            for (zone, key) in [
                ("unknown-zone", Some("DEL1234-RIGHT")),
                ("subtitle", Some("")),
                ("subtitle", Some("display6")),
            ] {
                assert!(set_zone_display(&path, zone, key).is_err());
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    primary,
                    "invalid edit writes nothing"
                );
            }
        }
        // Removing the only item must retain its comment and valid TOML.
        let alone =
            "[displays.\"DEL1234-LEFT\"]\nzones = [\n # keep when empty\n \"subtitle\",\n]\n";
        let empty = apply_zone_display(alone, "subtitle", None).unwrap();
        assert!(empty.contains("# keep when empty"));
        assert!(toml::from_str::<RawConfig>(&empty).is_ok());
        for source in [
            "[displays.\"DEL1234-EMPTY\"]\n",
            "displays = { 'DEL1234-EMPTY' = {} }\n",
        ] {
            let added = apply_zone_display(source, "subtitle", Some("DEL1234-EMPTY")).unwrap();
            let raw = toml::from_str(&added).unwrap();
            assert_eq!(
                crate::displays::zone_display_assignments(&raw)["subtitle"],
                "DEL1234-EMPTY"
            );
        }
        assert!(apply_zone_display("[displays.bad]\nzones = 1\n", "subtitle", None).is_err());
        assert!(matches!(
            set_zone_display(&dir.path().join("missing.toml"), "subtitle", None),
            Err(ConfigWriteError::NotFound(_))
        ));
    }

    thread_local! {
        pub(super) static WAITING_FOR_WRITER: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::Cell::new(None) };
    }

    /// Start the runtime writer inside the token writer's rename. It must
    /// encounter the held mutex before reading, then preserve both edits.
    #[test]
    fn concurrent_writers_lose_no_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        std::fs::write(
            &path,
            "# mine\n[runtime]\nprofile = \"full-display\" # keep\n\n[design_tokens]\n",
        )
        .unwrap();
        let updates = [("theme", TokenUpdate::Set("classic".into()))];
        std::thread::scope(|scope| {
            let path = &path;
            set_design_tokens_with(path, &updates, |from, to| {
                let (tx, rx) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    WAITING_FOR_WRITER.set(Some(tx));
                    set_runtime(path, &[RuntimeUpdate::Fps(Some(30))]).unwrap();
                });
                rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                std::fs::rename(from, to)
            })
            .unwrap();
        });
        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("theme = \"classic\""), "{out}");
        assert!(out.contains("fps = 30"), "{out}");
        assert!(out.contains("# mine") && out.contains("# keep"), "{out}");
    }

    fn set(k: &str, v: &str) -> (String, TokenUpdate) {
        (k.to_owned(), TokenUpdate::Set(v.to_owned()))
    }

    fn run(src: &str, updates: &[(String, TokenUpdate)]) -> std::io::Result<String> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tze_hud.toml");
        std::fs::write(&path, src)?;
        let refs: Vec<(&str, TokenUpdate)> = updates
            .iter()
            .map(|(k, u)| (k.as_str(), u.clone()))
            .collect();
        set_design_tokens(&path, &refs).map_err(std::io::Error::other)?;
        std::fs::read_to_string(&path)
    }

    const DOC: &str = "# my HUD\n[runtime]\nprofile = \"full-display\"  # keep\n\n[design_tokens]\n# pick one\ntheme = \"classic\" # trailing\n\"font.sans\" = \"Inter\"\n\"space.md\" = \"12\"\n\n[[tabs]]\nname = \"Main\"\n";

    #[test]
    fn edits_only_named_keys_and_keeps_everything_else_byte_for_byte() {
        let got = run(DOC, &[set("theme", "blueprint")]).unwrap();
        assert_eq!(got, DOC.replace("\"classic\"", "\"blueprint\""));
        let got = run(DOC, &[set("font.mono", "Consolas")]).unwrap();
        assert_eq!(
            got,
            DOC.replace(
                "\"space.md\" = \"12\"\n",
                "\"space.md\" = \"12\"\n\"font.mono\" = \"Consolas\"\n"
            )
        );
    }

    #[test]
    fn creates_a_missing_design_tokens_table_at_the_end() {
        let src = "[runtime]\nprofile = \"full-display\"\n";
        let got = run(src, &[set("theme", "classic")]).unwrap();
        assert!(got.starts_with(src), "{got}");
        let parsed: toml::Table = toml::from_str(&got).unwrap();
        assert_eq!(parsed["design_tokens"]["theme"].as_str(), Some("classic"));
        // Also works when the last line has no newline.
        let got = run("[runtime]\nprofile = \"x\"", &[set("theme", "classic")]).unwrap();
        assert!(toml::from_str::<toml::Table>(&got).is_ok(), "{got}");
    }

    #[test]
    fn invalid_theme_or_font_is_rejected_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        std::fs::write(&path, DOC).unwrap();
        for bad in [
            vec![("theme", TokenUpdate::Set("nope".into()))],
            vec![("font.sans", TokenUpdate::Set("  ".into()))],
            vec![("space.md", TokenUpdate::Set("1".into()))],
            // One bad update poisons the whole batch.
            vec![
                ("font.sans", TokenUpdate::Set("Fine".into())),
                ("theme", TokenUpdate::Set("nope".into())),
            ],
        ] {
            assert!(set_design_tokens(&path, &bad).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), DOC);
        }
        let entries = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(entries, 1, "no temp file left behind");
    }

    /// Any canonical token is writable with a value of its kind; a wrong
    /// kind or an unknown key writes nothing.
    #[test]
    fn canonical_tokens_are_writable_and_checked_by_kind() {
        let got = run(DOC, &[set("color.on_surface", "#112233")]).unwrap();
        let parsed: toml::Table = toml::from_str(&got).unwrap();
        assert_eq!(
            parsed["design_tokens"]["color.on_surface"].as_str(),
            Some("#112233")
        );
        let got = run(DOC, &[set("font.serif", "Georgia")]).unwrap();
        assert!(got.contains("\"font.serif\" = \"Georgia\""), "{got}");
        for bad in [
            set("color.on_surface", "blue"),
            set("not.a.token", "1"),
            set("font.serif", " "),
        ] {
            assert!(run(DOC, &[bad.clone()]).is_err(), "{bad:?}");
        }
    }

    /// A hand-written override the panel cannot set can still be removed.
    #[test]
    fn any_override_can_be_removed() {
        let src = DOC.replace(
            "\"space.md\" = \"12\"\n",
            "\"space.md\" = \"12\"\n\"portal.header.text_color\" = \"#00000000\"\n",
        );
        let key = "portal.header.text_color".to_owned();
        assert!(
            run(&src, &[set(&key, "#ffffffff")]).is_err(),
            "not settable"
        );
        let got = run(&src, &[(key, TokenUpdate::Remove)]).unwrap();
        assert!(!got.contains("portal.header"), "{got}");
    }

    #[test]
    fn crlf_files_stay_crlf() {
        let src = DOC.replace('\n', "\r\n");
        let got = run(&src, &[set("font.mono", "Consolas")]).unwrap();
        assert!(
            !got.replace("\r\n", "").contains('\n'),
            "lone LF in {got:?}"
        );
        assert!(got.contains("\"font.mono\" = \"Consolas\"\r\n"));
        assert_eq!(got.replace("\"font.mono\" = \"Consolas\"\r\n", ""), src);
    }

    #[test]
    fn temp_file_is_removed_when_the_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        std::fs::write(&path, DOC).unwrap();
        let err = set_design_tokens_with(
            &path,
            &[("theme", TokenUpdate::Set("blueprint".into()))],
            |_, _| Err(std::io::Error::other("boom")),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigWriteError::Io(_)), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DOC);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let err = edit_with(
            &path,
            |src| apply_runtime(src, &[RuntimeUpdate::AnswerWindowMs(Some(30_000))]),
            |_, _| Err(std::io::Error::other("runtime rename refused")),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigWriteError::Io(_)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DOC);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn remove_deletes_the_key_and_is_a_no_op_when_absent() {
        let got = run(DOC, &[("font.sans".to_owned(), TokenUpdate::Remove)]).unwrap();
        assert_eq!(got, DOC.replace("\"font.sans\" = \"Inter\"\n", ""));
        let src = "[runtime]\nprofile = \"x\"\n";
        let got = run(src, &[("font.sans".to_owned(), TokenUpdate::Remove)]).unwrap();
        assert_eq!(got, src);
    }

    #[test]
    fn missing_file_is_a_typed_error_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        let err =
            set_design_tokens(&path, &[("theme", TokenUpdate::Set("classic".into()))]).unwrap_err();
        assert!(matches!(err, ConfigWriteError::NotFound(_)));
        assert!(!path.exists());
    }

    /// `[runtime]` keys are written typed, beside the owner's comments,
    /// and removing one leaves the rest of the file as it was.
    #[test]
    fn runtime_keys_round_trip_typed_and_keep_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        std::fs::write(&path, DOC).unwrap();
        set_runtime(
            &path,
            &[
                RuntimeUpdate::GrpcPort(Some(50061)),
                RuntimeUpdate::Fps(Some(30)),
                RuntimeUpdate::AnswerWindowMs(Some(120_000)),
                RuntimeUpdate::LogLevel(Some("debug".into())),
                RuntimeUpdate::QuestionPlacement(Some("pointer".into())),
                RuntimeUpdate::DebugZones(Some(true)),
                RuntimeUpdate::Hotkey(ChordRole::Panel, Some("Ctrl+Alt+F9".into())),
                RuntimeUpdate::Hotkey(ChordRole::Answer, Some("Alt+F8".into())),
                RuntimeUpdate::Hotkey(ChordRole::Hide, Some("Ctrl+Alt+H".into())),
                RuntimeUpdate::ExcludeFromCapture(Some(true)),
            ],
        )
        .unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(
            got.starts_with("# my HUD\n[runtime]\nprofile = \"full-display\"  # keep\n"),
            "{got}"
        );
        assert!(
            got.contains("# pick one\ntheme = \"classic\" # trailing\n"),
            "{got}"
        );
        let runtime = crate::loader::runtime_section(&got).expect("valid [runtime]");
        assert_eq!(runtime.grpc_port, Some(50061));
        assert_eq!(runtime.fps, Some(30));
        assert_eq!(runtime.answer_window_ms, Some(120_000));
        assert_eq!(runtime.log_level.as_deref(), Some("debug"));
        assert_eq!(runtime.question_placement.as_deref(), Some("pointer"));
        assert_eq!(runtime.debug_zones, Some(true));
        assert_eq!(runtime.panel_hotkey.as_deref(), Some("Ctrl+Alt+F9"));
        assert_eq!(runtime.answer_hotkey.as_deref(), Some("Alt+F8"));
        assert_eq!(runtime.hide_hotkey.as_deref(), Some("Ctrl+Alt+H"));
        assert_eq!(runtime.exclude_from_capture, Some(true));
        assert!(got.contains("exclude_from_capture = true"), "{got}");

        set_runtime(
            &path,
            &[
                RuntimeUpdate::GrpcPort(None),
                RuntimeUpdate::Fps(None),
                RuntimeUpdate::AnswerWindowMs(None),
                RuntimeUpdate::LogLevel(None),
                RuntimeUpdate::QuestionPlacement(None),
                RuntimeUpdate::DebugZones(None),
                RuntimeUpdate::Hotkey(ChordRole::Panel, None),
                RuntimeUpdate::Hotkey(ChordRole::Answer, None),
                RuntimeUpdate::Hotkey(ChordRole::Hide, None),
                RuntimeUpdate::ExcludeFromCapture(None),
            ],
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DOC);
    }

    /// A runtime value that would make `[runtime]` invalid is refused and
    /// nothing is written: equal ports, fps out of range, unknown log level,
    /// a chord that does not parse or that another HUD chord uses.
    #[test]
    fn invalid_runtime_values_are_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        let src = "[runtime]\nprofile = \"full-display\"\nmcp_port = 9290\n";
        std::fs::write(&path, src).unwrap();
        for (bad, field) in [
            (RuntimeUpdate::GrpcPort(Some(9290)), "runtime.grpc_port"),
            // gRPC is unset, so it would start on its default.
            (RuntimeUpdate::McpPort(Some(50051)), "runtime.grpc_port"),
            (
                RuntimeUpdate::AnswerWindowMs(Some(0)),
                "runtime.answer_window_ms",
            ),
            (
                RuntimeUpdate::AnswerWindowMs(Some(300_001)),
                "runtime.answer_window_ms",
            ),
            (RuntimeUpdate::Fps(Some(0)), "runtime.fps"),
            (RuntimeUpdate::Fps(Some(241)), "runtime.fps"),
            (
                RuntimeUpdate::LogLevel(Some("loud".into())),
                "runtime.log_level",
            ),
            (
                RuntimeUpdate::QuestionPlacement(Some("everywhere".into())),
                "runtime.question_placement",
            ),
            (
                RuntimeUpdate::Hotkey(ChordRole::Pause, Some("F12".into())),
                "runtime.safe_mode_hotkey",
            ),
            (
                RuntimeUpdate::Hotkey(ChordRole::Pairing, Some("Ctrl+Shift+F11".into())),
                "runtime.pairing_hotkey",
            ),
            (
                RuntimeUpdate::Hotkey(ChordRole::Answer, Some("Ctrl+Shift+F11".into())),
                "runtime.answer_hotkey",
            ),
            (
                RuntimeUpdate::Hotkey(ChordRole::Hide, Some("Ctrl+Shift+F12".into())),
                "runtime.hide_hotkey",
            ),
        ] {
            match set_runtime(&path, &[bad.clone()]) {
                Err(ConfigWriteError::InvalidValue { key, .. }) => {
                    assert_eq!(key, field, "{bad:?}")
                }
                other => panic!("{bad:?}: {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
        }
        for invalid in ["-1", "1.5", "nan", "inf"] {
            let src =
                format!("[runtime]\nprofile = \"full-display\"\nanswer_window_ms = {invalid}\n");
            assert!(toml::from_str::<RawConfig>(&src).is_err(), "{invalid}");
        }
        // Port 0 (disabled) twice is fine.
        set_runtime(
            &path,
            &[
                RuntimeUpdate::McpPort(Some(0)),
                RuntimeUpdate::GrpcPort(Some(0)),
            ],
        )
        .unwrap();
    }

    /// A widget's layout and auto-clear are written into its own
    /// `[[tabs.widgets]]` entry, in its geometry table's own form, leaving
    /// every comment and every other entry as it was.
    #[test]
    fn widget_entries_are_edited_in_place() {
        let src = "[[tabs]]\nname = \"Main\"\n\n# the gauge\n[[tabs.widgets]]\nwidget_type = \"gauge\"\ninstance_id = \"main-gauge\"\n\n[tabs.widgets.geometry]\nx_pct      = 0.0125 # left edge\ny_pct      = 0.4\nwidth_pct  = 0.03\nheight_pct = 0.15\n\n[[tabs.widgets]]\nwidget_type = \"gauge\"\ninstance_id = \"other\"\ngeometry = { x = 10.0, y = 20.0, width = 30.0, height = 40.0 }\n\n[[tabs.widgets]]\nwidget_type = \"progress-bar\"\n";
        let geometry = WidgetUpdate::Geometry {
            x_pct: 0.25,
            y_pct: 0.5,
            width_pct: 0.1,
            height_pct: 0.2,
        };
        let out = apply_widget(src, "Main", "main-gauge", &geometry).unwrap();
        assert!(out.contains("x_pct      = 0.25 # left edge"), "{out}");
        assert!(out.contains("height_pct = 0.2\n") && out.contains("# the gauge"));
        assert!(
            out.contains("geometry = { x = 10.0"),
            "other entries untouched"
        );

        // Pixel form is replaced; an entry with no geometry gains one.
        let out = apply_widget(&out, "Main", "other", &geometry).unwrap();
        assert!(
            !out.contains("x = 10.0") && out.contains("width_pct = 0.1"),
            "{out}"
        );
        let out = apply_widget(
            &out,
            "Main",
            "progress-bar",
            &WidgetUpdate::AutoClearMs(Some(30_000)),
        )
        .unwrap();
        assert!(
            out.ends_with("widget_type = \"progress-bar\"\nauto_clear_ms = 30000\n"),
            "{out}"
        );
        let back = apply_widget(
            &out,
            "Main",
            "progress-bar",
            &WidgetUpdate::AutoClearMs(None),
        )
        .unwrap();
        assert!(!back.contains("auto_clear_ms"));

        // What was written loads as the same layout.
        let raw: RawConfig = toml::from_str(&out).unwrap();
        let g = raw.tabs[0].widgets[1].geometry.as_ref().unwrap();
        assert_eq!((g.x_pct, g.width_pct, g.x), (Some(0.25), Some(0.1), None));

        for (tab, instance) in [("Main", "nope"), ("Other", "main-gauge")] {
            assert!(matches!(
                apply_widget(src, tab, instance, &geometry),
                Err(ConfigWriteError::InvalidValue { .. })
            ));
        }
    }

    /// A box outside the display is refused before the file is touched.
    #[test]
    fn widget_geometry_must_fit_the_display() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tze_hud.toml");
        let src = "[[tabs]]\nname = \"Main\"\n[[tabs.widgets]]\nwidget_type = \"gauge\"\n";
        std::fs::write(&path, src).unwrap();
        let geometry = |x_pct, width_pct| WidgetUpdate::Geometry {
            x_pct,
            y_pct: 0.0,
            width_pct,
            height_pct: 0.5,
        };
        for bad in [geometry(0.9, 0.2), geometry(0.1, 0.0), geometry(-0.1, 0.2)] {
            assert!(matches!(
                set_widget(&path, "Main", "gauge", &bad),
                Err(ConfigWriteError::InvalidValue { .. })
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
        }
        set_widget(&path, "Main", "gauge", &geometry(0.8, 0.2)).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("x_pct = 0.8")
        );
    }
}
