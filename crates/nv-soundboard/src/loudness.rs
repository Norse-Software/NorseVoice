//! EBU R128 loudness measurement and three-step normalization gain planning (`07-soundboard.md` §7.3).
//!
//! 1. Analyze the trimmed audio range `[trim_start_ms, trim_end_ms]` with `ebur128` for
//!    `integrated_lufs` (gated), `max_momentary_lufs` (400 ms window), and `true_peak_dbtp` (4x).
//! 2. Select the measurement basis by trimmed duration:
//!    - `duration >= 1000 ms` (and finite integrated LUFS): use `integrated_lufs`.
//!    - `< 1000 ms` (or non-finite integrated LUFS): fall back to `max_momentary_lufs`
//!      (or RMS fallback for ultra-short impulses if momentary energy is non-finite).
//! 3. Plan gain toward `target_lufs` (default `-18.0 LUFS`), capped at `+12.0 dB` positive gain
//!    and constrained so projected true peak never exceeds `-1.0 dBTP`.

use crate::error::{Result, SoundboardError};
use crate::model::{LoudnessBasis, LoudnessMetadata};
use ebur128::{EbuR128, Mode};

/// Default normalization target loudness in LUFS (`07-soundboard.md` §7.3, D17.33).
pub const DEFAULT_TARGET_LUFS: f64 = -18.0;

/// Minimum configurable normalization target in LUFS.
pub const MIN_TARGET_LUFS: f64 = -30.0;

/// Maximum configurable normalization target in LUFS.
pub const MAX_TARGET_LUFS: f64 = -12.0;

/// Hard true-peak ceiling in dBTP (`07-soundboard.md` §7.3, D17.33).
pub const DEFAULT_CEILING_DBTP: f64 = -1.0;

/// Maximum automatic upward gain in dB (`07-soundboard.md` §7.3).
pub const MAX_AUTO_GAIN_DB: f64 = 12.0;

/// Minimum trimmed duration in ms to prefer gated integrated LUFS over max momentary LUFS.
pub const INTEGRATED_MIN_DURATION_MS: u64 = 1_000;

/// Configuration for soundboard clip normalization planning.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormalizationConfig {
    /// Target loudness in LUFS (default `-18.0`, allowed `-30.0..=-12.0`).
    pub target_lufs: f64,
    /// Hard true-peak ceiling in dBTP (default `-1.0`).
    pub ceiling_dbtp: f64,
    /// Maximum positive automatic gain in dB (default `+12.0`).
    pub max_positive_gain_db: f64,
    /// Duration threshold (ms) above which gated integrated LUFS is preferred (default `1000`).
    pub integrated_min_duration_ms: u64,
}

impl Default for NormalizationConfig {
    fn default() -> Self {
        Self {
            target_lufs: DEFAULT_TARGET_LUFS,
            ceiling_dbtp: DEFAULT_CEILING_DBTP,
            max_positive_gain_db: MAX_AUTO_GAIN_DB,
            integrated_min_duration_ms: INTEGRATED_MIN_DURATION_MS,
        }
    }
}

impl NormalizationConfig {
    /// Validates normalization configuration bounds.
    pub fn validate(&self) -> Result<()> {
        if !self.target_lufs.is_finite()
            || !(MIN_TARGET_LUFS..=MAX_TARGET_LUFS).contains(&self.target_lufs)
        {
            return Err(SoundboardError::InvalidAudio(format!(
                "target_lufs ({}) must be finite and within {MIN_TARGET_LUFS}..={MAX_TARGET_LUFS} LUFS",
                self.target_lufs
            )));
        }
        if !self.ceiling_dbtp.is_finite() || !(-12.0..=0.0).contains(&self.ceiling_dbtp) {
            return Err(SoundboardError::InvalidAudio(format!(
                "ceiling_dbtp ({}) must be finite and within -12.0..=0.0 dBTP",
                self.ceiling_dbtp
            )));
        }
        if !self.max_positive_gain_db.is_finite()
            || !(0.0..=MAX_AUTO_GAIN_DB).contains(&self.max_positive_gain_db)
        {
            return Err(SoundboardError::InvalidAudio(format!(
                "max_positive_gain_db ({}) must be finite and within 0.0..={MAX_AUTO_GAIN_DB} dB",
                self.max_positive_gain_db
            )));
        }
        Ok(())
    }
}

/// Raw loudness measurements produced by [`measure_clip_loudness`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipMeasurement {
    /// Duration of the measured (trimmed) region in milliseconds.
    pub duration_ms: u64,
    /// Gated integrated loudness in LUFS (`None` when `-inf` or unavailable).
    pub integrated_lufs: Option<f64>,
    /// Maximum 400 ms momentary loudness in LUFS (`None` when `-inf` or unavailable).
    pub max_momentary_lufs: Option<f64>,
    /// 4x-oversampled true peak across all channels in dBTP (`None` for silence).
    pub true_peak_dbtp: Option<f64>,
    /// Overall unweighted RMS level in dBFS (`None` for silence).
    pub rms_dbfs: Option<f64>,
}

/// Measures EBU R128 integrated LUFS, max 400 ms momentary LUFS, 4x true peak, and RMS
/// on the trimmed region `[trim_start_ms, trim_end_ms]` of interleaved `f32` audio.
pub fn measure_clip_loudness(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    trim_start_ms: u64,
    trim_end_ms: Option<u64>,
) -> Result<ClipMeasurement> {
    if channels == 0 {
        return Err(SoundboardError::InvalidAudio(
            "channels must be >= 1".to_owned(),
        ));
    }
    if sample_rate < 16 {
        return Err(SoundboardError::InvalidAudio(format!(
            "sample_rate {sample_rate} Hz is too low (must be >= 16 Hz)"
        )));
    }
    let ch = usize::from(channels);
    if !samples.len().is_multiple_of(ch) {
        return Err(SoundboardError::InvalidAudio(format!(
            "interleaved sample count {} is not divisible by {ch} channels",
            samples.len()
        )));
    }
    if samples.iter().any(|s| !s.is_finite()) {
        return Err(SoundboardError::InvalidAudio(
            "audio buffer contains non-finite (NaN/Inf) samples".to_owned(),
        ));
    }

    let total_frames = samples.len() / ch;
    if total_frames == 0 {
        return Err(SoundboardError::InvalidAudio(
            "audio buffer is empty".to_owned(),
        ));
    }

    let ceil_duration_ms = (total_frames as u64)
        .saturating_mul(1_000)
        .div_ceil(u64::from(sample_rate));
    let start_frame = ms_to_frame(trim_start_ms, sample_rate);
    if start_frame >= total_frames {
        return Err(SoundboardError::InvalidTrim {
            pad_id: "<clip>".to_owned(),
            start_ms: trim_start_ms,
            end_ms: trim_end_ms,
            duration_ms: Some(ceil_duration_ms),
            reason: "trim_start_ms reaches or exceeds clip duration",
        });
    }

    let end_frame = match trim_end_ms {
        Some(end_ms) => {
            if trim_start_ms >= end_ms {
                return Err(SoundboardError::InvalidTrim {
                    pad_id: "<clip>".to_owned(),
                    start_ms: trim_start_ms,
                    end_ms: Some(end_ms),
                    duration_ms: Some(ceil_duration_ms),
                    reason: "trim_start_ms must be strictly less than trim_end_ms",
                });
            }
            if end_ms > ceil_duration_ms {
                return Err(SoundboardError::InvalidTrim {
                    pad_id: "<clip>".to_owned(),
                    start_ms: trim_start_ms,
                    end_ms: Some(end_ms),
                    duration_ms: Some(ceil_duration_ms),
                    reason: "trim_end_ms exceeds clip duration",
                });
            }
            ms_to_frame(end_ms, sample_rate).min(total_frames)
        }
        None => total_frames,
    };

    if start_frame >= end_frame {
        return Err(SoundboardError::InvalidTrim {
            pad_id: "<clip>".to_owned(),
            start_ms: trim_start_ms,
            end_ms: trim_end_ms,
            duration_ms: Some(ceil_duration_ms),
            reason: "trimmed region contains zero frames",
        });
    }

    let trimmed = &samples[start_frame * ch..end_frame * ch];
    let trimmed_frames = end_frame - start_frame;
    let duration_ms = (trimmed_frames as u64)
        .saturating_mul(1_000)
        .div_ceil(u64::from(sample_rate))
        .max(1);

    let mode = Mode::I | Mode::M | Mode::TRUE_PEAK;
    let mut ebu = EbuR128::new(u32::from(channels), sample_rate, mode)
        .map_err(|e| SoundboardError::LoudnessBackend(e.to_string()))?;

    let step_frames = (sample_rate / 10).max(1) as usize; // 100 ms blocks
    let step_elems = step_frames * ch;
    let mut max_momentary: Option<f64> = None;

    for chunk in trimmed.chunks(step_elems) {
        ebu.add_frames_f32(chunk)
            .map_err(|e| SoundboardError::LoudnessBackend(e.to_string()))?;
        if let Ok(m) = ebu.loudness_momentary()
            && m.is_finite()
        {
            max_momentary = Some(max_momentary.map_or(m, |prev| prev.max(m)));
        }
    }
    if let Ok(m) = ebu.loudness_momentary()
        && m.is_finite()
    {
        max_momentary = Some(max_momentary.map_or(m, |prev| prev.max(m)));
    }

    let integrated_lufs = ebu
        .loudness_global()
        .map_err(|e| SoundboardError::LoudnessBackend(e.to_string()))?
        .is_finite()
        .then(|| ebu.loudness_global().ok())
        .flatten();

    let mut peak_lin = 0.0f64;
    for c in 0..u32::from(channels) {
        let p = ebu
            .true_peak(c)
            .map_err(|e| SoundboardError::LoudnessBackend(e.to_string()))?;
        peak_lin = peak_lin.max(p);
    }
    let true_peak_dbtp = (peak_lin > 0.0).then(|| 20.0 * peak_lin.log10());

    let mean_sq = trimmed
        .iter()
        .map(|&s| f64::from(s) * f64::from(s))
        .sum::<f64>()
        / trimmed.len() as f64;
    let rms_dbfs = (mean_sq > 0.0).then(|| 10.0 * mean_sq.log10());

    Ok(ClipMeasurement {
        duration_ms,
        integrated_lufs,
        max_momentary_lufs: max_momentary,
        true_peak_dbtp,
        rms_dbfs,
    })
}

/// Computes the normalization plan ([`LoudnessMetadata`]) from a [`ClipMeasurement`]
/// and [`NormalizationConfig`].
pub fn plan_normalization(
    measurement: &ClipMeasurement,
    config: &NormalizationConfig,
) -> Result<LoudnessMetadata> {
    config.validate()?;

    let (basis, measured_lufs) = if measurement.duration_ms >= config.integrated_min_duration_ms
        && let Some(integrated) = measurement.integrated_lufs
    {
        (LoudnessBasis::Integrated, Some(integrated))
    } else if let Some(momentary) = measurement.max_momentary_lufs {
        (LoudnessBasis::Momentary, Some(momentary))
    } else if let Some(rms) = measurement.rms_dbfs {
        (LoudnessBasis::RmsFallback, Some(rms))
    } else {
        (LoudnessBasis::Silence, None)
    };

    let (computed_gain_db, gain_capped, ceiling_limited) = match measured_lufs {
        None => (0.0, false, false),
        Some(measured) => {
            let raw_gain = config.target_lufs - measured;
            let after_cap = raw_gain.min(config.max_positive_gain_db);
            let capped = raw_gain > config.max_positive_gain_db;

            match measurement.true_peak_dbtp {
                Some(tp) => {
                    let max_for_ceiling = config.ceiling_dbtp - tp;
                    if after_cap > max_for_ceiling {
                        (max_for_ceiling, capped, true)
                    } else {
                        (after_cap, capped, false)
                    }
                }
                None => (after_cap, capped, false),
            }
        }
    };

    Ok(LoudnessMetadata {
        duration_ms: measurement.duration_ms,
        integrated_lufs: measurement.integrated_lufs,
        max_momentary_lufs: measurement.max_momentary_lufs,
        true_peak_dbtp: measurement.true_peak_dbtp,
        basis,
        target_lufs: config.target_lufs,
        ceiling_dbtp: config.ceiling_dbtp,
        computed_gain_db,
        gain_capped,
        ceiling_limited,
    })
}

/// Convenience helper: measures the trimmed clip region and computes its normalization plan.
pub fn analyze_and_plan(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    trim_start_ms: u64,
    trim_end_ms: Option<u64>,
    config: &NormalizationConfig,
) -> Result<LoudnessMetadata> {
    let measurement =
        measure_clip_loudness(samples, channels, sample_rate, trim_start_ms, trim_end_ms)?;
    plan_normalization(&measurement, config)
}

fn ms_to_frame(ms: u64, sample_rate: u32) -> usize {
    let frames = (u128::from(ms) * u128::from(sample_rate)) / 1_000;
    usize::try_from(frames).unwrap_or(usize::MAX)
}
