//! `keys.toml` serialization, XDG config storage, and TOML import/export.
//!
//! The default storage path is `$XDG_CONFIG_HOME/norse-voice/keys.toml`, falling back to
//! `$HOME/.config/norse-voice/keys.toml` when `XDG_CONFIG_HOME` is unset or empty.

use crate::action::Action;
use crate::key::{KeyCombo, KeyParseError, is_reserved};
use crate::keymap::{BindError, Collision, Keymap};
use crate::preset::Preset;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Current `keys.toml` schema version.
pub const SCHEMA: u32 = 1;

/// Subdirectory under `$XDG_CONFIG_HOME` / `$HOME/.config`.
pub const APP_DIR: &str = "norse-voice";

/// File name of the keymap configuration.
pub const KEYS_FILE: &str = "keys.toml";

/// Computes `<config_home>/norse-voice/keys.toml`.
pub fn path_from_config_home(config_home: &Path) -> PathBuf {
    config_home.join(APP_DIR).join(KEYS_FILE)
}

/// Computes the `keys.toml` path from explicit `XDG_CONFIG_HOME` and `HOME` values.
///
/// Mirrors the XDG Base Directory specification: non-empty `XDG_CONFIG_HOME` wins; otherwise
/// non-empty `HOME` gives `$HOME/.config/norse-voice/keys.toml`. Returns `None` if neither is set.
pub fn path_from_env_vars(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let base = xdg_config_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(path_from_config_home(&base))
}

/// Resolves `$XDG_CONFIG_HOME/norse-voice/keys.toml` (falling back to `$HOME/.config/...`).
pub fn default_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    path_from_env_vars(xdg.as_deref(), home.as_deref())
}

/// Errors when reading, parsing, or writing `keys.toml`.
#[derive(Debug)]
pub enum KeysError {
    Io(io::Error),
    Parse(String),
    UnsupportedSchema(u32),
    UnknownBase(String),
    UnknownAction(String),
    InvalidKey {
        action: String,
        key: String,
        error: KeyParseError,
    },
    Bind(BindError),
}

impl fmt::Display for KeysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Parse(e) => write!(f, "keys.toml is not valid: {e}"),
            Self::UnsupportedSchema(s) => {
                write!(
                    f,
                    "keys.toml has schema {s}; this version reads schema {SCHEMA}"
                )
            }
            Self::UnknownBase(b) => write!(f, "unknown base keymap preset {b:?}"),
            Self::UnknownAction(a) => write!(f, "unknown action {a:?}"),
            Self::InvalidKey { action, key, error } => {
                write!(f, "invalid key {key:?} for action {action:?}: {error}")
            }
            Self::Bind(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for KeysError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Bind(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for KeysError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<BindError> for KeysError {
    fn from(err: BindError) -> Self {
        Self::Bind(err)
    }
}

/// A single action change produced by importing a TOML keymap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportChange {
    pub action: Action,
    pub before: Vec<KeyCombo>,
    pub after: Vec<KeyCombo>,
}

/// A key entry skipped during lenient import because it could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedKey {
    pub action: Action,
    pub raw_key: String,
    pub reason: String,
}

/// A reserved key rejected during lenient import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedReserved {
    pub action: Action,
    pub key: KeyCombo,
    pub reason: &'static str,
}

/// Result of importing a TOML file or snippet via [`Keymap::import_toml`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportResult {
    pub keymap: Keymap,
    pub unknown_actions: Vec<String>,
    pub skipped_keys: Vec<SkippedKey>,
    pub rejected_reserved: Vec<RejectedReserved>,
    pub collisions: Vec<Collision>,
    pub changes: Vec<ImportChange>,
}

#[derive(Serialize)]
struct KeysDoc<'a> {
    schema: u32,
    base: &'a str,
    bind: Vec<BindEntryOut>,
}

#[derive(Serialize)]
struct BindEntryOut {
    action: &'static str,
    keys: Vec<String>,
}

#[derive(Deserialize)]
struct RawKeysDoc {
    schema: Option<u32>,
    base: Option<String>,
    #[serde(default)]
    bind: Vec<RawBindEntry>,
}

#[derive(Deserialize)]
struct RawBindEntry {
    action: String,
    #[serde(default)]
    keys: Vec<String>,
}

impl Keymap {
    /// Serializes the complete keymap to deterministic TOML (`schema = 1`).
    ///
    /// Writing [`Self::to_toml`] and reading back via [`Self::from_toml`] produces an identical
    /// [`Keymap`] whose [`Self::to_toml`] output is byte-for-byte identical.
    pub fn to_toml(&self) -> String {
        let bind = Action::ALL
            .into_iter()
            .map(|action| BindEntryOut {
                action: action.id(),
                keys: self
                    .keys_for(action)
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            })
            .collect();
        let doc = KeysDoc {
            schema: SCHEMA,
            base: self.base().id(),
            bind,
        };
        toml::to_string_pretty(&doc).unwrap_or_default()
    }

    /// Parses a strict `keys.toml` document.
    ///
    /// Refuses missing/unsupported `schema`, unknown `base`, unknown action ids, invalid or
    /// reserved keys, and same-state collisions.
    pub fn from_toml(text: &str) -> Result<Self, KeysError> {
        let raw: RawKeysDoc =
            toml::from_str(text).map_err(|e| KeysError::Parse(e.message().to_owned()))?;
        let schema = raw
            .schema
            .ok_or_else(|| KeysError::Parse("missing `schema`".to_owned()))?;
        if schema != SCHEMA {
            return Err(KeysError::UnsupportedSchema(schema));
        }
        let base_str = raw
            .base
            .ok_or_else(|| KeysError::Parse("missing `base`".to_owned()))?;
        let base = Preset::parse(&base_str).ok_or(KeysError::UnknownBase(base_str))?;

        let mut km = Self::from_preset(base);
        for entry in raw.bind {
            let action = Action::from_id(&entry.action)
                .ok_or_else(|| KeysError::UnknownAction(entry.action.clone()))?;
            let mut parsed = Vec::with_capacity(entry.keys.len());
            for raw_key in entry.keys {
                let combo = KeyCombo::parse(&raw_key).map_err(|error| KeysError::InvalidKey {
                    action: action.id().to_owned(),
                    key: raw_key,
                    error,
                })?;
                if let Some(reason) = is_reserved(combo) {
                    return Err(KeysError::Bind(BindError::Reserved { key: combo, reason }));
                }
                if !parsed.contains(&combo) {
                    parsed.push(combo);
                }
            }
            km.set_keys_unchecked(action, parsed);
        }

        let collisions = km.all_collisions();
        if !collisions.is_empty() {
            return Err(KeysError::Bind(BindError::Collision(collisions)));
        }
        Ok(km)
    }

    /// Imports a TOML keymap or partial override snippet, skipping unknown actions and invalid or
    /// reserved keys while reporting every skipped entry and binding change.
    pub fn import_toml(&self, text: &str) -> Result<ImportResult, KeysError> {
        self.import_toml_with(text, |_, _| None)
    }

    /// [`Self::import_toml`] where `refuse` can also refuse a key for an action (the host app's
    /// own keys, F49): those are reported in `rejected_reserved` with the given reason, like
    /// the keys this crate reserves.
    pub fn import_toml_with(
        &self,
        text: &str,
        refuse: impl Fn(Action, KeyCombo) -> Option<&'static str>,
    ) -> Result<ImportResult, KeysError> {
        let raw: RawKeysDoc =
            toml::from_str(text).map_err(|e| KeysError::Parse(e.message().to_owned()))?;
        if let Some(schema) = raw.schema
            && schema != SCHEMA
        {
            return Err(KeysError::UnsupportedSchema(schema));
        }

        let base = match raw.base {
            Some(ref b) => Preset::parse(b).ok_or_else(|| KeysError::UnknownBase(b.clone()))?,
            None => self.base(),
        };

        let mut km = Self::from_preset(base);
        let mut unknown_actions = Vec::new();
        let mut skipped_keys = Vec::new();
        let mut rejected_reserved = Vec::new();

        for entry in raw.bind {
            let Some(action) = Action::from_id(&entry.action) else {
                unknown_actions.push(entry.action);
                continue;
            };
            let mut parsed = Vec::with_capacity(entry.keys.len());
            for raw_key in entry.keys {
                match KeyCombo::parse(&raw_key) {
                    Ok(combo) => {
                        if let Some(reason) = is_reserved(combo).or_else(|| refuse(action, combo)) {
                            rejected_reserved.push(RejectedReserved {
                                action,
                                key: combo,
                                reason,
                            });
                        } else if !parsed.contains(&combo) {
                            parsed.push(combo);
                        }
                    }
                    Err(err) => {
                        skipped_keys.push(SkippedKey {
                            action,
                            raw_key,
                            reason: err.to_string(),
                        });
                    }
                }
            }
            km.set_keys_unchecked(action, parsed);
        }

        let collisions = km.all_collisions();
        let mut changes = Vec::new();
        for action in Action::ALL {
            let before = self.keys_for(action).to_vec();
            let after = km.keys_for(action).to_vec();
            if before != after {
                changes.push(ImportChange {
                    action,
                    before,
                    after,
                });
            }
        }

        Ok(ImportResult {
            keymap: km,
            unknown_actions,
            skipped_keys,
            rejected_reserved,
            collisions,
            changes,
        })
    }
}

/// Persistent storage handle for `keys.toml`.
#[derive(Clone, Debug)]
pub struct KeyStore {
    path: PathBuf,
}

impl KeyStore {
    /// Targets a specific `keys.toml` path (created on [`Self::save`]).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Resolves the default XDG path (`$XDG_CONFIG_HOME/norse-voice/keys.toml`).
    pub fn from_default_env() -> Option<Self> {
        default_path().map(Self::new)
    }

    /// File path managed by this store.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads `keys.toml` strictly. Returns `Ok(None)` if the file does not exist yet.
    pub fn load(&self) -> Result<Option<Keymap>, KeysError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Keymap::from_toml(&text).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(KeysError::Io(e)),
        }
    }

    /// Loads `keys.toml` or returns the default `"Norse Voice"` keymap when missing.
    pub fn load_or_default(&self) -> Result<Keymap, KeysError> {
        Ok(self.load()?.unwrap_or_default())
    }

    /// Writes `keymap` atomically to [`Self::path`] via a temporary file and `rename`.
    pub fn save(&self, keymap: &Keymap) -> Result<(), KeysError> {
        self.export_to(keymap, &self.path)
    }

    /// Exports `keymap` atomically as TOML to `dest`.
    pub fn export_to(&self, keymap: &Keymap, dest: &Path) -> Result<(), KeysError> {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let text = keymap.to_toml();
        write_atomic(dest, text.as_bytes())?;
        Ok(())
    }

    /// Imports TOML from `src` against `current`, returning skipped entries and changes.
    pub fn import_from(&self, current: &Keymap, src: &Path) -> Result<ImportResult, KeysError> {
        let text = std::fs::read_to_string(src)?;
        current.import_toml(&text)
    }
}

/// Writes `bytes` to `path` through a newly created temporary sibling file, synced and renamed.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static N: AtomicU32 = AtomicU32::new(0);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(tmp_name);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}
