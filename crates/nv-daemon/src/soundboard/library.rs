//! Soundboard library and import (W2-C): import a folder onto free pads, the clip library with
//! license/author/source/tags, bank folders (export and import) and the credit text.
//!
//! Decoding and hashing happen outside the soundboard lock (F9); the lock is taken to read the
//! banks and again to write them, and the room is checked again at the second step. Every
//! import or info change is one undo step.

use super::{
    MAX_AGENT_CLIP_BYTES, MAX_AGENT_GAIN_STEP_DB, SoundboardUndoStep, default_label_from_path, err,
    fit_trim_to_clip, has_hidden_component, unique_pad_id, validate_clip_source_path_in,
};
use crate::service::{Service, lock};
use nv_ipc::{
    Event, Response, SoundboardBankExport, SoundboardClipInfo, SoundboardClipInfoPatch,
    SoundboardClipStorage, SoundboardCreditsInfo, SoundboardImportReport, SoundboardImportSkip,
    SoundboardImportedPad, SoundboardLibraryClip, SoundboardLibraryUse, SoundboardSkipReason,
    StudioCaller,
};
use nv_soundboard::{
    BANK_SCHEMA, Bank, ClipInfoPatch, ClipRef, ClipStorage, MAX_BANKS, MAX_NAME_LEN,
    MAX_PADS_PER_BANK, Pad, sanitize_id, validate_id,
};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

/// Most files one folder import looks at.
pub const IMPORT_FOLDER_MAX_FILES: usize = 256;

/// Most source bytes one folder import by the assistant copies (all files together).
pub const AGENT_IMPORT_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

/// How a folder path is used.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FolderUse {
    /// The folder must exist (import).
    Existing,
    /// The folder is made when it is not there (export).
    New,
}

/// Validates a folder path from a request. The assistant may only use folders inside `home_dir`;
/// nobody may use hidden folders (outside the temp dir).
pub(super) fn validate_folder_path_in(
    path: &Path,
    by: StudioCaller,
    home_dir: Option<&Path>,
    usage: FolderUse,
) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err("Folder path must be an absolute path.".to_owned());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Folder path must not contain '..' components.".to_owned());
    }
    if path.to_string_lossy().contains('\0') {
        return Err("Folder path contains an invalid null byte.".to_owned());
    }
    // Resolve the folder, or for a new folder its nearest existing parent.
    let resolved = match usage {
        FolderUse::Existing => {
            let canonical = fs::canonicalize(path)
                .map_err(|e| format!("Could not access folder {}: {e}", path.display()))?;
            if !fs::metadata(&canonical).is_ok_and(|m| m.is_dir()) {
                return Err(format!("{} is not a folder.", path.display()));
            }
            canonical
        }
        FolderUse::New => {
            let mut existing = path.to_path_buf();
            let mut rest: Vec<std::ffi::OsString> = Vec::new();
            while fs::symlink_metadata(&existing).is_err() {
                let Some(name) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
                    return Err("Folder path has no existing parent folder.".to_owned());
                };
                rest.push(name);
                if !existing.pop() {
                    return Err("Folder path has no existing parent folder.".to_owned());
                }
            }
            let mut canonical = fs::canonicalize(&existing)
                .map_err(|e| format!("Could not access {}: {e}", existing.display()))?;
            if !fs::metadata(&canonical).is_ok_and(|m| m.is_dir()) {
                return Err(format!("{} is not a folder.", existing.display()));
            }
            for name in rest.into_iter().rev() {
                canonical.push(name);
            }
            canonical
        }
    };
    let in_temp = fs::canonicalize(std::env::temp_dir())
        .ok()
        .is_some_and(|tmp| resolved.starts_with(tmp));
    if by == StudioCaller::Agent {
        let home_path =
            home_dir.ok_or_else(|| "HOME is not set; cannot verify folder path.".to_owned())?;
        let home_canon = fs::canonicalize(home_path).map_err(|e| {
            format!(
                "HOME directory {} could not be resolved: {e}",
                home_path.display()
            )
        })?;
        for base in [home_path, home_canon.as_path()] {
            if let Ok(raw_rel) = path.strip_prefix(base)
                && has_hidden_component(raw_rel)
            {
                return Err(
                    "The assistant cannot use hidden folders or folders inside hidden folders."
                        .to_owned(),
                );
            }
        }
        let rel = resolved.strip_prefix(&home_canon).map_err(|_| {
            "The assistant can only use soundboard folders inside your home directory.".to_owned()
        })?;
        if has_hidden_component(rel) {
            return Err(
                "The assistant cannot use hidden folders or folders inside hidden folders."
                    .to_owned(),
            );
        }
    } else if !in_temp && has_hidden_component(&resolved) {
        return Err("Hidden folders are not allowed for soundboard imports.".to_owned());
    }
    Ok(resolved)
}

fn validate_folder_path(
    path: &Path,
    by: StudioCaller,
    usage: FolderUse,
) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    validate_folder_path_in(path, by, home.as_deref(), usage)
}

fn to_lib_patch(p: &SoundboardClipInfoPatch) -> ClipInfoPatch {
    ClipInfoPatch {
        license: p.license.clone(),
        author: p.author.clone(),
        source_url: p.source_url.clone(),
        tags: p.tags.clone(),
    }
}

fn to_ipc_clip(c: nv_soundboard::LibraryClip) -> SoundboardLibraryClip {
    SoundboardLibraryClip {
        sha256: c.sha256,
        file: c.file,
        storage: match c.storage {
            ClipStorage::Copied => SoundboardClipStorage::Copied,
            ClipStorage::Linked => SoundboardClipStorage::Linked,
        },
        title: c.title,
        duration_ms: c.duration_ms,
        info: SoundboardClipInfo {
            license: c.license,
            author: c.author,
            source_url: c.source_url,
            tags: c.tags,
        },
        used_by: c
            .used_by
            .into_iter()
            .map(|u| SoundboardLibraryUse {
                bank_id: u.bank_id,
                pad_id: u.pad_id,
                label: u.label,
            })
            .collect(),
        present: c.present,
    }
}

/// A file label that is always a valid pad label.
fn safe_label(path: &Path) -> String {
    let raw = default_label_from_path(path, "Sound");
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "Sound".to_owned()
    } else {
        cleaned.chars().take(MAX_NAME_LEN).collect()
    }
}

fn skip(name: &str, reason: SoundboardSkipReason, detail: Option<String>) -> SoundboardImportSkip {
    SoundboardImportSkip {
        name: name.to_owned(),
        reason,
        detail,
    }
}

fn lowest_free_index(banks: &[Bank]) -> Option<u8> {
    (0..MAX_BANKS as u8).find(|i| !banks.iter().any(|b| b.index == *i))
}

fn unique_bank_id(banks: &[Bank], base: &str) -> String {
    if !banks.iter().any(|b| b.id == base) {
        return base.to_owned();
    }
    for n in 2..=MAX_BANKS + 2 {
        let suffix = format!("-{n}");
        let keep = nv_soundboard::MAX_ID_LEN.saturating_sub(suffix.len());
        let stem: String = base.chars().take(keep).collect();
        let candidate = format!("{stem}{suffix}");
        if !banks.iter().any(|b| b.id == candidate) {
            return candidate;
        }
    }
    base.to_owned()
}

/// Why `slot` (or any slot, when `None`) cannot take a new pad in `bank`; `None` when it can.
/// A pad that is there is never overwritten.
pub(super) fn slot_problem(bank: &Bank, slot: Option<u8>) -> Option<String> {
    match slot {
        Some(s) if bank.pads.iter().any(|p| p.slot == Some(s)) => Some(format!(
            "Slot {s} of bank {:?} is not empty. Choose an empty slot; a pad is never replaced \
             this way.",
            bank.id
        )),
        Some(_) if bank.pads.len() >= MAX_PADS_PER_BANK => Some(format!(
            "Bank {:?} already has {MAX_PADS_PER_BANK} pads.",
            bank.id
        )),
        Some(_) => None,
        None if bank.free_slots().is_empty() => {
            Some(format!("Bank {:?} has no empty pad.", bank.id))
        }
        None => None,
    }
}

/// Puts the name, license, author and tags a generated sound carries in its file on `clip`, and
/// returns the label for its pad. Anything that would not pass the clip checks is left out.
fn apply_generated_info(clip: &mut ClipRef, info: nv_soundboard::InfoChunk) -> String {
    let title: String = info
        .title
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .take(MAX_NAME_LEN)
        .collect();
    let title = title.trim().to_owned();
    if !title.is_empty() {
        clip.original_name = Some(format!("{title}.wav"));
    }
    clip.license =
        nv_soundboard::clean_info_text("license", &info.license, nv_soundboard::MAX_LICENSE_LEN)
            .unwrap_or(None);
    clip.author =
        nv_soundboard::clean_info_text("author", &info.author, nv_soundboard::MAX_AUTHOR_LEN)
            .unwrap_or(None);
    clip.tags = nv_soundboard::clean_tags(&info.tags).unwrap_or_default();
    if title.is_empty() {
        "Generated sound".to_owned()
    } else {
        title
    }
}

/// A clip that has been imported (decoded, measured, stored) and waits for a pad.
struct Prepared {
    clip: ClipRef,
    loudness: nv_soundboard::LoudnessMetadata,
    label: String,
}

/// What the assistant may keep from a pad written by somebody else (a bank folder): no routing
/// to the virtual source, and a gain no further from 0 dB than the assistant could set it in one
/// step. The person may keep every value, because those are the person's own choices.
fn limit_pad_for_assistant(pad: &mut Pad) {
    pad.send_to_virtual_source = false;
    pad.gain_db = pad
        .gain_db
        .clamp(-MAX_AGENT_GAIN_STEP_DB, MAX_AGENT_GAIN_STEP_DB);
}

/// True when a linked sound file may be copied out by an export: a sound file, and for the
/// assistant also a visible file inside `home`.
fn export_source_allowed(path: &Path, by: StudioCaller, home: Option<&Path>) -> bool {
    if !nv_soundboard::is_supported_audio_path(path) {
        return false;
    }
    by != StudioCaller::Agent || validate_clip_source_path_in(path, by, home).is_ok()
}

impl Service {
    fn agent_size_limit(by: StudioCaller) -> u64 {
        if by == StudioCaller::Agent {
            MAX_AGENT_CLIP_BYTES
        } else {
            nv_soundboard::DEFAULT_MAX_FILE_BYTES
        }
    }

    /// Imports every audio file in a folder onto free pads.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn soundboard_import_folder(
        &self,
        folder: &Path,
        bank_id: Option<&str>,
        new_banks: bool,
        link_only: bool,
        max_files: Option<u32>,
        info: Option<&SoundboardClipInfoPatch>,
        by: StudioCaller,
    ) -> Response {
        if let Some(refusal) = self.agent_board_edit_refusal(by, "Importing sounds") {
            return refusal;
        }
        if let Some(id) = bank_id
            && let Err(e) = validate_id("bank", id)
        {
            return err(e.to_string());
        }
        let patch = match info.map(|p| to_lib_patch(p).cleaned()).transpose() {
            Ok(p) => p,
            Err(e) => return err(e.to_string()),
        };
        let root = match validate_folder_path(folder, by, FolderUse::Existing) {
            Ok(p) => p,
            Err(msg) => return err(msg),
        };
        let max = (max_files.unwrap_or(IMPORT_FOLDER_MAX_FILES as u32) as usize)
            .clamp(1, IMPORT_FOLDER_MAX_FILES);
        let scan = match nv_soundboard::scan_audio_folder(&root, max) {
            Ok(s) => s,
            Err(e) => return err(e.to_string()),
        };

        // Room and what is already on the board, read briefly.
        let (target_id, capacity, clips_dir, known_shas) = {
            let st = lock(&self.soundboard().state);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let target = match bank_id {
                Some(id) => banks.iter().find(|b| b.id == id),
                None => st
                    .active_bank_id
                    .as_deref()
                    .and_then(|id| banks.iter().find(|b| b.id == id))
                    .or_else(|| banks.first()),
            };
            let Some(target) = target else {
                return err(match bank_id {
                    Some(id) => format!("Soundboard bank {id:?} was not found."),
                    None => "There is no soundboard bank to import into.".to_owned(),
                });
            };
            let new_room = if new_banks {
                MAX_BANKS.saturating_sub(banks.len()) * MAX_PADS_PER_BANK
            } else {
                0
            };
            let shas: HashSet<String> = banks
                .iter()
                .flat_map(|b| b.pads.iter())
                .filter_map(|p| p.clip.sha256.clone())
                .collect();
            (
                target.id.clone(),
                target.free_pad_room() + new_room,
                st.config.clips_dir.clone(),
                shas,
            )
        };

        let mut report = SoundboardImportReport {
            found: scan.files.len() as u32 + scan.over_limit as u32,
            over_limit: scan.over_limit as u32,
            ignored_non_audio: scan.ignored_non_audio as u32,
            ..SoundboardImportReport::default()
        };
        if scan.entry_limit_reached {
            report.skipped.push(skip(
                "(folder)",
                SoundboardSkipReason::TooLarge,
                Some(format!(
                    "The folder has more than {} entries; only the first ones were looked at. \
                     Choose a smaller folder.",
                    nv_soundboard::MAX_SCAN_ENTRIES
                )),
            ));
        }
        let size_limit = Self::agent_size_limit(by);
        let mut budget = if by == StudioCaller::Agent {
            AGENT_IMPORT_TOTAL_BYTES
        } else {
            u64::MAX
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut prepared: Vec<Prepared> = Vec::new();

        for path in &scan.files {
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            if prepared.len() >= capacity {
                report.skipped.push(skip(
                    &rel,
                    SoundboardSkipReason::NoRoom,
                    Some("No free pad left.".to_owned()),
                ));
                continue;
            }
            let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if len > size_limit || len > budget {
                report.skipped.push(skip(
                    &rel,
                    SoundboardSkipReason::TooLarge,
                    Some(format!("{len} bytes is over the import size limit.")),
                ));
                continue;
            }
            // Reading the file to hash it counts against the budget, also for a file that then
            // turns out to be a duplicate or already on the board.
            budget = budget.saturating_sub(len);
            let sha = match nv_soundboard::sha256_file(path, size_limit) {
                Ok(s) => s,
                Err(e) => {
                    report.skipped.push(skip(
                        &rel,
                        SoundboardSkipReason::Unreadable,
                        Some(e.to_string()),
                    ));
                    continue;
                }
            };
            if known_shas.contains(&sha) {
                report
                    .skipped
                    .push(skip(&rel, SoundboardSkipReason::AlreadyOnBoard, None));
                continue;
            }
            if !seen.insert(sha) {
                report
                    .skipped
                    .push(skip(&rel, SoundboardSkipReason::Duplicate, None));
                continue;
            }
            match self.prepare_clip(path, clips_dir.as_deref(), link_only, by) {
                Ok((mut clip, loudness)) => {
                    if let Some(p) = &patch {
                        p.apply(&mut clip);
                    }
                    prepared.push(Prepared {
                        clip,
                        loudness,
                        label: safe_label(path),
                    });
                }
                Err(msg) => {
                    report
                        .skipped
                        .push(skip(&rel, SoundboardSkipReason::Unreadable, Some(msg)))
                }
            }
        }

        if prepared.is_empty() {
            return Response::SoundboardImportReport { report };
        }
        let folder_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.finish_import(
            &target_id,
            new_banks.then_some(folder_name.as_str()),
            prepared,
            report,
            by,
        )
    }

    /// Places prepared clips on free pads (in `target_id`, then in new banks when
    /// `new_bank_base` is given) as one undo step.
    fn finish_import(
        &self,
        target_id: &str,
        new_bank_base: Option<&str>,
        prepared: Vec<Prepared>,
        mut report: SoundboardImportReport,
        by: StudioCaller,
    ) -> Response {
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (all_ipc_banks, status, reload_bank) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let mut work = banks.clone();
            let mut touched: Vec<String> = Vec::new();
            let mut created: Vec<String> = Vec::new();
            let mut current = work.iter().position(|b| b.id == target_id);
            if current.is_none() {
                return err(format!("Soundboard bank {target_id:?} was not found."));
            }
            for item in prepared {
                // Find a bank with room, or make a new one.
                let mut idx = current.filter(|i| work[*i].free_pad_room() > 0);
                if idx.is_none()
                    && let Some(base) = new_bank_base
                    && work.len() < MAX_BANKS
                    && let Some(index) = lowest_free_index(&work)
                {
                    let n = created.len() + 1;
                    let stem = if base.trim().is_empty() {
                        "Imported"
                    } else {
                        base
                    };
                    let mut name: String = stem.chars().take(MAX_NAME_LEN - 4).collect();
                    name.retain(|c| !c.is_control());
                    if n > 1 {
                        name = format!("{name} {n}");
                    }
                    let id = unique_bank_id(&work, &sanitize_id(&name, "bank"));
                    if let Ok(b) = Bank::new(id.clone(), name, index) {
                        work.push(b);
                        created.push(id);
                        idx = Some(work.len() - 1);
                    }
                }
                let Some(i) = idx else {
                    report.skipped.push(skip(
                        &item.label,
                        SoundboardSkipReason::NoRoom,
                        Some("The bank filled up while importing.".to_owned()),
                    ));
                    continue;
                };
                current = Some(i);
                let bank = &mut work[i];
                let Some(slot) = bank.free_slots().first().copied() else {
                    report
                        .skipped
                        .push(skip(&item.label, SoundboardSkipReason::NoRoom, None));
                    continue;
                };
                let pad_id = unique_pad_id(bank, &sanitize_id(&item.label, "pad"));
                let mut pad = Pad::new(pad_id.clone(), item.label.clone(), item.clip);
                pad.loudness = Some(item.loudness);
                pad.slot = Some(slot);
                if let Err(e) = pad.validate() {
                    report.skipped.push(skip(
                        &item.label,
                        SoundboardSkipReason::Unreadable,
                        Some(e.to_string()),
                    ));
                    continue;
                }
                bank.pads.push(pad);
                if !touched.contains(&bank.id) {
                    touched.push(bank.id.clone());
                }
                report.added += 1;
                report.added_pads.push(SoundboardImportedPad {
                    bank_id: bank.id.clone(),
                    pad_id,
                    label: item.label,
                    slot,
                });
            }
            if report.added == 0 {
                return Response::SoundboardImportReport { report };
            }
            // Save new banks in index order, then the filled ones. On a failure put things back.
            let mut order: Vec<&Bank> = work
                .iter()
                .filter(|b| touched.contains(&b.id) || created.contains(&b.id))
                .collect();
            order.sort_by_key(|b| b.index);
            let mut failure = None;
            for bank in order {
                if let Err(msg) = st.save_bank(bank) {
                    failure = Some(msg);
                    break;
                }
            }
            if let Some(msg) = failure {
                let _ = st.restore_banks(snap_before.banks_before.clone());
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            let reload_bank = st
                .engine_loaded_bank
                .as_ref()
                .map(|(b, _)| b.clone())
                .filter(|b| touched.contains(b));
            report.banks_touched = touched;
            report.banks_created = created;
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (all_ipc, status, reload_bank)
        };

        if let Some(b) = reload_bank
            && self.engine_running()
        {
            self.sync_soundboard_to_engine(Some(&b));
        }
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardImportReport { report }
    }

    /// Puts a sound from the clip library on an empty pad slot, found by its SHA-256 in the
    /// service's own library, with the info it has (license, author, source, tags). A pad that
    /// is not empty is never overwritten. One undo step.
    pub(super) fn soundboard_put_library_clip(
        &self,
        sha256: &str,
        bank_id: Option<&str>,
        slot: Option<u8>,
        by: StudioCaller,
    ) -> Response {
        if let Some(refusal) = self.agent_board_edit_refusal(by, "Putting a sound on a pad") {
            return refusal;
        }
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return err(
                "sha256 must be 64 lowercase hexadecimal characters (see the library list).",
            );
        }
        if let Some(id) = bank_id
            && let Err(e) = validate_id("bank", id)
        {
            return err(e.to_string());
        }
        if let Some(s) = slot
            && usize::from(s) >= MAX_PADS_PER_BANK
        {
            return err(format!(
                "Slot {s} does not exist: the slots are 0 to {}.",
                MAX_PADS_PER_BANK - 1
            ));
        }

        /// Where the sound comes from.
        enum Source {
            /// A pad already has it: take its clip (with the info) and its measurement.
            Pad {
                clip: Box<ClipRef>,
                loudness: Option<nv_soundboard::LoudnessMetadata>,
                label: String,
            },
            /// A file in the clips folder that no pad uses.
            File(PathBuf),
        }

        // Look at the board and the library briefly.
        let (target_id, clips_dir, source) = {
            let st = lock(&self.soundboard().state);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let target = match bank_id {
                Some(id) => banks.iter().find(|b| b.id == id),
                None => st
                    .active_bank_id
                    .as_deref()
                    .and_then(|id| banks.iter().find(|b| b.id == id))
                    .or_else(|| banks.first()),
            };
            let Some(target) = target else {
                return err(match bank_id {
                    Some(id) => format!("Soundboard bank {id:?} was not found."),
                    None => "There is no soundboard bank to put the sound on.".to_owned(),
                });
            };
            if let Some(msg) = slot_problem(target, slot) {
                return err(msg);
            }
            let clips_dir = st.config.clips_dir.clone();
            let from_pad = banks
                .iter()
                .flat_map(|b| b.pads.iter())
                .find(|p| p.clip.sha256.as_deref() == Some(sha256));
            let source = if let Some(p) = from_pad {
                match super::resolve_clip_path(&p.clip, clips_dir.as_deref()) {
                    Ok(path) if fs::metadata(&path).is_ok() => Source::Pad {
                        clip: Box::new(p.clip.clone()),
                        loudness: p.loudness.clone(),
                        label: p.label.clone(),
                    },
                    _ => {
                        return err("The sound's file is missing, so it cannot be put on a pad.");
                    }
                }
            } else {
                let orphan = nv_soundboard::build_library(&banks, clips_dir.as_deref())
                    .into_iter()
                    .find(|c| c.sha256.as_deref() == Some(sha256) && c.present);
                match (orphan, clips_dir.as_deref()) {
                    (Some(c), Some(dir)) if c.storage == ClipStorage::Copied => {
                        Source::File(dir.join(&c.file))
                    }
                    _ => {
                        return err(
                            "No sound with that SHA-256 is in the library (see the library list).",
                        );
                    }
                }
            };
            (target.id.clone(), clips_dir, source)
        };

        // A file nobody uses yet is decoded and measured outside the lock (F9).
        let (clip, loudness, label) = match source {
            Source::Pad {
                clip,
                loudness: Some(loudness),
                label,
            } => (*clip, loudness, label),
            Source::Pad { clip, label, .. } => {
                let path = match super::resolve_clip_path(&clip, clips_dir.as_deref()) {
                    Ok(p) => p,
                    Err(msg) => return err(msg),
                };
                let link = clip.storage == ClipStorage::Linked;
                match self.prepare_clip(&path, clips_dir.as_deref(), link, by) {
                    Ok((_, loudness)) => (*clip, loudness, label),
                    Err(msg) => return err(msg),
                }
            }
            Source::File(path) => {
                match self.prepare_clip(&path, clips_dir.as_deref(), false, by) {
                    Ok((mut clip, loudness)) => {
                        // A generated sound says what it is inside the file (D17.44).
                        let label = match nv_soundboard::read_generated_info(&path) {
                            Some(info) => apply_generated_info(&mut clip, info),
                            None => default_label_from_path(&path, "clip"),
                        };
                        (clip, loudness, label)
                    }
                    Err(msg) => return err(msg),
                }
            }
        };
        if clip.sha256.as_deref() != Some(sha256) {
            return err("The sound's file does not match its checksum; it was not put on a pad.");
        }
        match self.place_on_empty_pad(&target_id, slot, clip, loudness, label, by) {
            Ok((bank_id, pad)) => Response::SoundboardPad { bank_id, pad },
            Err(msg) => err(msg),
        }
    }

    /// Puts a stored clip on an empty slot of `target_id` (the first empty one when `slot` is
    /// `None`) as one undo step, reloads the engine when that bank is loaded and tells every
    /// client. The slot is checked again under the lock: a pad that is there is never replaced.
    pub(super) fn place_on_empty_pad(
        &self,
        target_id: &str,
        slot: Option<u8>,
        clip: ClipRef,
        loudness: nv_soundboard::LoudnessMetadata,
        label: String,
        by: StudioCaller,
    ) -> Result<(String, nv_ipc::SoundboardPad), String> {
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_pad, all_ipc_banks, status, reload_engine) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = st.load_banks()?;
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(mut bank) = banks.into_iter().find(|b| b.id == target_id) else {
                return Err(format!("Soundboard bank {target_id:?} was not found."));
            };
            // Checked again: somebody may have used the slot in the meantime.
            if let Some(msg) = slot_problem(&bank, slot) {
                return Err(msg);
            }
            let Some(slot) = slot.or_else(|| bank.free_slots().first().copied()) else {
                return Err(format!("Bank {:?} has no empty pad.", bank.id));
            };
            let pad_id = unique_pad_id(&bank, &sanitize_id(&label, "pad"));
            let mut pad = Pad::new(pad_id, label, clip);
            pad.loudness = Some(loudness);
            pad.slot = Some(slot);
            if let Err(e) = pad.validate() {
                return Err(e.to_string());
            }
            bank.pads.push(pad.clone());
            st.save_bank(&bank)?;
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            let reload = st
                .engine_loaded_bank
                .as_ref()
                .is_some_and(|(b, _)| *b == target_id);
            let all = st.load_banks()?;
            let ipc_pad = st.build_ipc_pad(&pad, &bank.id, now);
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_pad, all_ipc, status, reload)
        };

        if reload_engine && self.engine_running() {
            self.sync_soundboard_to_engine(Some(target_id));
        }
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Ok((target_id.to_owned(), ipc_pad))
    }

    /// The clip library, filtered.
    pub(super) fn soundboard_library_list(
        &self,
        query: Option<&str>,
        tag: Option<&str>,
    ) -> Response {
        let st = lock(&self.soundboard().state);
        let banks = match st.load_banks() {
            Ok(b) => b,
            Err(msg) => return err(msg),
        };
        let clips = nv_soundboard::build_library(&banks, st.config.clips_dir.as_deref())
            .into_iter()
            .filter(|c| c.matches(query, tag))
            .map(to_ipc_clip)
            .collect();
        Response::SoundboardLibrary { clips }
    }

    /// Changes the info of a clip on every pad that uses it, as one undo step.
    pub(super) fn soundboard_set_clip_info(
        &self,
        sha256: &str,
        info: &SoundboardClipInfoPatch,
        by: StudioCaller,
    ) -> Response {
        if let Some(refusal) = self.agent_board_edit_refusal(by, "Changing clip info") {
            return refusal;
        }
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return err(
                "sha256 must be 64 lowercase hexadecimal characters (see the library list).",
            );
        }
        let patch = to_lib_patch(info);
        if patch.is_empty() {
            return err("Nothing to change: give license, author, source_url or tags.");
        }
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (all_ipc_banks, status, clips) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let mut work = banks;
            let changed = match nv_soundboard::set_clip_info(&mut work, sha256, &patch) {
                Ok(n) => n,
                Err(e) => return err(e.to_string()),
            };
            if changed == 0 {
                return err("No pad uses a clip with that sha256.");
            }
            for bank in work.iter().filter(|b| {
                b.pads
                    .iter()
                    .any(|p| p.clip.sha256.as_deref() == Some(sha256))
            }) {
                if let Err(msg) = st.save_bank(bank) {
                    let _ = st.restore_banks(snap_before.banks_before.clone());
                    return err(msg);
                }
            }
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let clips: Vec<SoundboardLibraryClip> =
                nv_soundboard::build_library(&all, st.config.clips_dir.as_deref())
                    .into_iter()
                    .filter(|c| c.sha256.as_deref() == Some(sha256))
                    .map(to_ipc_clip)
                    .collect();
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (all_ipc, status, clips)
        };
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardLibrary { clips }
    }

    /// Writes a bank as a folder.
    pub(super) fn soundboard_export_bank(
        &self,
        bank_id: &str,
        folder: &Path,
        by: StudioCaller,
    ) -> Response {
        if let Err(e) = validate_id("bank", bank_id) {
            return err(e.to_string());
        }
        let dest = match validate_folder_path(folder, by, FolderUse::New) {
            Ok(p) => p,
            Err(msg) => return err(msg),
        };
        let (bank, clips_dir) = {
            let st = lock(&self.soundboard().state);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let Some(bank) = banks.into_iter().find(|b| b.id == bank_id) else {
                return err(format!("Soundboard bank {bank_id:?} was not found."));
            };
            (bank, st.config.clips_dir.clone())
        };
        // Only sound files are read: a linked pad that points at anything else (or, for the
        // assistant, outside the home folder) is left out and listed.
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let mut bank = bank;
        let mut refused: Vec<String> = Vec::new();
        bank.pads.retain(|pad| {
            if pad.clip.storage != ClipStorage::Linked
                || export_source_allowed(Path::new(&pad.clip.path), by, home.as_deref())
            {
                return true;
            }
            refused.push(format!(
                "{}: the linked file is not a sound file the export may read",
                pad.label
            ));
            false
        });
        match nv_soundboard::export_bank(
            &bank,
            clips_dir.as_deref(),
            &dest,
            Self::agent_size_limit(by),
        ) {
            Ok(r) => Response::SoundboardBankExport {
                export: SoundboardBankExport {
                    bank_id: bank.id,
                    folder: dest,
                    pads: r.pads as u32,
                    clips: r.clips as u32,
                    skipped: refused.into_iter().chain(r.skipped).collect(),
                },
            },
            Err(e) => err(e.to_string()),
        }
    }

    /// Reads a bank folder and adds it as a new bank.
    pub(super) fn soundboard_import_bank(&self, folder: &Path, by: StudioCaller) -> Response {
        if let Some(refusal) = self.agent_board_edit_refusal(by, "Importing a bank") {
            return refusal;
        }
        let root = match validate_folder_path(folder, by, FolderUse::Existing) {
            Ok(p) => p,
            Err(msg) => return err(msg),
        };
        // The sounds are read from `clips/`; a link in its place could lead anywhere.
        if fs::symlink_metadata(root.join(nv_soundboard::EXPORT_CLIPS_DIR))
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return err(
                "The bank folder's clips folder is a symbolic link, which is not followed.",
            );
        }
        let source = match nv_soundboard::read_bank_folder(&root) {
            Ok(b) => b,
            Err(e) => return err(e.to_string()),
        };
        let clips_dir = {
            let st = lock(&self.soundboard().state);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            if banks.len() >= MAX_BANKS {
                return err(format!(
                    "Cannot import the bank: the soundboard already has {MAX_BANKS} banks."
                ));
            }
            st.config.clips_dir.clone()
        };

        let mut report = SoundboardImportReport {
            found: source.pads.len() as u32,
            ..SoundboardImportReport::default()
        };
        let size_limit = Self::agent_size_limit(by);
        let mut budget = if by == StudioCaller::Agent {
            AGENT_IMPORT_TOTAL_BYTES
        } else {
            u64::MAX
        };
        let mut pads: Vec<Pad> = Vec::new();
        for old in &source.pads {
            // A voice effect pad has no sound. The person's own import keeps it (it was in a
            // bank the person exported); the assistant cannot bring one in.
            if old.is_voice_fx() {
                if by == StudioCaller::Agent {
                    report.skipped.push(skip(
                        &old.label,
                        SoundboardSkipReason::Unreadable,
                        Some("The assistant cannot import a voice effect pad.".to_owned()),
                    ));
                } else {
                    pads.push(old.clone());
                }
                continue;
            }
            let path = match nv_soundboard::bank_folder_clip_path(&root, &old.clip) {
                Ok(p) => p,
                Err(e) => {
                    report.skipped.push(skip(
                        &old.label,
                        SoundboardSkipReason::Unreadable,
                        Some(e.to_string()),
                    ));
                    continue;
                }
            };
            let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if len > size_limit || len > budget {
                report
                    .skipped
                    .push(skip(&old.label, SoundboardSkipReason::TooLarge, None));
                continue;
            }
            // Hashing reads the whole file, so it counts against the budget.
            budget = budget.saturating_sub(len);
            match nv_soundboard::file_matches_sha(&path, old.clip.sha256.as_deref(), size_limit) {
                Ok(true) => {}
                Ok(false) => {
                    report.skipped.push(skip(
                        &old.label,
                        SoundboardSkipReason::ChecksumMismatch,
                        Some("The file does not match the checksum in bank.toml.".to_owned()),
                    ));
                    continue;
                }
                Err(e) => {
                    report.skipped.push(skip(
                        &old.label,
                        SoundboardSkipReason::Unreadable,
                        Some(e.to_string()),
                    ));
                    continue;
                }
            }
            match self.prepare_clip(&path, clips_dir.as_deref(), false, by) {
                Ok((mut clip, loudness)) => {
                    clip.license = old.clip.license.clone();
                    clip.author = old.clip.author.clone();
                    clip.source_url = old.clip.source_url.clone();
                    clip.tags = old.clip.tags.clone();
                    if old.clip.original_name.is_some() {
                        clip.original_name = old.clip.original_name.clone();
                    }
                    let mut pad = old.clone();
                    pad.clip = clip;
                    pad.loudness = Some(loudness);
                    if by == StudioCaller::Agent {
                        limit_pad_for_assistant(&mut pad);
                    }
                    fit_trim_to_clip(&mut pad);
                    if let Err(e) = pad.validate() {
                        report.skipped.push(skip(
                            &old.label,
                            SoundboardSkipReason::Unreadable,
                            Some(e.to_string()),
                        ));
                        continue;
                    }
                    pads.push(pad);
                }
                Err(msg) => report.skipped.push(skip(
                    &old.label,
                    SoundboardSkipReason::Unreadable,
                    Some(msg),
                )),
            }
        }
        if pads.is_empty() {
            return Response::SoundboardImportReport { report };
        }

        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (all_ipc_banks, status) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(index) = lowest_free_index(&banks) else {
                return err(format!(
                    "Cannot import the bank: the soundboard already has {MAX_BANKS} banks."
                ));
            };
            let id = unique_bank_id(&banks, &source.id);
            let mut bank = match Bank::new(id.clone(), source.name.clone(), index) {
                Ok(b) => b,
                Err(e) => return err(e.to_string()),
            };
            bank.schema = BANK_SCHEMA;
            for pad in pads {
                report.added_pads.push(SoundboardImportedPad {
                    bank_id: id.clone(),
                    pad_id: pad.id.clone(),
                    label: pad.label.clone(),
                    slot: pad.slot.unwrap_or(0),
                });
                bank.pads.push(pad);
            }
            report.added = bank.pads.len() as u32;
            report.routed_to_virtual_source = bank
                .pads
                .iter()
                .filter(|p| p.send_to_virtual_source)
                .map(|p| p.label.clone())
                .collect();
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            report.banks_created = vec![id];
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (all_ipc, status)
        };
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardImportReport { report }
    }

    /// The credit text for one bank or all banks.
    pub(super) fn soundboard_credits(&self, bank_id: Option<&str>) -> Response {
        if let Some(id) = bank_id
            && let Err(e) = validate_id("bank", id)
        {
            return err(e.to_string());
        }
        let st = lock(&self.soundboard().state);
        let banks = match st.load_banks() {
            Ok(b) => b,
            Err(msg) => return err(msg),
        };
        let banks: Vec<Bank> = match bank_id {
            Some(id) => {
                let found: Vec<Bank> = banks.into_iter().filter(|b| b.id == id).collect();
                if found.is_empty() {
                    return err(format!("Soundboard bank {id:?} was not found."));
                }
                found
            }
            None => banks,
        };
        let c = nv_soundboard::credits_text(&banks);
        Response::SoundboardCredits {
            credits: SoundboardCreditsInfo {
                text: c.text,
                credited: c.credited as u32,
                no_credit_needed: c.no_credit_needed as u32,
                unknown_license: c.unknown_license as u32,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn the_assistant_may_only_use_visible_folders_inside_home() {
        let t = tmpdir();
        let home = t.path().join("home");
        let outside = t.path().join("outside");
        for d in [
            home.join("Sounds"),
            home.join(".secret/sounds"),
            home.join("Sounds/.hidden"),
            outside.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let a = StudioCaller::Agent;
        let ok = |p: &Path, u| validate_folder_path_in(p, a, Some(&home), u);

        assert!(ok(&home.join("Sounds"), FolderUse::Existing).is_ok());
        // A new folder inside an existing visible one.
        assert!(ok(&home.join("Sounds/new/bank"), FolderUse::New).is_ok());
        // Outside $HOME, hidden, parent components, relative.
        assert!(ok(&outside, FolderUse::Existing).is_err());
        assert!(ok(&outside.join("new"), FolderUse::New).is_err());
        assert!(ok(&home.join(".secret/sounds"), FolderUse::Existing).is_err());
        assert!(ok(&home.join(".secret/new"), FolderUse::New).is_err());
        assert!(ok(&home.join("Sounds/.hidden"), FolderUse::Existing).is_err());
        assert!(ok(&home.join("Sounds/.newhidden"), FolderUse::New).is_err());
        assert!(ok(&home.join("Sounds/../.secret"), FolderUse::Existing).is_err());
        assert!(ok(Path::new("Sounds"), FolderUse::Existing).is_err());
        assert!(ok(&home.join("missing"), FolderUse::Existing).is_err());
        // Without HOME the assistant gets nothing.
        assert!(
            validate_folder_path_in(&home.join("Sounds"), a, None, FolderUse::Existing).is_err()
        );
        // A file is not a folder.
        fs::write(home.join("Sounds/f.wav"), b"x").unwrap();
        assert!(ok(&home.join("Sounds/f.wav"), FolderUse::Existing).is_err());

        // A link out of $HOME is followed and refused; a link to a hidden folder too.
        std::os::unix::fs::symlink(&outside, home.join("Sounds/out")).unwrap();
        assert!(ok(&home.join("Sounds/out"), FolderUse::Existing).is_err());
        assert!(ok(&home.join("Sounds/out/new"), FolderUse::New).is_err());
        std::os::unix::fs::symlink(home.join(".secret"), home.join("Sounds/hid")).unwrap();
        assert!(ok(&home.join("Sounds/hid"), FolderUse::Existing).is_err());
    }

    #[test]
    fn the_person_may_use_folders_anywhere_but_not_hidden_ones() {
        let t = tmpdir();
        let u = StudioCaller::User;
        let dir = t.path().join("visible");
        fs::create_dir_all(&dir).unwrap();
        assert!(validate_folder_path_in(&dir, u, None, FolderUse::Existing).is_ok());
        assert!(validate_folder_path_in(&dir.join("x/y"), u, None, FolderUse::New).is_ok());
        assert!(validate_folder_path_in(Path::new("rel"), u, None, FolderUse::Existing).is_err());
        assert!(
            validate_folder_path_in(&dir.join("a/../b"), u, None, FolderUse::Existing).is_err()
        );
    }

    #[test]
    fn labels_and_bank_ids_are_always_valid() {
        assert_eq!(safe_label(Path::new("/x/Big Hit!.wav")), "Big Hit!");
        assert_eq!(safe_label(Path::new("/x/ .wav")), "Sound");
        let long = format!("/x/{}.wav", "a".repeat(200));
        assert_eq!(safe_label(Path::new(&long)).chars().count(), MAX_NAME_LEN);
        let banks = vec![Bank::new("pack", "Pack", 0).unwrap()];
        assert_eq!(unique_bank_id(&banks, "pack"), "pack-2");
        assert_eq!(unique_bank_id(&banks, "other"), "other");
        assert_eq!(lowest_free_index(&banks), Some(1));
    }
}
