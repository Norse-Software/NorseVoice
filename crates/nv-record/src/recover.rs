//! Recovery of takes whose journal still says `recording`.

use crate::error::{Error, Result};
use crate::journal::{Journal, RecoveryInfo, RecoveryTrackInfo, TakeState};
use crate::peaks::{Pyramid, peaks_path};
use crate::time::CivilTime;
use crate::wav::{BextInfo, Format, HEADER_LEN, build_header, build_tail, finalize};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// What happened to one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackRecovery {
    /// Track display name from the journal (e.g. `"TX1"`).
    pub name: String,
    pub file: String,
    /// The file was gone; it is left out of the take.
    pub missing: bool,
    /// Whole valid frames found after the header.
    pub frames_found: u64,
    /// Whole valid frames preserved in this recovered file (`0` if missing).
    pub recovered_frames: u64,
    /// Trailing partial-frame (or post-`final_frames`) bytes cut off from this file.
    pub truncated_bytes: u64,
    /// The header was missing, cut off or wrong and has been rewritten.
    pub header_rewritten: bool,
    /// The track's peak overview (`peaks/<file>.nvpk`) was cut off by the crash or did not match
    /// the repaired file, and was removed so it is built again from the audio.
    pub peaks_removed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    pub tracks: Vec<TrackRecovery>,
    /// Effective/common frame count across all existing recovered tracks (shortest
    /// existing track, or `0` when all track files are missing). Individual tracks may
    /// preserve more frames; see [`TrackRecovery::recovered_frames`] and `max_frames`.
    pub frames: u64,
    /// Shortest recovered frame count among existing tracks (equals `frames`).
    pub min_frames: u64,
    /// Longest recovered frame count among existing tracks.
    pub max_frames: u64,
    /// True when existing recovered tracks have different valid frame counts.
    pub track_length_mismatch: bool,
    /// Human-readable description of track length differences or missing files, if any.
    pub mismatch_note: Option<String>,
    pub rate: u32,
    /// Frames the journal said were `fdatasync`ed but are not there (should be 0).
    pub lost_synced_frames: u64,
    /// Frames the journal knew about but did not mark synced (what a crash can cost).
    pub lost_frames: u64,
}

impl RecoveryReport {
    pub fn seconds(&self) -> f64 {
        self.frames as f64 / f64::from(self.rate.max(1))
    }

    /// Longest recovered track length, in seconds.
    pub fn max_seconds(&self) -> f64 {
        self.max_frames as f64 / f64::from(self.rate.max(1))
    }

    /// Longest stretch that may have been lost, in seconds.
    pub fn lost_seconds(&self) -> f64 {
        self.lost_frames as f64 / f64::from(self.rate.max(1))
    }
}

/// The take folders directly inside `root` whose journal (`take.toml`, or `take.toml.tmp`
/// after a crash before rename) says `recording`. One directory listing, no watching. Sorted by
/// name.
pub fn find_unfinished(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && Journal::read_unfinished(p).is_some())
        .collect();
    found.sort();
    found
}

fn build_mismatch_note(
    reports: &[TrackRecovery],
    min_frames: u64,
    max_frames: u64,
    track_length_mismatch: bool,
) -> Option<String> {
    let any_missing = reports.iter().any(|r| r.missing);
    if !track_length_mismatch && !any_missing {
        return None;
    }
    let details: Vec<String> = reports
        .iter()
        .map(|r| {
            if r.missing {
                format!("{} ({}): missing", r.name, r.file)
            } else if r.truncated_bytes > 0 {
                format!(
                    "{} ({}): {} frames ({} truncated bytes)",
                    r.name, r.file, r.recovered_frames, r.truncated_bytes
                )
            } else {
                format!("{} ({}): {} frames", r.name, r.file, r.recovered_frames)
            }
        })
        .collect();
    if track_length_mismatch {
        Some(format!(
            "Recovered tracks differ in length ({min_frames}..{max_frames} frames): {}",
            details.join("; ")
        ))
    } else {
        Some(format!(
            "Recovered with missing track(s): {}",
            details.join("; ")
        ))
    }
}

/// Repairs an unfinished take in place.
///
/// For each existing file: the header is rebuilt from the journal (so a header cut off midway
/// does not matter), the valid length comes from the file size, any partial trailing frame is
/// stripped, and each track is preserved up to its own valid whole-frame boundary (never
/// truncated down to the shortest track). Marker chunks are written at the end, clamped to each
/// file's recovered length. Nothing is copied. The journal becomes `recovered` and records any
/// track-length difference. A peak overview the crash cut off is removed, so the service builds
/// it again from the repaired audio ([`TrackRecovery::peaks_removed`]).
///
/// `rf64_limit` must be the limit the take was recorded with
/// ([`crate::DEFAULT_RF64_LIMIT`] normally).
pub fn recover_take(dir: &Path, rf64_limit: u64) -> Result<RecoveryReport> {
    let mut journal = match Journal::read_unfinished(dir) {
        Some(j) => j,
        None => {
            let j = Journal::read(dir)?;
            if j.state != TakeState::Recording {
                return Err(Error::Invalid("this take is not unfinished".into()));
            }
            j
        }
    };
    let start = CivilTime::parse_iso(&journal.started).unwrap_or(CivilTime {
        year: 1970,
        month: 1,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
    });
    let bext = BextInfo {
        description: journal.name.clone(),
        start,
        time_reference: journal.time_reference,
    };

    // Pass 1: how much valid whole-frame audio is in each file independently.
    struct Found {
        idx: usize,
        fmt: Format,
        frames: u64,
        size: u64,
    }
    let mut reports = Vec::with_capacity(journal.tracks.len());
    let mut found = Vec::new();
    for (idx, t) in journal.tracks.iter().enumerate() {
        let fmt = Format {
            sample_format: t.sample_format,
            channels: t.channels,
            rate: journal.rate,
        };
        let path = dir.join(&t.file);
        let mut report = TrackRecovery {
            name: t.name.clone(),
            file: t.file.clone(),
            missing: false,
            frames_found: 0,
            recovered_frames: 0,
            truncated_bytes: 0,
            header_rewritten: false,
            peaks_removed: false,
        };
        match fs::metadata(&path) {
            Ok(m) if m.is_file() => {
                let size = m.len();
                let mut frames = size
                    .saturating_sub(HEADER_LEN)
                    .checked_div(fmt.frame_bytes())
                    .unwrap_or(0);
                if let Some(fin) = t.final_frames {
                    frames = frames.min(fin);
                }
                report.frames_found = frames;
                report.recovered_frames = frames;
                found.push(Found {
                    idx,
                    fmt,
                    frames,
                    size,
                });
            }
            _ => report.missing = true,
        }
        reports.push(report);
    }
    let min_frames = found.iter().map(|f| f.frames).min().unwrap_or(0);
    let max_frames = found.iter().map(|f| f.frames).max().unwrap_or(0);
    let track_length_mismatch = found.len() > 1 && min_frames != max_frames;

    // Pass 2: trim partial trailing bytes and rewrite each file to its own valid whole frames.
    // Journal markers beyond the longest surviving track are clamped to `max_frames`; each
    // WAV file's `cue ` list clamps markers to that file's recovered frame count.
    let journal_markers: Vec<_> = journal
        .markers
        .iter()
        .map(|m| {
            let mut m = m.clone();
            m.frame = m.frame.min(max_frames);
            m
        })
        .collect();
    let mut truncated_total = 0;
    for f in &found {
        let path = dir.join(&journal.tracks[f.idx].file);
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        let track_markers: Vec<_> = journal_markers
            .iter()
            .map(|m| {
                let mut m = m.clone();
                m.frame = m.frame.min(f.frames);
                m
            })
            .collect();
        let data_bytes = f.frames * f.fmt.frame_bytes();
        let keep = HEADER_LEN + data_bytes;
        let truncated = f.size.saturating_sub(keep);
        // Does the header already say the right thing?
        let tail_len = build_tail(&track_markers).len() as u64;
        let wanted = build_header(&f.fmt, &bext, data_bytes, tail_len, data_bytes > rf64_limit);
        let mut current = vec![0u8; HEADER_LEN as usize];
        let have = file.read_at(&mut current, 0)?;
        let same = have == current.len() && current == wanted;
        finalize(&file, &f.fmt, &bext, f.frames, &track_markers, rf64_limit)?;
        let r = &mut reports[f.idx];
        r.truncated_bytes = truncated;
        r.header_rewritten = !same;
        truncated_total += truncated;
    }

    // The peak overview is a cache. One a crash cut off (or that does not match the repaired
    // file) is removed, so it is built again from the audio rather than drawn short or wrong.
    for r in &mut reports {
        let pk = peaks_path(dir, &r.file);
        if !pk.exists() {
            continue;
        }
        let good = !r.missing
            && Pyramid::read(&pk).is_ok_and(|p| p.complete && p.frames == r.recovered_frames);
        if !good {
            r.peaks_removed = fs::remove_file(&pk).is_ok();
        }
    }

    let mut lost_synced = 0;
    let mut lost = 0;
    for (t, r) in journal.tracks.iter().zip(&reports) {
        if !r.missing {
            lost_synced = lost_synced.max(t.frames_synced.saturating_sub(r.recovered_frames));
            lost = lost.max(t.frames_written.saturating_sub(r.recovered_frames));
        }
    }

    for (t, r) in journal.tracks.iter_mut().zip(&reports) {
        if !r.missing {
            t.frames_written = r.recovered_frames;
            t.frames_flushed = r.recovered_frames;
            t.frames_synced = r.recovered_frames;
            t.final_frames = Some(r.recovered_frames);
        }
    }
    let mismatch_note =
        build_mismatch_note(&reports, min_frames, max_frames, track_length_mismatch);
    let recovery_tracks: Vec<RecoveryTrackInfo> = reports
        .iter()
        .map(|r| RecoveryTrackInfo {
            name: r.name.clone(),
            file: r.file.clone(),
            frames: r.recovered_frames,
            missing: r.missing,
            truncated_bytes: r.truncated_bytes,
            header_rewritten: r.header_rewritten,
        })
        .collect();

    journal.markers = journal_markers;
    journal.state = TakeState::Recovered;
    journal.recovery = Some(RecoveryInfo {
        frames: min_frames,
        truncated_bytes: truncated_total,
        min_frames: Some(min_frames),
        max_frames: Some(max_frames),
        track_length_mismatch,
        note: mismatch_note.clone(),
        tracks: recovery_tracks,
    });
    journal.write(dir)?;

    Ok(RecoveryReport {
        tracks: reports,
        frames: min_frames,
        min_frames,
        max_frames,
        track_length_mismatch,
        mismatch_note,
        rate: journal.rate,
        lost_synced_frames: lost_synced,
        lost_frames: lost,
    })
}
