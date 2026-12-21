//! Demo export: the presets (as nv-export names them), jobs that finish at once without writing
//! anything, with the file names nv-export gives (`{take}`, `{take} - {track}`, `{n} {part}`),
//! and the folders the assistant may export to (D17.23, D17.29).

use super::studio::{Handled, StudioDemo};
use nv_ipc::{
    Event, ExportConflictPolicy, ExportFileOutcome, ExportFormatSpec, ExportFrameRange,
    ExportJobState, ExportJobStatus, ExportLoudnessReport, ExportPresetSummary, ExportStage,
    ExportTrackSelection, ExportWhat, Request, Response, StudioCaller, StudioEditState,
    StudioLoudnessTarget,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The demo's export side.
pub(super) struct ExportDemo {
    presets: Vec<ExportPresetSummary>,
    jobs: Vec<ExportJobStatus>,
    dirs: Vec<PathBuf>,
    next: u32,
}

/// A preset row: id, name, format, extension, lossy, per track, LUFS target (stereo).
type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    bool,
    bool,
    Option<f64>,
);

const PRESETS: &[Row] = &[
    (
        "youtube-voice-wav",
        "YouTube voice: WAV 24-bit mono (-16 LUFS)",
        "WAV",
        "wav",
        false,
        false,
        Some(-16.0),
    ),
    (
        "youtube-finished-wav",
        "YouTube voice: finished audio (-14 LUFS)",
        "WAV",
        "wav",
        false,
        false,
        Some(-14.0),
    ),
    (
        "podcast-mp3-128-mono",
        "Podcast: MP3 128 kbps mono",
        "MP3 (CBR)",
        "mp3",
        true,
        false,
        Some(-16.0),
    ),
    (
        "podcast-mp3-192-stereo",
        "Podcast: MP3 192 kbps stereo",
        "MP3 (CBR)",
        "mp3",
        true,
        false,
        Some(-16.0),
    ),
    (
        "podcast-opus-64",
        "Podcast: Opus 64 kbps",
        "Opus",
        "opus",
        true,
        false,
        Some(-16.0),
    ),
    (
        "podcast-vorbis-96",
        "Podcast: Vorbis 96 kbps",
        "Vorbis in Ogg",
        "ogg",
        true,
        false,
        Some(-16.0),
    ),
    (
        "archive-flac",
        "Archive: FLAC",
        "FLAC",
        "flac",
        false,
        false,
        None,
    ),
    (
        "broadcast-wav-r128",
        "Broadcast: WAV EBU R128",
        "BWF",
        "wav",
        false,
        false,
        Some(-23.0),
    ),
    (
        "small-opus-speech-32",
        "Small file: Opus for speech",
        "Opus in Ogg",
        "opus",
        true,
        false,
        Some(-16.0),
    ),
    (
        "editing-wav-per-track",
        "Editing: WAV per track",
        "WAV",
        "wav",
        false,
        true,
        None,
    ),
    (
        "apple-alac",
        "Apple: ALAC",
        "ALAC in CAF",
        "caf",
        false,
        false,
        None,
    ),
    (
        "apple-aac-128",
        "Apple: AAC 128 kbps",
        "AAC",
        "m4a",
        true,
        false,
        Some(-16.0),
    ),
];

/// Where the demo pretends to export: the music folder under the home folder, when there is one.
fn default_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Music")
        .join("Norse Voice")
}

impl ExportDemo {
    pub(super) fn new() -> Self {
        let presets = PRESETS
            .iter()
            .map(
                |&(id, name, format, ext, lossy, per_track, lufs)| ExportPresetSummary {
                    id: id.into(),
                    name: name.into(),
                    format: format.into(),
                    extension: ext.into(),
                    lossy,
                    // AAC needs ffmpeg, and the demo pretends it is not installed.
                    needs_ffmpeg: ext == "m4a",
                    available: ext != "m4a",
                    per_track,
                    target_lufs_stereo: lufs,
                    target_lufs_mono: lufs.map(|l| l - 3.0),
                    ceiling_dbtp: lufs.map(|_| -1.0),
                    settings_summary: vec![
                        ("Format".into(), format.into()),
                        ("Sample rate".into(), "48 kHz".into()),
                    ],
                },
            )
            .collect();
        ExportDemo {
            presets,
            jobs: Vec::new(),
            dirs: vec![default_dir()],
            next: 1,
        }
    }
}

fn format_spec_info(spec: ExportFormatSpec) -> (&'static str, &'static str, bool) {
    match spec {
        ExportFormatSpec::Wav { .. } => ("WAV", "wav", false),
        ExportFormatSpec::Bwf { .. } => ("BWF", "wav", false),
        ExportFormatSpec::Aiff { .. } => ("AIFF", "aiff", false),
        ExportFormatSpec::Caf { .. } => ("CAF", "caf", false),
        ExportFormatSpec::Flac { .. } => ("FLAC", "flac", false),
        ExportFormatSpec::Alac => ("ALAC in CAF", "caf", false),
        ExportFormatSpec::Mp3 { .. } => ("MP3 (CBR)", "mp3", true),
        ExportFormatSpec::Opus { .. } => ("Opus", "opus", true),
        ExportFormatSpec::Vorbis { .. } => ("Vorbis in Ogg", "ogg", true),
        ExportFormatSpec::Aac { .. } => ("AAC", "m4a", true),
    }
}

fn cut_union(edits: &StudioEditState, total: u64) -> Vec<(u64, u64)> {
    let mut cuts: Vec<(u64, u64)> = edits
        .cuts
        .iter()
        .map(|c| (c.from.min(total), c.to.min(total)))
        .filter(|(a, b)| a < b)
        .collect();
    cuts.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (a, b) in cuts {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn to_raw(cuts: &[(u64, u64)], edited_frame: u64) -> u64 {
    let mut t = edited_frame;
    for &(a, b) in cuts {
        if a <= t {
            t += b - a;
        } else {
            break;
        }
    }
    t
}

fn plan_segments(
    what: ExportWhat,
    edits: &StudioEditState,
    pauses: &[u64],
    total: u64,
    (raw_lo, raw_hi): (u64, u64),
    edited: bool,
    split_at_pauses: bool,
) -> Vec<(Option<usize>, String, u64)> {
    let union = if edited {
        cut_union(edits, total)
    } else {
        Vec::new()
    };
    let mut intervals: Vec<(u64, u64, String)> = match what {
        ExportWhat::Lines => Vec::new(),
        ExportWhat::Parts => {
            let mut parts = edits.parts.clone();
            parts.sort_by_key(|p| p.at);
            let mut starts: Vec<(u64, String)> = vec![(0, String::new())];
            for p in &parts {
                let mut at = p.at;
                if let Some(r) = union.iter().find(|r| r.0 <= at && at < r.1) {
                    at = r.1;
                }
                if at >= total {
                    continue;
                }
                if at == 0 {
                    starts[0].1.clone_from(&p.name);
                } else if !starts.last().is_some_and(|l| l.0 == at) {
                    starts.push((at, p.name.clone()));
                }
            }
            let mut out = Vec::new();
            for (i, (from, name)) in starts.iter().enumerate() {
                let to = starts.get(i + 1).map_or(total, |s| s.0);
                let a = (*from).max(raw_lo);
                let b = to.min(raw_hi);
                if a < b {
                    out.push((a, b, name.clone()));
                }
            }
            out
        }
        ExportWhat::Mix | ExportWhat::Tracks => {
            if raw_lo < raw_hi {
                vec![(raw_lo, raw_hi, String::new())]
            } else {
                Vec::new()
            }
        }
    };

    if split_at_pauses && !pauses.is_empty() {
        let mut pause_ats: Vec<u64> = pauses
            .iter()
            .filter_map(|&p| {
                let mut at = p;
                if let Some(r) = union.iter().find(|r| r.0 <= at && at < r.1) {
                    at = r.1;
                }
                (at > raw_lo && at < raw_hi).then_some(at)
            })
            .collect();
        pause_ats.sort_unstable();
        pause_ats.dedup();
        if !pause_ats.is_empty() {
            let mut split = Vec::new();
            for (a, b, name) in intervals {
                let mut cur = a;
                for &at in &pause_ats {
                    if at > cur && at < b {
                        split.push((cur, at, name.clone()));
                        cur = at;
                    }
                }
                if cur < b {
                    split.push((cur, b, name));
                }
            }
            intervals = split;
        }
    }

    let kept: Vec<(String, u64)> = intervals
        .into_iter()
        .filter_map(|(a, b, name)| {
            let cut: u64 = union
                .iter()
                .map(|&(ca, cb)| cb.min(b).saturating_sub(ca.max(a)))
                .sum();
            let frames = (b - a).saturating_sub(cut);
            (frames > 0).then_some((name, frames))
        })
        .collect();

    let multi = what == ExportWhat::Parts || (split_at_pauses && kept.len() > 1);
    kept.into_iter()
        .enumerate()
        .map(|(i, (name, frames))| (multi.then_some(i + 1), name, frames))
        .collect()
}

struct ExportStartArgs {
    take: String,
    preset: Option<String>,
    format: Option<ExportFormatSpec>,
    what: ExportWhat,
    target_dir: Option<PathBuf>,
    edited: bool,
    by: StudioCaller,
    base_name: Option<String>,
    conflict: Option<ExportConflictPolicy>,
    tracks: Option<ExportTrackSelection>,
    range: Option<ExportFrameRange>,
    split_at_pauses: bool,
    chapter_timestamps: bool,
    loudness_override: Option<StudioLoudnessTarget>,
}

fn start(s: &mut StudioDemo, args: ExportStartArgs) -> Result<Response, String> {
    let ExportStartArgs {
        take,
        preset,
        format,
        what,
        target_dir,
        edited,
        by,
        base_name,
        conflict,
        tracks,
        range,
        split_at_pauses,
        chapter_timestamps,
        loudness_override,
    } = args;
    if by == StudioCaller::Agent && conflict == Some(ExportConflictPolicy::Replace) {
        return Err("The assistant cannot replace existing export files; use keep-both.".into());
    }
    let clean_base_name = match base_name {
        Some(b) => {
            let trimmed = b.trim();
            if trimmed.is_empty() {
                return Err("Export base_name must not be empty.".into());
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    let dir = target_dir.unwrap_or_else(|| default_dir().join(&take).join("Export"));
    if by == StudioCaller::Agent && !s.export.dirs.iter().any(|d| dir.starts_with(d)) {
        return Err(format!(
            "The assistant may only export to folders you chose in the app. Pick {} in the \
             export dialog once to allow it.",
            dir.display()
        ));
    }
    let p = match &preset {
        Some(id) => s
            .export
            .presets
            .iter()
            .find(|p| p.id == *id)
            .cloned()
            .ok_or_else(|| format!("There is no export preset {id}."))?,
        None => s.export.presets[0].clone(),
    };
    let ffmpeg_ok = s
        .export
        .presets
        .iter()
        .all(|pr| !pr.needs_ffmpeg || pr.available);
    let (ext, lossy) = if let Some(spec) = format {
        if matches!(spec, ExportFormatSpec::Aac { .. }) && !ffmpeg_ok {
            return Err("AAC export needs FFmpeg, which is not installed.".into());
        }
        let (_, ext, lossy) = format_spec_info(spec);
        (ext.to_owned(), lossy)
    } else {
        if !p.available {
            return Err(format!(
                "{} needs ffmpeg, which is not installed. Install ffmpeg, or pick another preset.",
                p.name
            ));
        }
        (p.extension.clone(), p.lossy)
    };
    let loudness_target = match loudness_override {
        None | Some(StudioLoudnessTarget::FollowExport) => p
            .target_lufs_stereo
            .map(|t| (t, p.ceiling_dbtp.unwrap_or(-1.0))),
        Some(StudioLoudnessTarget::Lufs {
            integrated_lufs,
            true_peak_max_db,
            ..
        }) => Some((f64::from(integrated_lufs), f64::from(true_peak_max_db))),
        Some(StudioLoudnessTarget::Rms {
            rms_db,
            peak_max_db,
            ..
        }) => Some((f64::from(rms_db), f64::from(peak_max_db))),
    };

    let t = s
        .takes
        .get(&take)
        .ok_or_else(|| format!("There is no take called {take}."))?;
    let summary = &t.detail.summary;
    if s.transport.is_open() && s.transport.take_id() == Some(take.as_str()) {
        return Err("Stop the recording before you export this take.".into());
    }
    let edits = crate::studio::export::edits_of(&t.detail);
    if what == ExportWhat::Lines && crate::studio::export::chosen_lines(&t.detail).is_empty() {
        return Err("This take has no recorded script lines.".into());
    }
    if what == ExportWhat::Parts && edits.parts.is_empty() {
        return Err("The take has no parts. Split it into parts first, or export the mix.".into());
    }

    let existing_tracks: Vec<String> = summary
        .tracks
        .iter()
        .filter(|tr| tr.exists)
        .map(|tr| tr.name.clone())
        .collect();
    let validate_tracks = |names: &[String]| -> Result<(), String> {
        for n in names {
            if !existing_tracks.iter().any(|e| e == n) {
                return Err(format!("Take has no existing track named {n:?}."));
            }
        }
        Ok(())
    };
    let (per_track, selected_tracks): (bool, Vec<String>) = match &tracks {
        Some(ExportTrackSelection::PerTrack(names)) => {
            if names.is_empty() {
                (true, existing_tracks.clone())
            } else {
                validate_tracks(names)?;
                (true, names.clone())
            }
        }
        Some(ExportTrackSelection::Track(name)) => {
            validate_tracks(std::slice::from_ref(name))?;
            (false, vec![name.clone()])
        }
        Some(ExportTrackSelection::Sum(names)) => {
            if !names.is_empty() {
                validate_tracks(names)?;
            }
            (false, vec!["Mix".into()])
        }
        Some(ExportTrackSelection::Mix) => (false, vec!["Mix".into()]),
        None => match what {
            ExportWhat::Tracks => (true, existing_tracks.clone()),
            ExportWhat::Mix | ExportWhat::Parts | ExportWhat::Lines => (false, vec!["Mix".into()]),
        },
    };

    let edited_total = if edited {
        summary.edited_frames
    } else {
        summary.frames
    };
    let (raw_lo, raw_hi) = if let Some(r) = range {
        if r.from_frame >= r.to_frame {
            return Err(format!(
                "export range to_frame ({}) must be greater than from_frame ({})",
                r.to_frame, r.from_frame
            ));
        }
        if r.to_frame > edited_total {
            return Err(format!(
                "export range [{}..{}) exceeds take length ({} frames)",
                r.from_frame, r.to_frame, edited_total
            ));
        }
        if edited {
            let union = cut_union(&t.detail.edits, summary.frames);
            let lo = to_raw(&union, r.from_frame);
            let hi = if r.to_frame == edited_total {
                summary.frames
            } else {
                to_raw(&union, r.to_frame).min(summary.frames)
            };
            (lo, hi)
        } else {
            (r.from_frame, r.to_frame)
        }
    } else {
        (0, summary.frames)
    };

    let pause_ats: Vec<u64> = t.detail.pauses.iter().map(|pa| pa.at_frame).collect();
    let mut segments = plan_segments(
        what,
        &edits,
        &pause_ats,
        summary.frames,
        (raw_lo, raw_hi),
        edited,
        split_at_pauses,
    );
    if what == ExportWhat::Lines {
        let union = if edited {
            cut_union(&edits, summary.frames)
        } else {
            Vec::new()
        };
        segments = crate::studio::export::line_segments(&t.detail, &union);
    }
    if segments.is_empty() {
        return Err("nothing to export: edited take has zero frames".into());
    }

    let take_base = clean_base_name.as_deref().unwrap_or(&summary.name);
    let take_base_safe = crate::studio::export::sanitize(take_base);
    let fallback_prefix = match what {
        ExportWhat::Parts => "Chapter",
        ExportWhat::Lines => "Line",
        ExportWhat::Mix | ExportWhat::Tracks => "Part",
    };
    let digits = crate::studio::export::digits(what, &segments);
    let mut planned_items: Vec<(String, Option<String>, u64)> = Vec::new();
    if per_track {
        for track_name in &selected_tracks {
            let track_safe = crate::studio::export::sanitize(track_name);
            for (part_idx, part_name, seg_frames) in &segments {
                let (stem, part_label) = match part_idx {
                    None => (format!("{take_base_safe} - {track_safe}"), None),
                    Some(n) => {
                        let shown = if part_name.trim().is_empty() {
                            format!("{fallback_prefix} {n}")
                        } else {
                            part_name.clone()
                        };
                        let part_safe = crate::studio::export::sanitize(&shown);
                        (
                            format!("{take_base_safe} - {n:0digits$} {part_safe} - {track_safe}"),
                            Some(shown),
                        )
                    }
                };
                planned_items.push((stem, part_label, *seg_frames));
            }
        }
    } else {
        for (part_idx, part_name, seg_frames) in &segments {
            let (stem, part_label) = match part_idx {
                None => (take_base_safe.clone(), None),
                Some(n) => {
                    let shown = if part_name.trim().is_empty() {
                        format!("{fallback_prefix} {n}")
                    } else {
                        part_name.clone()
                    };
                    let part_safe = crate::studio::export::sanitize(&shown);
                    (
                        format!("{take_base_safe} - {n:0digits$} {part_safe}"),
                        Some(shown),
                    )
                }
            };
            planned_items.push((stem, part_label, *seg_frames));
        }
    }

    let mut used = HashSet::new();
    let files: Vec<ExportFileOutcome> = planned_items
        .into_iter()
        .map(|(stem, part, seg_frames)| {
            let mut candidate = format!("{stem}.{ext}");
            if used.contains(&candidate) {
                let mut k = 2usize;
                loop {
                    let next = format!("{stem} ({k}).{ext}");
                    if !used.contains(&next) {
                        candidate = next;
                        break;
                    }
                    k += 1;
                }
            }
            used.insert(candidate.clone());
            ExportFileOutcome {
                part_name: part,
                ..outcome(
                    &dir,
                    &candidate,
                    &p,
                    lossy,
                    loudness_target,
                    seg_frames,
                    summary.rate,
                )
            }
        })
        .collect();
    let files_planned: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
    let chapter_timestamps_file =
        (chapter_timestamps && edited && !t.detail.edits.parts.is_empty())
            .then(|| dir.join(format!("{take_base_safe} - chapters.txt")));
    let job = ExportJobStatus {
        job_id: format!("export-{}", s.export.next),
        take,
        preset: Some(p.id.clone()),
        format,
        what,
        target_dir: dir,
        edited,
        state: ExportJobState::Done,
        stage: Some(ExportStage::Finishing),
        fraction: 1.0,
        files_planned,
        files,
        chapter_timestamps_file,
        error: None,
    };
    s.export.next += 1;
    s.export.jobs.push(job.clone());
    s.emit(Event::StudioExportProgress {
        job_id: job.job_id.clone(),
        stage: ExportStage::Finishing,
        fraction: 1.0,
    });
    s.emit(Event::StudioExportDone {
        job: Box::new(job.clone()),
    });
    Ok(Response::StudioExportJob { job })
}

fn outcome(
    dir: &Path,
    file_name: &str,
    p: &ExportPresetSummary,
    lossy: bool,
    loudness_target: Option<(f64, f64)>,
    frames: u64,
    rate: u32,
) -> ExportFileOutcome {
    let channels: u16 = if p.id.contains("mono") || p.id.contains("voice") {
        1
    } else {
        2
    };
    let secs = frames as f64 / f64::from(rate.max(1));
    let bytes = if lossy {
        (secs * 128_000.0 / 8.0) as u64
    } else {
        frames * u64::from(channels) * 3
    };
    ExportFileOutcome {
        path: dir.join(file_name),
        part_name: None,
        bytes,
        sample_rate: rate,
        channels,
        frames,
        loudness: loudness_target.map(|(target, ceiling)| ExportLoudnessReport {
            measured_lufs: -19.4,
            measured_true_peak_dbtp: -3.1,
            target_lufs: target,
            ceiling_dbtp: ceiling,
            change_db: target + 19.4,
            limited: target > -16.5,
            result_lufs: target,
            result_true_peak_dbtp: ceiling,
            meets_target: true,
        }),
    }
}

/// Answers export requests.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    Handled::Done(match req {
        Request::StudioExportPresets => Ok(Response::StudioExportPresets {
            presets: s.export.presets.clone(),
        }),
        Request::StudioExportStart {
            take,
            preset,
            format,
            what,
            target_dir,
            edited,
            by,
            base_name,
            conflict,
            tracks,
            range,
            split_at_pauses,
            loudness_override,
            chapter_timestamps,
            enhanced: _,
        } => start(
            s,
            ExportStartArgs {
                take,
                preset,
                format,
                what,
                target_dir,
                edited,
                by,
                base_name,
                conflict,
                tracks,
                range,
                split_at_pauses,
                chapter_timestamps,
                loudness_override,
            },
        ),
        Request::StudioExportStatus { job_id } => s
            .export
            .jobs
            .iter()
            .find(|j| j.job_id == job_id)
            .map(|j| Response::StudioExportJob { job: j.clone() })
            .ok_or_else(|| format!("There is no export {job_id}.")),
        Request::StudioExportCancel { job_id } => {
            match s.export.jobs.iter().find(|j| j.job_id == job_id) {
                Some(j) if j.state == ExportJobState::Done => {
                    Err("The export is finished already, so there is nothing to cancel.".into())
                }
                Some(_) => {
                    let Some(j) = s.export.jobs.iter_mut().find(|j| j.job_id == job_id) else {
                        return Handled::Done(Err(format!("There is no export {job_id}.")));
                    };
                    j.state = ExportJobState::Cancelled;
                    j.files.clear();
                    let job = j.clone();
                    s.emit(Event::StudioExportDone {
                        job: Box::new(job.clone()),
                    });
                    Ok(Response::StudioExportJob { job })
                }
                None => Err(format!("There is no export {job_id}.")),
            }
        }
        Request::StudioExportKnownDirs => Ok(Response::StudioExportDirs {
            dirs: s.export.dirs.clone(),
        }),
        Request::StudioExportAllowDir { dir } => {
            if !s.export.dirs.contains(&dir) {
                s.export.dirs.push(dir);
            }
            Ok(Response::StudioExportDirs {
                dirs: s.export.dirs.clone(),
            })
        }
        other => return Handled::Pass(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_finishes_with_files_per_part_and_the_assistant_needs_a_known_folder() {
        let mut s = StudioDemo::new();
        let take = s.takes.takes[0].id().to_owned();
        let start = |what, by, dir: Option<PathBuf>| Request::StudioExportStart {
            take: take.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what,
            target_dir: dir,
            edited: true,
            by,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        };
        let Response::StudioExportJob { job } = s
            .handle(start(ExportWhat::Parts, StudioCaller::User, None))
            .unwrap()
        else {
            panic!("a job");
        };
        assert_eq!(job.state, ExportJobState::Done);
        assert_eq!(job.files.len(), 3, "Intro, Setup, First test");
        let names: Vec<String> = job
            .files
            .iter()
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "Episode 13 - 01 Intro.wav",
                "Episode 13 - 02 Setup.wav",
                "Episode 13 - 03 First test.wav"
            ],
            "the names nv-export gives"
        );
        assert!(
            job.files
                .iter()
                .all(|f| f.loudness.is_some_and(|l| l.meets_target))
        );
        let elsewhere = PathBuf::from("/srv/elsewhere");
        assert!(
            s.handle(start(
                ExportWhat::Mix,
                StudioCaller::Agent,
                Some(elsewhere.clone())
            ))
            .is_err()
        );
        s.handle(Request::StudioExportAllowDir {
            dir: elsewhere.clone(),
        })
        .unwrap();
        assert!(
            s.handle(start(ExportWhat::Mix, StudioCaller::Agent, Some(elsewhere)))
                .is_ok()
        );
    }

    #[test]
    fn extended_export_options_plan_files_and_refuse_agent_replace() {
        let mut s = StudioDemo::new();
        let take = s.takes.takes[0].id().to_owned();
        // Agent cannot replace existing files.
        assert!(
            s.handle(Request::StudioExportStart {
                take: take.clone(),
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: None,
                edited: true,
                by: StudioCaller::Agent,
                base_name: None,
                conflict: Some(ExportConflictPolicy::Replace),
                tracks: None,
                range: None,
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            })
            .is_err()
        );
        // Custom base_name, format, range, tracks, split_at_pauses and loudness_override.
        let Response::StudioExportJob { job } = s
            .handle(Request::StudioExportStart {
                take: take.clone(),
                preset: Some("youtube-voice-wav".into()),
                format: Some(ExportFormatSpec::Flac { bits: 24 }),
                what: ExportWhat::Mix,
                target_dir: None,
                edited: true,
                by: StudioCaller::User,
                base_name: Some("Custom cut".into()),
                conflict: Some(ExportConflictPolicy::Replace),
                tracks: Some(ExportTrackSelection::Mix),
                range: Some(ExportFrameRange {
                    from_frame: 0,
                    to_frame: 48_000 * 10,
                }),
                split_at_pauses: false,
                loudness_override: Some(StudioLoudnessTarget::Lufs {
                    integrated_lufs: -14.0,
                    mono_lufs: None,
                    tolerance_lu: 1.0,
                    true_peak_max_db: -1.5,
                }),
                chapter_timestamps: false,
                enhanced: false,
            })
            .unwrap()
        else {
            panic!("a job");
        };
        assert_eq!(job.files_planned.len(), 1);
        assert_eq!(
            job.files_planned[0].file_name().unwrap().to_string_lossy(),
            "Custom cut.flac"
        );
        assert_eq!(job.files[0].frames, 48_000 * 10);
        let l = job.files[0].loudness.unwrap();
        assert_eq!(l.target_lufs, -14.0);
        assert_eq!(l.ceiling_dbtp, -1.5);

        // split_at_pauses across Episode 13's pause splits into 2 files.
        let Response::StudioExportJob { job } = s
            .handle(Request::StudioExportStart {
                take,
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: None,
                edited: true,
                by: StudioCaller::User,
                base_name: None,
                conflict: Some(ExportConflictPolicy::KeepBoth),
                tracks: None,
                range: None,
                split_at_pauses: true,
                loudness_override: None,
                chapter_timestamps: true,
                enhanced: false,
            })
            .unwrap()
        else {
            panic!("a split job");
        };
        assert_eq!(job.files_planned.len(), 2);
        assert_eq!(
            job.files_planned
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["Episode 13 - 01 Part 1.wav", "Episode 13 - 02 Part 2.wav"]
        );
        assert_eq!(
            job.chapter_timestamps_file
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
            Some("Episode 13 - chapters.txt".to_owned())
        );
    }
}
