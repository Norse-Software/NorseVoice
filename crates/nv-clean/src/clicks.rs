//! Offline mouth-click / lip-smack detection — **MARKERS ONLY** (D17.29, research 05 §5.6 & §8.2).
//!
//! Per D17.29, mouth clicks are surfaced strictly as marker suggestions (`ClickMarker` and
//! [`nv_record::Marker`]) so the person can inspect them on the timeline. This module never
//! modifies audio and never emits `Op::Cut` or destructive edits.

use crate::audio::validate_interleaved;
use crate::dsp::{BUTTERWORTH4_Q, Biquad};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use nv_record::{Marker, MarkerKind};
use serde::{Deserialize, Serialize};

/// Default high-pass cutoff (Hz) used to isolate high-frequency mouth clicks.
pub const DEFAULT_CLICK_HIGHPASS_HZ: f32 = 1800.0;
/// Default maximum transient duration (ms) for a mouth click (research 05 §5.6: < 5–6 ms).
pub const DEFAULT_CLICK_MAX_DURATION_MS: f32 = 6.0;

const FLOOR_DB: f32 = -120.0;

/// Configuration for [`find_clicks`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClickConfig {
    /// High-pass cutoff frequency in Hz to isolate click energy from voice fundamentals.
    pub highpass_hz: f32,
    /// Minimum high-band peak level in dBFS. Default: `-45.0`.
    pub min_peak_db: f32,
    /// Required transient prominence above the local surrounding high-band background (dB).
    /// Default: `12.0`.
    pub spike_ratio_db: f32,
    /// Maximum transient width in milliseconds at `-6 dB` from peak. Default: `6.0`.
    pub max_duration_ms: f32,
    /// Minimum spacing in milliseconds between distinct click markers. Default: `15.0`.
    pub min_gap_ms: f32,
    /// Minimum confidence in `0.0..=1.0` required to emit a marker suggestion. Default: `0.25`.
    pub min_confidence: f32,
}

impl Default for ClickConfig {
    fn default() -> Self {
        Self {
            highpass_hz: DEFAULT_CLICK_HIGHPASS_HZ,
            min_peak_db: -45.0,
            spike_ratio_db: 12.0,
            max_duration_ms: DEFAULT_CLICK_MAX_DURATION_MS,
            min_gap_ms: 15.0,
            min_confidence: 0.25,
        }
    }
}

/// One suggested mouth-click marker in raw frame coordinates (never an audio edit).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClickMarker {
    /// Stable marker suggestion identifier (`"k1"`, `"k2"`, ...).
    pub id: String,
    /// Peak frame index in the raw recording.
    pub frame: u64,
    /// Transient start frame (inclusive).
    pub from: u64,
    /// Transient end frame (exclusive).
    pub to: u64,
    /// Peak timestamp in seconds.
    pub time_s: f64,
    /// High-band peak level in dBFS.
    pub peak_db: f32,
    /// Prominence above surrounding local high-band RMS, in dB.
    pub spike_ratio_db: f32,
    /// Measured transient duration in milliseconds.
    pub duration_ms: f32,
    /// Detection confidence in `0.0..=1.0`.
    pub confidence: f32,
}

impl ClickMarker {
    /// Converts this suggestion into an [`nv_record::Marker`] (`MarkerKind::User`) for the take
    /// journal, without altering any audio.
    pub fn to_record_marker(&self) -> Marker {
        Marker {
            frame: self.frame,
            kind: MarkerKind::User,
            label: format!("Click ({:.0}%)", self.confidence * 100.0),
        }
    }
}

/// Marker-only report produced by [`find_clicks`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClickReport {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Suggested mouth-click markers in chronological order.
    pub clicks: Vec<ClickMarker>,
}

impl ClickReport {
    /// Converts all suggested clicks to [`nv_record::Marker`] entries.
    pub fn markers(&self) -> Vec<Marker> {
        self.clicks
            .iter()
            .map(ClickMarker::to_record_marker)
            .collect()
    }

    /// Returns the raw peak frame positions for all suggested clicks.
    pub fn positions_frames(&self) -> Vec<u64> {
        self.clicks.iter().map(|c| c.frame).collect()
    }
}

fn validate_click_config(cfg: &ClickConfig) -> Result<()> {
    if !cfg.highpass_hz.is_finite() || cfg.highpass_hz <= 100.0 {
        return Err(CleanError::InvalidInput(
            "highpass_hz must be > 100.0 and finite".into(),
        ));
    }
    if !cfg.min_peak_db.is_finite() {
        return Err(CleanError::InvalidInput(
            "min_peak_db must be finite".into(),
        ));
    }
    if !cfg.spike_ratio_db.is_finite() || cfg.spike_ratio_db <= 0.0 {
        return Err(CleanError::InvalidInput(
            "spike_ratio_db must be positive and finite".into(),
        ));
    }
    if !cfg.max_duration_ms.is_finite() || cfg.max_duration_ms <= 0.0 {
        return Err(CleanError::InvalidInput(
            "max_duration_ms must be positive and finite".into(),
        ));
    }
    if !cfg.min_gap_ms.is_finite() || cfg.min_gap_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "min_gap_ms must be non-negative and finite".into(),
        ));
    }
    if !cfg.min_confidence.is_finite() || !(0.0..=1.0).contains(&cfg.min_confidence) {
        return Err(CleanError::InvalidInput(
            "min_confidence must be in 0.0..=1.0".into(),
        ));
    }
    Ok(())
}

/// Detects short broadband/high-frequency mouth clicks and returns marker suggestions only
/// (D17.29). Never modifies audio.
pub fn find_clicks(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &ClickConfig,
) -> Result<ClickReport> {
    find_clicks_with_control(
        samples,
        channels,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn find_clicks_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &ClickConfig,
    ctl: &mut CleanJobControl,
) -> Result<ClickReport> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    validate_click_config(config)?;
    ctl.check_cancelled()?;
    if frames < 8 {
        return Ok(ClickReport {
            sample_rate,
            clicks: Vec::new(),
        });
    }

    let ch = channels as usize;
    let sr = sample_rate as f32;
    let hp_freq = config.highpass_hz.min(0.42 * sr);

    // 4th-order high-pass per channel; take max energy across channels per frame.
    let mut filters = vec![
        [
            Biquad::highpass(hp_freq, BUTTERWORTH4_Q[0], sr),
            Biquad::highpass(hp_freq, BUTTERWORTH4_Q[1], sr),
        ];
        ch
    ];

    let mut hf_sq = Vec::with_capacity(frames);
    let mut hf_abs = Vec::with_capacity(frames);
    ctl.stage(
        CleanStage::Analyzing,
        0.0,
        0.45,
        "High-pass filtering for mouth clicks",
    )?;
    for f in 0..frames {
        if f.is_multiple_of(4096) {
            ctl.step(f as f32 / frames as f32)?;
        }
        let base = f * ch;
        let mut max_abs = 0.0f32;
        for (c, stage) in filters.iter_mut().enumerate() {
            let y1 = stage[0].tick(samples[base + c]);
            let y2 = stage[1].tick(y1).abs();
            max_abs = max_abs.max(y2);
        }
        hf_abs.push(max_abs);
        hf_sq.push(f64::from(max_abs) * f64::from(max_abs));
    }

    // Prefix sum of squared high-band samples for O(N) fast and background RMS queries.
    let mut prefix = Vec::with_capacity(frames + 1);
    prefix.push(0.0f64);
    for &e in &hf_sq {
        prefix.push(prefix.last().copied().unwrap_or(0.0) + e);
    }

    let fast_half = ((0.0004 * f64::from(sample_rate)).round() as usize).max(1);
    let guard_half = ((0.004 * f64::from(sample_rate)).round() as usize).max(2);
    let bg_wing = ((0.015 * f64::from(sample_rate)).round() as usize).max(8);
    let max_dur_frames = ((f64::from(config.max_duration_ms) * 0.001 * f64::from(sample_rate))
        .round() as usize)
        .max(1);
    let min_gap_frames =
        (f64::from(config.min_gap_ms) * 0.001 * f64::from(sample_rate)).round() as usize;

    let rms_db_range = |a: usize, b: usize| -> f32 {
        if a >= b {
            return FLOOR_DB;
        }
        let e = (prefix[b] - prefix[a]).max(0.0);
        let rms = (e / (b - a) as f64).sqrt() as f32;
        nv_dsp::lin_to_db(rms).max(FLOOR_DB)
    };

    // Short-window RMS series for peak & width measurement.
    ctl.stage(
        CleanStage::Analyzing,
        0.45,
        0.30,
        "Detecting transient click peaks",
    )?;
    let mut fast_db = Vec::with_capacity(frames);
    for f in 0..frames {
        if f.is_multiple_of(8192) {
            ctl.step((f as f32 / frames as f32) * 0.5)?;
        }
        let a = f.saturating_sub(fast_half);
        let b = (f + fast_half + 1).min(frames);
        fast_db.push(rms_db_range(a, b));
    }

    // Collect local maxima that exceed threshold and local background spike ratio.
    let mut raw_peaks: Vec<(usize, f32, f32)> = Vec::new();
    for f in 1..frames - 1 {
        if f.is_multiple_of(8192) {
            ctl.step(0.5 + (f as f32 / frames as f32) * 0.5)?;
        }
        let pk = fast_db[f];
        if pk < config.min_peak_db || pk < fast_db[f - 1] || pk < fast_db[f + 1] {
            continue;
        }
        // Compute surrounding local background RMS outside the center guard window.
        let left_end = f.saturating_sub(guard_half);
        let left_start = left_end.saturating_sub(bg_wing);
        let right_start = (f + guard_half + 1).min(frames);
        let right_end = (right_start + bg_wing).min(frames);

        let left_len = left_end.saturating_sub(left_start);
        let right_len = right_end.saturating_sub(right_start);
        let bg_len = left_len + right_len;
        let bg_db = if bg_len == 0 {
            FLOOR_DB
        } else {
            let e =
                (prefix[left_end] - prefix[left_start]) + (prefix[right_end] - prefix[right_start]);
            let rms = (e.max(0.0) / bg_len as f64).sqrt() as f32;
            nv_dsp::lin_to_db(rms).max(FLOOR_DB)
        };

        let spike_ratio = pk - bg_db;
        if spike_ratio >= config.spike_ratio_db {
            raw_peaks.push((f, pk, spike_ratio));
        }
    }

    // Deduplicate nearby local maxima within min_gap_frames, keeping the strongest peak.
    let mut merged_peaks: Vec<(usize, f32, f32)> = Vec::new();
    for cand in raw_peaks {
        if let Some(prev) = merged_peaks.last_mut()
            && cand.0 <= prev.0 + min_gap_frames
        {
            if cand.1 > prev.1 {
                *prev = cand;
            }
        } else {
            merged_peaks.push(cand);
        }
    }

    ctl.stage(CleanStage::Planning, 0.75, 0.25, "Filtering click markers")?;
    let total_merged = merged_peaks.len().max(1);
    let mut clicks = Vec::new();
    let search_cap = max_dur_frames * 3;
    for (peak_idx, (peak_f, peak_db, spike_ratio)) in merged_peaks.into_iter().enumerate() {
        if peak_idx.is_multiple_of(16) {
            ctl.step(peak_idx as f32 / total_merged as f32)?;
        }
        let width_thresh = peak_db - 6.0;
        let left_limit = peak_f.saturating_sub(search_cap);
        let right_limit = (peak_f + search_cap).min(frames - 1);

        let mut span_from = peak_f;
        for i in (left_limit..peak_f).rev() {
            if fast_db[i] >= width_thresh {
                span_from = i;
            } else {
                break;
            }
        }
        let mut span_to = peak_f + 1;
        for (offset, &val) in fast_db[peak_f + 1..=right_limit].iter().enumerate() {
            if val >= width_thresh {
                span_to = peak_f + 1 + offset + 1;
            } else {
                break;
            }
        }

        let dur_frames = span_to.saturating_sub(span_from);
        let duration_ms = (dur_frames as f64 * 1000.0 / f64::from(sample_rate)) as f32;
        if duration_ms > config.max_duration_ms {
            continue;
        }

        // Refine exact sample peak inside the transient span.
        let mut exact_frame = peak_f;
        let mut exact_abs = 0.0f32;
        for (idx, &a) in hf_abs[span_from..span_to].iter().enumerate() {
            if a > exact_abs {
                exact_abs = a;
                exact_frame = span_from + idx;
            }
        }

        let ratio_score = ((spike_ratio - config.spike_ratio_db) / 15.0).clamp(0.0, 1.0);
        let level_score = ((peak_db - config.min_peak_db) / 20.0).clamp(0.0, 1.0);
        let crisp_score =
            (1.0 - (duration_ms / config.max_duration_ms).clamp(0.0, 1.0)).clamp(0.0, 1.0);
        let confidence =
            (0.50 * ratio_score + 0.25 * level_score + 0.25 * crisp_score).clamp(0.05, 1.0);

        if confidence < config.min_confidence {
            continue;
        }

        clicks.push(ClickMarker {
            id: format!("k{}", clicks.len() + 1),
            frame: exact_frame as u64,
            from: span_from as u64,
            to: span_to as u64,
            time_s: exact_frame as f64 / f64::from(sample_rate),
            peak_db,
            spike_ratio_db: spike_ratio,
            duration_ms,
            confidence,
        });
    }

    Ok(ClickReport {
        sample_rate,
        clicks,
    })
}
