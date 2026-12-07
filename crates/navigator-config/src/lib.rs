//! Portable configuration for navigator.
//!
//! Stored next to the executable: `<exe_dir>/config.toml`. Plugins sit in
//! `<exe_dir>/plugins/*.dll`. Nothing touches `%APPDATA%`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use navigator_core::ConflictMode;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub mod jobs;
pub mod shortcuts;
pub mod sounds;

pub use jobs::{Job, JobKind, JobRun, RUSTIC_DEST_PREFIX, is_rustic_dest};
pub use navigator_core::ConflictMode as PasteConflictMode;
pub use shortcuts::{HOTSPOT_COUNT, InternalCommand, ShortcutAction, ShortcutChord};
pub use sounds::{SOUNDS_DIR_NAME, SoundEvent, Sounds, list_sounds, sound_path, sounds_dir};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("io at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("serialize: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("cannot resolve exe directory: {0}")]
    ExeDir(std::io::Error),
}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// Root config struct. Fields default so partial files still load.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub plugins: Plugins,
    pub rclone: Rclone,
    pub extraction: Extraction,
    pub rustic: Rustic,
    pub vault: Vault,
    pub sounds: Sounds,
    pub recent_paths: Vec<String>,
    #[serde(default = "shortcuts::default_actions")]
    pub shortcuts: Vec<ShortcutAction>,
    /// Saved hotspot targets, one per slot (1..=HOTSPOT_COUNT). An empty
    /// string means the slot is empty; next press will record the current
    /// single selection into it. Strings are absolute paths to the entry
    /// itself — the parent folder is derived on invocation so the listview
    /// can focus the entry by filename. (Stored as `Vec<String>` rather
    /// than `Vec<Option<String>>` because TOML arrays can't hold `None`.)
    #[serde(default = "default_hotspots")]
    pub hotspots: Vec<String>,
    /// Saved copy / backup jobs, run from Tools → Jobs. See [`jobs`].
    pub jobs: Vec<Job>,
}

fn default_hotspots() -> Vec<String> {
    vec![String::new(); HOTSPOT_COUNT as usize]
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: General::default(),
            plugins: Plugins::default(),
            rclone: Rclone::default(),
            extraction: Extraction::default(),
            rustic: Rustic::default(),
            vault: Vault::default(),
            sounds: Sounds::default(),
            recent_paths: Vec::new(),
            shortcuts: shortcuts::default_actions(),
            hotspots: default_hotspots(),
            jobs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub show_hidden: bool,
    pub show_system: bool,
    /// Seconds between periodic progress announcements through prism
    /// while a file operation runs. `0` = say nothing until it finishes.
    ///
    /// Defaults to 5, not 0: batching a paste into one rclone invocation
    /// removed the per-item narration that used to make a long copy
    /// audible, and this is what replaces it. An operation that completes
    /// inside one interval still says nothing beyond its summary, so the
    /// cadence only ever costs speech on operations long enough to want
    /// it.
    pub announce_interval_secs: u32,
    /// Display times as "5 minutes ago" instead of "2026-04-22 14:07".
    pub show_relative_dates: bool,
    /// When a file appears while a directory is being shown, append it at
    /// the bottom instead of re-sorting into its sorted position — this is
    /// the default Explorer behaviour and avoids visual reflow under the
    /// user's cursor.
    pub new_items_at_bottom: bool,
    /// Sort key for directory listings. Persisted across runs.
    pub sort_mode: SortMode,
    /// If true, sort in descending order.
    pub sort_descending: bool,
    /// Per-column visibility. The Name column is always shown; the rest
    /// can be toggled from Options → Columns. Sort mode is independent —
    /// e.g. you can sort by type without the Type column visible.
    pub columns: Columns,
    /// What the Delete key does. Ctrl+Shift+Delete is always permanent,
    /// whatever this says.
    pub delete_mode: DeleteMode,
}

impl Default for General {
    fn default() -> Self {
        Self {
            show_hidden: false,
            show_system: false,
            // Roughly two utterances' worth of speech plus breathing room,
            // so progress never queues up behind itself.
            announce_interval_secs: 5,
            show_relative_dates: false,
            new_items_at_bottom: true,
            sort_mode: SortMode::Name,
            sort_descending: false,
            columns: Columns::default(),
            delete_mode: DeleteMode::default(),
        }
    }
}

/// What the Delete key does. Options → General writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMode {
    /// Stage into the volume's `.trash` folder, with undo.
    #[default]
    Trash,
    /// The Ctrl+Shift+Delete path: size the selection, confirm
    /// (defaulting to No), delete for good. No undo.
    Permanent,
}

/// rclone-specific knobs. Kept in their own section because they drive
/// the external `rclone` binary's flags rather than GUI behaviour.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Rclone {
    /// `true` = show the progress window while a copy/move/delete runs.
    /// Errors still surface as a dialog regardless. Moved here from
    /// `general` because its audience is the rclone pipeline.
    pub progress_window: bool,
    /// Maps to rclone's `--transfers N`. Caps concurrent file transfers
    /// within one op; higher values speed up many-small-files copies over
    /// fast links but can saturate slow disks or network shares. rclone's
    /// native default is 4; ours is 8 based on typical SSD throughput.
    /// Clamped to `1..=64` at load time so a junk value cannot brick ops.
    pub transfers: u32,
    /// What a plain paste does about destinations that already exist.
    /// Defaults to [`ConflictMode::Update`]: copy what differs, never
    /// replace a destination that is newer than the source. A paste only
    /// prompts when this mode would actually destroy something.
    ///
    /// [`ConflictMode::Mirror`] deserializes here but is **not** honoured as
    /// a plain-paste default: it deletes destination files the user never
    /// selected, so it must come from an explicit Paste special choice
    /// rather than from a setting edited weeks earlier. `op_paste` clamps it
    /// to [`ConflictMode::Update`]. The Options combo does not offer it, and
    /// a hand-edited config that sets it only affects which radio Paste
    /// special pre-selects.
    pub on_conflict: ConflictMode,
    /// Run copies and moves between two filesystem paths (local drives,
    /// UNC shares) on Windows' robocopy instead of rclone. Remotes always
    /// use rclone, as do renames, deletes and a move within one drive
    /// (rclone renames; robocopy would copy every byte). `transfers` feeds
    /// robocopy's `/MT:n` too. Off = everything on rclone, as before.
    pub robocopy: bool,
}

impl Default for Rclone {
    fn default() -> Self {
        Self {
            progress_window: false,
            transfers: 8,
            on_conflict: ConflictMode::Update,
            robocopy: true,
        }
    }
}

impl Rclone {
    /// Clamped transfers value suitable for handing straight to the
    /// driver. Zero / absurd values get normalised to the default so a
    /// hand-edited config can't wedge the pipeline.
    pub fn transfers_clamped(&self) -> u32 {
        self.transfers.clamp(1, 64)
    }
}

/// Knobs for the Extract action (Ctrl+E by default). Drives 7z.exe via
/// the `extract` module in `navigator-gui`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct Extraction {
    /// Delete each archive after a successful extraction. Failures never
    /// trigger a delete.
    pub delete_when_extracted: bool,
    /// Wrap the extracted contents in a folder named after the archive
    /// when the archive has more than one top-level entry. Archives that
    /// already contain a single top-level folder are extracted as-is to
    /// avoid the `name/name/...` double-folder pattern.
    pub create_folder: bool,
}

impl Default for Extraction {
    fn default() -> Self {
        Self {
            delete_when_extracted: true,
            create_folder: true,
        }
    }
}

/// Browsing rustic backup repositories (`navigator --rustic <repo>`).
/// Navigator only reads them — browsing snapshots and restoring out of
/// them — and never runs a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rustic {
    /// The rustic binary. A bare name is looked up on `PATH`.
    pub exe: String,
    /// rustic config profile to use (`rustic -P <profile>`). Empty means
    /// rustic's own default — `rustic.toml` in its config directory, if
    /// there is one. A password set in the profile is used as-is.
    pub profile: String,
    /// File holding the repository password, handed to rustic for every
    /// repository. Empty = take the password from the profile or the
    /// `RUSTIC_PASSWORD*` environment, and otherwise ask. A password typed
    /// into navigator's prompt is kept in memory for the session only.
    pub password_file: String,
}

impl Default for Rustic {
    fn default() -> Self {
        Self {
            exe: "rustic".into(),
            profile: String::new(),
            password_file: String::new(),
        }
    }
}

/// Encrypted folders (rclone crypt vaults). No Options tab — hand-edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Vault {
    /// Lock every unlocked vault once the computer has had no keyboard or
    /// mouse input for this many minutes. `0` = never by idle time.
    pub auto_lock_minutes: u32,
    /// Lock every vault when Windows is locked (Win+L), the session is
    /// switched away from, or the machine goes to sleep.
    pub lock_with_windows: bool,
}

impl Default for Vault {
    fn default() -> Self {
        Self {
            auto_lock_minutes: 10,
            lock_with_windows: true,
        }
    }
}

/// Which ListView columns to display. Name is always shown. Each flag
/// defaults to `true` so pre-existing configs (which lack this section)
/// keep the historical four-column view unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Columns {
    pub show_size: bool,
    pub show_type: bool,
    pub show_modified: bool,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            show_size: true,
            show_type: true,
            show_modified: true,
        }
    }
}

/// How directory entries are ordered. Folder-first tiebreak is always
/// applied before the chosen key, matching Explorer's behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortMode {
    #[default]
    Name,
    Size,
    Type,
    Modified,
    Created,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Plugins {
    pub entries: Vec<PluginEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginEntry {
    /// Filename only, e.g. `sample.dll`. Resolved relative to `<exe_dir>/plugins`.
    pub file: String,
    pub enabled: bool,
}

/// Thread-safe, clone-able config handle. Snapshot reads are cheap; writes
/// mutate in place and persist on `save()`.
#[derive(Clone)]
pub struct ConfigHandle {
    inner: Arc<RwLock<Config>>,
    path: PathBuf,
}

impl ConfigHandle {
    pub fn load_or_default() -> Self {
        let path = config_path_or_default();
        let mut created = false;
        let inner = match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    warn!(
                        "config parse error at {}: {}; using defaults",
                        path.display(),
                        e
                    );
                    Config::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                info!("no config at {}; writing defaults", path.display());
                created = true;
                Config::default()
            }
            Err(e) => {
                warn!(
                    "config read error at {}: {}; using defaults",
                    path.display(),
                    e
                );
                Config::default()
            }
        };
        let handle = Self {
            inner: Arc::new(RwLock::new(inner)),
            path,
        };
        // First run: write a default config.toml next to the exe so the
        // user can discover the file, hand-edit it, or just confirm where
        // settings live. Failure here is logged but non-fatal — the app
        // still runs against the in-memory defaults.
        if created && let Err(e) = handle.save() {
            warn!("failed to write default config: {}", e);
        }
        handle
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> parking_lot::RwLockReadGuard<'_, Config> {
        self.inner.read()
    }

    pub fn with_mut<R>(&self, f: impl FnOnce(&mut Config) -> R) -> R {
        let mut g = self.inner.write();
        f(&mut g)
    }

    pub fn save(&self) -> Result<()> {
        let text = toml::to_string_pretty(&*self.inner.read())?;
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&self.path, text).map_err(|e| ConfigError::Io {
            path: self.path.clone(),
            source: e,
        })
    }

    pub fn push_recent(&self, path: &str, max: usize) {
        self.with_mut(|cfg| {
            cfg.recent_paths.retain(|p| p != path);
            cfg.recent_paths.insert(0, path.to_string());
            if cfg.recent_paths.len() > max {
                cfg.recent_paths.truncate(max);
            }
        });
    }
}

/// Directory containing the running executable.
pub fn exe_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(ConfigError::ExeDir)?;
    Ok(exe.parent().unwrap_or(Path::new(".")).to_path_buf())
}

/// Config file path. Falls back to current working directory if exe path
/// resolution fails — the caller still gets a usable handle.
pub fn config_path_or_default() -> PathBuf {
    exe_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("config.toml")
}

/// Directory plugins are loaded from.
pub fn plugin_dir() -> PathBuf {
    exe_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("plugins")
}
