//! Offline silence detection and non-destructive pause tightening (`nv_record::edits::Op::Cut`).

use crate::audio::{validate_interleaved, validate_tracks};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use crate::noise::{
    estimate_noise_floor_db_with_control, estimate_noise_floor_tracks_db_with_control,
};
use nv_record::edits::Op;
use serde::{Deserialize, Serialize};

/// Default RMS analysis window length for silence detection (ms).
pub const DEFAULT_SILENCE_WINDOW_MS: f32 = 20.0;
/// Default hop size between analysis windows (ms).
pub const DEFAULT_SILENCE_HOP_MS: f32 = 10.0;
/// Default Schmitt-trigger hysteresis above the threshold (dB).
pub const DEFAULT_HYSTERESIS_DB: f32 = 3.0;
/// Default offset above the estimated noise floor for automatic thresholding (dB).
pub const AUTO_THRESHOLD_OFFSET_DB: f32 = 6.0;

/// Configuration for [`find_silences`] and [`find_silences_tracks`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SilenceConfig {
    /// Threshold in dBFS. `None` sets `noise_floor_db + 6 dB` automatically
    /// (research 05, section 5.6).
    pub threshold_db: Option<f32>,
    /// Minimum duration of a detected silence region, in milliseconds.
    pub min_duration_ms: f32,
    /// Hysteresis in dB: once inside silence, level must exceed `threshold_db + hysteresis_db`
    /// to exit silence.
    pub hysteresis_db: f32,
    /// Inward edge padding in milliseconds kept on both sides of a silence region.
    pub padding_ms: f32,
    /// Analysis RMS window length in milliseconds.
    pub window_ms: f32,
    /// Hop between consecutive analysis windows in milliseconds.
    pub hop_ms: f32,
}

impl Default for SilenceConfig {
    fn default() -> Self {
        Self {
            threshold_db: None,
            min_duration_ms: 500.0,
            hysteresis_db: DEFAULT_HYSTERESIS_DB,
            padding_ms: 0.0,
            window_ms: DEFAULT_SILENCE_WINDOW_MS,
            hop_ms: DEFAULT_SILENCE_HOP_MS,
        }
    }
}

/// One detected silent stretch in raw frame coordinates `[from, to)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SilenceRegion {
    /// Start frame (inclusive).
    pub from: u64,
    /// End frame (exclusive).
    pub to: u64,
    /// Mean RMS level across the region, in dBFS.
    pub mean_db: f32,
    /// Quietest analysis window RMS level in the region, in dBFS.
    pub min_db: f32,
}

impl SilenceRegion {
    /// Length in frames.
    pub fn duration_frames(&self) -> u64 {
        self.to.saturating_sub(self.from)
    }

    /// Length in seconds at `sample_rate`.
    pub fn duration_s(&self, sample_rate: u32) -> f64 {
        self.duration_frames() as f64 / f64::from(sample_rate.max(1))
    }
}

/// Result of running the silence finder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SilenceReport {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Estimated noise floor in dBFS.
    pub noise_floor_db: f32,
    /// Actual silence threshold in dBFS (manual or automatic).
    pub threshold_db: f32,
    /// Detected silent regions in chronological order.
    pub silences: Vec<SilenceRegion>,
}

/// Configuration for [`plan_tighten_pauses`] (research 05, section 5.6).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TightenPausesConfig {
    /// Pauses strictly longer than this duration (seconds) are shortened. Default: `0.7`.
    pub longer_than_s: f64,
    /// Target duration (seconds) left after cutting the middle of the pause. Default: `0.4`.
    pub target_s: f64,
    /// Preserve breaths at pause boundaries by cutting the quietest interior segment.
    pub keep_breaths: bool,
    /// Underlying silence detection settings.
    pub silence: SilenceConfig,
}

impl Default for TightenPausesConfig {
    fn default() -> Self {
        Self {
            longer_than_s: 0.7,
            target_s: 0.4,
            keep_breaths: true,
            silence: SilenceConfig {
                min_duration_ms: 700.0,
                ..SilenceConfig::default()
            },
        }
    }
}

/// One proposed pause cut, ready for review ("Skip this one") or conversion into [`Op::Cut`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PauseEdit {
    /// The underlying detected silence region.
    pub silence: SilenceRegion,
    /// Cut start frame (inclusive), in raw time.
    pub cut_from: u64,
    /// Cut end frame (exclusive), in raw time.
    pub cut_to: u64,
    /// Remaining pause frames after applying the cut.
    pub kept_frames: u64,
    /// Whether the user/caller chose to skip this pause edit.
    pub skipped: bool,
}

impl PauseEdit {
    /// Number of frames removed by this cut.
    pub fn removed_frames(&self) -> u64 {
        self.cut_to.saturating_sub(self.cut_from)
    }

    /// Converts this pause edit into a non-destructive [`nv_record::edits::Op::Cut`].
    pub fn op(&self) -> Op {
        Op::Cut {
            from: self.cut_from,
            to: self.cut_to,
            why: "pace".to_string(),
        }
    }
}

/// Complete plan produced by [`plan_tighten_pauses`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TightenPausesPlan {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Estimated noise floor in dBFS.
    pub noise_floor_db: f32,
    /// Silence threshold used in dBFS.
    pub threshold_db: f32,
    /// Candidate pause edits in chronological order.
    pub pauses: Vec<PauseEdit>,
}

impl TightenPausesPlan {
    /// Generates [`Op::Cut`] operations (`why = "pace"`) for all non-skipped pauses.
    pub fn ops(&self) -> Vec<Op> {
        self.pauses
            .iter()
            .filter(|p| !p.skipped && p.cut_from < p.cut_to)
            .map(PauseEdit::op)
            .collect()
    }

    /// Number of active (non-skipped) pause cuts.
    pub fn active_count(&self) -> usize {
        self.pauses
            .iter()
            .filter(|p| !p.skipped && p.cut_from < p.cut_to)
            .count()
    }

    /// Total frames removed by all non-skipped pause cuts.
    pub fn total_removed_frames(&self) -> u64 {
        self.pauses
            .iter()
            .filter(|p| !p.skipped)
            .map(PauseEdit::removed_frames)
            .sum()
    }

    /// Total seconds removed by all non-skipped pause cuts.
    pub fn total_removed_s(&self) -> f64 {
        self.total_removed_frames() as f64 / f64::from(self.sample_rate.max(1))
    }
}

#[derive(Clone, Copy)]
struct WinLevel {
    start: usize,
    end: usize,
    db: f32,
}

fn validate_silence_config(cfg: &SilenceConfig) -> Result<()> {
    if let Some(th) = cfg.threshold_db
        && !th.is_finite()
    {
        return Err(CleanError::InvalidInput(
            "threshold_db must be finite".into(),
        ));
    }
    if !cfg.min_duration_ms.is_finite() || cfg.min_duration_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "min_duration_ms must be non-negative and finite".into(),
        ));
    }
    if !cfg.hysteresis_db.is_finite() || cfg.hysteresis_db < 0.0 {
        return Err(CleanError::InvalidInput(
            "hysteresis_db must be non-negative and finite".into(),
        ));
    }
    if !cfg.padding_ms.is_finite() || cfg.padding_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "padding_ms must be non-negative and finite".into(),
        ));
    }
    if !cfg.window_ms.is_finite() || cfg.window_ms <= 0.0 {
        return Err(CleanError::InvalidInput(
            "window_ms must be positive and finite".into(),
        ));
    }
    if !cfg.hop_ms.is_finite() || cfg.hop_ms <= 0.0 {
        return Err(CleanError::InvalidInput(
            "hop_ms must be positive and finite".into(),
        ));
    }
    Ok(())
}

/// Finds silent stretches in an interleaved `f32` audio buffer.
pub fn find_silences(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &SilenceConfig,
) -> Result<SilenceReport> {
    find_silences_with_control(
        samples,
        channels,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn find_silences_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &SilenceConfig,
    ctl: &mut CleanJobControl,
) -> Result<SilenceReport> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    validate_silence_config(config)?;
    ctl.stage(CleanStage::Analyzing, 0.0, 0.25, "Estimating noise floor")?;
    let noise_floor_db = estimate_noise_floor_db_with_control(samples, channels, sample_rate, ctl)?;
    let threshold_db = resolve_threshold(config.threshold_db, noise_floor_db);
    if frames == 0 {
        return Ok(SilenceReport {
            sample_rate,
            noise_floor_db,
            threshold_db,
            silences: Vec::new(),
        });
    }
    let ch = channels as usize;
    ctl.stage(
        CleanStage::Analyzing,
        0.25,
        0.55,
        "Scanning silence windows",
    )?;
    let windows = compute_windows(frames, sample_rate, config, ctl, |a, b| {
        let slice = &samples[a * ch..b * ch];
        let sum_sq: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
        nv_dsp::lin_to_db(rms)
    })?;
    ctl.stage(
        CleanStage::Analyzing,
        0.80,
        0.20,
        "Extracting silence regions",
    )?;
    let silences = extract_regions(&windows, sample_rate, threshold_db, config, ctl, |a, b| {
        let slice = &samples[a * ch..b * ch];
        let sum_sq: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
        nv_dsp::lin_to_db(rms)
    })?;
    Ok(SilenceReport {
        sample_rate,
        noise_floor_db,
        threshold_db,
        silences,
    })
}

/// Finds silent stretches across multiple equal-length mono tracks.
///
/// A region counts as silent only when **all** tracks are below the threshold (research 05,
/// section 5.6).
pub fn find_silences_tracks(
    tracks: &[&[f32]],
    sample_rate: u32,
    config: &SilenceConfig,
) -> Result<SilenceReport> {
    find_silences_tracks_with_control(tracks, sample_rate, config, &mut CleanJobControl::none())
}

pub(crate) fn find_silences_tracks_with_control(
    tracks: &[&[f32]],
    sample_rate: u32,
    config: &SilenceConfig,
    ctl: &mut CleanJobControl,
) -> Result<SilenceReport> {
    let frames = validate_tracks(tracks, sample_rate)?;
    validate_silence_config(config)?;
    ctl.stage(CleanStage::Analyzing, 0.0, 0.25, "Estimating noise floor")?;
    let noise_floor_db = estimate_noise_floor_tracks_db_with_control(tracks, sample_rate, ctl)?;
    let threshold_db = resolve_threshold(config.threshold_db, noise_floor_db);
    if frames == 0 {
        return Ok(SilenceReport {
            sample_rate,
            noise_floor_db,
            threshold_db,
            silences: Vec::new(),
        });
    }
    ctl.stage(
        CleanStage::Analyzing,
        0.25,
        0.55,
        "Scanning silence windows",
    )?;
    let windows = compute_windows(frames, sample_rate, config, ctl, |a, b| {
        max_track_rms_db(tracks, a, b)
    })?;
    ctl.stage(
        CleanStage::Analyzing,
        0.80,
        0.20,
        "Extracting silence regions",
    )?;
    let silences = extract_regions(&windows, sample_rate, threshold_db, config, ctl, |a, b| {
        max_track_rms_db(tracks, a, b)
    })?;
    Ok(SilenceReport {
        sample_rate,
        noise_floor_db,
        threshold_db,
        silences,
    })
}

fn max_track_rms_db(tracks: &[&[f32]], a: usize, b: usize) -> f32 {
    let mut max_db = nv_dsp::SILENCE_DB;
    for t in tracks {
        let slice = &t[a..b];
        let sum_sq: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
        max_db = max_db.max(nv_dsp::lin_to_db(rms));
    }
    max_db
}

fn resolve_threshold(manual: Option<f32>, noise_floor_db: f32) -> f32 {
    match manual {
        Some(t) => t,
        None => (noise_floor_db + AUTO_THRESHOLD_OFFSET_DB)
            .clamp(nv_dsp::SILENCE_DB + AUTO_THRESHOLD_OFFSET_DB, -12.0),
    }
}

fn compute_windows(
    frames: usize,
    sample_rate: u32,
    config: &SilenceConfig,
    ctl: &mut CleanJobControl,
    mut measure: impl FnMut(usize, usize) -> f32,
) -> Result<Vec<WinLevel>> {
    ctl.check_cancelled()?;
    let win =
        ((f64::from(config.window_ms) * 0.001 * f64::from(sample_rate)).round() as usize).max(1);
    let hop = ((f64::from(config.hop_ms) * 0.001 * f64::from(sample_rate)).round() as usize).max(1);
    if frames <= win {
        return Ok(vec![WinLevel {
            start: 0,
            end: frames,
            db: measure(0, frames),
        }]);
    }
    let total = (frames - win) / hop + 1;
    let mut windows = Vec::with_capacity(total + 1);
    let mut start = 0usize;
    let mut idx = 0usize;
    while start + win <= frames {
        if idx.is_multiple_of(64) {
            ctl.step(idx as f32 / total.max(1) as f32)?;
        }
        let end = start + win;
        windows.push(WinLevel {
            start,
            end,
            db: measure(start, end),
        });
        start += hop;
        idx += 1;
    }
    if windows.last().is_some_and(|w| w.end < frames) {
        let s = frames.saturating_sub(win);
        windows.push(WinLevel {
            start: s,
            end: frames,
            db: measure(s, frames),
        });
    }
    Ok(windows)
}

fn extract_regions(
    windows: &[WinLevel],
    sample_rate: u32,
    threshold_db: f32,
    config: &SilenceConfig,
    ctl: &mut CleanJobControl,
    mut mean_measure: impl FnMut(usize, usize) -> f32,
) -> Result<Vec<SilenceRegion>> {
    ctl.check_cancelled()?;
    let exit_db = threshold_db + config.hysteresis_db;
    let pad_frames = (f64::from(config.padding_ms) * 0.001 * f64::from(sample_rate)).round() as u64;
    let min_frames =
        (f64::from(config.min_duration_ms) * 0.001 * f64::from(sample_rate)).round() as u64;

    let mut runs: Vec<(usize, usize, f32)> = Vec::new();
    let mut active: Option<(usize, usize, f32)> = None;

    for w in windows {
        match active {
            None => {
                if w.db < threshold_db {
                    active = Some((w.start, w.end, w.db));
                }
            }
            Some((rs, _re, rmin)) => {
                if w.db < exit_db {
                    active = Some((rs, w.end, rmin.min(w.db)));
                } else {
                    runs.push((rs, _re, rmin));
                    active = None;
                }
            }
        }
    }
    if let Some(r) = active {
        runs.push(r);
    }

    let total_runs = runs.len().max(1);
    let mut out = Vec::new();
    for (idx, (rs, re, min_db)) in runs.into_iter().enumerate() {
        if idx.is_multiple_of(32) {
            ctl.step(idx as f32 / total_runs as f32)?;
        }
        let from = (rs as u64).saturating_add(pad_frames);
        let to = (re as u64).saturating_sub(pad_frames);
        if from < to && (to - from) >= min_frames {
            let mean_db = mean_measure(from as usize, to as usize);
            out.push(SilenceRegion {
                from,
                to,
                mean_db,
                min_db,
            });
        }
    }
    Ok(out)
}

/// Plans non-destructive pause tightening on an interleaved audio buffer.
pub fn plan_tighten_pauses(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &TightenPausesConfig,
) -> Result<TightenPausesPlan> {
    plan_tighten_pauses_with_control(
        samples,
        channels,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn plan_tighten_pauses_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &TightenPausesConfig,
    ctl: &mut CleanJobControl,
) -> Result<TightenPausesPlan> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    let (longer_than_frames, target_frames, search_cfg) =
        prepare_tighten_config(sample_rate, config)?;
    let report = ctl.with_window(0.0, 0.75, |c| {
        find_silences_with_control(samples, channels, sample_rate, &search_cfg, c)
    })?;
    ctl.stage(CleanStage::Planning, 0.75, 0.25, "Planning pause cuts")?;
    let total_sil = report.silences.len().max(1);
    let ch = channels as usize;
    let mut pauses = Vec::new();
    for (idx, s) in report.silences.into_iter().enumerate() {
        ctl.step(idx as f32 / total_sil as f32)?;
        let len = s.duration_frames();
        if len <= longer_than_frames {
            continue;
        }
        let cut_from = choose_cut_start(
            s.from,
            len,
            target_frames,
            sample_rate,
            config.keep_breaths,
            |i| {
                let base = i * ch;
                samples[base..base + ch]
                    .iter()
                    .map(|&v| f64::from(v) * f64::from(v))
                    .sum()
            },
        );
        let cut_len = len - target_frames;
        let cut_to = cut_from + cut_len;
        debug_assert!(cut_to <= frames as u64);
        pauses.push(PauseEdit {
            silence: s,
            cut_from,
            cut_to,
            kept_frames: target_frames,
            skipped: false,
        });
    }
    Ok(TightenPausesPlan {
        sample_rate,
        noise_floor_db: report.noise_floor_db,
        threshold_db: report.threshold_db,
        pauses,
    })
}

/// Plans non-destructive pause tightening across multiple equal-length mono tracks.
pub fn plan_tighten_pauses_tracks(
    tracks: &[&[f32]],
    sample_rate: u32,
    config: &TightenPausesConfig,
) -> Result<TightenPausesPlan> {
    plan_tighten_pauses_tracks_with_control(
        tracks,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn plan_tighten_pauses_tracks_with_control(
    tracks: &[&[f32]],
    sample_rate: u32,
    config: &TightenPausesConfig,
    ctl: &mut CleanJobControl,
) -> Result<TightenPausesPlan> {
    let _frames = validate_tracks(tracks, sample_rate)?;
    let (longer_than_frames, target_frames, search_cfg) =
        prepare_tighten_config(sample_rate, config)?;
    let report = ctl.with_window(0.0, 0.75, |c| {
        find_silences_tracks_with_control(tracks, sample_rate, &search_cfg, c)
    })?;
    ctl.stage(CleanStage::Planning, 0.75, 0.25, "Planning pause cuts")?;
    let total_sil = report.silences.len().max(1);
    let mut pauses = Vec::new();
    for (idx, s) in report.silences.into_iter().enumerate() {
        ctl.step(idx as f32 / total_sil as f32)?;
        let len = s.duration_frames();
        if len <= longer_than_frames {
            continue;
        }
        let cut_from = choose_cut_start(
            s.from,
            len,
            target_frames,
            sample_rate,
            config.keep_breaths,
            |i| {
                tracks
                    .iter()
                    .map(|t| f64::from(t[i]) * f64::from(t[i]))
                    .sum()
            },
        );
        let cut_len = len - target_frames;
        let cut_to = cut_from + cut_len;
        pauses.push(PauseEdit {
            silence: s,
            cut_from,
            cut_to,
            kept_frames: target_frames,
            skipped: false,
        });
    }
    Ok(TightenPausesPlan {
        sample_rate,
        noise_floor_db: report.noise_floor_db,
        threshold_db: report.threshold_db,
        pauses,
    })
}

/// Convenience helper returning `nv_record::edits::Op::Cut` items directly.
pub fn tighten_pauses_ops(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &TightenPausesConfig,
) -> Result<Vec<Op>> {
    Ok(plan_tighten_pauses(samples, channels, sample_rate, config)?.ops())
}

fn prepare_tighten_config(
    sample_rate: u32,
    config: &TightenPausesConfig,
) -> Result<(u64, u64, SilenceConfig)> {
    if !config.longer_than_s.is_finite() || config.longer_than_s <= 0.0 {
        return Err(CleanError::InvalidInput(
            "longer_than_s must be positive and finite".into(),
        ));
    }
    if !config.target_s.is_finite() || config.target_s < 0.0 {
        return Err(CleanError::InvalidInput(
            "target_s must be non-negative and finite".into(),
        ));
    }
    if config.target_s > config.longer_than_s {
        return Err(CleanError::InvalidInput(
            "target_s cannot exceed longer_than_s".into(),
        ));
    }
    let longer_than_frames = (config.longer_than_s * f64::from(sample_rate)).round() as u64;
    let target_frames = (config.target_s * f64::from(sample_rate)).round() as u64;
    let mut search_cfg = config.silence;
    search_cfg.min_duration_ms = (config.longer_than_s * 1000.0) as f32;
    Ok((longer_than_frames, target_frames, search_cfg))
}

/// Picks the cut start frame inside `[from, from + len)` leaving `target_frames` remaining.
///
/// When `keep_breaths` is enabled, chooses the interior cut interval with the lowest energy
/// (breaking exact ties toward the center) so edge breaths and tails stay intact.
fn choose_cut_start(
    from: u64,
    len: u64,
    target_frames: u64,
    sample_rate: u32,
    keep_breaths: bool,
    mut frame_energy: impl FnMut(usize) -> f64,
) -> u64 {
    let slack = target_frames;
    let center_left = slack / 2;
    if !keep_breaths || slack == 0 {
        return from + center_left;
    }
    let len_usize = len as usize;
    let cut_len = (len - target_frames) as usize;
    let from_usize = from as usize;
    let mut prefix = Vec::with_capacity(len_usize + 1);
    prefix.push(0.0f64);
    for i in 0..len_usize {
        let e = frame_energy(from_usize + i);
        prefix.push(prefix[i] + e);
    }
    let total_energy = prefix[len_usize];
    if total_energy <= 0.0 {
        return from + center_left;
    }

    let slack_usize = slack as usize;
    let step = (sample_rate as usize / 200).max(1); // 5 ms resolution
    let center = center_left as usize;
    let mut best_left = center;
    let mut best_score = f64::INFINITY;

    let mut eval = |left: usize| {
        let e = prefix[left + cut_len] - prefix[left];
        // Tiny bias toward centered split when energies are effectively equal.
        let dist = left.abs_diff(center) as f64 / slack_usize.max(1) as f64;
        let score = e + total_energy * 1e-9 * dist;
        if score < best_score {
            best_score = score;
            best_left = left;
        }
    };

    eval(center);
    let mut left = 0usize;
    while left <= slack_usize {
        eval(left);
        left += step;
    }
    eval(slack_usize);

    from + best_left as u64
}
