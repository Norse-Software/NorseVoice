//! Offline plosive / P-pop detection and localized high-pass repair
//! ("Fix pops", research 05, sections 5.6, 8.2, and S19).

use crate::audio::{AudioBuf, validate_interleaved};
use crate::dsp::{Biquad, time_coef, zero_phase_highpass_24db};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

/// Default split frequency (Hz) separating sub-150 Hz plosive energy from speech formants.
pub const DEFAULT_POP_SPLIT_HZ: f32 = 150.0;
/// Default localized high-pass corner frequency (Hz) applied to detected plosive bursts.
pub const DEFAULT_POP_HIGHPASS_HZ: f32 = 180.0;
/// Level change (dB) that "Fix pops" writes to the edit list for each pop: a non-destructive dip
/// over the burst ([`nv_record::edits::Op::Gain`]), not the high-pass repair of [`fix_pops`].
pub const DEFAULT_POP_SOFTEN_DB: f32 = -10.0;

const ENV_RELEASE_MS: f32 = 18.0;
const FLOOR_DB: f32 = -100.0;

/// Configuration for [`find_pops`] and [`fix_pops`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PopConfig {
    /// Detector crossover frequency in Hz (low band `< split_hz`, high band `> split_hz`).
    pub split_hz: f32,
    /// Corner frequency in Hz of the localized 24 dB/oct high-pass used to attenuate pops.
    pub highpass_hz: f32,
    /// Minimum low-band peak level in dBFS. Default: `-30.0`.
    pub threshold_db: f32,
    /// Minimum rapid low-band rise in dB within `rise_window_ms`. Default: `10.0`.
    pub rise_db: f32,
    /// Lookback window in milliseconds for measuring rapid low-band rise. Default: `8.0`.
    pub rise_window_ms: f32,
    /// Minimum low-band dominance over the high band (or relative rise dominance) in dB.
    pub dominance_db: f32,
    /// Maximum transient burst duration in milliseconds (rejects steady bass hums). Default: `180.0`.
    pub max_duration_ms: f32,
    /// Minimum gap in milliseconds between distinct pop events; closer triggers merge. Default: `40.0`.
    pub min_gap_ms: f32,
    /// Padding before the trigger frame included in the repair region (ms). Default: `5.0`.
    pub pad_before_ms: f32,
    /// Padding after the burst tail included in the repair region (ms). Default: `15.0`.
    pub pad_after_ms: f32,
    /// Smooth raised-cosine blend length at repair region edges (ms). Default: `5.0`.
    pub fade_ms: f32,
}

impl Default for PopConfig {
    fn default() -> Self {
        Self {
            split_hz: DEFAULT_POP_SPLIT_HZ,
            highpass_hz: DEFAULT_POP_HIGHPASS_HZ,
            threshold_db: -30.0,
            rise_db: 10.0,
            rise_window_ms: 8.0,
            dominance_db: 4.0,
            max_duration_ms: 180.0,
            min_gap_ms: 40.0,
            pad_before_ms: 5.0,
            pad_after_ms: 15.0,
            fade_ms: 5.0,
        }
    }
}

/// One detected plosive burst in raw frame coordinates `[from, to)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PopCandidate {
    /// Stable candidate identifier (`"p1"`, `"p2"`, ...).
    pub id: String,
    /// Start frame of the localized repair region (inclusive).
    pub from: u64,
    /// End frame of the localized repair region (exclusive).
    pub to: u64,
    /// Frame where low-band plosive energy peaked.
    pub peak_frame: u64,
    /// Low-band peak level in dBFS.
    pub low_peak_db: f32,
    /// Maximum low-over-high band dominance in dB.
    pub dominance_db: f32,
    /// Detection confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Whether the user/caller chose to skip repairing this pop.
    pub skipped: bool,
}

impl PopCandidate {
    /// Duration of the repair window in frames.
    pub fn duration_frames(&self) -> u64 {
        self.to.saturating_sub(self.from)
    }

    /// Peak timestamp in seconds at `sample_rate`.
    pub fn peak_time_s(&self, sample_rate: u32) -> f64 {
        self.peak_frame as f64 / f64::from(sample_rate.max(1))
    }
}

/// Complete plosive detection and repair plan produced by [`find_pops`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PopPlan {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// High-pass corner frequency in Hz used during repair.
    pub highpass_hz: f32,
    /// Raised-cosine blend length in milliseconds at repair edges.
    pub fade_ms: f32,
    /// Detected plosive bursts in chronological order.
    pub pops: Vec<PopCandidate>,
}

impl PopPlan {
    /// Returns all non-skipped pop candidates.
    pub fn active_pops(&self) -> impl Iterator<Item = &PopCandidate> {
        self.pops.iter().filter(|p| !p.skipped)
    }

    /// One non-destructive [`nv_record::edits::Op::Gain`] of `gain_db` per active pop, with this
    /// plan's soft edges. `track: None` applies to every track of the take.
    pub fn gain_ops(&self, track: Option<&str>, gain_db: f32) -> Vec<nv_record::edits::Op> {
        self.active_pops()
            .filter(|p| p.from < p.to)
            .map(|p| {
                nv_record::edits::Op::gain(
                    track.map(ToOwned::to_owned),
                    p.from,
                    p.to,
                    gain_db,
                    self.fade_ms,
                    "pop",
                )
            })
            .collect()
    }

    /// Number of non-skipped pop candidates.
    pub fn active_count(&self) -> usize {
        self.active_pops().count()
    }

    /// Marks a pop candidate by `id` as skipped or active. Returns `true` if found.
    pub fn set_skipped(&mut self, id: &str, skipped: bool) -> bool {
        if let Some(p) = self.pops.iter_mut().find(|p| p.id == id) {
            p.skipped = skipped;
            true
        } else {
            false
        }
    }

    /// Applies localized zero-phase high-pass repair for all non-skipped pops in place.
    ///
    /// Samples outside the `[from, to)` repair intervals are left bit-for-bit untouched.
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
        if frames == 0 {
            return Ok(());
        }
        let ch = channels as usize;
        let sr = self.sample_rate as f32;
        let ctx_frames = ((0.060 * f64::from(self.sample_rate)).round() as usize).max(32);
        let max_fade =
            ((f64::from(self.fade_ms) * 0.001 * f64::from(self.sample_rate)).round()) as usize;

        let total = self.active_count().max(1);
        for (idx, pop) in self.active_pops().enumerate() {
            ctl.step(idx as f32 / total as f32)?;
            if pop.from >= pop.to {
                continue;
            }
            let from = (pop.from as usize).min(frames);
            let to = (pop.to as usize).min(frames);
            let len = to.saturating_sub(from);
            if len == 0 {
                continue;
            }
            let fade = max_fade.min(len / 2);
            let ctx_start = from.saturating_sub(ctx_frames);
            let ctx_end = (to + ctx_frames).min(frames);
            let ctx_len = ctx_end - ctx_start;
            let offset = from - ctx_start;

            let mut channel_buf = vec![0.0f32; ctx_len];
            for c in 0..ch {
                for (i, dst) in channel_buf.iter_mut().enumerate() {
                    *dst = samples[(ctx_start + i) * ch + c];
                }
                zero_phase_highpass_24db(&mut channel_buf, self.highpass_hz, sr);
                for i in 0..len {
                    let w = blend_weight(i, len, fade);
                    let frame_idx = (from + i) * ch + c;
                    let orig = samples[frame_idx];
                    let filt = channel_buf[offset + i];
                    samples[frame_idx] = orig + w * (filt - orig);
                }
            }
        }
        ctl.step(1.0)?;
        Ok(())
    }

    /// Returns a processed copy of `audio` with non-skipped pops repaired.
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

fn blend_weight(idx: usize, len: usize, fade: usize) -> f32 {
    if fade == 0 {
        return 1.0;
    }
    if idx < fade {
        (0.5 * (1.0 - (PI * (idx as f64 + 0.5) / fade as f64).cos())) as f32
    } else if idx >= len - fade {
        let k = len - 1 - idx;
        (0.5 * (1.0 - (PI * (k as f64 + 0.5) / fade as f64).cos())) as f32
    } else {
        1.0
    }
}

fn validate_pop_config(cfg: &PopConfig) -> Result<()> {
    if !cfg.split_hz.is_finite() || cfg.split_hz <= 20.0 {
        return Err(CleanError::InvalidInput(
            "split_hz must be > 20.0 and finite".into(),
        ));
    }
    if !cfg.highpass_hz.is_finite() || cfg.highpass_hz <= 20.0 {
        return Err(CleanError::InvalidInput(
            "highpass_hz must be > 20.0 and finite".into(),
        ));
    }
    if !cfg.threshold_db.is_finite() {
        return Err(CleanError::InvalidInput(
            "threshold_db must be finite".into(),
        ));
    }
    if !cfg.rise_db.is_finite() || cfg.rise_db < 0.0 {
        return Err(CleanError::InvalidInput(
            "rise_db must be non-negative and finite".into(),
        ));
    }
    if !cfg.rise_window_ms.is_finite() || cfg.rise_window_ms <= 0.0 {
        return Err(CleanError::InvalidInput(
            "rise_window_ms must be positive and finite".into(),
        ));
    }
    if !cfg.dominance_db.is_finite() {
        return Err(CleanError::InvalidInput(
            "dominance_db must be finite".into(),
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
    if !cfg.pad_before_ms.is_finite() || cfg.pad_before_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "pad_before_ms must be non-negative and finite".into(),
        ));
    }
    if !cfg.pad_after_ms.is_finite() || cfg.pad_after_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "pad_after_ms must be non-negative and finite".into(),
        ));
    }
    if !cfg.fade_ms.is_finite() || cfg.fade_ms < 0.0 {
        return Err(CleanError::InvalidInput(
            "fade_ms must be non-negative and finite".into(),
        ));
    }
    Ok(())
}

/// Detects low-frequency plosive bursts in an interleaved `f32` audio buffer.
pub fn find_pops(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &PopConfig,
) -> Result<PopPlan> {
    find_pops_with_control(
        samples,
        channels,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn find_pops_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &PopConfig,
    ctl: &mut CleanJobControl,
) -> Result<PopPlan> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    validate_pop_config(config)?;
    ctl.check_cancelled()?;
    if frames == 0 {
        return Ok(PopPlan {
            sample_rate,
            highpass_hz: config.highpass_hz,
            fade_ms: config.fade_ms,
            pops: Vec::new(),
        });
    }

    let ch = channels as usize;
    let sr = sample_rate as f32;
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let mut split_low = vec![Biquad::lowpass(config.split_hz, q, sr); ch];
    let mut split_high = vec![Biquad::highpass(config.split_hz, q, sr); ch];

    let env_release = time_coef(ENV_RELEASE_MS, sr);
    let win_len = ((f64::from(config.rise_window_ms) * 0.001 * f64::from(sample_rate)).round()
        as usize)
        .max(1);
    let mut low_hist = vec![FLOOR_DB; win_len];
    let mut high_hist = vec![FLOOR_DB; win_len];
    let mut hist_pos = 0usize;

    let mut low_env = 0.0f32;
    let mut high_env = 0.0f32;
    let mut low_db_series = Vec::with_capacity(frames);
    let mut dom_series = Vec::with_capacity(frames);
    let mut triggers = Vec::new();

    ctl.stage(
        CleanStage::Analyzing,
        0.0,
        0.75,
        "Scanning sub-band energy for plosives",
    )?;
    for f in 0..frames {
        if f.is_multiple_of(4096) {
            ctl.step(f as f32 / frames as f32)?;
        }
        let base = f * ch;
        let mut lo_max = 0.0f32;
        let mut hi_max = 0.0f32;
        for c in 0..ch {
            let x = samples[base + c];
            lo_max = lo_max.max(split_low[c].tick(x).abs());
            hi_max = hi_max.max(split_high[c].tick(x).abs());
        }
        low_env = if lo_max > low_env {
            lo_max
        } else {
            lo_max + (low_env - lo_max) * env_release
        };
        high_env = if hi_max > high_env {
            hi_max
        } else {
            hi_max + (high_env - hi_max) * env_release
        };

        let low_db = nv_dsp::lin_to_db(low_env).max(FLOOR_DB);
        let high_db = nv_dsp::lin_to_db(high_env).max(FLOOR_DB);
        let past_low_db = low_hist[hist_pos];
        let past_high_db = high_hist[hist_pos];
        low_hist[hist_pos] = low_db;
        high_hist[hist_pos] = high_db;
        hist_pos = (hist_pos + 1) % win_len;

        low_db_series.push(low_db);
        let dom = low_db - high_db;
        dom_series.push(dom);

        let low_rise = low_db - past_low_db;
        let high_rise = high_db - past_high_db;
        let strong_low_dominance = dom > config.dominance_db;
        let selective_low_jump = low_rise - high_rise > config.dominance_db + 2.0 && dom > -2.0;

        if low_rise > config.rise_db
            && low_db > config.threshold_db
            && (strong_low_dominance || selective_low_jump)
        {
            triggers.push(f);
        }
    }

    let min_gap_frames =
        (f64::from(config.min_gap_ms) * 0.001 * f64::from(sample_rate)).round() as usize;
    let max_dur_frames = ((f64::from(config.max_duration_ms) * 0.001 * f64::from(sample_rate))
        .round() as usize)
        .max(1);
    let pad_before =
        (f64::from(config.pad_before_ms) * 0.001 * f64::from(sample_rate)).round() as usize;
    let pad_after =
        (f64::from(config.pad_after_ms) * 0.001 * f64::from(sample_rate)).round() as usize;

    // Group nearby triggers into candidate burst events.
    let mut clusters: Vec<(usize, usize)> = Vec::new();
    for t in triggers {
        if let Some(last) = clusters.last_mut()
            && t <= last.1 + min_gap_frames
        {
            last.1 = t;
        } else {
            clusters.push((t, t));
        }
    }

    ctl.stage(
        CleanStage::Planning,
        0.75,
        0.25,
        "Clustering plosive bursts",
    )?;
    let total_clusters = clusters.len().max(1);
    let mut pops: Vec<PopCandidate> = Vec::new();
    for (cluster_idx, (c_start, c_end)) in clusters.into_iter().enumerate() {
        if cluster_idx.is_multiple_of(16) {
            ctl.step(cluster_idx as f32 / total_clusters as f32)?;
        }
        // Walk forward from the cluster end to find where the low-band burst subsides.
        let search_limit = (c_start + max_dur_frames * 2).min(frames);
        let mut peak_frame = c_start;
        let mut low_peak_db = low_db_series[c_start];
        let mut max_dom = dom_series[c_start];
        for i in c_start..=(c_end + win_len).min(frames - 1) {
            if low_db_series[i] > low_peak_db {
                low_peak_db = low_db_series[i];
                peak_frame = i;
            }
            max_dom = max_dom.max(dom_series[i]);
        }

        let end_level = (low_peak_db - 8.0).max(config.threshold_db - 4.0);
        let mut burst_end = peak_frame;
        for (i, &lvl) in low_db_series[peak_frame..search_limit].iter().enumerate() {
            let idx = peak_frame + i;
            if lvl < end_level && idx >= c_end {
                burst_end = idx;
                break;
            }
            burst_end = idx + 1;
        }

        // Walk slightly backward from trigger to capture onset before rise threshold crossed.
        let onset_search_start = c_start.saturating_sub(win_len);
        let onset_level = (low_peak_db - 12.0).max(config.threshold_db - 6.0);
        let mut burst_start = c_start;
        for i in (onset_search_start..=c_start).rev() {
            burst_start = i;
            if low_db_series[i] <= onset_level {
                break;
            }
        }

        let burst_dur = burst_end.saturating_sub(burst_start);
        if burst_dur > max_dur_frames {
            // Sustained low-frequency signal (hum/bass note), not a short plosive transient.
            continue;
        }

        let from = burst_start.saturating_sub(pad_before) as u64;
        let to = (burst_end + pad_after).min(frames) as u64;
        if from >= to {
            continue;
        }

        // Merge with previous pop if padded repair windows overlap.
        if let Some(prev) = pops.last_mut()
            && from <= prev.to
        {
            prev.to = prev.to.max(to);
            if low_peak_db > prev.low_peak_db {
                prev.low_peak_db = low_peak_db;
                prev.peak_frame = peak_frame as u64;
            }
            prev.dominance_db = prev.dominance_db.max(max_dom);
            continue;
        }

        let lvl_score = ((low_peak_db - config.threshold_db) / 18.0).clamp(0.0, 1.0);
        let dom_score = ((max_dom - config.dominance_db) / 12.0).clamp(0.0, 1.0);
        let confidence = (0.5 * lvl_score + 0.5 * dom_score).clamp(0.1, 1.0);

        pops.push(PopCandidate {
            id: format!("p{}", pops.len() + 1),
            from,
            to,
            peak_frame: peak_frame as u64,
            low_peak_db,
            dominance_db: max_dom,
            confidence,
            skipped: false,
        });
    }

    Ok(PopPlan {
        sample_rate,
        highpass_hz: config.highpass_hz,
        fade_ms: config.fade_ms,
        pops,
    })
}

/// Detects plosives and returns both the [`PopPlan`] and a repaired interleaved copy.
pub fn fix_pops(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    config: &PopConfig,
) -> Result<(PopPlan, Vec<f32>)> {
    let plan = find_pops(samples, channels, sample_rate, config)?;
    let mut out = samples.to_vec();
    plan.apply_interleaved(&mut out, channels)?;
    Ok((plan, out))
}
