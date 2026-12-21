//! Script import and atomic sidecar persistence alongside a take directory (`take.toml`).
//!
//! Saves the original `.txt` or `.md` script (`script.txt` / `script.md`) together with
//! `script-sidecar.toml` (parse options, metadata, and [`TakeStore`]) atomically via temporary
//! files, `sync_data`, and `rename`, matching `nv_record::Journal` and `nv_record::EditList`.

use crate::error::{Result, ScriptError};
use crate::journal::{extract_line_markers, reconstruct_take_store};
use crate::model::{ParseOptions, Script, ScriptFormat};
use crate::parser::parse;
use crate::takes::{DEFAULT_RELINK_THRESHOLD, MIN_READING_FRAMES, RelinkReport, TakeStore};
use nv_record::Journal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// Sidecar metadata and line-takes file stored beside `take.toml`.
pub const SCRIPT_SIDECAR_FILE: &str = "script-sidecar.toml";
pub(crate) const SCRIPT_SIDECAR_TMP_FILE: &str = "script-sidecar.toml.tmp";

/// Preserved plain-text script filename inside a take directory.
pub const SCRIPT_TEXT_FILE: &str = "script.txt";
pub(crate) const SCRIPT_TEXT_TMP_FILE: &str = "script.txt.tmp";

/// Preserved Markdown script filename inside a take directory.
pub const SCRIPT_MARKDOWN_FILE: &str = "script.md";
pub(crate) const SCRIPT_MARKDOWN_TMP_FILE: &str = "script.md.tmp";

/// Current schema version of `script-sidecar.toml`.
pub const SCRIPT_SIDECAR_SCHEMA: u32 = 1;

/// Returns the canonical script filename (`script.txt` or `script.md`) for `format`.
pub fn sidecar_script_file_name(format: ScriptFormat) -> &'static str {
    match format {
        ScriptFormat::PlainText => SCRIPT_TEXT_FILE,
        ScriptFormat::Markdown => SCRIPT_MARKDOWN_FILE,
    }
}

fn sidecar_script_tmp_name(format: ScriptFormat) -> &'static str {
    match format {
        ScriptFormat::PlainText => SCRIPT_TEXT_TMP_FILE,
        ScriptFormat::Markdown => SCRIPT_MARKDOWN_TMP_FILE,
    }
}

fn opposite_script_file_name(format: ScriptFormat) -> &'static str {
    match format {
        ScriptFormat::PlainText => SCRIPT_MARKDOWN_FILE,
        ScriptFormat::Markdown => SCRIPT_TEXT_FILE,
    }
}

/// Returns `true` when `take_dir` contains a `script-sidecar.toml` file.
pub fn has_script_sidecar(take_dir: &Path) -> bool {
    take_dir.join(SCRIPT_SIDECAR_FILE).is_file()
}

/// Removes any script sidecar files (`script-sidecar.toml`, `script.txt`, `script.md`, and
/// leftover `.tmp` files) from `take_dir`.
pub fn remove_script_sidecar(take_dir: &Path) -> Result<()> {
    for name in [
        SCRIPT_SIDECAR_FILE,
        SCRIPT_SIDECAR_TMP_FILE,
        SCRIPT_TEXT_FILE,
        SCRIPT_TEXT_TMP_FILE,
        SCRIPT_MARKDOWN_FILE,
        SCRIPT_MARKDOWN_TMP_FILE,
    ] {
        let p = take_dir.join(name);
        if p.exists() {
            fs::remove_file(p)?;
        }
    }
    Ok(())
}

/// On-disk TOML representation of `script-sidecar.toml`.
#[derive(Debug, Serialize, Deserialize)]
struct SidecarFile {
    schema: u32,
    script_file: String,
    #[serde(default)]
    options: ParseOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_name: Option<String>,
    #[serde(default)]
    takes: TakeStore,
}

/// Complete script + line-takes sidecar state associated with a take directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptSidecar {
    /// Original raw UTF-8 script source (`.txt` or `.md`).
    pub raw_text: String,
    /// Parse options used to derive `script` (including [`ScriptFormat`]).
    pub options: ParseOptions,
    /// Optional script title (first heading, imported filename stem, or explicit title).
    pub title: Option<String>,
    /// Optional original imported filename (basename only, never a full path).
    pub source_name: Option<String>,
    /// Parsed teleprompter script matching `raw_text` and `options`.
    pub script: Script,
    /// Per-line recorded takes and selections.
    pub take_store: TakeStore,
}

/// The chosen take of one script line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChosenLine {
    /// 1-based line number in the script.
    pub number: usize,
    /// First raw frame of the chosen take.
    pub from: u64,
    /// Its end.
    pub to: u64,
    /// The line's spoken text.
    pub text: String,
}

impl ScriptSidecar {
    /// Where the script's headings start in the recording: raw frame and title, in recording
    /// order. A heading starts where its first line was first read; one nobody read is left out,
    /// and the first one starts at 0 when nothing was read before it. Empty without headings.
    pub fn section_starts(&self) -> Vec<(u64, String)> {
        let mut firsts: BTreeMap<Option<usize>, (u64, String)> = BTreeMap::new();
        for line in &self.script.lines {
            let Some(group) = self.take_store.get(&line.id) else {
                continue;
            };
            let first = group.takes.iter().filter(|t| t.is_usable());
            if let Some(from) = first.map(|t| t.from).min() {
                let title = line.section.clone().unwrap_or_default();
                let entry = firsts.entry(line.section_index).or_insert((from, title));
                entry.0 = entry.0.min(from);
            }
        }
        let mut starts: Vec<(Option<usize>, u64, String)> = firsts
            .into_iter()
            .map(|(section, (from, title))| (section, from, title))
            .collect();
        starts.sort_by_key(|s| s.1);
        if let Some(first) = starts.first_mut() {
            first.1 = 0;
        }
        starts
            .into_iter()
            .filter(|(section, _, _)| section.is_some())
            .map(|(_, from, title)| (from, title))
            .collect()
    }

    /// The chosen take of every line that was read, in script order. A line only passed on the way
    /// to another ([`crate::takes::MIN_READING_FRAMES`]) is left out.
    pub fn chosen_lines(&self) -> Vec<ChosenLine> {
        self.script
            .lines
            .iter()
            .filter_map(|line| {
                let take = self.take_store.get(&line.id)?.selected_take()?;
                let read = take.is_usable() && take.frame_len() >= MIN_READING_FRAMES;
                read.then(|| ChosenLine {
                    number: line.number(),
                    from: take.from,
                    to: take.to,
                    text: line.text.clone(),
                })
            })
            .collect()
    }

    /// Builds a sidecar from raw UTF-8 script text and [`ParseOptions`].
    pub fn from_text(raw_text: impl Into<String>, options: ParseOptions) -> Self {
        Self::from_text_with_title(raw_text, options, None)
    }

    /// Builds a sidecar from raw UTF-8 script text, [`ParseOptions`], and an optional title.
    pub fn from_text_with_title(
        raw_text: impl Into<String>,
        options: ParseOptions,
        title: Option<String>,
    ) -> Self {
        let raw_text = raw_text.into();
        let normalized_options = normalize_options(options);
        let script = parse(&raw_text, normalized_options);
        let title = title
            .filter(|t| !t.trim().is_empty())
            .or_else(|| script.sections.first().map(|s| s.title.clone()));
        Self {
            raw_text,
            options: normalized_options,
            title,
            source_name: None,
            script,
            take_store: TakeStore::new(),
        }
    }

    /// Reads and parses a `.txt` or `.md` script file into a [`ScriptSidecar`], inferring
    /// [`ScriptFormat`] from the file extension.
    pub fn from_file(path: &Path) -> Result<Self> {
        let options = ParseOptions {
            format: ScriptFormat::from_path(path),
            ..ParseOptions::default()
        };
        Self::from_file_with(path, options)
    }

    /// Reads and parses a script file into a [`ScriptSidecar`] with explicit [`ParseOptions`].
    pub fn from_file_with(path: &Path, options: ParseOptions) -> Result<Self> {
        let raw_text = fs::read_to_string(path)?;
        let normalized_options = normalize_options(options);
        let script = parse(&raw_text, normalized_options);
        let source_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = script
            .sections
            .first()
            .map(|s| s.title.clone())
            .or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        Ok(Self {
            raw_text,
            options: normalized_options,
            title,
            source_name,
            script,
            take_store: TakeStore::new(),
        })
    }

    /// Imports a `.txt` or `.md` file from `source_path` and saves it atomically into
    /// `take_dir` beside `take.toml`.
    pub fn import_file_into_take_dir(source_path: &Path, take_dir: &Path) -> Result<Self> {
        let sidecar = Self::from_file(source_path)?;
        sidecar.save_to_take_dir(take_dir)?;
        Ok(sidecar)
    }

    /// Imports a script file with explicit [`ParseOptions`] and saves it atomically into
    /// `take_dir`.
    pub fn import_file_into_take_dir_with(
        source_path: &Path,
        take_dir: &Path,
        options: ParseOptions,
    ) -> Result<Self> {
        let sidecar = Self::from_file_with(source_path, options)?;
        sidecar.save_to_take_dir(take_dir)?;
        Ok(sidecar)
    }

    /// Imports raw script text and saves it atomically into `take_dir`.
    pub fn import_text_into_take_dir(
        raw_text: impl Into<String>,
        options: ParseOptions,
        title: Option<String>,
        take_dir: &Path,
    ) -> Result<Self> {
        let sidecar = Self::from_text_with_title(raw_text, options, title);
        sidecar.save_to_take_dir(take_dir)?;
        Ok(sidecar)
    }

    /// Returns the script filename (`script.txt` or `script.md`) used in the take directory.
    pub fn script_file_name(&self) -> &'static str {
        sidecar_script_file_name(self.options.format)
    }

    /// Saves the raw script (`script.txt` or `script.md`) and `script-sidecar.toml` atomically
    /// into `take_dir`.
    pub fn save_to_take_dir(&self, take_dir: &Path) -> Result<()> {
        fs::create_dir_all(take_dir)?;
        let script_file = self.script_file_name();
        let script_tmp = sidecar_script_tmp_name(self.options.format);

        // Write the script body first so `script-sidecar.toml` never points to a missing file.
        write_atomic(take_dir, script_file, script_tmp, self.raw_text.as_bytes())?;
        self.write_sidecar_toml(take_dir, script_file)?;

        let old_other = take_dir.join(opposite_script_file_name(self.options.format));
        if old_other.exists() {
            fs::remove_file(old_other)?;
        }
        Ok(())
    }

    /// Atomically updates `script-sidecar.toml` (for example after recording or selecting line
    /// takes). Falls back to [`Self::save_to_take_dir`] if the raw script file is not yet on disk.
    pub fn save_takes_to_take_dir(&self, take_dir: &Path) -> Result<()> {
        let script_file = self.script_file_name();
        if !take_dir.join(script_file).is_file() {
            return self.save_to_take_dir(take_dir);
        }
        self.write_sidecar_toml(take_dir, script_file)
    }

    fn write_sidecar_toml(&self, take_dir: &Path, script_file: &str) -> Result<()> {
        let payload = SidecarFile {
            schema: SCRIPT_SIDECAR_SCHEMA,
            script_file: script_file.to_owned(),
            options: normalize_options(self.options),
            title: self.title.clone(),
            source_name: self.source_name.clone(),
            takes: self.take_store.clone(),
        };
        let toml_text = toml::to_string_pretty(&payload).map_err(|e| {
            ScriptError::Invalid(format!("failed to serialize script sidecar: {e}"))
        })?;
        write_atomic(
            take_dir,
            SCRIPT_SIDECAR_FILE,
            SCRIPT_SIDECAR_TMP_FILE,
            toml_text.as_bytes(),
        )
    }

    /// Loads `script-sidecar.toml` and its associated `script.txt` / `script.md` from `take_dir`,
    /// re-parsing `Script` with the saved [`ParseOptions`] and restoring `TakeStore`.
    pub fn load_from_take_dir(take_dir: &Path) -> Result<Self> {
        let sidecar_path = take_dir.join(SCRIPT_SIDECAR_FILE);
        let toml_text = fs::read_to_string(&sidecar_path)?;
        let file: SidecarFile = toml::from_str(&toml_text)
            .map_err(|e| ScriptError::Invalid(format!("invalid script sidecar TOML: {e}")))?;

        if file.schema != SCRIPT_SIDECAR_SCHEMA {
            return Err(ScriptError::Invalid(format!(
                "unsupported script sidecar schema version {} (expected {})",
                file.schema, SCRIPT_SIDECAR_SCHEMA
            )));
        }
        validate_script_file_name(&file.script_file)?;

        let raw_text = fs::read_to_string(take_dir.join(&file.script_file))?;
        let options = normalize_options(file.options);
        let script = parse(&raw_text, options);

        Ok(Self {
            raw_text,
            options,
            title: file.title,
            source_name: file.source_name,
            script,
            take_store: file.takes,
        })
    }

    /// Loads the sidecar from `take_dir`, and if `take_store` has no tracked or orphaned takes
    /// yet while `journal` contains script line markers, reconstructs `take_store` from `journal`.
    pub fn load_from_take_dir_with_journal(
        take_dir: &Path,
        journal: &Journal,
        total_frames: Option<u64>,
    ) -> Result<Self> {
        let mut sidecar = Self::load_from_take_dir(take_dir)?;
        let store_empty =
            sidecar.take_store.iter().next().is_none() && sidecar.take_store.orphaned().is_empty();
        if store_empty && !extract_line_markers(journal).is_empty() {
            sidecar.rebuild_takes_from_journal(journal, total_frames);
        }
        Ok(sidecar)
    }

    /// Replaces the script text/options, re-parses `self.script`, and re-links existing takes in
    /// `self.take_store` using [`DEFAULT_RELINK_THRESHOLD`].
    pub fn update_script(
        &mut self,
        raw_text: impl Into<String>,
        options: ParseOptions,
    ) -> RelinkReport {
        let old_script = std::mem::take(&mut self.script);
        self.raw_text = raw_text.into();
        self.options = normalize_options(options);
        self.script = parse(&self.raw_text, self.options);
        if self.title.is_none() {
            self.title = self.script.sections.first().map(|s| s.title.clone());
        }
        self.take_store
            .relink_to_script(&self.script, Some(&old_script), DEFAULT_RELINK_THRESHOLD)
    }

    /// Rebuilds `self.take_store` from script markers inside `journal` and `self.script`.
    pub fn rebuild_takes_from_journal(&mut self, journal: &Journal, total_frames: Option<u64>) {
        self.take_store = reconstruct_take_store(journal, Some(&self.script), total_frames);
    }
}

fn normalize_options(mut options: ParseOptions) -> ParseOptions {
    options.max_row_words = options.max_row_words.max(1);
    options
}

fn validate_script_file_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
        return Err(ScriptError::Invalid(format!(
            "invalid script_file name in sidecar: {name:?}"
        )));
    }
    Ok(())
}

fn write_atomic(dir: &Path, file_name: &str, tmp_name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = dir.join(tmp_name);
    let mut f = File::create(&tmp)?;
    if let Err(err) = f.write_all(bytes).and_then(|()| f.sync_data()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    drop(f);
    if let Err(err) = fs::rename(&tmp, dir.join(file_name)) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}
