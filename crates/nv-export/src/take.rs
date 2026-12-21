//! Take and edit-list assembly and export (`PartPlan`, whole-take and per-part).

use std::collections::HashMap;
use std::f64::consts::FRAC_PI_2;
use std::path::{Path, PathBuf};

use nv_record::naming::sanitize_component;
use nv_record::{EditList, Journal, PartPlan, Piece, SilenceFill, TrackPlan, inspect_take};

use crate::audio::{Audio, WavReader};
use crate::chapters::{ChapterMark, chapters_from_edits, format_youtube_timestamps};
use crate::control::{Control, Stage};
use crate::crossfade::{DEFAULT_CUT_FADE_MS, crossfade_frames, fade_cut_boundaries};
use crate::error::ExportError;
use crate::export::{
    ConflictPolicy, ExportOutcome, check_dir_writable, export_inner, export_inner_with_chapters,
    prepare, resolve_batch_paths_with, resolve_unique_path,
};
use crate::loudness;
use crate::presets::{Capabilities, ExportSettings};
use crate::report::ExportBatchReport;

/// Default file name for a take's captured room tone inside the take folder.
pub const ROOM_TONE_FILE: &str = "room-tone.wav";

/// Default crossfade length (ms) for [`SilenceFill::RoomTone`] boundaries and loop wraps.
pub const DEFAULT_ROOM_TONE_FADE_MS: f64 = 50.0;

/// How [`nv_record::SilenceFill::RoomTone`] stretches are filled during assembly.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum RoomToneFill {
    /// Look for `room-tone.wav` in the take folder; if absent, fall back to smooth
    /// digital silence (zeroes with soft boundary fades).
    #[default]
    Auto,
    /// Load room tone from a specific WAV file (fails if missing or empty).
    File(PathBuf),
    /// Use an in-memory room-tone clip.
    Audio(Audio),
    /// Synthesise deterministic low-level comfort pink noise at the given RMS level
    /// in dBFS (for example `-60.0`).
    NoiseFloor {
        /// Target RMS level in dBFS (must be finite and `<= 0.0`).
        rms_dbfs: f32,
    },
    /// Fill with digital silence (zeroes) and soft boundary fades.
    Digital,
}

/// Options controlling how a [`nv_record::PartPlan`] is assembled from source tracks.
#[derive(Debug, Clone, PartialEq)]
pub struct AssemblyOptions {
    /// Soft crossfade duration at cut and digital-silence boundaries, in milliseconds
    /// (default: [`DEFAULT_CUT_FADE_MS`], 10.0 ms). Set to `0.0` for hard cuts.
    pub cut_fade_ms: f64,
    /// Crossfade duration when transitioning into/out of or looping room tone, in
    /// milliseconds (default: [`DEFAULT_ROOM_TONE_FADE_MS`], 50.0 ms).
    pub room_tone_fade_ms: f64,
    /// How [`nv_record::SilenceFill::RoomTone`] spans are filled.
    pub room_tone: RoomToneFill,
    /// The edit state whose level changes ([`nv_record::edits::Op::Gain`], from "Reduce breaths"
    /// and "Fix pops") are applied to every [`Piece::Source`] stretch. `None`: no level changes.
    /// The take exports ([`export_take_to_file`], [`export_take_to_dir`]) fill this in from
    /// `edits.toml` when edits are applied.
    pub gains: Option<nv_record::EditState>,
}

impl Default for AssemblyOptions {
    fn default() -> Self {
        Self {
            cut_fade_ms: DEFAULT_CUT_FADE_MS,
            room_tone_fade_ms: DEFAULT_ROOM_TONE_FADE_MS,
            room_tone: RoomToneFill::Auto,
            gains: None,
        }
    }
}

/// Which track(s) from a take to include in the export.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TrackSelection {
    /// Export the take's `"Mix"` track if present; otherwise sum all tracks in the take.
    #[default]
    Mix,
    /// Sum the named tracks after applying per-track edits (silences and nudges).
    /// When the list is empty, all non-`"Mix"` tracks are summed (or `"Mix"` if alone).
    Sum(Vec<String>),
    /// Export a single named track (for example `"TX1"` or `"Mix"`).
    Track(String),
    /// Export one file per track. When the list is empty, every track in the take is
    /// exported; otherwise only the named tracks.
    PerTrack(Vec<String>),
}

/// Whether to export the whole edited take as one file or one file per part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportScope {
    /// Export the entire edited recording (from `EditList::plan_take`) as one file
    /// (or one file per track when [`TrackSelection::PerTrack`] is selected).
    #[default]
    WholeTake,
    /// Export one file per part (from `EditList::plan_parts`). Empty parts are skipped.
    PerPart,
    /// Export one file per entry in [`TakeExportOptions::ranges`]. Empty ones are skipped. They
    /// share one loudness gain, so short pieces of one voice keep their level next to each other.
    Ranges,
}

/// One stretch of a take that becomes a file of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRange {
    /// The number in its file name.
    pub number: usize,
    /// First raw frame.
    pub from: u64,
    /// End, in raw frames.
    pub to: u64,
    /// The name in its file name.
    pub name: String,
}

/// Configuration for exporting a recorded take directory.
#[derive(Debug, Clone)]
pub struct TakeExportOptions {
    /// Codec, sample rate, channel mode and loudness target.
    pub settings: ExportSettings,
    /// Whole take or one file per part.
    pub scope: ExportScope,
    /// Which track(s) to export.
    pub tracks: TrackSelection,
    /// Whether to apply `edits.toml` (`true`) or export the raw unedited take (`false`).
    pub apply_edits: bool,
    /// How to handle filename collisions on disk.
    pub conflict: ConflictPolicy,
    /// Assembly options (10 ms cut crossfades, 50 ms room-tone crossfades, room tone source).
    pub assembly: AssemblyOptions,
    /// Optional base file name (without extension) for whole-take export to a folder.
    /// Defaults to the take's name from `take.toml`.
    pub base_name: Option<String>,
    /// Optional frame range `[from_frame, to_frame)` in edited frames (or raw frames when
    /// `apply_edits == false`) to export. `None` exports the full take/parts.
    pub range: Option<(u64, u64)>,
    /// The files of [`ExportScope::Ranges`].
    pub ranges: Vec<NamedRange>,
    /// Parts (raw frame and name) to use when the edit list has none.
    pub default_parts: Vec<(u64, String)>,
    /// Split output into separate files at recorded pause seams (`journal.pauses`).
    pub split_at_pauses: bool,
    /// Write a YouTube-ready `<name> - chapters.txt` timestamps file alongside exported audio when
    /// chapters exist (`apply_edits` must be `true`).
    pub write_chapter_timestamps: bool,
}

impl TakeExportOptions {
    /// Sensible defaults for exporting an edited whole-take mix with collision-safe names.
    pub fn new(settings: ExportSettings) -> Self {
        Self {
            settings,
            scope: ExportScope::WholeTake,
            tracks: TrackSelection::Mix,
            apply_edits: true,
            conflict: ConflictPolicy::Unique,
            assembly: AssemblyOptions::default(),
            base_name: None,
            range: None,
            ranges: Vec::new(),
            default_parts: Vec::new(),
            split_at_pauses: false,
            write_chapter_timestamps: false,
        }
    }
}

/// One produced file in a take export, with context on which part/track it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportedItem {
    /// Part name (empty for whole take or an unnamed first part).
    pub part_name: String,
    /// Track name (for single-track or per-track exports; empty for a summed mix).
    pub track_name: String,
    /// 1-based part index (`Some` in [`ExportScope::PerPart`], `None` for whole take).
    pub part_index: Option<usize>,
    /// Underlying file export outcome (path, bytes, rate, channels, frames, loudness).
    pub outcome: ExportOutcome,
}

/// A planned destination path for one item in a take export batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedExportPath {
    /// Part name (empty for whole take or an unnamed first part).
    pub part_name: String,
    /// Track name (for single-track or per-track exports; empty for a summed mix).
    pub track_name: String,
    /// 1-based part index (`Some` in [`ExportScope::PerPart`], `None` for whole take).
    pub part_index: Option<usize>,
    /// Collision-resolved output file path.
    pub path: PathBuf,
    /// True if `path` already existed on disk before this export (possible under
    /// [`ConflictPolicy::Overwrite`]).
    pub existed_before: bool,
}

/// Summary of a completed take export (one or more files).
#[derive(Debug, Clone, PartialEq)]
pub struct TakeExportOutcome {
    /// All exported files, in export order.
    pub items: Vec<ExportedItem>,
    /// Total bytes written across all files.
    pub total_bytes: u64,
    /// Per-file and batch summary report (duration, format, measured/target/change loudness).
    pub report: ExportBatchReport,
    /// Path to the generated YouTube-ready chapter timestamps `.txt` file, if requested and written.
    pub chapter_timestamps_file: Option<PathBuf>,
}

impl TakeExportOutcome {
    /// Format a human-readable summary table covering every exported file.
    pub fn format_report(&self) -> String {
        self.report.format_report()
    }
}

/// Source audio for assembling a track plan.
enum TrackSource<'a> {
    Reader(&'a mut WavReader),
    Memory(&'a Audio),
}

impl TrackSource<'_> {
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Reader(r) => r.sample_rate(),
            Self::Memory(a) => a.sample_rate,
        }
    }

    fn channels(&self) -> u16 {
        match self {
            Self::Reader(r) => r.channels(),
            Self::Memory(a) => a.channels,
        }
    }

    fn read_frames(
        &mut self,
        from: u64,
        frames: u64,
        check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
    ) -> Result<Audio, ExportError> {
        match self {
            Self::Reader(r) => r.read_frames(from, frames, check),
            Self::Memory(a) => {
                check(0.0)?;
                let avail = a.frames() as u64;
                if from.saturating_add(frames) > avail {
                    return Err(ExportError::InvalidInput(format!(
                        "audio span [{from}..{}) exceeds available {avail} frames",
                        from.saturating_add(frames)
                    )));
                }
                let ch = a.channels as usize;
                let start = from as usize * ch;
                let end = (from + frames) as usize * ch;
                Audio::new(a.sample_rate, a.channels, a.samples[start..end].to_vec())
            }
        }
    }
}

/// Resolved room-tone source ready to adapt to any track rate/channel count.
#[derive(Debug, Clone)]
enum RoomToneSource {
    Clip(Audio),
    NoiseFloor(f32),
    Digital,
}

impl RoomToneSource {
    fn resolve(take_dir: Option<&Path>, fill: &RoomToneFill) -> Result<Self, ExportError> {
        match fill {
            RoomToneFill::Auto => {
                if let Some(dir) = take_dir {
                    let p = dir.join(ROOM_TONE_FILE);
                    if p.is_file() {
                        let a = Audio::read_wav(&p)?;
                        if a.frames() > 0 {
                            return Ok(Self::Clip(a));
                        }
                    }
                }
                Ok(Self::Digital)
            }
            RoomToneFill::File(path) => {
                let a = Audio::read_wav(path)?;
                if a.frames() == 0 {
                    return Err(ExportError::InvalidInput(format!(
                        "room tone file {} is empty",
                        path.display()
                    )));
                }
                Ok(Self::Clip(a))
            }
            RoomToneFill::Audio(a) => {
                if a.frames() == 0 {
                    return Err(ExportError::InvalidInput("room tone audio is empty".into()));
                }
                Ok(Self::Clip(a.clone()))
            }
            RoomToneFill::NoiseFloor { rms_dbfs } => {
                if !rms_dbfs.is_finite() || *rms_dbfs > 0.0 {
                    return Err(ExportError::InvalidInput(format!(
                        "room tone noise floor must be finite and <= 0 dBFS, got {rms_dbfs}"
                    )));
                }
                Ok(Self::NoiseFloor(*rms_dbfs))
            }
            RoomToneFill::Digital => Ok(Self::Digital),
        }
    }

    fn is_digital(&self) -> bool {
        matches!(self, Self::Digital)
    }

    fn prepare_clip(
        &self,
        rate: u32,
        channels: u16,
        ctl: &mut Control,
    ) -> Result<Option<Audio>, ExportError> {
        match self {
            Self::Digital => Ok(None),
            Self::Clip(a) => {
                let ch_adapted = if a.channels == channels {
                    a.clone()
                } else {
                    a.with_channels(channels)?
                };
                let resampled = if ch_adapted.sample_rate == rate {
                    ch_adapted
                } else {
                    ch_adapted.resampled(rate, &mut |f| ctl.step(f))?
                };
                Ok(Some(resampled))
            }
            Self::NoiseFloor(rms_dbfs) => Ok(Some(comfort_pink_noise(rate, channels, *rms_dbfs)?)),
        }
    }
}

/// Assemble a single [`TrackPlan`] from a seekable [`WavReader`].
///
/// Copies all [`Piece::Source`] spans, fills [`Piece::Silence`] spans (with room-tone
/// looping and 50 ms crossfades when `room_tone` or `opts.room_tone` is active), and
/// applies `opts.cut_fade_ms` (default 10 ms) soft fades at cut and digital-silence
/// boundaries.
pub fn assemble_track_plan(
    source: &mut WavReader,
    plan: &TrackPlan,
    total_frames: u64,
    opts: &AssemblyOptions,
    room_tone: Option<&Audio>,
    ctl: &mut Control,
) -> Result<Audio, ExportError> {
    let rt = match room_tone {
        Some(a) => RoomToneSource::resolve(None, &RoomToneFill::Audio(a.clone()))?,
        None => RoomToneSource::resolve(None, &opts.room_tone)?,
    };
    let mut src = TrackSource::Reader(source);
    assemble_track_impl(&mut src, plan, total_frames, opts, &rt, ctl)
}

/// Assemble a single [`TrackPlan`] from an in-memory [`Audio`] buffer.
pub fn assemble_track_plan_from_audio(
    source: &Audio,
    plan: &TrackPlan,
    total_frames: u64,
    opts: &AssemblyOptions,
    room_tone: Option<&Audio>,
    ctl: &mut Control,
) -> Result<Audio, ExportError> {
    let rt = match room_tone {
        Some(a) => RoomToneSource::resolve(None, &RoomToneFill::Audio(a.clone()))?,
        None => RoomToneSource::resolve(None, &opts.room_tone)?,
    };
    let mut src = TrackSource::Memory(source);
    assemble_track_impl(&mut src, plan, total_frames, opts, &rt, ctl)
}

/// Assemble a [`PartPlan`] from a take directory and its [`Journal`].
///
/// When `plan.tracks` has one entry, that track is assembled directly. When it has
/// multiple entries, each track is assembled according to its own [`TrackPlan`] and
/// summed into a single mix buffer.
pub fn assemble_part_plan(
    take_dir: &Path,
    journal: &Journal,
    plan: &PartPlan,
    opts: &AssemblyOptions,
    ctl: &mut Control,
) -> Result<Audio, ExportError> {
    let rt = RoomToneSource::resolve(Some(take_dir), &opts.room_tone)?;
    let mut readers = open_track_readers(take_dir, journal, &plan.tracks)?;
    assemble_part_with_readers(&mut readers, plan, opts, &rt, ctl)
}

/// Assemble a [`PartPlan`] and export it to a single file `out`.
#[allow(clippy::too_many_arguments)]
pub fn export_part_plan(
    take_dir: &Path,
    journal: &Journal,
    plan: &PartPlan,
    settings: &ExportSettings,
    out: &Path,
    assembly: &AssemblyOptions,
    caps: &Capabilities,
    overwrite: bool,
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    check_dir_writable(dir)?;
    if out.symlink_metadata().is_ok() && !overwrite {
        return Err(ExportError::AlreadyExists(out.to_path_buf()));
    }
    let rt = RoomToneSource::resolve(Some(take_dir), &assembly.room_tone)?;
    let mut readers = open_track_readers(take_dir, journal, &plan.tracks)?;
    let audio = ctl.with_window(0.0, 0.2, |c| {
        c.stage(Stage::Preparing, 0.0, 1.0)?;
        assemble_part_with_readers(&mut readers, plan, assembly, &rt, c)
    })?;
    let outcome = ctl.with_window(0.2, 0.8, |c| {
        export_inner(&audio, settings, out, caps, overwrite, false, false, c)
    })?;
    ctl.done();
    Ok(outcome)
}

/// Export an edited (or raw) whole take as a single file at `out_file`.
///
/// Fails with [`ExportError::InvalidInput`] when `opts.scope == ExportScope::PerPart` or
/// `opts.tracks` is [`TrackSelection::PerTrack`]; use [`export_take_to_dir`] for
/// multi-file exports.
pub fn export_take_to_file(
    take_dir: &Path,
    out_file: &Path,
    opts: &TakeExportOptions,
    caps: &Capabilities,
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    if opts.scope != ExportScope::WholeTake {
        return Err(ExportError::InvalidInput(
            "per-part export requires a destination folder; use export_take_to_dir".into(),
        ));
    }
    if matches!(opts.tracks, TrackSelection::PerTrack(_)) {
        return Err(ExportError::InvalidInput(
            "per-track export requires a destination folder; use export_take_to_dir".into(),
        ));
    }
    if out_file.as_os_str().is_empty() || out_file.file_name().is_none() {
        return Err(ExportError::InvalidInput(
            "output path has no file name".into(),
        ));
    }
    if opts.settings.format.needs_ffmpeg() && caps.ffmpeg.is_none() {
        return Err(ExportError::FfmpegMissing);
    }
    let out_dir = out_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    check_dir_writable(out_dir)?;

    let resolved_path = match opts.conflict {
        ConflictPolicy::Unique => resolve_unique_path(out_file),
        ConflictPolicy::Fail => {
            if out_file.symlink_metadata().is_ok() {
                return Err(ExportError::AlreadyExists(out_file.to_path_buf()));
            }
            out_file.to_path_buf()
        }
        ConflictPolicy::Overwrite => out_file.to_path_buf(),
    };
    let overwrite = opts.conflict == ConflictPolicy::Overwrite;

    let loaded = load_take(take_dir, opts)?;
    let track_refs: Vec<&str> = loaded.selected_tracks.iter().map(String::as_str).collect();
    let mut segments = plan_segments(&loaded, opts, &track_refs);
    if segments.len() > 1 {
        return Err(ExportError::InvalidInput(
            "split export requires a destination folder; use export_take_to_dir".into(),
        ));
    }
    let (_, plan) = segments.pop().ok_or_else(|| {
        ExportError::InvalidInput("nothing to export: edited take has zero frames".into())
    })?;
    if plan.frames == 0 {
        return Err(ExportError::InvalidInput(
            "nothing to export: edited take has zero frames".into(),
        ));
    }
    let chapters: Vec<ChapterMark> = if opts.apply_edits {
        chapters_from_edits(
            &loaded.edits,
            loaded.total_frames,
            loaded.journal.rate,
            opts.range,
        )
    } else {
        Vec::new()
    };
    let timestamps_path = if opts.write_chapter_timestamps && !chapters.is_empty() {
        let stem = resolved_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&loaded.journal.name);
        let raw_txt = out_dir.join(format!("{} - chapters.txt", sanitize_component(stem)));
        Some(match opts.conflict {
            ConflictPolicy::Unique => resolve_unique_path(&raw_txt),
            ConflictPolicy::Fail => {
                if raw_txt.symlink_metadata().is_ok() {
                    return Err(ExportError::AlreadyExists(raw_txt));
                }
                raw_txt
            }
            ConflictPolicy::Overwrite => raw_txt,
        })
    } else {
        None
    };

    let rt = RoomToneSource::resolve(Some(take_dir), &opts.assembly.room_tone)?;
    let assembly = assembly_with_gains(opts, &loaded);
    let mut readers = open_track_readers(take_dir, &loaded.journal, &plan.tracks)?;
    let audio = ctl.with_window(0.0, 0.2, |c| {
        c.stage(Stage::Preparing, 0.0, 1.0)?;
        assemble_part_with_readers(&mut readers, &plan, &assembly, &rt, c)
    })?;
    let outcome = ctl.with_window(0.2, 0.8, |c| {
        export_inner_with_chapters(
            &audio,
            &opts.settings,
            &resolved_path,
            caps,
            overwrite,
            false,
            false,
            &chapters,
            None,
            c,
        )
    })?;
    if let Some(txt_path) = timestamps_path {
        let body = format_youtube_timestamps(&chapters, loaded.journal.rate);
        if let Err(e) = write_text_atomic(&txt_path, &body, overwrite) {
            let _ = std::fs::remove_file(&outcome.path);
            return Err(e);
        }
    }
    ctl.done();
    Ok(outcome)
}

/// Plan all collision-resolved output paths for exporting `take_dir` into `out_dir`.
///
/// Loads the take and edit list, constructs the part/track export jobs, and resolves all
/// target filenames against both existing files on disk and intra-batch duplicates
/// without opening track WAVs or encoding audio.
pub fn plan_take_export_paths(
    take_dir: &Path,
    out_dir: &Path,
    opts: &TakeExportOptions,
) -> Result<Vec<PlannedExportPath>, ExportError> {
    let loaded = load_take(take_dir, opts)?;
    let (planned, _) = plan_jobs_and_targets(&loaded, out_dir, opts)?;
    Ok(planned
        .into_iter()
        .map(|job| PlannedExportPath {
            part_name: job.part_name,
            track_name: job.track_name,
            part_index: job.part_index,
            path: job.path,
            existed_before: job.existed_before,
        })
        .collect())
}

/// Plan the collision-resolved path for `<name> - chapters.txt` if `opts.write_chapter_timestamps`
/// is enabled and the take has at least one non-empty chapter.
pub fn plan_take_timestamps_path(
    take_dir: &Path,
    out_dir: &Path,
    opts: &TakeExportOptions,
) -> Result<Option<PathBuf>, ExportError> {
    let loaded = load_take(take_dir, opts)?;
    let (_, timestamps_target) = plan_jobs_and_targets(&loaded, out_dir, opts)?;
    Ok(timestamps_target.map(|(p, _)| p))
}

/// Export a take directory into `out_dir` (either one whole-take file, one file per
/// part, or one file per track).
///
/// Checks directory writability upfront, uses collision-safe filenames when
/// [`ConflictPolicy::Unique`] is selected, reports monotonic progress across all
/// exported files, and cleans up partial/created outputs if cancelled.
pub fn export_take_to_dir(
    take_dir: &Path,
    out_dir: &Path,
    opts: &TakeExportOptions,
    caps: &Capabilities,
    ctl: &mut Control,
) -> Result<TakeExportOutcome, ExportError> {
    if opts.settings.format.needs_ffmpeg() && caps.ffmpeg.is_none() {
        return Err(ExportError::FfmpegMissing);
    }
    check_dir_writable(out_dir)?;

    let loaded = load_take(take_dir, opts)?;
    let rt = RoomToneSource::resolve(Some(take_dir), &opts.assembly.room_tone)?;
    let assembly = assembly_with_gains(opts, &loaded);
    let (planned, timestamps_target) = plan_jobs_and_targets(&loaded, out_dir, opts)?;
    let chapters_for_audio: Vec<ChapterMark> =
        if opts.scope == ExportScope::WholeTake && !opts.split_at_pauses && opts.apply_edits {
            chapters_from_edits(
                &loaded.edits,
                loaded.total_frames,
                loaded.journal.rate,
                opts.range,
            )
        } else {
            Vec::new()
        };
    let chapters_for_txt: Vec<ChapterMark> = if timestamps_target.is_some() && opts.apply_edits {
        chapters_from_edits(
            &loaded.edits,
            loaded.total_frames,
            loaded.journal.rate,
            opts.range,
        )
    } else {
        Vec::new()
    };

    // Open each required track reader once for the whole batch.
    let unique_track_plans: Vec<TrackPlan> = loaded
        .selected_tracks
        .iter()
        .map(|t| TrackPlan {
            track: t.clone(),
            pieces: Vec::new(),
        })
        .collect();
    let mut readers = open_track_readers(take_dir, &loaded.journal, &unique_track_plans)?;

    let job_count = planned.len();
    let mut items = Vec::with_capacity(job_count);
    let mut total_bytes = 0u64;
    let mut created_files: Vec<PathBuf> = Vec::new();
    let overwrite = opts.conflict == ConflictPolicy::Overwrite;

    // Ranges share a gain per track, measured over all of them first.
    let mut gains: HashMap<String, f64> = HashMap::new();
    let mut lead = 0.0;
    if let (ExportScope::Ranges, Some(target)) = (opts.scope, opts.settings.loudness) {
        lead = 0.25;
        let mut programmes: HashMap<String, (loudness::Programme, u16)> = HashMap::new();
        for (idx, job) in planned.iter().enumerate() {
            let span = lead / job_count as f32;
            let piece = ctl.with_window(idx as f32 * span, span, |c| {
                c.stage(Stage::Preparing, 0.0, 1.0)?;
                let audio = assemble_part_with_readers(&mut readers, &job.plan, &assembly, &rt, c)?;
                prepare(&audio, &opts.settings, c)
            });
            let piece = piece?;
            if !programmes.contains_key(&job.track_name) {
                let new = (loudness::Programme::new(&piece)?, piece.channels);
                programmes.insert(job.track_name.clone(), new);
            }
            if let Some((p, _)) = programmes.get_mut(&job.track_name) {
                p.add(&piece)?;
            }
        }
        for (track, (programme, channels)) in programmes {
            let lufs = programme.lufs()?;
            let gain = if lufs.is_finite() {
                target.lufs_for(channels) - lufs
            } else {
                0.0
            };
            gains.insert(track, gain);
        }
    }

    for (idx, job) in planned.into_iter().enumerate() {
        if ctl.cancel_token().is_cancelled() {
            cleanup_created(&created_files);
            return Err(ExportError::Cancelled);
        }
        let span = (1.0 - lead) / job_count as f32;
        let base = lead + idx as f32 * span;
        let shared_gain = gains.get(&job.track_name).copied();

        let res = ctl.with_window(base, span, |c| {
            let audio = c.with_window(0.0, 0.2, |prep| {
                prep.stage(Stage::Preparing, 0.0, 1.0)?;
                assemble_part_with_readers(&mut readers, &job.plan, &assembly, &rt, prep)
            })?;
            c.with_window(0.2, 0.8, |enc| {
                export_inner_with_chapters(
                    &audio,
                    &opts.settings,
                    &job.path,
                    caps,
                    overwrite,
                    false,
                    false,
                    &chapters_for_audio,
                    shared_gain,
                    enc,
                )
            })
        });

        match res {
            Ok(outcome) => {
                if !job.existed_before {
                    created_files.push(outcome.path.clone());
                }
                total_bytes += outcome.bytes;
                items.push(ExportedItem {
                    part_name: job.part_name,
                    track_name: job.track_name,
                    part_index: job.part_index,
                    outcome,
                });
            }
            Err(e) => {
                cleanup_created(&created_files);
                return Err(e);
            }
        }
    }

    let chapter_timestamps_file = if let Some((txt_path, _existed)) = timestamps_target {
        let body = format_youtube_timestamps(&chapters_for_txt, loaded.journal.rate);
        if let Err(e) = write_text_atomic(&txt_path, &body, overwrite) {
            cleanup_created(&created_files);
            return Err(e);
        }
        Some(txt_path)
    } else {
        None
    };

    ctl.done();
    let report = ExportBatchReport::from_items(&items);
    Ok(TakeExportOutcome {
        items,
        total_bytes,
        report,
        chapter_timestamps_file,
    })
}

struct PlannedJob {
    part_index: Option<usize>,
    part_name: String,
    track_name: String,
    plan: PartPlan,
    path: PathBuf,
    existed_before: bool,
}

fn write_text_atomic(out: &Path, text: &str, overwrite: bool) -> Result<(), ExportError> {
    let mut part: std::ffi::OsString = out.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    if let Err(e) = std::fs::write(&part, text.as_bytes()) {
        let _ = std::fs::remove_file(&part);
        return Err(ExportError::Io(e));
    }
    let moved = if overwrite {
        std::fs::rename(&part, out)
    } else {
        std::fs::hard_link(&part, out).and_then(|_| std::fs::remove_file(&part))
    };
    if let Err(e) = moved {
        let _ = std::fs::remove_file(&part);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            ExportError::AlreadyExists(out.to_path_buf())
        } else {
            ExportError::Io(e)
        });
    }
    Ok(())
}

/// Format a filesystem-safe stem `<base> - <NN> <chapter>` for one chapter file.
pub fn format_chapter_stem(
    take_base: &str,
    index: usize,
    chapter_name: &str,
    fallback_prefix: &str,
) -> String {
    numbered_stem(take_base, index, 2, chapter_name, fallback_prefix)
}

/// The same with the number at least `digits` wide, so a long list sorts by name.
fn numbered_stem(
    take_base: &str,
    index: usize,
    digits: usize,
    chapter_name: &str,
    fallback_prefix: &str,
) -> String {
    let base_safe = sanitize_component(take_base);
    let raw = if chapter_name.trim().is_empty() {
        format!("{fallback_prefix} {index}")
    } else {
        chapter_name.to_owned()
    };
    let chap_safe = sanitize_component(&raw);
    format!("{base_safe} - {index:0digits$} {chap_safe}")
}

type PlannedExportBatch = (Vec<PlannedJob>, Option<(PathBuf, bool)>);

fn plan_jobs_and_targets(
    loaded: &LoadedTake,
    out_dir: &Path,
    opts: &TakeExportOptions,
) -> Result<PlannedExportBatch, ExportError> {
    let ext = opts.settings.format.extension();
    let take_base = opts
        .base_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&loaded.journal.name);

    let mut jobs: Vec<(Option<usize>, String, String, PartPlan)> = Vec::new();
    match &opts.tracks {
        TrackSelection::PerTrack(_) => {
            for track_name in &loaded.selected_tracks {
                for (part_idx, plan) in plan_segments(loaded, opts, &[track_name.as_str()]) {
                    let part_name = plan.name.clone();
                    jobs.push((part_idx, part_name, track_name.clone(), plan));
                }
            }
        }
        _ => {
            let track_refs: Vec<&str> = loaded.selected_tracks.iter().map(String::as_str).collect();
            let track_label = match &opts.tracks {
                TrackSelection::Track(t) => t.clone(),
                _ => String::new(),
            };
            for (part_idx, plan) in plan_segments(loaded, opts, &track_refs) {
                let part_name = plan.name.clone();
                jobs.push((part_idx, part_name, track_label.clone(), plan));
            }
        }
    }

    if jobs.is_empty() {
        return Err(ExportError::InvalidInput(
            "nothing to export: edited take has zero frames".into(),
        ));
    }

    let fallback_prefix = match opts.scope {
        ExportScope::PerPart => "Chapter",
        ExportScope::Ranges => "Line",
        ExportScope::WholeTake => "Part",
    };
    let digits = match opts.scope {
        ExportScope::Ranges => {
            let most = jobs.iter().filter_map(|j| j.0).max().unwrap_or(0);
            most.to_string().len().max(2)
        }
        _ => 2,
    };
    let mut candidates: Vec<PathBuf> = jobs
        .iter()
        .map(|(part_idx, part_name, track_name, _)| {
            let stem = match (part_idx, &opts.tracks) {
                (None, TrackSelection::PerTrack(_)) => {
                    format!(
                        "{} - {}",
                        sanitize_component(take_base),
                        sanitize_component(track_name)
                    )
                }
                (None, _) => sanitize_component(take_base),
                (Some(n), TrackSelection::PerTrack(_)) => {
                    format!(
                        "{} - {}",
                        numbered_stem(take_base, *n, digits, part_name, fallback_prefix),
                        sanitize_component(track_name)
                    )
                }
                (Some(n), _) => numbered_stem(take_base, *n, digits, part_name, fallback_prefix),
            };
            out_dir.join(format!("{stem}.{ext}"))
        })
        .collect();

    let has_txt = opts.write_chapter_timestamps
        && opts.apply_edits
        && !chapters_from_edits(
            &loaded.edits,
            loaded.total_frames,
            loaded.journal.rate,
            opts.range,
        )
        .is_empty();
    if has_txt {
        candidates.push(out_dir.join(format!("{} - chapters.txt", sanitize_component(take_base))));
    }

    let mut resolved_targets =
        resolve_batch_paths_with(&candidates, |p| p.symlink_metadata().is_ok(), opts.conflict)?;
    let timestamps_target = if has_txt {
        resolved_targets.pop()
    } else {
        None
    };

    let planned = jobs
        .into_iter()
        .zip(resolved_targets)
        .map(
            |((part_index, part_name, track_name, plan), (path, existed_before))| PlannedJob {
                part_index,
                part_name,
                track_name,
                plan,
                path,
                existed_before,
            },
        )
        .collect();
    Ok((planned, timestamps_target))
}

fn cleanup_created(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

/// The caller's assembly options with the take's level changes ([`nv_record::edits::Op::Gain`])
/// when edits are applied and the caller set none.
fn assembly_with_gains(opts: &TakeExportOptions, loaded: &LoadedTake) -> AssemblyOptions {
    let mut assembly = opts.assembly.clone();
    if opts.apply_edits && assembly.gains.is_none() && !loaded.edits.gains().is_empty() {
        assembly.gains = Some(loaded.edits.state().clone());
    }
    assembly
}

struct LoadedTake {
    journal: Journal,
    total_frames: u64,
    raw_lo: u64,
    raw_hi: u64,
    edits: EditList,
    selected_tracks: Vec<String>,
}

fn plan_segments(
    loaded: &LoadedTake,
    opts: &TakeExportOptions,
    track_refs: &[&str],
) -> Vec<(Option<usize>, PartPlan)> {
    if opts.scope == ExportScope::Ranges {
        return opts
            .ranges
            .iter()
            .filter_map(|r| {
                let (a, b) = (r.from.max(loaded.raw_lo), r.to.min(loaded.raw_hi));
                if a >= b {
                    return None;
                }
                let total = loaded.total_frames;
                let plan = loaded.edits.plan_window(a, b, total, &r.name, track_refs);
                (plan.frames > 0).then_some((Some(r.number), plan))
            })
            .collect();
    }
    if loaded.edits.state().reordered() {
        return plan_segments_in_play_order(loaded, opts, track_refs);
    }
    let mut intervals: Vec<(u64, u64, String)> = match opts.scope {
        ExportScope::Ranges => Vec::new(),
        ExportScope::WholeTake => {
            if loaded.raw_lo < loaded.raw_hi {
                vec![(loaded.raw_lo, loaded.raw_hi, String::new())]
            } else {
                Vec::new()
            }
        }
        ExportScope::PerPart => {
            let starts = loaded.edits.part_starts(loaded.total_frames);
            let mut out = Vec::new();
            for (i, (from, name)) in starts.iter().enumerate() {
                let to = starts.get(i + 1).map_or(loaded.total_frames, |s| s.0);
                let a = (*from).max(loaded.raw_lo);
                let b = to.min(loaded.raw_hi);
                if a < b {
                    out.push((a, b, name.clone()));
                }
            }
            out
        }
    };

    if opts.split_at_pauses && !loaded.journal.pauses.is_empty() {
        let cut_union = loaded.edits.cut_union();
        let mut pause_ats: Vec<u64> = loaded
            .journal
            .pauses
            .iter()
            .filter_map(|p| {
                let mut at = p.at;
                if let Some(r) = cut_union.iter().find(|r| r.start <= at && at < r.end) {
                    at = r.end;
                }
                (at > loaded.raw_lo && at < loaded.raw_hi).then_some(at)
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

    let plans: Vec<PartPlan> = intervals
        .into_iter()
        .map(|(a, b, name)| {
            loaded
                .edits
                .plan_window(a, b, loaded.total_frames, &name, track_refs)
        })
        .filter(|p| p.frames > 0)
        .collect();

    let multi = opts.scope == ExportScope::PerPart || (opts.split_at_pauses && plans.len() > 1);
    plans
        .into_iter()
        .enumerate()
        .map(|(i, p)| (multi.then_some(i + 1), p))
        .collect()
}

/// [`plan_segments`] for a take where a chapter was read again later ("Retake chapter"): the
/// files follow the play order, so a chapter's retake is in its chapter and not at the end.
fn plan_segments_in_play_order(
    loaded: &LoadedTake,
    opts: &TakeExportOptions,
    track_refs: &[&str],
) -> Vec<(Option<usize>, PartPlan)> {
    let state = loaded.edits.state();
    let total = loaded.total_frames;
    let edited_total = state.edited_len(total);
    let (lo, hi) = opts.range.unwrap_or((0, edited_total));
    let chapters = state.chapter_kept_in(lo, hi.min(edited_total), total);
    let mut lists: Vec<(String, Vec<std::ops::Range<u64>>)> = match opts.scope {
        ExportScope::PerPart => chapters,
        _ => vec![(
            String::new(),
            chapters.into_iter().flat_map(|(_, kept)| kept).collect(),
        )],
    };
    if opts.split_at_pauses && !loaded.journal.pauses.is_empty() {
        let mut pause_ats: Vec<u64> = loaded.journal.pauses.iter().map(|p| p.at).collect();
        pause_ats.sort_unstable();
        pause_ats.dedup();
        let mut split = Vec::new();
        for (name, kept) in lists {
            let mut cur: Vec<std::ops::Range<u64>> = Vec::new();
            for r in kept {
                let mut a = r.start;
                for &at in pause_ats.iter().filter(|&&at| at > r.start && at < r.end) {
                    cur.push(a..at);
                    split.push((name.clone(), std::mem::take(&mut cur)));
                    a = at;
                }
                cur.push(a..r.end);
            }
            if !cur.is_empty() {
                split.push((name, cur));
            }
        }
        lists = split;
    }
    let plans: Vec<PartPlan> = lists
        .into_iter()
        .map(|(name, kept)| state.plan_ranges(kept, total, &name, track_refs))
        .filter(|p| p.frames > 0)
        .collect();
    let multi = opts.scope == ExportScope::PerPart || (opts.split_at_pauses && plans.len() > 1);
    plans
        .into_iter()
        .enumerate()
        .map(|(i, p)| (multi.then_some(i + 1), p))
        .collect()
}

fn load_take(take_dir: &Path, opts: &TakeExportOptions) -> Result<LoadedTake, ExportError> {
    let summary = inspect_take(take_dir)
        .map_err(|e| ExportError::InvalidInput(format!("cannot read take: {e}")))?;
    let journal = Journal::read(take_dir)
        .map_err(|e| ExportError::InvalidInput(format!("cannot read take journal: {e}")))?;
    if summary.frames == 0 {
        return Err(ExportError::InvalidInput(
            "take contains no audio frames".into(),
        ));
    }

    let existing_by_name: HashMap<&str, bool> = summary
        .tracks
        .iter()
        .map(|t| (t.name.as_str(), t.exists))
        .collect();

    let require_existing = |name: &str| -> Result<String, ExportError> {
        match existing_by_name.get(name) {
            Some(true) => Ok(name.to_owned()),
            Some(false) => Err(ExportError::InvalidInput(format!(
                "track WAV file for {name:?} is missing"
            ))),
            None => Err(ExportError::InvalidInput(format!(
                "take has no track named {name:?}"
            ))),
        }
    };

    let selected_tracks = match &opts.tracks {
        TrackSelection::Mix => {
            if let Some(mix) = summary
                .tracks
                .iter()
                .find(|t| t.exists && t.name.eq_ignore_ascii_case("mix"))
            {
                vec![mix.name.clone()]
            } else {
                let all: Vec<String> = summary
                    .tracks
                    .iter()
                    .filter(|t| t.exists)
                    .map(|t| t.name.clone())
                    .collect();
                if all.is_empty() {
                    return Err(ExportError::InvalidInput(
                        "take has no existing track WAV files".into(),
                    ));
                }
                all
            }
        }
        TrackSelection::Sum(names) => {
            if names.is_empty() {
                let non_mix: Vec<String> = summary
                    .tracks
                    .iter()
                    .filter(|t| t.exists && !t.name.eq_ignore_ascii_case("mix"))
                    .map(|t| t.name.clone())
                    .collect();
                if !non_mix.is_empty() {
                    non_mix
                } else {
                    summary
                        .tracks
                        .iter()
                        .filter(|t| t.exists)
                        .map(|t| t.name.clone())
                        .collect()
                }
            } else {
                names
                    .iter()
                    .map(|n| require_existing(n))
                    .collect::<Result<Vec<_>, _>>()?
            }
        }
        TrackSelection::Track(name) => vec![require_existing(name)?],
        TrackSelection::PerTrack(names) => {
            if names.is_empty() {
                let all: Vec<String> = summary
                    .tracks
                    .iter()
                    .filter(|t| t.exists)
                    .map(|t| t.name.clone())
                    .collect();
                if all.is_empty() {
                    return Err(ExportError::InvalidInput(
                        "take has no existing track WAV files".into(),
                    ));
                }
                all
            } else {
                names
                    .iter()
                    .map(|n| require_existing(n))
                    .collect::<Result<Vec<_>, _>>()?
            }
        }
    };

    let edits = if opts.apply_edits {
        EditList::open(take_dir, summary.rate)
            .map_err(|e| ExportError::InvalidInput(format!("cannot read edits.toml: {e}")))?
            .with_default_parts(&opts.default_parts)
    } else {
        EditList::new(take_dir, summary.rate)
    };

    let edited_total = edits.edited_len(summary.frames);
    let (raw_lo, raw_hi) = if let Some((from, to)) = opts.range {
        if from >= to {
            return Err(ExportError::InvalidInput(format!(
                "export range to_frame ({to}) must be greater than from_frame ({from})"
            )));
        }
        if to > edited_total {
            return Err(ExportError::InvalidInput(format!(
                "export range [{from}..{to}) exceeds take length ({edited_total} frames)"
            )));
        }
        let lo = edits.source_at(from);
        let hi = if to == edited_total {
            summary.frames
        } else {
            edits.source_at(to).min(summary.frames)
        };
        (lo, hi)
    } else {
        (0, summary.frames)
    };

    Ok(LoadedTake {
        journal,
        total_frames: summary.frames,
        raw_lo,
        raw_hi,
        edits,
        selected_tracks,
    })
}

fn open_track_readers(
    take_dir: &Path,
    journal: &Journal,
    tracks: &[TrackPlan],
) -> Result<HashMap<String, WavReader>, ExportError> {
    let mut readers = HashMap::new();
    for tp in tracks {
        if readers.contains_key(&tp.track) {
            continue;
        }
        let jt = journal
            .tracks
            .iter()
            .find(|t| t.name == tp.track)
            .ok_or_else(|| {
                ExportError::InvalidInput(format!("track {:?} not found in take.toml", tp.track))
            })?;
        let reader = WavReader::open(&take_dir.join(&jt.file))?;
        readers.insert(tp.track.clone(), reader);
    }
    Ok(readers)
}

fn assemble_part_with_readers(
    readers: &mut HashMap<String, WavReader>,
    plan: &PartPlan,
    opts: &AssemblyOptions,
    rt: &RoomToneSource,
    ctl: &mut Control,
) -> Result<Audio, ExportError> {
    if plan.tracks.is_empty() {
        return Err(ExportError::InvalidInput(
            "part plan has no tracks to assemble".into(),
        ));
    }
    let track_count = plan.tracks.len();
    let mut assembled = Vec::with_capacity(track_count);
    for (idx, tp) in plan.tracks.iter().enumerate() {
        let reader = readers.get_mut(&tp.track).ok_or_else(|| {
            ExportError::InvalidInput(format!("no reader opened for track {:?}", tp.track))
        })?;
        let base = idx as f32 / track_count as f32;
        let span = 1.0 / track_count as f32;
        let mut src = TrackSource::Reader(reader);
        let a = ctl.with_window(base, span, |c| {
            assemble_track_impl(&mut src, tp, plan.frames, opts, rt, c)
        })?;
        assembled.push(a);
    }
    if assembled.len() == 1 {
        return Ok(assembled.pop().expect("len == 1"));
    }
    sum_tracks(&assembled)
}

fn sum_tracks(tracks: &[Audio]) -> Result<Audio, ExportError> {
    let first = tracks
        .first()
        .ok_or_else(|| ExportError::InvalidInput("no tracks to sum".into()))?;
    let rate = first.sample_rate;
    let frames = first.frames();
    let mut target_ch = first.channels;
    for t in &tracks[1..] {
        if t.sample_rate != rate || t.frames() != frames {
            return Err(ExportError::InvalidInput(format!(
                "track mismatch when summing: expected {rate} Hz / {frames} frames, got {} Hz / {} frames",
                t.sample_rate,
                t.frames()
            )));
        }
        target_ch = target_ch.max(t.channels);
    }
    let mut mixed = vec![0.0f32; frames * target_ch as usize];
    for t in tracks {
        let adapted = if t.channels == target_ch {
            std::borrow::Cow::Borrowed(t)
        } else {
            std::borrow::Cow::Owned(t.with_channels(target_ch)?)
        };
        for (dst, &src) in mixed.iter_mut().zip(&adapted.samples) {
            *dst += src;
        }
    }
    Audio::new(rate, target_ch, mixed)
}

fn assemble_track_impl(
    source: &mut TrackSource<'_>,
    plan: &TrackPlan,
    total_frames: u64,
    opts: &AssemblyOptions,
    rt: &RoomToneSource,
    ctl: &mut Control,
) -> Result<Audio, ExportError> {
    if !opts.cut_fade_ms.is_finite() || opts.cut_fade_ms < 0.0 {
        return Err(ExportError::InvalidInput(
            "cut_fade_ms must be non-negative and finite".into(),
        ));
    }
    if !opts.room_tone_fade_ms.is_finite() || opts.room_tone_fade_ms < 0.0 {
        return Err(ExportError::InvalidInput(
            "room_tone_fade_ms must be non-negative and finite".into(),
        ));
    }

    let rate = source.sample_rate();
    let channels = source.channels();
    let ch = channels as usize;

    let mut cursor = 0u64;
    for p in &plan.pieces {
        if p.out_at() != cursor {
            return Err(ExportError::InvalidInput(format!(
                "non-contiguous track plan: expected out_at {cursor}, got {}",
                p.out_at()
            )));
        }
        cursor = cursor.saturating_add(p.frames());
    }
    if cursor != total_frames {
        return Err(ExportError::InvalidInput(format!(
            "track plan frames ({cursor}) do not match part plan ({total_frames})"
        )));
    }

    let total_usize = usize::try_from(total_frames)
        .map_err(|_| ExportError::InvalidInput("assembled audio too large for memory".into()))?;
    let total_samples = total_usize
        .checked_mul(ch)
        .ok_or_else(|| ExportError::InvalidInput("assembled audio too large for memory".into()))?;
    let mut samples = vec![0.0f32; total_samples];

    if total_frames == 0 {
        return Audio::new(rate, channels, samples);
    }

    // 1. Copy all source audio spans into place.
    let piece_count = plan.pieces.len().max(1);
    for (idx, piece) in plan.pieces.iter().enumerate() {
        ctl.step(idx as f32 / piece_count as f32 * 0.7)?;
        if let Piece::Source {
            out_at,
            from,
            frames,
        } = *piece
        {
            if frames == 0 {
                continue;
            }
            let base = idx as f32 / piece_count as f32 * 0.7;
            let span = 0.7 / piece_count as f32;
            let span_audio =
                source.read_frames(from, frames, &mut |f| ctl.step(base + span * f))?;
            let dst_start = out_at as usize * ch;
            let dst_end = dst_start + frames as usize * ch;
            samples[dst_start..dst_end].copy_from_slice(&span_audio.samples);
            if let Some(g) = &opts.gains {
                g.apply_gains(
                    &plan.track,
                    from,
                    &mut samples[dst_start..dst_end],
                    ch,
                    rate,
                );
            }
        }
    }

    let has_room_tone_fill = !rt.is_digital()
        && plan.pieces.iter().any(|p| {
            matches!(
                p,
                Piece::Silence {
                    fill: SilenceFill::RoomTone,
                    frames,
                    ..
                } if *frames > 0
            )
        });

    // 2. Apply 10 ms soft fades at cut boundaries and digital-silence boundaries.
    let mut cut_boundaries = Vec::new();
    for pair in plan.pieces.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        let at = b.out_at() as usize;
        let boundary_needs_soft_cut = match (a, b) {
            (Piece::Source { .. }, Piece::Source { .. }) => true,
            (Piece::Source { .. }, Piece::Silence { fill, .. })
            | (Piece::Silence { fill, .. }, Piece::Source { .. }) => {
                *fill == SilenceFill::Digital || !has_room_tone_fill
            }
            _ => false,
        };
        if boundary_needs_soft_cut {
            cut_boundaries.push(at);
        }
    }

    let mut audio = Audio::new(rate, channels, samples)?;
    fade_cut_boundaries(&mut audio, &cut_boundaries, opts.cut_fade_ms);

    // 3. Fill SilenceFill::RoomTone stretches with looped room tone and 50 ms crossfades.
    if has_room_tone_fill {
        let rt_clip = rt
            .prepare_clip(rate, channels, ctl)?
            .expect("has_room_tone_fill implies non-digital room tone");
        let xfade_target = crossfade_frames(rate, opts.room_tone_fade_ms);
        let loop_xfade = xfade_target.min(rt_clip.frames() / 4);

        for (idx, piece) in plan.pieces.iter().enumerate() {
            ctl.step(0.7 + 0.3 * (idx as f32 / piece_count as f32))?;
            let Piece::Silence {
                out_at,
                frames,
                fill: SilenceFill::RoomTone,
            } = *piece
            else {
                continue;
            };
            if frames == 0 {
                continue;
            }
            let sil_from = out_at as usize;
            let gap = frames as usize;
            let sil_to = sil_from + gap;

            let (left_xfade, inner_fade_in) = if idx > 0 {
                match plan.pieces[idx - 1] {
                    Piece::Source {
                        frames: prev_len, ..
                    } => {
                        let avail = if idx >= 2 && is_room_tone_piece(&plan.pieces[idx - 2]) {
                            prev_len / 2
                        } else {
                            prev_len
                        };
                        (xfade_target.min(avail as usize), 0)
                    }
                    Piece::Silence {
                        fill: SilenceFill::Digital,
                        ..
                    } => (0, xfade_target.min(gap / 2)),
                    Piece::Silence {
                        fill: SilenceFill::RoomTone,
                        ..
                    } => (0, 0),
                }
            } else {
                (0, 0)
            };

            let (right_xfade, inner_fade_out) = if idx + 1 < plan.pieces.len() {
                match plan.pieces[idx + 1] {
                    Piece::Source {
                        frames: next_len, ..
                    } => {
                        let avail = if idx + 2 < plan.pieces.len()
                            && is_room_tone_piece(&plan.pieces[idx + 2])
                        {
                            next_len / 2
                        } else {
                            next_len
                        };
                        (xfade_target.min(avail as usize), 0)
                    }
                    Piece::Silence {
                        fill: SilenceFill::Digital,
                        ..
                    } => (0, xfade_target.min(gap / 2)),
                    Piece::Silence {
                        fill: SilenceFill::RoomTone,
                        ..
                    } => (0, 0),
                }
            } else {
                (0, 0)
            };

            let seed = out_at ^ (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let total_rt_frames = left_xfade + gap + right_xfade;
            let tone = render_room_tone_loop(&rt_clip, total_rt_frames, loop_xfade, seed);

            // Crossfade Source -> RoomTone over [sil_from - left_xfade .. sil_from).
            for i in 0..left_xfade {
                let theta = ((i as f64 + 0.5) / left_xfade as f64) * FRAC_PI_2;
                let g_src = theta.cos() as f32;
                let g_rt = theta.sin() as f32;
                let dst_base = (sil_from - left_xfade + i) * ch;
                let rt_base = i * ch;
                for c in 0..ch {
                    audio.samples[dst_base + c] =
                        audio.samples[dst_base + c] * g_src + tone[rt_base + c] * g_rt;
                }
            }

            // Copy gap body [sil_from .. sil_to), applying inner fades if adjacent to Digital silence.
            let body_dst = sil_from * ch;
            let body_src = left_xfade * ch;
            audio.samples[body_dst..body_dst + gap * ch]
                .copy_from_slice(&tone[body_src..body_src + gap * ch]);

            for i in 0..inner_fade_in {
                let theta = ((i as f64 + 0.5) / inner_fade_in as f64) * FRAC_PI_2;
                let g = theta.sin() as f32;
                let base = (sil_from + i) * ch;
                for c in 0..ch {
                    audio.samples[base + c] *= g;
                }
            }
            for i in 0..inner_fade_out {
                let theta = ((i as f64 + 0.5) / inner_fade_out as f64) * FRAC_PI_2;
                let g = theta.cos() as f32;
                let base = (sil_to - inner_fade_out + i) * ch;
                for c in 0..ch {
                    audio.samples[base + c] *= g;
                }
            }

            // Crossfade RoomTone -> Source over [sil_to .. sil_to + right_xfade).
            for i in 0..right_xfade {
                let theta = ((i as f64 + 0.5) / right_xfade as f64) * FRAC_PI_2;
                let g_rt = theta.cos() as f32;
                let g_src = theta.sin() as f32;
                let dst_base = (sil_to + i) * ch;
                let rt_base = (left_xfade + gap + i) * ch;
                for c in 0..ch {
                    audio.samples[dst_base + c] =
                        tone[rt_base + c] * g_rt + audio.samples[dst_base + c] * g_src;
                }
            }
        }
    }

    ctl.step(1.0)?;
    Ok(audio)
}

fn is_room_tone_piece(p: &Piece) -> bool {
    matches!(
        p,
        Piece::Silence {
            fill: SilenceFill::RoomTone,
            ..
        }
    )
}

fn render_room_tone_loop(rt: &Audio, frames: usize, xfade_frames: usize, seed: u64) -> Vec<f32> {
    let ch = rt.channels as usize;
    let src_frames = rt.frames();
    if frames == 0 || src_frames == 0 {
        return vec![0.0; frames * ch];
    }
    let xfade = xfade_frames.min(src_frames / 4);
    let stride = src_frames - xfade;
    let mut pos = (splitmix64(seed) % src_frames as u64) as usize;
    let mut out = vec![0.0f32; frames * ch];

    for frame_out in out.chunks_exact_mut(ch) {
        if xfade > 0 && pos >= stride {
            let k = pos - stride;
            let theta = ((k as f64 + 0.5) / xfade as f64) * FRAC_PI_2;
            let fade_out = theta.cos() as f32;
            let fade_in = theta.sin() as f32;
            for (c, dst) in frame_out.iter_mut().enumerate() {
                *dst = rt.samples[pos * ch + c] * fade_out + rt.samples[k * ch + c] * fade_in;
            }
        } else {
            frame_out.copy_from_slice(&rt.samples[pos * ch..(pos + 1) * ch]);
        }
        pos += 1;
        if pos >= src_frames {
            pos = xfade;
        }
    }
    out
}

fn comfort_pink_noise(rate: u32, channels: u16, rms_dbfs: f32) -> Result<Audio, ExportError> {
    let frames = (rate as usize).saturating_mul(2).max(4800);
    let ch = channels as usize;
    let mut samples = vec![0.0f32; frames * ch];
    let mut sum_sq = 0.0f64;

    for c in 0..ch {
        let mut state = splitmix64(0x243F_6A88_85A3_08D3 ^ (c as u64).wrapping_mul(7919));
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for i in 0..frames {
            state = splitmix64(state);
            let w = ((state >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            b0 = 0.99886 * b0 + w * 0.0555179;
            b1 = 0.99332 * b1 + w * 0.0750759;
            b2 = 0.96900 * b2 + w * 0.1538520;
            b3 = 0.86650 * b3 + w * 0.3104856;
            b4 = 0.55000 * b4 + w * 0.5329522;
            b5 = -0.7616 * b5 - w * 0.0168980;
            let p = (b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362) * 0.11;
            b6 = w * 0.115926;
            samples[i * ch + c] = p as f32;
            sum_sq += p * p;
        }
    }

    let current_rms = (sum_sq / samples.len().max(1) as f64).sqrt();
    let target_rms = 10.0f64.powf(f64::from(rms_dbfs) / 20.0);
    if current_rms > 0.0 {
        let g = (target_rms / current_rms) as f32;
        for s in &mut samples {
            *s *= g;
        }
    }
    Audio::new(rate, channels, samples)
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comfort_pink_noise_hits_target_rms() {
        let a = comfort_pink_noise(48_000, 2, -55.0).unwrap();
        assert_eq!(a.frames(), 96_000);
        let rms = (a.samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>()
            / a.samples.len() as f64)
            .sqrt();
        let db = 20.0 * rms.log10();
        assert!((db + 55.0).abs() < 0.1, "got {db} dBFS");
    }

    #[test]
    fn room_tone_loop_wraps_without_clicks() {
        let n = 4800;
        let samples: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * 220.0 * i as f64 / 48_000.0).sin() as f32 * 0.01)
            .collect();
        let rt = Audio::new(48_000, 1, samples).unwrap();
        let looped = render_room_tone_loop(&rt, 24_000, 1200, 42);
        assert_eq!(looped.len(), 24_000);
        let max_step = looped
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.002, "max step {max_step}");
    }

    #[test]
    fn assemble_from_audio_applies_10ms_cut_crossfade_and_keeps_length() {
        // Opposite polarity (+0.5 -> -0.5) across a cut [10_000, 20_000).
        let mut src_samples = vec![0.5f32; 30_000];
        for s in &mut src_samples[15_000..] {
            *s = -0.5;
        }
        let src = Audio::new(48_000, 1, src_samples).unwrap();
        let plan = TrackPlan {
            track: "A".into(),
            pieces: vec![
                Piece::Source {
                    out_at: 0,
                    from: 0,
                    frames: 10_000,
                },
                Piece::Source {
                    out_at: 10_000,
                    from: 20_000,
                    frames: 10_000,
                },
            ],
        };
        let out = assemble_track_plan_from_audio(
            &src,
            &plan,
            20_000,
            &AssemblyOptions::default(),
            None,
            &mut Control::none(),
        )
        .unwrap();
        assert_eq!(out.frames(), 20_000);
        assert!(out.samples[9_999].abs() < 1e-6);
        assert!(out.samples[10_000].abs() < 1e-6);
        let max_step = out
            .samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.01, "max_step {max_step}");
    }
}
