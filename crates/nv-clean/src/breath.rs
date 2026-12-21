//! Offline breath detection and smooth non-destructive gain attenuation
//! ("Reduce breaths", research 05, sections 5.6, 6.3, 8.2, and S19).

use crate::audio::{AudioBuf, slice_rms_db, validate_interleaved};
use crate::dsp::{
    downmix_mono, hann_window, high_band_ratio, power_spectrum, spectral_flatness,
    voiced_periodicity,
};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

/// Default attenuation applied to detected breaths (dB, research 05 §5.6).
pub const DEFAULT_BREATH_REDUCTION_DB: f32 = -10.0;
/// Default smooth gain transition length at breath boundaries (ms, research 05 §6.3).
pub const DEFAULT_BREATH_FADE_MS: f32 = 20.0;

/// Configuration for [`find_breaths`] and [`reduce_breaths`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BreathConfig {
    /// Gain adjustment in dB applied during reduction (negative, e.g. `-10.0`).
    pub reduction_db: f32,
    /// Minimum breath duration in milliseconds. Default: `120.0`.
    pub min_duration_ms: f32,
    /// Maximum breath duration in milliseconds. Default: `800.0`.
    pub max_duration_ms: f32,
    /// Raised-cosine fade length at both ends of a breath in milliseconds. Default: `20.0`.
    pub fade_ms: f32,
    /// Minimum RMS above the estimated noise floor in dB. Default: `6.0`.
    pub min_above_noise_db: f32,
    /// Minimum margin below the active speech level in dB. Default: `6.0`.
    pub max_below_speech_db: f32,
    /// Minimum spectral flatness in `250..=6000 Hz` (`0.0..=1.0`). Default: `0.15`.
    pub min_spectral_flatness: f32,
    /// Maximum pitch periodicity (`0.0..=1.0`) above which a segment counts as voiced speech.
    pub max_periodicity: f32,
    /// Require an active speech phrase both before and after the breath. Default: `true`.
    pub between_speech_only: bool,
    /// Maximum gap (seconds) to neighboring speech phrases. Default: `4.0`.
    pub max_speech_gap_s: f64,
}

impl Default for BreathConfig {
    fn default() -> Self {
        Self {
            reduction_db: DEFAULT_BREATH_REDUCTION_DB,
            min_duration_ms: 120.0,
            max_duration_ms: 800.0,
            fade_ms: DEFAULT_BREATH_FADE_MS,
            min_above_noise_db: 6.0,
            max_below_speech_db: 6.0,
            min_spectral_flatness: 0.15,
            max_periodicity: 0.45,
            between_speech_only: true,
            max_speech_gap_s: 4.0,
        }
    }
}

/// One detected breath segment in raw frame coordinates `[from, to)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreathCandidate {
    /// Stable candidate identifier (`"b1"`, `"b2"`, ...).
    pub id: String,
    /// Start frame (inclusive).
    pub from: u64,
    /// End frame (exclusive).
    pub to: u64,
    /// Mean RMS level across the breath segment, in dBFS.
    pub level_db: f32,
    /// Mean spectral flatness across `250..=6000 Hz` (`0.0..=1.0`).
    pub spectral_flatness: f32,
    /// Mean voiced periodicity (`0.0..=1.0`).
    pub periodicity: f32,
    /// Detection confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Whether the user/caller chose to skip attenuating this breath.
    pub skipped: bool,
}

impl BreathCandidate {
    /// Duration in frames.
    pub fn duration_frames(&self) -> u64 {
        self.to.saturating_sub(self.from)
    }

    /// Duration in seconds at `sample_rate`.
    pub fn duration_s(&self, sample_rate: u32) -> f64 {
        self.duration_frames() as f64 / f64::from(sample_rate.max(1))
    }
}

/// Non-destructive gain attenuation edit corresponding to a `[[gain]]` entry (research 05 §6.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreathGainEdit {
    /// Identifier of the source breath candidate.
    pub id: String,
    /// Optional target track name (`None` for single/mix buffer).
    pub track: Option<String>,
    /// Start frame (inclusive).
    pub from: u64,
    /// End frame (exclusive).
    pub to: u64,
    /// Gain attenuation in dB (negative, e.g. `-10.0`).
    pub gain_db: f32,
    /// Smooth boundary transition duration in milliseconds.
    pub fade_ms: f32,
    /// Reason tag (`"breath"`).
    pub why: String,
}

/// Complete detection and attenuation plan produced by [`find_breaths`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreathPlan {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Estimated background noise floor in dBFS.
    pub noise_floor_db: f32,
    /// Estimated active speech level in dBFS.
    pub speech_level_db: f32,
    /// Configured gain reduction in dB.
    pub reduction_db: f32,
    /// Configured smooth boundary fade in milliseconds.
    pub fade_ms: f32,
    /// Detected breath candidates in chronological order.
    pub breaths: Vec<BreathCandidate>,
}

impl BreathPlan {
    /// Returns all non-skipped breath candidates.
    pub fn active_breaths(&self) -> impl Iterator<Item = &BreathCandidate> {
        self.breaths.iter().filter(|b| !b.skipped)
    }

    /// Number of non-skipped breath candidates.
    pub fn active_count(&self) -> usize {
        self.active_breaths().count()
    }

    /// Marks a candidate by `id` as skipped or active. Returns `true` if found.
    pub fn set_skipped(&mut self, id: &str, skipped: bool) -> bool {
        if let Some(b) = self.breaths.iter_mut().find(|b| b.id == id) {
            b.skipped = skipped;
            true
        } else {
            false
        }
    }

    /// Produces non-destructive gain attenuation edits for all non-skipped breaths.
    pub fn gain_edits(&self, track: Option<&str>) -> Vec<BreathGainEdit> {
        self.active_breaths()
            .filter(|b| b.from < b.to)
            .map(|b| BreathGainEdit {
                id: b.id.clone(),
                track: track.map(ToOwned::to_owned),
                from: b.from,
                to: b.to,
                gain_db: self.reduction_db,
                fade_ms: self.fade_ms,
                why: "breath".to_string(),
            })
            .collect()
    }

    /// The active breaths as non-destructive [`nv_record::edits::Op::Gain`] edit-list operations
    /// (one per breath, this plan's reduction and soft edges). `track: None` applies to every
    /// track of the take.
    pub fn gain_ops(&self, track: Option<&str>) -> Vec<nv_record::edits::Op> {
        self.gain_edits(track)
            .into_iter()
            .map(|g| {
                nv_record::edits::Op::gain(g.track, g.from, g.to, g.gain_db, g.fade_ms, &g.why)
            })
            .collect()
    }

    /// Applies the planned breath attenuations in place to an interleaved `f32` buffer.
    pub fn apply_interleaved(&self, samples: &mut [f32], channels: u16) -> Result<()> {
        self.apply_interleaved_with_control(samples, channels, &mut CleanJobControl::none())
    }

    pub(crate) fn apply_interleaved_with_control(
        &self,
        samples: &mut [f32],
        channels: u16,
        ctl: &mut CleanJobControl,
    ) -> Result<()> {
        let frames = validate_interleaved(samples, channels, self.sample_rate)?;
        ctl.check_cancelled()?;
        if self.reduction_db >= 0.0 || frames == 0 {
            return Ok(());
        }
        let ch = channels as usize;
        let target_gain = nv_dsp::db_to_lin(self.reduction_db);
        let max_fade_frames =
            ((f64::from(self.fade_ms) * 0.001 * f64::from(self.sample_rate)).round()) as usize;

        let total = self.active_count().max(1);
        for (idx, b) in self.active_breaths().enumerate() {
            ctl.step(idx as f32 / total as f32)?;
            if b.from >= b.to {
                continue;
            }
            let from = (b.from as usize).min(frames);
            let to = (b.to as usize).min(frames);
            let len = to.saturating_sub(from);
            if len == 0 {
                continue;
            }
            let fade = max_fade_frames.min(len / 2);
            for i in 0..len {
                let g = envelope_gain(i, len, fade, target_gain);
                let base = (from + i) * ch;
                for s in &mut samples[base..base + ch] {
                    *s *= g;
                }
            }
        }
        ctl.step(1.0)?;
        Ok(())
    }

    /// Returns a processed copy of `audio` with non-skipped breaths attenuated.
    pub fn apply_to_buffer(&self, audio: &AudioBuf) -> Result<AudioBuf> {
        if audio.sample_rate != self.sample_rate {
            return Err(CleanError::InvalidInput(format!(
                "sample rate mismatch: buffer is {} Hz, plan is {} Hz",
                audio.sample_rate, self.sample_rate
            )));
        }
        let mut out = audio.clone();
        self.apply_interleaved(&mut out.samples, out.channels)?;
        Ok(out)
    }
}

fn envelope_gain(idx: usize, len: usize, fade: usize, target_gain: f32) -> f32 {
    if fade == 0 {
        return target_gain;
    }
    if idx < fade {
        let w = 0.5 * (1.0 - (PI * (idx as f64 + 0.5) / fade as f64).cos());
        1.0 + (target_gain - 1.0) * w as f32
    } else if idx >= len - fade {
        let k = len - 1 - idx;
        let w = 0.5 * (1.0 - (PI * (k as f64 + 0.5) / fade as f64).cos());
        1.0 + (target_gain - 1.0) * w as f32
    } else {
        target_gain
    }
}

fn validate_breath_config(cfg: &BreathConfig) -> Result<()> {
    if !cfg.reduction_db.is_finite() || cfg.reduction_db > 0.0 || cfg.reduction_db < -30.0 {
        return Err(CleanError::InvalidInput(
            "reduction_db must be finite and in -30.0..=0.0".into(),
        ));
    }
    if !cfg.min_duration_ms.is_finite() || cfg.min_duration_ms <= 0.0 {
        return Err(CleanError::InvalidInput(
            "min_duration_ms must be positive and finite".into(),
        ));
    }
    if !cfg.max_duration_ms.is_finite() || cfg.max_duration_ms < cfg.min_duration_ms {
        return Err(CleanError::InvalidInput(
            "max_duration_ms must be finite and >= min_duration_ms".into(),
        ));
    }
    if !cfg.fade_ms.is_finite() || cfg.fade_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "fade_ms must be non-negative and finite".into(),
        ));
    }
    if !cfg.min_above_noise_db.is_finite() {
        return Err(CleanError::InvalidInput(
            "min_above_noise_db must be finite".into(),
        ));
    }
    if !cfg.max_below_speech_db.is_finite() || cfg.max_below_speech_db < 0.0 {
        return Err(CleanError::InvalidInput(
            "max_below_speech_db must be non-negative and finite".into(),
        ));
    }
    if !cfg.min_spectral_flatness.is_finite() || !(0.0..=1.0).contains(&cfg.min_spectral_flatness) {
        return Err(CleanError::InvalidInput(
            "min_spectral_flatness must be in 0.0..=1.0".into(),
        ));
    }
    if !cfg.max_periodicity.is_finite() || !(0.0..=1.0).contains(&cfg.max_periodicity) {
        return Err(CleanError::InvalidInput(
            "max_periodicity must be in 0.0..=1.0".into(),
        ));
    }
    if !cfg.max_speech_gap_s.is_finite() || cfg.max_speech_gap_s <= 0.0 {
        return Err(CleanError::InvalidInput(
            "max_speech_gap_s must be positive and finite".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct FrameFeatures {
    start: usize,
    end: usize,
    flatness: f32,
    periodicity: f32,
    is_speech: bool,
    is_breath_like: bool,
}

pub(crate) fn estimate_short_frame_levels(rms_levels: &[f32]) -> (f32, f32) {
    if rms_levels.is_empty() {
        return (nv_dsp::SILENCE_DB, nv_dsp::SILENCE_DB);
    }
    let mut sorted = rms_levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    let p90_idx = ((sorted.len() - 1) as f64 * 0.90).round() as usize;
    let active_level_db = sorted[p90_idx];

    let cutoff = active_level_db - 15.0;
    let inactive: Vec<f32> = sorted.iter().copied().filter(|&db| db < cutoff).collect();
    let pool = if inactive.is_empty() {
        &sorted[..]
    } else {
        &inactive[..]
    };
    let p10_idx = ((pool.len() - 1) as f64 * 0.10).round() as usize;
    (pool[p10_idx], active_level_db)
}

/// Detects breath segments in an interleaved `f32` audio buffer without modifying audio.
pub fn find_breaths(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &BreathConfig,
) -> Result<BreathPlan> {
    find_breaths_with_control(
        samples,
        channels,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn find_breaths_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &BreathConfig,
    ctl: &mut CleanJobControl,
) -> Result<BreathPlan> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    validate_breath_config(config)?;
    ctl.check_cancelled()?;

    let min_frames = ((f64::from(config.min_duration_ms) * 0.001 * f64::from(sample_rate)).round()
        as usize)
        .max(1);
    let max_frames = ((f64::from(config.max_duration_ms) * 0.001 * f64::from(sample_rate)).round()
        as usize)
        .max(min_frames);

    let hop = ((0.010 * f64::from(sample_rate)).round() as usize).max(1);
    let target_win = ((0.025 * f64::from(sample_rate)).round() as usize).max(32);
    let fft_size = target_win.next_power_of_two().clamp(512, 4096);
    if frames < min_frames || frames < fft_size {
        return Ok(BreathPlan {
            sample_rate,
            noise_floor_db: nv_dsp::SILENCE_DB,
            speech_level_db: nv_dsp::SILENCE_DB,
            reduction_db: config.reduction_db,
            fade_ms: config.fade_ms,
            breaths: Vec::new(),
        });
    }

    let mono = downmix_mono(samples, channels);
    let hann = hann_window(fft_size);

    struct RawFrame {
        start: usize,
        end: usize,
        rms_db: f32,
        flatness: f32,
        periodicity: f32,
        hi_ratio: f32,
    }

    let total_steps = ((frames - fft_size) / hop + 1).max(1);
    let mut raw_frames = Vec::with_capacity(total_steps);
    let mut rms_levels = Vec::with_capacity(total_steps);
    let mut start = 0usize;
    let mut idx = 0usize;
    ctl.stage(
        CleanStage::Analyzing,
        0.0,
        0.75,
        "Analyzing breath spectral features",
    )?;
    while start + fft_size <= frames {
        if idx.is_multiple_of(8) {
            ctl.step(idx as f32 / total_steps as f32)?;
        }
        let end = start + fft_size;
        let slice = &mono[start..end];
        let rms_db = slice_rms_db(slice);
        let power = power_spectrum(slice, &hann);
        let flatness = spectral_flatness(&power, fft_size, sample_rate, 250.0, 6000.0);
        let hi_ratio = high_band_ratio(&power, fft_size, sample_rate, 250.0);
        let periodicity = voiced_periodicity(slice, sample_rate);
        rms_levels.push(rms_db);
        raw_frames.push(RawFrame {
            start,
            end,
            rms_db,
            flatness,
            periodicity,
            hi_ratio,
        });
        start += hop;
        idx += 1;
    }

    ctl.stage(
        CleanStage::Planning,
        0.75,
        0.25,
        "Refining breath candidates",
    )?;
    let (noise_floor_db, speech_level_db) = estimate_short_frame_levels(&rms_levels);

    // Without clear speech above the noise floor, breath detection has no reference context.
    if speech_level_db <= noise_floor_db + 6.0 || speech_level_db <= nv_dsp::SILENCE_DB + 6.0 {
        return Ok(BreathPlan {
            sample_rate,
            noise_floor_db,
            speech_level_db,
            reduction_db: config.reduction_db,
            fade_ms: config.fade_ms,
            breaths: Vec::new(),
        });
    }

    let min_breath_db = noise_floor_db + config.min_above_noise_db;
    let max_breath_db = (speech_level_db - config.max_below_speech_db).max(min_breath_db);

    let features: Vec<FrameFeatures> = raw_frames
        .into_iter()
        .map(|rf| {
            let above_floor = rf.rms_db >= min_breath_db;
            let is_loud_speech = rf.rms_db > max_breath_db;
            let is_voiced_quiet_speech = above_floor
                && (rf.periodicity > config.max_periodicity
                    || rf.flatness < config.min_spectral_flatness * 0.65);
            let is_speech = is_loud_speech || is_voiced_quiet_speech;
            let is_breath_like = above_floor
                && !is_speech
                && rf.flatness >= config.min_spectral_flatness
                && rf.periodicity <= config.max_periodicity
                && rf.hi_ratio >= 0.20;
            FrameFeatures {
                start: rf.start,
                end: rf.end,
                flatness: rf.flatness,
                periodicity: rf.periodicity,
                is_speech,
                is_breath_like,
            }
        })
        .collect();

    let speech_segments = extract_speech_segments(&features, sample_rate);
    let max_gap_frames = (config.max_speech_gap_s * f64::from(sample_rate)).round() as u64;
    let candidate_runs = extract_breath_runs(&features, hop);
    let total_runs = candidate_runs.len().max(1);

    let mut breaths = Vec::new();
    for (run_idx, (run_start_idx, run_end_idx)) in candidate_runs.into_iter().enumerate() {
        ctl.step(run_idx as f32 / total_runs as f32)?;
        let coarse_from = features[run_start_idx].start;
        let coarse_to = features[run_end_idx].end;
        let (raw_from, raw_to) =
            refine_breath_bounds(&mono, coarse_from, coarse_to, min_breath_db, sample_rate);
        let dur_frames = raw_to.saturating_sub(raw_from) as usize;
        if dur_frames < min_frames || dur_frames > max_frames {
            continue;
        }

        if !matches_speech_context(
            raw_from,
            raw_to,
            &speech_segments,
            max_gap_frames,
            (fft_size / 2).max(hop) as u64,
            config.between_speech_only,
        ) {
            continue;
        }

        let count = (run_end_idx - run_start_idx + 1) as f32;
        let mean_flatness: f32 = features[run_start_idx..=run_end_idx]
            .iter()
            .map(|f| f.flatness)
            .sum::<f32>()
            / count;
        let mean_periodicity: f32 = features[run_start_idx..=run_end_idx]
            .iter()
            .map(|f| f.periodicity)
            .sum::<f32>()
            / count;
        let level_db = slice_rms_db(&mono[raw_from as usize..raw_to as usize]);
        let snr_score = ((level_db - min_breath_db) / 12.0).clamp(0.0, 1.0);
        let flat_score = ((mean_flatness - config.min_spectral_flatness) / 0.35).clamp(0.0, 1.0);
        let unvoiced_score = ((config.max_periodicity - mean_periodicity)
            / config.max_periodicity.max(0.05))
        .clamp(0.0, 1.0);
        let confidence =
            (0.35 * snr_score + 0.35 * flat_score + 0.30 * unvoiced_score).clamp(0.05, 1.0);

        let id = format!("b{}", breaths.len() + 1);
        breaths.push(BreathCandidate {
            id,
            from: raw_from,
            to: raw_to,
            level_db,
            spectral_flatness: mean_flatness,
            periodicity: mean_periodicity,
            confidence,
            skipped: false,
        });
    }

    Ok(BreathPlan {
        sample_rate,
        noise_floor_db,
        speech_level_db,
        reduction_db: config.reduction_db,
        fade_ms: config.fade_ms,
        breaths,
    })
}

/// Detects breaths and returns both the [`BreathPlan`] and a processed interleaved copy with
/// non-skipped breaths attenuated.
pub fn reduce_breaths(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &BreathConfig,
) -> Result<(BreathPlan, Vec<f32>)> {
    let plan = find_breaths(samples, channels, sample_rate, config)?;
    let mut out = samples.to_vec();
    plan.apply_interleaved(&mut out, channels)?;
    Ok((plan, out))
}

fn extract_speech_segments(features: &[FrameFeatures], sample_rate: u32) -> Vec<(u64, u64)> {
    let merge_gap = (0.060 * f64::from(sample_rate)).round() as u64;
    let min_speech_len = (0.050 * f64::from(sample_rate)).round() as u64;
    let mut raw: Vec<(u64, u64)> = Vec::new();
    for f in features {
        if !f.is_speech {
            continue;
        }
        let s = f.start as u64;
        let e = f.end as u64;
        if let Some(last) = raw.last_mut()
            && s <= last.1 + merge_gap
        {
            last.1 = last.1.max(e);
        } else {
            raw.push((s, e));
        }
    }
    raw.into_iter()
        .filter(|&(s, e)| e.saturating_sub(s) >= min_speech_len)
        .collect()
}

fn extract_breath_runs(features: &[FrameFeatures], hop: usize) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < features.len() {
        if !features[i].is_breath_like {
            i += 1;
            continue;
        }
        let run_start = i;
        let mut run_end = i;
        let mut j = i + 1;
        while j < features.len() {
            if features[j].is_breath_like {
                run_end = j;
                j += 1;
            } else if !features[j].is_speech
                && j + 1 < features.len()
                && features[j + 1].is_breath_like
                && features[j + 1].start.saturating_sub(features[run_end].end) <= hop * 2
            {
                // Allow a single non-speech dip frame inside a breath.
                run_end = j + 1;
                j += 2;
            } else {
                break;
            }
        }
        runs.push((run_start, run_end));
        i = j;
    }
    runs
}

fn matches_speech_context(
    from: u64,
    to: u64,
    speech_segments: &[(u64, u64)],
    max_gap_frames: u64,
    tol: u64,
    between_speech_only: bool,
) -> bool {
    let has_before = speech_segments
        .iter()
        .any(|&(_s, e)| e <= from + tol && from.saturating_sub(e) <= max_gap_frames);
    let has_after = speech_segments
        .iter()
        .any(|&(s, _e)| s + tol >= to && s.saturating_sub(to) <= max_gap_frames);
    if between_speech_only {
        has_before && has_after
    } else {
        has_before || has_after
    }
}

fn refine_breath_bounds(
    mono: &[f32],
    coarse_from: usize,
    coarse_to: usize,
    min_breath_db: f32,
    sample_rate: u32,
) -> (u64, u64) {
    let win = ((0.006 * f64::from(sample_rate)).round() as usize).max(8);
    let step = ((0.002 * f64::from(sample_rate)).round() as usize).max(1);
    if coarse_to <= coarse_from + win {
        return (coarse_from as u64, coarse_to as u64);
    }

    let mut blocks = Vec::new();
    let mut peak_db = nv_dsp::SILENCE_DB;
    let mut pos = coarse_from;
    while pos + win <= coarse_to {
        let db = slice_rms_db(&mono[pos..pos + win]);
        peak_db = peak_db.max(db);
        blocks.push((pos, pos + win, db));
        pos += step;
    }
    if blocks.is_empty() {
        return (coarse_from as u64, coarse_to as u64);
    }

    let edge_thresh = (peak_db - 14.0).max(min_breath_db);
    let first = blocks.iter().find(|&&(_, _, db)| db >= edge_thresh);
    let last = blocks.iter().rev().find(|&&(_, _, db)| db >= edge_thresh);
    match (first, last) {
        (Some(&(f, _, _)), Some(&(_, t, _))) if f < t => (f as u64, t as u64),
        _ => (coarse_from as u64, coarse_from as u64),
    }
}
