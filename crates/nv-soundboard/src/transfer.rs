//! Moving sounds in and out as folders: scanning a folder tree for audio files, and exporting or
//! reading a bank as a folder (`bank.toml` plus a `clips/` folder with the sound files).
//!
//! No archive format and no new dependencies: a bank folder can be zipped or shared with any
//! tool.

use crate::error::{Result, SoundboardError};
use crate::library::{is_supported_audio_path, sha256_bytes, sha256_file};
use crate::model::{Bank, ClipRef, ClipStorage, MAX_PADS_PER_BANK, validate_safe_filename};
use crate::store::{BANK_FILE_NAME, write_atomic};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Folder inside an exported bank folder that holds the sound files.
pub const EXPORT_CLIPS_DIR: &str = "clips";

/// Most folder levels a scan goes down.
pub const MAX_SCAN_DEPTH: usize = 12;

/// Most directory entries (files and folders) one scan looks at. A scan of a huge tree stops
/// here instead of walking it all.
pub const MAX_SCAN_ENTRIES: usize = 10_000;

/// Largest `bank.toml` an import reads.
pub const MAX_BANK_FILE_BYTES: u64 = 1024 * 1024;

fn transfer(msg: impl Into<String>) -> SoundboardError {
    SoundboardError::Transfer(msg.into())
}

/// The audio files found in a folder tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderScan {
    /// Audio files in a stable order (folder by folder, sorted by name), at most the limit given.
    pub files: Vec<PathBuf>,
    /// Audio files found beyond the limit (counted, not listed).
    pub over_limit: usize,
    /// Other files that were not audio (counted, not listed).
    pub ignored_non_audio: usize,
    /// True when the scan stopped early because the folder has too many entries
    /// (see [`MAX_SCAN_ENTRIES`]); the counts then cover only what was looked at.
    pub entry_limit_reached: bool,
}

/// Scans `root` recursively for audio files. Hidden files and folders (names starting with `.`)
/// and symbolic links are skipped. Lists at most `max_files` files and counts the rest.
pub fn scan_audio_folder(root: &Path, max_files: usize) -> Result<FolderScan> {
    scan_audio_folder_with_entry_limit(root, max_files, MAX_SCAN_ENTRIES)
}

/// [`scan_audio_folder`] with a chosen limit on the number of directory entries looked at.
pub fn scan_audio_folder_with_entry_limit(
    root: &Path,
    max_files: usize,
    max_entries: usize,
) -> Result<FolderScan> {
    let meta = fs::symlink_metadata(root).map_err(SoundboardError::io)?;
    if !meta.is_dir() {
        return Err(transfer(format!(
            "{} is not a folder.",
            root.file_name().map_or_else(
                || "The path".to_owned(),
                |n| n.to_string_lossy().into_owned()
            )
        )));
    }
    let mut scan = FolderScan::default();
    let mut left = max_entries;
    scan_dir(root, 0, max_files, &mut left, &mut scan)?;
    Ok(scan)
}

fn scan_dir(
    dir: &Path,
    depth: usize,
    max_files: usize,
    left: &mut usize,
    scan: &mut FolderScan,
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry in fs::read_dir(dir).map_err(SoundboardError::io)?.flatten() {
        if entries.len() >= *left {
            scan.entry_limit_reached = true;
            break;
        }
        entries.push(entry);
    }
    *left -= entries.len();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if depth < MAX_SCAN_DEPTH {
                scan_dir(&path, depth + 1, max_files, left, scan)?;
            }
        } else if kind.is_file() {
            if !is_supported_audio_path(&path) {
                scan.ignored_non_audio += 1;
            } else if scan.files.len() < max_files {
                scan.files.push(path);
            } else {
                scan.over_limit += 1;
            }
        }
    }
    Ok(())
}

impl Bank {
    /// Free grid slots (`0..16`) in ascending order. A bank with 16 pads has none, even when some
    /// pads have no slot.
    pub fn free_slots(&self) -> Vec<u8> {
        if self.pads.len() >= MAX_PADS_PER_BANK {
            return Vec::new();
        }
        (0..MAX_PADS_PER_BANK as u8)
            .filter(|s| !self.pads.iter().any(|p| p.slot == Some(*s)))
            .collect()
    }

    /// How many more pads fit on this bank.
    pub fn free_pad_room(&self) -> usize {
        MAX_PADS_PER_BANK
            .saturating_sub(self.pads.len())
            .min(self.free_slots().len())
    }
}

/// What an export wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportReport {
    /// Pads written to the exported `bank.toml`.
    pub pads: usize,
    /// Sound files written (a file used by two pads is written once).
    pub clips: usize,
    /// Pads left out, each with the reason (for example a missing file).
    pub skipped: Vec<String>,
}

/// Checks that `dest` is a place an export can go: not there yet, or an empty folder, and not a
/// symbolic link.
pub fn check_export_destination(dest: &Path) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(transfer("The export folder must not be a symbolic link."));
            }
            if !meta.is_dir() {
                return Err(transfer("The export path exists and is not a folder."));
            }
            let mut entries = fs::read_dir(dest).map_err(SoundboardError::io)?;
            if entries.next().is_some() {
                return Err(transfer(
                    "The export folder is not empty. Choose a new or empty folder.",
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(SoundboardError::io(e)),
    }
}

/// Exports `bank` into the folder `dest`: `bank.toml` and `clips/<sha256>.<ext>`. Linked clips are
/// copied in, so the folder is complete on its own. Pads whose file is missing are left out and
/// listed in the report. `dest` must be new or empty; nothing is ever overwritten.
pub fn export_bank(
    bank: &Bank,
    clips_dir: Option<&Path>,
    dest: &Path,
    max_clip_bytes: u64,
) -> Result<ExportReport> {
    check_export_destination(dest)?;
    let clips_out = dest.join(EXPORT_CLIPS_DIR);
    fs::create_dir_all(&clips_out).map_err(SoundboardError::io)?;

    let mut out = bank.clone();
    out.pads.clear();
    let mut report = ExportReport::default();
    let mut written: HashMap<String, String> = HashMap::new();

    for pad in &bank.pads {
        // A voice effect pad has no sound to copy; it goes along as it is.
        if pad.is_voice_fx() {
            out.pads.push(pad.clone());
            continue;
        }
        let src = match pad.clip.storage {
            ClipStorage::Copied => match clips_dir {
                Some(d) => d.join(&pad.clip.path),
                None => {
                    report
                        .skipped
                        .push(format!("{}: no clips folder is configured", pad.label));
                    continue;
                }
            },
            ClipStorage::Linked => PathBuf::from(&pad.clip.path),
        };
        let Ok(meta) = fs::metadata(&src) else {
            report
                .skipped
                .push(format!("{}: the sound file is missing", pad.label));
            continue;
        };
        if !meta.is_file() || meta.len() > max_clip_bytes {
            report
                .skipped
                .push(format!("{}: the sound file cannot be exported", pad.label));
            continue;
        }
        let bytes = match fs::read(&src) {
            Ok(b) => b,
            Err(e) => {
                report.skipped.push(format!(
                    "{}: the sound file cannot be read ({e})",
                    pad.label
                ));
                continue;
            }
        };
        let sha = sha256_bytes(&bytes);
        let file_name = match written.get(&sha) {
            Some(name) => name.clone(),
            None => {
                let ext = src
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| {
                        e.chars()
                            .filter(char::is_ascii_alphanumeric)
                            .take(16)
                            .collect::<String>()
                            .to_ascii_lowercase()
                    })
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| "audio".to_owned());
                let name = format!("{sha}.{ext}");
                write_atomic(&clips_out.join(&name), &bytes).map_err(SoundboardError::io)?;
                written.insert(sha.clone(), name.clone());
                report.clips += 1;
                name
            }
        };
        let mut pad = pad.clone();
        pad.clip = ClipRef {
            path: file_name,
            storage: ClipStorage::Copied,
            sha256: Some(sha),
            ..pad.clip
        };
        out.pads.push(pad);
    }
    report.pads = out.pads.len();
    out.save_atomic(&dest.join(BANK_FILE_NAME))?;
    Ok(report)
}

/// Reads and checks `<dir>/bank.toml` of an exported bank folder (a regular file, at most
/// [`MAX_BANK_FILE_BYTES`]).
pub fn read_bank_folder(dir: &Path) -> Result<Bank> {
    let manifest = dir.join(BANK_FILE_NAME);
    let meta = fs::symlink_metadata(&manifest).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            transfer("The folder has no bank.toml. Choose a folder made by \"export bank\".")
        } else {
            SoundboardError::io(e)
        }
    })?;
    if !meta.is_file() {
        return Err(transfer("bank.toml must be a regular file."));
    }
    if meta.len() > MAX_BANK_FILE_BYTES {
        return Err(transfer("bank.toml is too large."));
    }
    Bank::load(&manifest)
}

/// The sound file of an exported pad: `<dir>/clips/<name>`. Only a plain file name is accepted,
/// and the file must be a regular file (not a link) with a supported audio extension.
pub fn bank_folder_clip_path(dir: &Path, clip: &ClipRef) -> Result<PathBuf> {
    if clip.storage != ClipStorage::Copied {
        return Err(transfer("An exported bank can only hold copied sounds."));
    }
    validate_safe_filename("<import>", &clip.path)?;
    let path = dir.join(EXPORT_CLIPS_DIR).join(&clip.path);
    if !is_supported_audio_path(&path) {
        return Err(transfer("The sound file has an unsupported extension."));
    }
    let meta = fs::symlink_metadata(&path)
        .map_err(|_| transfer("The sound file is missing from the folder."))?;
    if !meta.is_file() {
        return Err(transfer("The sound file is not a regular file."));
    }
    Ok(path)
}

/// True when the SHA-256 of `path` equals `expected` (when `expected` is given).
pub fn file_matches_sha(path: &Path, expected: Option<&str>, max_bytes: u64) -> Result<bool> {
    match expected {
        None => Ok(true),
        Some(e) => Ok(sha256_file(path, max_bytes)? == e),
    }
}
