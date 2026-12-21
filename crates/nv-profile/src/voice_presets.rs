//! Versioned voice DSP preset storage (`$XDG_CONFIG_HOME/norse-voice/voice-presets/`).
//!
//! Built on top of [`nv_dsp::Preset`] (the 8 built-in voice presets plus `Off`) and
//! [`nv_dsp::VoicePreset`] (`schema = 1`, physical units, clamped on read/write).
//!
//! * Built-in presets cannot be modified, renamed, or deleted, though they can be duplicated into
//!   new user presets.
//! * User presets are stored as `<dir>/<id>.toml`, written atomically through temporary files and
//!   never through symlinks.
//! * Deletions move the preset to `<dir>/.trash/` so user and agent deletions are reversible via
//!   [`VoicePresetStore::restore`] and [`VoicePresetStore::restore_latest`].

use crate::{config_subdir_from_env, same_name, write_atomic};
use nv_dsp::{ChainSettings, LoudnessTarget, PRESET_SCHEMA, Preset, PresetError, VoicePreset};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Current TOML schema version for stored voice presets.
pub const VOICE_PRESET_SCHEMA: u32 = PRESET_SCHEMA;

/// Subdirectory under `$XDG_CONFIG_HOME/norse-voice/` for user voice presets.
pub const VOICE_PRESETS_DIR_NAME: &str = "voice-presets";

/// Maximum length of a voice preset id in bytes (matches [`VoicePreset::valid_id`]).
pub const MAX_PRESET_ID_LEN: usize = 64;

/// Maximum length of a voice preset display name in Unicode scalar values.
pub const MAX_PRESET_NAME_LEN: usize = 64;

const TRASH_DIR_NAME: &str = ".trash";

static TRASH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Whether a preset comes from `nv-dsp` or from user storage on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetOrigin {
    /// One of the built-in presets in `nv-dsp` (`Off` or the 8 voice presets).
    BuiltIn(Preset),
    /// A user-created preset stored as TOML on disk.
    User,
}

/// A voice preset paired with its origin and optional on-disk path.
#[derive(Debug, Clone, PartialEq)]
pub struct VoicePresetEntry {
    pub origin: PresetOrigin,
    pub preset: VoicePreset,
    /// File path on disk for user presets (`None` for built-in presets).
    pub path: Option<PathBuf>,
}

impl VoicePresetEntry {
    /// True if this is a built-in `nv-dsp` preset.
    pub fn is_built_in(&self) -> bool {
        matches!(self.origin, PresetOrigin::BuiltIn(_))
    }

    /// True if this is a user-created preset on disk.
    pub fn is_user(&self) -> bool {
        matches!(self.origin, PresetOrigin::User)
    }

    /// Returns the built-in [`Preset`] variant if this is a built-in preset.
    pub fn built_in(&self) -> Option<Preset> {
        match self.origin {
            PresetOrigin::BuiltIn(p) => Some(p),
            PresetOrigin::User => None,
        }
    }

    /// The preset id (matches the TOML file stem for user presets).
    pub fn id(&self) -> &str {
        &self.preset.id
    }

    /// The preset display name.
    pub fn name(&self) -> &str {
        &self.preset.name
    }

    /// Short description of the sound style.
    pub fn style(&self) -> &str {
        &self.preset.style
    }

    /// Loudness target for meters and export checks.
    pub fn target(&self) -> LoudnessTarget {
        self.preset.target
    }

    /// Channel strip DSP settings.
    pub fn chain(&self) -> &ChainSettings {
        &self.preset.chain
    }

    fn from_built_in(preset: Preset) -> Self {
        Self {
            origin: PresetOrigin::BuiltIn(preset),
            preset: preset.to_voice_preset(),
            path: None,
        }
    }
}

/// A deleted user preset kept in the undo/trash folder until restored or purged.
#[derive(Debug, Clone, PartialEq)]
pub struct TrashedVoicePreset {
    /// Identifier of the entry in the trash list (pass to [`VoicePresetStore::restore`] or
    /// [`VoicePresetStore::purge_trashed`]).
    pub trash_id: String,
    pub preset: VoicePreset,
}

/// Result of importing a TOML preset, including any parameters clamped into range.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedVoicePreset {
    pub entry: VoicePresetEntry,
    /// Parameter ids (or `"target"`) that were clamped to valid ranges during import.
    pub clamped: Vec<&'static str>,
}

/// Result of scanning the user voice presets directory, including skipped damaged files.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanReport {
    pub user_presets: Vec<VoicePresetEntry>,
    pub skipped: Vec<(PathBuf, VoicePresetError)>,
}

/// Errors returned by voice preset validation and storage operations.
#[derive(Debug, Clone, PartialEq)]
pub enum VoicePresetError {
    /// Filesystem I/O failure.
    Io {
        kind: io::ErrorKind,
        message: String,
    },
    /// TOML parsing, schema version, or `nv-dsp` preset validation failure.
    Preset(PresetError),
    /// Invalid preset display name (empty, too long, or contains control characters).
    BadName(String),
    /// Invalid preset id (empty, too long, or characters outside `a-z`, `0-9`, `-`).
    BadId(String),
    /// Attempted to overwrite, modify, rename, or delete a built-in preset.
    BuiltInImmutable(String),
    /// A user preset with that id or name already exists.
    AlreadyExists(String),
    /// No preset with that id or name was found.
    NotFound(String),
    /// No trashed preset with that `trash_id` was found.
    TrashNotFound(String),
    /// The undo/trash list is empty.
    TrashEmpty,
}

impl fmt::Display for VoicePresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { message, .. } => write!(f, "could not access voice presets: {message}"),
            Self::Preset(e) => write!(f, "{e}"),
            Self::BadName(reason) => write!(f, "invalid voice preset name: {reason}"),
            Self::BadId(id) => write!(
                f,
                "invalid voice preset id {id:?}: must be 1 to {MAX_PRESET_ID_LEN} lower-case \
                 ASCII letters, digits, or '-'"
            ),
            Self::BuiltInImmutable(label) => {
                write!(
                    f,
                    "{label:?} is a built-in preset and cannot be changed or deleted; duplicate \
                     it to create your own copy"
                )
            }
            Self::AlreadyExists(label) => {
                write!(f, "a voice preset named {label:?} already exists")
            }
            Self::NotFound(label) => write!(f, "no voice preset named {label:?} was found"),
            Self::TrashNotFound(id) => {
                write!(f, "no deleted voice preset with trash id {id:?} was found")
            }
            Self::TrashEmpty => write!(f, "there are no deleted voice presets to restore"),
        }
    }
}

impl std::error::Error for VoicePresetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Preset(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for VoicePresetError {
    fn from(err: io::Error) -> Self {
        Self::Io {
            kind: err.kind(),
            message: err.to_string(),
        }
    }
}

impl From<PresetError> for VoicePresetError {
    fn from(err: PresetError) -> Self {
        Self::Preset(err)
    }
}

/// Resolves the voice presets folder from explicit `XDG_CONFIG_HOME` and `HOME` values.
///
/// Mirrors XDG Base Directory rules: non-empty `XDG_CONFIG_HOME` wins; otherwise non-empty `HOME`
/// gives `$HOME/.config/norse-voice/voice-presets`.
pub fn voice_presets_dir_from_env(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    config_subdir_from_env(xdg_config_home, home, VOICE_PRESETS_DIR_NAME)
}

/// The default voice presets folder: `$XDG_CONFIG_HOME/norse-voice/voice-presets`, else
/// `$HOME/.config/norse-voice/voice-presets`.
pub fn default_voice_presets_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    voice_presets_dir_from_env(xdg.as_deref(), home.as_deref())
}

/// True if `id` is reserved by one of `nv-dsp`'s built-in presets (`Off` or the 8 voices).
pub fn is_built_in_id(id: &str) -> bool {
    Preset::from_id(id).is_some()
}

/// True if `name` matches one of `nv-dsp`'s built-in preset names (ignoring case and outer spaces).
pub fn is_built_in_name(name: &str) -> bool {
    Preset::ALL.iter().any(|p| same_name(p.name(), name))
}

/// Sanitizes an arbitrary display name into a valid [`VoicePreset`] id.
///
/// Always satisfies [`VoicePreset::valid_id`]: 1 to 64 bytes of `[a-z0-9-]`, with no leading,
/// trailing, or consecutive `-`, and no path separators. Falls back to `"preset"` if nothing
/// alphanumeric remains.
pub fn sanitize_voice_preset_id(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true; // suppresses leading '-'

    for ch in name.trim().chars() {
        let mapped = transliterate_ascii(ch);
        if let Some(s) = mapped {
            for b in s.bytes() {
                if out.len() >= MAX_PRESET_ID_LEN {
                    break;
                }
                out.push(b as char);
            }
            last_dash = false;
        } else if ch.is_ascii_alphanumeric() {
            if out.len() >= MAX_PRESET_ID_LEN {
                break;
            }
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && out.len() < MAX_PRESET_ID_LEN {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= MAX_PRESET_ID_LEN {
            break;
        }
    }

    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "preset".to_string()
    } else {
        out
    }
}

fn transliterate_ascii(ch: char) -> Option<&'static str> {
    match ch {
        'æ' | 'Æ' => Some("ae"),
        'ø' | 'Ø' | 'ö' | 'Ö' | 'ó' | 'ò' | 'ô' | 'õ' | 'Ó' | 'Ò' | 'Ô' | 'Õ' => {
            Some("o")
        }
        'å' | 'Å' | 'ä' | 'Ä' | 'á' | 'à' | 'â' | 'ã' | 'Á' | 'À' | 'Â' | 'Ã' => {
            Some("a")
        }
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => Some("e"),
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => Some("i"),
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => Some("u"),
        'ñ' | 'Ñ' => Some("n"),
        'ç' | 'Ç' => Some("c"),
        'ß' => Some("ss"),
        _ => None,
    }
}

/// Validates and trims a voice preset display name.
pub fn validate_voice_preset_name(name: &str) -> Result<String, VoicePresetError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(VoicePresetError::BadName("name cannot be empty".into()));
    }
    if trimmed.chars().count() > MAX_PRESET_NAME_LEN {
        return Err(VoicePresetError::BadName(format!(
            "name cannot be longer than {MAX_PRESET_NAME_LEN} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(VoicePresetError::BadName(
            "name cannot contain control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Validates a user voice preset's schema, id, and display name, ensuring it does not collide with
/// built-in presets.
pub fn validate_user_voice_preset(preset: &VoicePreset) -> Result<(), VoicePresetError> {
    if preset.schema != VOICE_PRESET_SCHEMA {
        return Err(VoicePresetError::Preset(PresetError::Schema(preset.schema)));
    }
    if !VoicePreset::valid_id(&preset.id) {
        return Err(VoicePresetError::BadId(preset.id.clone()));
    }
    if is_built_in_id(&preset.id) {
        return Err(VoicePresetError::BuiltInImmutable(preset.id.clone()));
    }
    let trimmed = validate_voice_preset_name(&preset.name)?;
    if is_built_in_name(&trimmed) {
        return Err(VoicePresetError::BuiltInImmutable(trimmed));
    }
    Ok(())
}

/// Manages built-in and user-created voice presets in one directory.
#[derive(Clone, Debug)]
pub struct VoicePresetStore {
    dir: PathBuf,
}

impl VoicePresetStore {
    /// Creates a store backed by `dir` (the directory is created lazily when writing).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory holding user `<id>.toml` preset files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The undo/trash directory (`<dir>/.trash`).
    pub fn trash_dir(&self) -> PathBuf {
        self.dir.join(TRASH_DIR_NAME)
    }

    /// Lists the 8 built-in voice presets (`Preset::VOICES`) followed by all valid user presets
    /// sorted by name.
    pub fn list(&self) -> Vec<VoicePresetEntry> {
        let mut out: Vec<VoicePresetEntry> = Preset::VOICES
            .into_iter()
            .map(VoicePresetEntry::from_built_in)
            .collect();
        out.extend(self.list_user());
        out
    }

    /// Lists all built-in presets (`Off` + the 8 voices, `Preset::ALL`) followed by all valid user
    /// presets sorted by name.
    pub fn list_all(&self) -> Vec<VoicePresetEntry> {
        let mut out: Vec<VoicePresetEntry> = Preset::ALL
            .into_iter()
            .map(VoicePresetEntry::from_built_in)
            .collect();
        out.extend(self.list_user());
        out
    }

    /// Lists only user-created presets, sorted case-insensitively by name (then by id).
    pub fn list_user(&self) -> Vec<VoicePresetEntry> {
        self.scan_user().user_presets
    }

    /// Scans the directory and returns valid user presets alongside any `.toml` files that could
    /// not be loaded (e.g. corrupt TOML, newer schema, unknown keys, or reserved built-in ids).
    pub fn scan_user(&self) -> ScanReport {
        let Ok(read_dir) = std::fs::read_dir(&self.dir) else {
            return ScanReport {
                user_presets: Vec::new(),
                skipped: Vec::new(),
            };
        };

        let mut candidates: Vec<PathBuf> = read_dir
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "toml"))
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
            .map(|e| e.path())
            .collect();
        candidates.sort();

        let mut user_presets = Vec::new();
        let mut skipped = Vec::new();
        let mut seen_ids = HashSet::new();

        // Process canonical `<id>.toml` paths before non-canonical filenames if duplicates exist.
        let mut parsed_files = Vec::new();
        for path in candidates {
            match std::fs::read_to_string(&path) {
                Ok(text) => match VoicePreset::from_toml(&text) {
                    Ok(loaded) => {
                        if let Err(err) = validate_user_voice_preset(&loaded.preset) {
                            skipped.push((path, err));
                        } else {
                            parsed_files.push((path, loaded.preset));
                        }
                    }
                    Err(err) => skipped.push((path, VoicePresetError::Preset(err))),
                },
                Err(err) => skipped.push((path, VoicePresetError::from(err))),
            }
        }

        // Canonical `<id>.toml` files first so they win if someone duplicated a file manually.
        parsed_files.sort_by_key(|(path, preset)| {
            let stem = path.file_stem().and_then(OsStr::to_str);
            let is_canonical = stem == Some(preset.id.as_str());
            (!is_canonical, path.clone())
        });

        for (path, preset) in parsed_files {
            if !seen_ids.insert(preset.id.clone()) {
                skipped.push((path, VoicePresetError::AlreadyExists(preset.id)));
                continue;
            }
            user_presets.push(VoicePresetEntry {
                origin: PresetOrigin::User,
                preset,
                path: Some(path),
            });
        }

        user_presets.sort_by(|a, b| {
            a.preset
                .name
                .to_lowercase()
                .cmp(&b.preset.name.to_lowercase())
                .then_with(|| a.preset.id.cmp(&b.preset.id))
        });

        ScanReport {
            user_presets,
            skipped,
        }
    }

    /// Looks up a built-in (`Preset::ALL`) or user preset by exact id.
    pub fn get(&self, id: &str) -> Option<VoicePresetEntry> {
        if let Some(built_in) = Preset::from_id(id) {
            return Some(VoicePresetEntry::from_built_in(built_in));
        }
        self.list_user().into_iter().find(|e| e.preset.id == id)
    }

    /// Finds a built-in (`Preset::ALL`) or user preset by exact id, exact name, or unique
    /// case-and-whitespace-insensitive name ([`same_name`]).
    pub fn find(&self, id_or_name: &str) -> Option<VoicePresetEntry> {
        if let Some(entry) = self.get(id_or_name) {
            return Some(entry);
        }
        let all = self.list_all();
        if let Some(exact_name) = all.iter().find(|e| e.preset.name == id_or_name) {
            return Some(exact_name.clone());
        }
        let mut loose = all
            .into_iter()
            .filter(|e| same_name(&e.preset.name, id_or_name));
        match (loose.next(), loose.next()) {
            (Some(entry), None) => Some(entry),
            _ => None,
        }
    }

    /// True if any built-in or user preset matches `id_or_name` by id or [`same_name`].
    pub fn exists(&self, id_or_name: &str) -> bool {
        if is_built_in_id(id_or_name) || is_built_in_name(id_or_name) {
            return true;
        }
        self.list_user()
            .iter()
            .any(|e| e.preset.id == id_or_name || same_name(&e.preset.name, id_or_name))
    }

    /// Computes a valid, unused preset id derived from `base_name_or_id`.
    pub fn unique_id(&self, base_name_or_id: &str) -> String {
        let used: HashSet<String> = self.list_user().into_iter().map(|e| e.preset.id).collect();
        unique_id_excluding(base_name_or_id, &used)
    }

    /// Creates and saves a brand-new user preset.
    ///
    /// Refuses built-in names (`BuiltInImmutable`) and names that match an existing user preset
    /// (`AlreadyExists`). Values are clamped to valid DSP ranges when serialized.
    pub fn create(
        &self,
        name: &str,
        style: &str,
        target: LoudnessTarget,
        chain: ChainSettings,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        let clean_name = validate_voice_preset_name(name)?;
        if is_built_in_name(&clean_name) {
            return Err(VoicePresetError::BuiltInImmutable(clean_name));
        }
        let existing = self.list_user();
        if existing
            .iter()
            .any(|e| same_name(&e.preset.name, &clean_name))
        {
            return Err(VoicePresetError::AlreadyExists(clean_name));
        }
        let used: HashSet<String> = existing.iter().map(|e| e.preset.id.clone()).collect();
        let id = unique_id_excluding(&clean_name, &used);
        let preset = VoicePreset {
            schema: VOICE_PRESET_SCHEMA,
            id,
            name: clean_name,
            style: style.trim().to_string(),
            target,
            chain,
        };
        self.write_user_preset(&preset, None)
    }

    /// Saves a [`VoicePreset`] as a brand-new user preset without overwriting any existing preset.
    ///
    /// If `preset.id` is empty, a unique id is derived from `preset.name`.
    pub fn save_new(&self, mut preset: VoicePreset) -> Result<VoicePresetEntry, VoicePresetError> {
        let clean_name = validate_voice_preset_name(&preset.name)?;
        if is_built_in_name(&clean_name) {
            return Err(VoicePresetError::BuiltInImmutable(clean_name));
        }
        preset.name = clean_name;
        preset.schema = VOICE_PRESET_SCHEMA;

        let existing = self.list_user();
        if existing
            .iter()
            .any(|e| same_name(&e.preset.name, &preset.name))
        {
            return Err(VoicePresetError::AlreadyExists(preset.name));
        }
        if preset.id.is_empty() {
            let used: HashSet<String> = existing.iter().map(|e| e.preset.id.clone()).collect();
            preset.id = unique_id_excluding(&preset.name, &used);
        } else {
            validate_user_voice_preset(&preset)?;
            if existing.iter().any(|e| e.preset.id == preset.id) {
                return Err(VoicePresetError::AlreadyExists(preset.id));
            }
        }
        self.write_user_preset(&preset, None)
    }

    /// Saves a user preset, overwriting an existing user preset with the same `id` if present.
    ///
    /// Refuses built-in presets and refuses saving when `name` matches a different user preset.
    pub fn save(&self, mut preset: VoicePreset) -> Result<VoicePresetEntry, VoicePresetError> {
        let clean_name = validate_voice_preset_name(&preset.name)?;
        if is_built_in_name(&clean_name) {
            return Err(VoicePresetError::BuiltInImmutable(clean_name));
        }
        preset.name = clean_name;
        preset.schema = VOICE_PRESET_SCHEMA;

        let existing = self.list_user();
        if preset.id.is_empty() {
            let used: HashSet<String> = existing.iter().map(|e| e.preset.id.clone()).collect();
            preset.id = unique_id_excluding(&preset.name, &used);
        } else {
            validate_user_voice_preset(&preset)?;
        }

        if existing
            .iter()
            .any(|e| e.preset.id != preset.id && same_name(&e.preset.name, &preset.name))
        {
            return Err(VoicePresetError::AlreadyExists(preset.name));
        }

        let old_path = existing
            .iter()
            .find(|e| e.preset.id == preset.id)
            .and_then(|e| e.path.clone());
        self.write_user_preset(&preset, old_path.as_deref())
    }

    /// Updates an existing user preset identified by `preset.id`.
    ///
    /// Fails with [`VoicePresetError::NotFound`] if no user preset with `preset.id` exists.
    pub fn update(&self, mut preset: VoicePreset) -> Result<VoicePresetEntry, VoicePresetError> {
        if is_built_in_id(&preset.id) {
            return Err(VoicePresetError::BuiltInImmutable(preset.id));
        }
        let clean_name = validate_voice_preset_name(&preset.name)?;
        if is_built_in_name(&clean_name) {
            return Err(VoicePresetError::BuiltInImmutable(clean_name));
        }
        preset.name = clean_name;
        preset.schema = VOICE_PRESET_SCHEMA;
        validate_user_voice_preset(&preset)?;

        let existing = self.list_user();
        let Some(current) = existing.iter().find(|e| e.preset.id == preset.id) else {
            return Err(VoicePresetError::NotFound(preset.id));
        };
        if existing
            .iter()
            .any(|e| e.preset.id != preset.id && same_name(&e.preset.name, &preset.name))
        {
            return Err(VoicePresetError::AlreadyExists(preset.name));
        }

        self.write_user_preset(&preset, current.path.as_deref())
    }

    /// Updates the DSP chain (and optionally loudness target) of an existing user preset.
    pub fn update_settings(
        &self,
        id_or_name: &str,
        target: Option<LoudnessTarget>,
        chain: ChainSettings,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        let entry = self.require_mutable_user_entry(id_or_name)?;
        let mut updated = entry.preset;
        if let Some(t) = target {
            updated.target = t;
        }
        updated.chain = chain;
        self.write_user_preset(&updated, entry.path.as_deref())
    }

    /// Copies any built-in or user preset into a new user preset.
    ///
    /// When `new_name` is `None`, generates `"<Source Name> copy"`, `"<Source Name> copy 2"`, etc.
    pub fn duplicate(
        &self,
        source_id_or_name: &str,
        new_name: Option<&str>,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        let Some(source) = self.find(source_id_or_name) else {
            return Err(VoicePresetError::NotFound(source_id_or_name.to_string()));
        };

        let existing = self.list_user();
        let target_name = match new_name {
            Some(name) => {
                let clean = validate_voice_preset_name(name)?;
                if is_built_in_name(&clean) {
                    return Err(VoicePresetError::BuiltInImmutable(clean));
                }
                if existing.iter().any(|e| same_name(&e.preset.name, &clean)) {
                    return Err(VoicePresetError::AlreadyExists(clean));
                }
                clean
            }
            None => next_suffixed_name(&source.preset.name, "copy", &existing),
        };

        let used: HashSet<String> = existing.iter().map(|e| e.preset.id.clone()).collect();
        let id = unique_id_excluding(&target_name, &used);
        let copy = VoicePreset {
            schema: VOICE_PRESET_SCHEMA,
            id,
            name: target_name,
            style: source.preset.style,
            target: source.preset.target,
            chain: source.preset.chain,
        };
        self.write_user_preset(&copy, None)
    }

    /// Renames an existing user preset (and updates its id and filename to match the new name).
    pub fn rename(
        &self,
        id_or_name: &str,
        new_name: &str,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        let entry = self.require_mutable_user_entry(id_or_name)?;
        let clean_name = validate_voice_preset_name(new_name)?;
        if is_built_in_name(&clean_name) {
            return Err(VoicePresetError::BuiltInImmutable(clean_name));
        }

        let existing = self.list_user();
        if existing
            .iter()
            .any(|e| e.preset.id != entry.preset.id && same_name(&e.preset.name, &clean_name))
        {
            return Err(VoicePresetError::AlreadyExists(clean_name));
        }

        let other_ids: HashSet<String> = existing
            .iter()
            .filter(|e| e.preset.id != entry.preset.id)
            .map(|e| e.preset.id.clone())
            .collect();
        let desired_base = sanitize_voice_preset_id(&clean_name);
        let new_id = if desired_base == entry.preset.id {
            entry.preset.id.clone()
        } else {
            unique_id_excluding(&clean_name, &other_ids)
        };

        let mut renamed = entry.preset;
        renamed.id = new_id;
        renamed.name = clean_name;
        self.write_user_preset(&renamed, entry.path.as_deref())
    }

    /// Soft-deletes a user preset by moving it into the undo/trash folder.
    ///
    /// Built-in presets cannot be deleted (`BuiltInImmutable`). Returns [`TrashedVoicePreset`]
    /// whose `trash_id` can be passed to [`Self::restore`] or [`Self::purge_trashed`].
    pub fn delete(&self, id_or_name: &str) -> Result<TrashedVoicePreset, VoicePresetError> {
        let entry = self.require_mutable_user_entry(id_or_name)?;
        let src_path = entry
            .path
            .as_deref()
            .ok_or_else(|| VoicePresetError::NotFound(id_or_name.to_string()))?;

        let meta = std::fs::symlink_metadata(src_path)?;
        if !meta.is_file() {
            return Err(VoicePresetError::NotFound(id_or_name.to_string()));
        }

        let trash_dir = self.trash_dir();
        std::fs::create_dir_all(&trash_dir)?;
        let trash_id = self.allocate_trash_id(&entry.preset.id);
        let dest_path = trash_dir.join(format!("{trash_id}.toml"));

        let normalized = entry.preset.to_toml();
        write_atomic(&dest_path, normalized.as_bytes())?;
        std::fs::remove_file(src_path)?;

        let loaded = VoicePreset::from_toml(&normalized)?;
        Ok(TrashedVoicePreset {
            trash_id,
            preset: loaded.preset,
        })
    }

    /// Lists deleted presets in the undo/trash folder, newest deleted first.
    pub fn list_trash(&self) -> Vec<TrashedVoicePreset> {
        let trash_dir = self.trash_dir();
        let Ok(read_dir) = std::fs::read_dir(&trash_dir) else {
            return Vec::new();
        };

        let mut entries = Vec::new();
        for item in read_dir.filter_map(Result::ok) {
            let path = item.path();
            if path.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            if !item.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let Some(trash_id) = path.file_stem().and_then(OsStr::to_str).map(str::to_owned) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(loaded) = VoicePreset::from_toml(&text) else {
                continue;
            };
            entries.push(TrashedVoicePreset {
                trash_id,
                preset: loaded.preset,
            });
        }

        // Trash ids are zero-padded `<seq:010>_<id>`, so descending order is newest first.
        entries.sort_by(|a, b| b.trash_id.cmp(&a.trash_id));
        entries
    }

    /// Restores a deleted preset from the undo/trash list back to its original id and name.
    ///
    /// Fails with [`VoicePresetError::AlreadyExists`] (without removing the trash entry) if an
    /// active preset with the same id or name was created after deletion. Use [`Self::restore_as`]
    /// to disambiguate on conflict.
    pub fn restore(&self, trash_id: &str) -> Result<VoicePresetEntry, VoicePresetError> {
        let (trash_path, preset) = self.read_trash_entry(trash_id)?;
        validate_user_voice_preset(&preset)?;

        let existing = self.list_user();
        if existing
            .iter()
            .any(|e| e.preset.id == preset.id || same_name(&e.preset.name, &preset.name))
        {
            return Err(VoicePresetError::AlreadyExists(preset.name));
        }

        let entry = self.write_user_preset(&preset, None)?;
        std::fs::remove_file(trash_path)?;
        Ok(entry)
    }

    /// Restores a deleted preset, using `new_name` if supplied or automatically choosing a
    /// non-conflicting `"<name> (restored)"` name if the original name/id is now taken.
    pub fn restore_as(
        &self,
        trash_id: &str,
        new_name: Option<&str>,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        let (trash_path, mut preset) = self.read_trash_entry(trash_id)?;
        let existing = self.list_user();

        match new_name {
            Some(name) => {
                let clean = validate_voice_preset_name(name)?;
                if is_built_in_name(&clean) {
                    return Err(VoicePresetError::BuiltInImmutable(clean));
                }
                if existing.iter().any(|e| same_name(&e.preset.name, &clean)) {
                    return Err(VoicePresetError::AlreadyExists(clean));
                }
                let used: HashSet<String> = existing.iter().map(|e| e.preset.id.clone()).collect();
                preset.id = unique_id_excluding(&clean, &used);
                preset.name = clean;
            }
            None => {
                let conflict = is_built_in_id(&preset.id)
                    || is_built_in_name(&preset.name)
                    || existing.iter().any(|e| {
                        e.preset.id == preset.id || same_name(&e.preset.name, &preset.name)
                    });
                if conflict {
                    let disambiguated = next_suffixed_name(&preset.name, "restored", &existing);
                    let used: HashSet<String> =
                        existing.iter().map(|e| e.preset.id.clone()).collect();
                    preset.id = unique_id_excluding(&disambiguated, &used);
                    preset.name = disambiguated;
                }
            }
        }

        preset.schema = VOICE_PRESET_SCHEMA;
        let entry = self.write_user_preset(&preset, None)?;
        std::fs::remove_file(trash_path)?;
        Ok(entry)
    }

    /// Restores the most recently deleted preset from the undo/trash list.
    pub fn restore_latest(&self) -> Result<VoicePresetEntry, VoicePresetError> {
        let Some(latest) = self.list_trash().into_iter().next() else {
            return Err(VoicePresetError::TrashEmpty);
        };
        self.restore(&latest.trash_id)
    }

    /// Permanently removes one entry from the undo/trash folder. Returns `false` if not found.
    pub fn purge_trashed(&self, trash_id: &str) -> Result<bool, VoicePresetError> {
        if !is_safe_trash_id(trash_id) {
            return Ok(false);
        }
        let path = self.trash_dir().join(format!("{trash_id}.toml"));
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
                std::fs::remove_file(path)?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Permanently removes all entries in the undo/trash folder and returns how many were removed.
    pub fn empty_trash(&self) -> Result<usize, VoicePresetError> {
        let trash_dir = self.trash_dir();
        let read_dir = match std::fs::read_dir(&trash_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };

        let mut removed = 0;
        for item in read_dir.filter_map(Result::ok) {
            let path = item.path();
            if path.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&path)
                && (meta.is_file() || meta.file_type().is_symlink())
            {
                std::fs::remove_file(&path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Exports any built-in or user preset as versioned TOML (`schema = 1`).
    pub fn export_toml(&self, id_or_name: &str) -> Result<String, VoicePresetError> {
        let Some(entry) = self.find(id_or_name) else {
            return Err(VoicePresetError::NotFound(id_or_name.to_string()));
        };
        Ok(entry.preset.to_toml())
    }

    /// Exports any built-in or user preset atomically to `dest`.
    pub fn export_to_file(&self, id_or_name: &str, dest: &Path) -> Result<(), VoicePresetError> {
        if let Ok(meta) = std::fs::symlink_metadata(dest)
            && meta.file_type().is_symlink()
        {
            return Err(VoicePresetError::Io {
                kind: io::ErrorKind::InvalidInput,
                message: format!("refusing to write through symbolic link {}", dest.display()),
            });
        }
        let toml_text = self.export_toml(id_or_name)?;
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        write_atomic(dest, toml_text.as_bytes())?;
        Ok(())
    }

    /// Imports a preset from TOML text without overwriting any built-in or existing user preset.
    pub fn import_toml(&self, toml_text: &str) -> Result<ImportedVoicePreset, VoicePresetError> {
        let mut loaded = VoicePreset::from_toml(toml_text)?;
        loaded.preset.name = validate_voice_preset_name(&loaded.preset.name)?;
        validate_user_voice_preset(&loaded.preset)?;

        let existing = self.list_user();
        if existing.iter().any(|e| {
            e.preset.id == loaded.preset.id || same_name(&e.preset.name, &loaded.preset.name)
        }) {
            return Err(VoicePresetError::AlreadyExists(loaded.preset.name));
        }

        let entry = self.write_user_preset(&loaded.preset, None)?;
        Ok(ImportedVoicePreset {
            entry,
            clamped: loaded.clamped,
        })
    }

    /// Imports a preset from TOML text, optionally renaming it or auto-disambiguating collisions.
    pub fn import_toml_as(
        &self,
        toml_text: &str,
        new_name: Option<&str>,
    ) -> Result<ImportedVoicePreset, VoicePresetError> {
        let mut loaded = VoicePreset::from_toml(toml_text)?;
        let existing = self.list_user();

        match new_name {
            Some(name) => {
                let clean = validate_voice_preset_name(name)?;
                if is_built_in_name(&clean) {
                    return Err(VoicePresetError::BuiltInImmutable(clean));
                }
                if existing.iter().any(|e| same_name(&e.preset.name, &clean)) {
                    return Err(VoicePresetError::AlreadyExists(clean));
                }
                let used: HashSet<String> = existing.iter().map(|e| e.preset.id.clone()).collect();
                loaded.preset.id = unique_id_excluding(&clean, &used);
                loaded.preset.name = clean;
            }
            None => {
                let clean = validate_voice_preset_name(&loaded.preset.name)?;
                let name_taken = is_built_in_name(&clean)
                    || existing.iter().any(|e| same_name(&e.preset.name, &clean));
                let final_name = if name_taken {
                    next_suffixed_name(&clean, "imported", &existing)
                } else {
                    clean
                };
                let id_taken = is_built_in_id(&loaded.preset.id)
                    || existing.iter().any(|e| e.preset.id == loaded.preset.id);
                if name_taken || id_taken {
                    let used: HashSet<String> =
                        existing.iter().map(|e| e.preset.id.clone()).collect();
                    loaded.preset.id = unique_id_excluding(&final_name, &used);
                }
                loaded.preset.name = final_name;
            }
        }

        let entry = self.write_user_preset(&loaded.preset, None)?;
        Ok(ImportedVoicePreset {
            entry,
            clamped: loaded.clamped,
        })
    }

    /// Imports a preset from a `.toml` file on disk.
    pub fn import_from_file(&self, src: &Path) -> Result<ImportedVoicePreset, VoicePresetError> {
        let text = std::fs::read_to_string(src)?;
        self.import_toml(&text)
    }

    fn require_mutable_user_entry(
        &self,
        id_or_name: &str,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        let Some(entry) = self.find(id_or_name) else {
            return Err(VoicePresetError::NotFound(id_or_name.to_string()));
        };
        if entry.is_built_in() {
            return Err(VoicePresetError::BuiltInImmutable(entry.preset.name));
        }
        Ok(entry)
    }

    fn write_user_preset(
        &self,
        preset: &VoicePreset,
        previous_path: Option<&Path>,
    ) -> Result<VoicePresetEntry, VoicePresetError> {
        validate_user_voice_preset(preset)?;
        std::fs::create_dir_all(&self.dir)?;

        let dest = self.safe_target_path(&preset.id, previous_path)?;
        let toml_text = preset.to_toml();
        write_atomic(&dest, toml_text.as_bytes())?;

        if let Some(old) = previous_path
            && old != dest
            && std::fs::symlink_metadata(old).is_ok_and(|m| m.is_file())
        {
            std::fs::remove_file(old)?;
        }

        let loaded = VoicePreset::from_toml(&toml_text)?;
        Ok(VoicePresetEntry {
            origin: PresetOrigin::User,
            preset: loaded.preset,
            path: Some(dest),
        })
    }

    /// Picks `<dir>/<id>.toml` unless that path is a symlink or occupied by another preset.
    fn safe_target_path(
        &self,
        id: &str,
        previous_path: Option<&Path>,
    ) -> Result<PathBuf, VoicePresetError> {
        let primary = self.dir.join(format!("{id}.toml"));
        match std::fs::symlink_metadata(&primary) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(primary),
            Err(e) => Err(e.into()),
            Ok(meta) if meta.file_type().is_symlink() => Err(VoicePresetError::Io {
                kind: io::ErrorKind::InvalidInput,
                message: format!(
                    "refusing to write through symbolic link {}",
                    primary.display()
                ),
            }),
            Ok(meta) if meta.is_file() => {
                if previous_path == Some(primary.as_path()) {
                    return Ok(primary);
                }
                let owner_id = std::fs::read_to_string(&primary)
                    .ok()
                    .and_then(|t| VoicePreset::from_toml(&t).ok())
                    .map(|l| l.preset.id);
                if owner_id.as_deref() == Some(id) {
                    Ok(primary)
                } else {
                    Err(VoicePresetError::AlreadyExists(id.to_string()))
                }
            }
            Ok(_) => Err(VoicePresetError::Io {
                kind: io::ErrorKind::InvalidInput,
                message: format!("{} is not a regular file", primary.display()),
            }),
        }
    }

    fn allocate_trash_id(&self, preset_id: &str) -> String {
        let max_on_disk = std::fs::read_dir(self.trash_dir())
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|e| {
                let stem = e.path().file_stem()?.to_str()?.to_owned();
                stem.split('_').next()?.parse::<u64>().ok()
            })
            .max()
            .unwrap_or(0);

        let mut seq = TRASH_SEQ
            .fetch_add(1, Ordering::Relaxed)
            .max(max_on_disk + 1);
        loop {
            let candidate = format!("{seq:010}_{preset_id}");
            let path = self.trash_dir().join(format!("{candidate}.toml"));
            if std::fs::symlink_metadata(&path).is_err() {
                TRASH_SEQ.fetch_max(seq + 1, Ordering::Relaxed);
                return candidate;
            }
            seq += 1;
        }
    }

    fn read_trash_entry(&self, trash_id: &str) -> Result<(PathBuf, VoicePreset), VoicePresetError> {
        if !is_safe_trash_id(trash_id) {
            return Err(VoicePresetError::TrashNotFound(trash_id.to_string()));
        }
        let path = self.trash_dir().join(format!("{trash_id}.toml"));
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(VoicePresetError::TrashNotFound(trash_id.to_string()));
            }
            Err(e) => return Err(e.into()),
        };
        if !meta.is_file() {
            return Err(VoicePresetError::TrashNotFound(trash_id.to_string()));
        }
        let text = std::fs::read_to_string(&path)?;
        let loaded = VoicePreset::from_toml(&text)?;
        Ok((path, loaded.preset))
    }
}

fn is_safe_trash_id(trash_id: &str) -> bool {
    !trash_id.is_empty()
        && trash_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn unique_id_excluding(base_name_or_id: &str, used_ids: &HashSet<String>) -> String {
    let base = sanitize_voice_preset_id(base_name_or_id);
    if !is_built_in_id(&base) && !used_ids.contains(&base) {
        return base;
    }
    for n in 2u32.. {
        let suffix = format!("-{n}");
        let max_prefix = MAX_PRESET_ID_LEN.saturating_sub(suffix.len());
        let mut prefix = base[..base.len().min(max_prefix)].trim_end_matches('-');
        if prefix.is_empty() {
            prefix = "p";
        }
        let candidate = format!("{prefix}{suffix}");
        if !is_built_in_id(&candidate) && !used_ids.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("an unused numeric suffix always exists")
}

fn next_suffixed_name(base: &str, tag: &str, existing: &[VoicePresetEntry]) -> String {
    let trimmed = base.trim();
    let base_tag = format!(" {tag}");
    let first = truncate_with_suffix(trimmed, &base_tag);
    if !is_built_in_name(&first) && !existing.iter().any(|e| same_name(&e.preset.name, &first)) {
        return first;
    }
    for n in 2u32.. {
        let suffix = format!(" {tag} {n}");
        let candidate = truncate_with_suffix(trimmed, &suffix);
        if !is_built_in_name(&candidate)
            && !existing
                .iter()
                .any(|e| same_name(&e.preset.name, &candidate))
        {
            return candidate;
        }
    }
    unreachable!("an unused numbered name always exists")
}

fn truncate_with_suffix(base: &str, suffix: &str) -> String {
    let suffix_len = suffix.chars().count();
    let max_base = MAX_PRESET_NAME_LEN.saturating_sub(suffix_len);
    let prefix: String = base.chars().take(max_base).collect();
    let trimmed = prefix.trim_end();
    if trimmed.is_empty() {
        suffix.trim_start().to_string()
    } else {
        format!("{trimmed}{suffix}")
    }
}
