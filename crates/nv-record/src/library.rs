//! Recording library: lists takes in a recordings directory with metadata.
//!
//! One directory listing, no background watching (zero cost when idle).

use crate::edits::{EDITS_FILE, EDITS_TMP_FILE, EditList};
use crate::error::Result;
use crate::journal::{JOURNAL_FILE, JOURNAL_TMP_FILE, Journal, TakeState};
use crate::time::CivilTime;
use crate::wav::{Format, HEADER_LEN, SampleFormat};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// High-level completion status of a take in the recordings library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeStatus {
    /// Stopped cleanly (`TakeState::Complete`) or repaired (`TakeState::Recovered`).
    Finished,
    /// Still recording, or left incomplete by a crash (`TakeState::Recording`).
    Unfinished,
}

/// Metadata for one track WAV file inside a take folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackSummary {
    pub name: String,
    pub file: String,
    pub channels: u16,
    pub sample_format: SampleFormat,
    /// Audio frames on disk (or from `final_frames` when present).
    pub frames: u64,
    /// File size on disk in bytes (0 when missing).
    pub size_bytes: u64,
    pub exists: bool,
}

/// Metadata for one take folder in the recordings library.
#[derive(Clone, Debug, PartialEq)]
pub struct TakeSummary {
    /// Folder name (used as the take identifier).
    pub id: String,
    /// Take title/name from `take.toml`.
    pub name: String,
    /// Path to the take folder.
    pub path: PathBuf,
    /// Raw `started` timestamp string from `take.toml` (`YYYY-MM-DDTHH:MM:SS`).
    pub started_iso: String,
    /// Parsed start timestamp, if valid.
    pub started: Option<CivilTime>,
    /// Parsed stop timestamp, if stopped and valid.
    pub stopped: Option<CivilTime>,
    /// Sample rate in Hz.
    pub rate: u32,
    /// Raw duration in frames (shortest existing track, or 0 if no track files exist).
    pub frames: u64,
    /// Longest existing track duration in frames (or `frames` if no track files exist).
    pub max_frames: u64,
    /// True when existing tracks differ in frame count or recovery noted a length mismatch.
    pub track_length_mismatch: bool,
    /// Recovery note recorded in `take.toml`, if any.
    pub recovery_note: Option<String>,
    /// Raw duration in seconds.
    pub duration_secs: f64,
    /// Duration in frames after applying `edits.toml` (equals `frames` when unedited).
    pub edited_frames: u64,
    /// Edited duration in seconds.
    pub edited_duration_secs: f64,
    /// Total channel count across all tracks in the take.
    pub channels: u16,
    /// Per-track details.
    pub tracks: Vec<TrackSummary>,
    /// Exact state from `take.toml`.
    pub state: TakeState,
    /// Whether the take is finished or unfinished.
    pub status: TakeStatus,
    /// Total size of all regular files inside the take folder, in bytes.
    pub size_bytes: u64,
    /// Number of markers recorded in `take.toml`.
    pub marker_count: usize,
    /// Number of pauses recorded in `take.toml`.
    pub pause_count: usize,
    /// Whether `edits.toml` exists and is readable.
    pub has_edits: bool,
    /// Current version of `edits.toml`, if present and readable.
    pub edits_version: Option<u64>,
    /// Whether leftover temporary files (`take.toml.tmp`, `edits.toml.tmp`) are present.
    pub has_temp_artifacts: bool,
}

impl TakeSummary {
    pub fn is_finished(&self) -> bool {
        self.status == TakeStatus::Finished
    }

    pub fn is_unfinished(&self) -> bool {
        self.status == TakeStatus::Unfinished
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.duration_secs.max(0.0))
    }

    pub fn edited_duration(&self) -> Duration {
        Duration::from_secs_f64(self.edited_duration_secs.max(0.0))
    }
}

fn dir_files_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            total = total.saturating_add(dir_files_size(&path));
        }
    }
    total
}

/// Reads metadata for one take folder (`dir`).
pub fn inspect_take(dir: &Path) -> Result<TakeSummary> {
    let journal = Journal::read_for_inspect(dir)?;
    let has_temp_artifacts =
        dir.join(JOURNAL_TMP_FILE).exists() || dir.join(EDITS_TMP_FILE).exists();

    let mut tracks = Vec::with_capacity(journal.tracks.len());
    let mut min_existing_frames: Option<u64> = None;
    let mut max_existing_frames: Option<u64> = None;
    let mut channels: u16 = 0;

    for t in &journal.tracks {
        channels = channels.saturating_add(t.channels);
        let fmt = Format {
            sample_format: t.sample_format,
            channels: t.channels,
            rate: journal.rate,
        };
        let path = dir.join(&t.file);
        let summary = match fs::metadata(&path) {
            Ok(m) if m.is_file() => {
                let file_size = m.len();
                let frame_bytes = fmt.frame_bytes();
                let disk_frames = file_size
                    .saturating_sub(HEADER_LEN)
                    .checked_div(frame_bytes)
                    .unwrap_or(0);
                let frames = match t.final_frames {
                    Some(fin) => fin.min(disk_frames),
                    None => disk_frames,
                };
                min_existing_frames = Some(match min_existing_frames {
                    Some(prev) => prev.min(frames),
                    None => frames,
                });
                max_existing_frames = Some(match max_existing_frames {
                    Some(prev) => prev.max(frames),
                    None => frames,
                });
                TrackSummary {
                    name: t.name.clone(),
                    file: t.file.clone(),
                    channels: t.channels,
                    sample_format: t.sample_format,
                    frames,
                    size_bytes: file_size,
                    exists: true,
                }
            }
            _ => TrackSummary {
                name: t.name.clone(),
                file: t.file.clone(),
                channels: t.channels,
                sample_format: t.sample_format,
                frames: t.final_frames.unwrap_or(t.frames_flushed),
                size_bytes: 0,
                exists: false,
            },
        };
        tracks.push(summary);
    }

    let frames = min_existing_frames
        .or_else(|| journal.recovery.as_ref().map(|r| r.frames))
        .unwrap_or(0);
    let max_frames = max_existing_frames
        .or_else(|| journal.recovery.as_ref().and_then(|r| r.max_frames))
        .unwrap_or(frames);
    let track_length_mismatch = match (min_existing_frames, max_existing_frames) {
        (Some(min_f), Some(max_f)) if min_f != max_f => true,
        _ => journal
            .recovery
            .as_ref()
            .is_some_and(|r| r.track_length_mismatch),
    };
    let recovery_note = journal.recovery.as_ref().and_then(|r| r.note.clone());
    let rate_f = f64::from(journal.rate.max(1));
    let duration_secs = frames as f64 / rate_f;

    let (has_edits, edits_version, edited_frames, edit_marker_count) =
        if dir.join(EDITS_FILE).is_file() {
            match EditList::open(dir, journal.rate) {
                Ok(edits) => (
                    true,
                    Some(edits.version()),
                    edits.edited_len(frames),
                    edits.state().markers.len(),
                ),
                Err(_) => (false, None, frames, 0),
            }
        } else {
            (false, None, frames, 0)
        };
    let edited_duration_secs = edited_frames as f64 / rate_f;

    let status = match journal.state {
        TakeState::Recording => TakeStatus::Unfinished,
        TakeState::Complete | TakeState::Recovered => TakeStatus::Finished,
    };

    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    Ok(TakeSummary {
        id,
        name: journal.name,
        path: dir.to_path_buf(),
        started: CivilTime::parse_iso(&journal.started),
        started_iso: journal.started,
        stopped: journal.stopped.as_deref().and_then(CivilTime::parse_iso),
        rate: journal.rate,
        frames,
        max_frames,
        track_length_mismatch,
        recovery_note,
        duration_secs,
        edited_frames,
        edited_duration_secs,
        channels,
        tracks,
        state: journal.state,
        status,
        size_bytes: dir_files_size(dir),
        marker_count: journal.markers.len() + edit_marker_count,
        pause_count: journal.pauses.len(),
        has_edits,
        edits_version,
        has_temp_artifacts,
    })
}

/// Lists all readable take folders directly inside `root`, sorted newest-first by start
/// timestamp (then folder id descending). Returns an empty list if `root` does not exist.
pub fn list_takes(root: &Path) -> Vec<TakeSummary> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut takes = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join(JOURNAL_FILE).is_file() && !path.join(JOURNAL_TMP_FILE).is_file() {
            continue;
        }
        if let Ok(summary) = inspect_take(&path) {
            takes.push(summary);
        }
    }
    takes.sort_by(|a, b| {
        b.started_iso
            .cmp(&a.started_iso)
            .then_with(|| b.id.cmp(&a.id))
    });
    takes
}
