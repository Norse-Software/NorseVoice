//! Offline "Match voice" spectral envelope analysis and EQ matching
//! (research 05, sections 5.6, 8.2, and S19).

use crate::audio::{AudioBuf, validate_interleaved};
use crate::dsp::{Biquad, downmix_mono, hann_window, power_spectrum};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use nv_dsp::{Stage, VoiceEq, VoiceEqParams};
use serde::{Deserialize, Serialize};

/// Safe default maximum corrective EQ gain/cut in dB (research 05 §5.6: ±6 dB).
pub const DEFAULT_MATCH_MAX_GAIN_DB: f32 = 6.0;

/// Standard ISO 1/3-octave center frequencies covering the vocal spectrum (Hz).
const THIRD_OCTAVE_HZ: [f32; 25] = [
    63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0, 800.0, 1000.0,
    1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0, 8000.0, 10000.0, 12500.0,
    16000.0,
];

/// Octave-spaced anchor frequencies for optional residual corrective EQ in [`MatchVoiceResult::apply_spectral_match`].
const RESIDUAL_ANCHOR_HZ: [f32; 8] = [100.0, 200.0, 400.0, 800.0, 1600.0, 3150.0, 6300.0, 12500.0];

/// Configuration for [`analyze_match_voice`] and [`match_voice`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MatchVoiceConfig {
    /// Maximum allowed corrective EQ gain or cut in dB (clamped to `<= 9.0`). Default: `6.0`.
    pub max_gain_db: f32,
    /// Active voice frame gate relative to the 90th-percentile frame RMS (dB). Default: `20.0`.
    pub active_threshold_below_peak_db: f32,
    /// Absolute minimum frame RMS (dBFS) to count as active voice. Default: `-60.0`.
    pub min_active_db: f32,
    /// Apply 3-tap `[0.25, 0.5, 0.25]` smoothing across 1/3-octave band deltas. Default: `true`.
    pub smooth_bands: bool,
    /// Include overall broadband gain match (`level_offset_db`) when applying offline. Default: `true`.
    pub apply_level_match: bool,
    /// Also optimize Voice EQ band corner frequencies within `nv-dsp` bounds. Default: `false`.
    pub fit_frequencies: bool,
}

impl Default for MatchVoiceConfig {
    fn default() -> Self {
        Self {
            max_gain_db: DEFAULT_MATCH_MAX_GAIN_DB,
            active_threshold_below_peak_db: 20.0,
            min_active_db: -60.0,
            smooth_bands: true,
            apply_level_match: true,
            fit_frequencies: false,
        }
    }
}

/// One 1/3-octave band comparison between the reference and target recordings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BandDelta {
    /// Band center frequency in Hz.
    pub center_hz: f32,
    /// Reference long-term average band level in dB.
    pub reference_db: f32,
    /// Target long-term average band level in dB.
    pub target_db: f32,
    /// Smoothed and safely capped corrective EQ delta in dB (after removing `level_offset_db`).
    pub delta_db: f32,
    /// Whether both recordings had usable vocal energy in this band.
    pub active: bool,
}

/// Smooth corrective peaking band for residual spectral matching beyond the 4-band [`VoiceEqParams`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CorrectiveBand {
    /// Center frequency in Hz.
    pub freq_hz: f32,
    /// Peaking filter Q factor.
    pub q: f32,
    /// Corrective gain in dB (safely capped).
    pub gain_db: f32,
}

/// Complete spectral analysis and EQ matching proposal produced by [`analyze_match_voice`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchVoicePlan {
    /// Sample rate in Hz (common to reference and target).
    pub sample_rate: u32,
    /// Maximum gain cap applied in dB.
    pub max_gain_db: f32,
    /// Number of active voice frames analyzed in the reference recording.
    pub reference_active_frames: usize,
    /// Number of active voice frames analyzed in the target recording.
    pub target_active_frames: usize,
    /// Mean active RMS level of the reference recording in dBFS.
    pub reference_active_rms_db: f32,
    /// Mean active RMS level of the target recording in dBFS.
    pub target_active_rms_db: f32,
    /// Suggested broadband level trim in dB (`reference - target` aligned to EQ curve).
    pub level_offset_db: f32,
    /// Fitted live-strip [`VoiceEqParams`] proposal (Warmth, Mud cut, Presence, Air).
    pub voice_eq: VoiceEqParams,
    /// Residual corrective peaking bands (after `voice_eq`), used by [`Self::apply_spectral_match`].
    pub residual_bands: Vec<CorrectiveBand>,
    /// Per-band 1/3-octave comparison and smoothed corrective curve.
    pub bands: Vec<BandDelta>,
    /// RMS spectral deviation across active bands before matching (dB, level-aligned).
    pub spectral_error_before_db: f32,
    /// Estimated RMS spectral deviation across active bands after applying `voice_eq` (dB).
    pub spectral_error_after_voice_eq_db: f32,
}

impl MatchVoicePlan {
    /// Human-readable summary of the Voice EQ and level suggestion (research 05 §5.6).
    pub fn summary(&self) -> String {
        format!(
            "Warmth {:+.1} dB, Mud cut {:+.1} dB, Presence {:+.1} dB, Air {:+.1} dB, level {:+.1} dB",
            self.voice_eq.warmth_db,
            self.voice_eq.mud_cut_db,
            self.voice_eq.presence_db,
            self.voice_eq.air_db,
            self.level_offset_db
        )
    }

    /// Evaluates the combined corrective EQ response (Voice EQ + residual bands) at `freq_hz`.
    pub fn total_response_db(&self, freq_hz: f32) -> f32 {
        let sr = self.sample_rate as f32;
        let eq_db = self.voice_eq.response_db(freq_hz, self.sample_rate);
        let res_db: f32 = self
            .residual_bands
            .iter()
            .map(|b| Biquad::peaking(b.freq_hz, b.q, b.gain_db, sr).response_db(freq_hz, sr))
            .sum();
        eq_db + res_db
    }

    /// Applies the fitted [`VoiceEqParams`] (and optional `level_offset_db`) offline in place.
    pub fn apply_voice_eq(
        &self,
        samples: &mut [f32],
        channels: u16,
        include_level: bool,
    ) -> Result<()> {
        let frames = validate_interleaved(samples, channels, self.sample_rate)?;
        if frames == 0 {
            return Ok(());
        }
        let ch = channels as usize;
        let level_lin = if include_level {
            nv_dsp::db_to_lin(self.level_offset_db)
        } else {
            1.0
        };

        let mut mono_buf = vec![0.0f32; frames];
        for c in 0..ch {
            for (i, dst) in mono_buf.iter_mut().enumerate() {
                *dst = samples[i * ch + c];
            }
            let mut eq = VoiceEq::new(self.sample_rate, self.voice_eq);
            eq.process(&mut mono_buf);
            for (i, &v) in mono_buf.iter().enumerate() {
                samples[i * ch + c] = v * level_lin;
            }
        }
        Ok(())
    }

    /// Applies full offline spectral matching (`VoiceEq` + residual smooth peaking bands + optional
    /// broadband level trim) in place to `samples`.
    pub fn apply_spectral_match(
        &self,
        samples: &mut [f32],
        channels: u16,
        include_level: bool,
    ) -> Result<()> {
        self.apply_spectral_match_with_control(
            samples,
            channels,
            include_level,
            &mut CleanJobControl::none(),
        )
    }

    pub(crate) fn apply_spectral_match_with_control(
        &self,
        samples: &mut [f32],
        channels: u16,
        include_level: bool,
        ctl: &mut CleanJobControl,
    ) -> Result<()> {
        let frames = validate_interleaved(samples, channels, self.sample_rate)?;
        ctl.check_cancelled()?;
        if frames == 0 {
            return Ok(());
        }
        let ch = channels as usize;
        let sr = self.sample_rate as f32;
        let level_lin = if include_level {
            nv_dsp::db_to_lin(self.level_offset_db)
        } else {
            1.0
        };

        let mut mono_buf = vec![0.0f32; frames];
        for c in 0..ch {
            ctl.step(c as f32 / ch as f32)?;
            for (i, dst) in mono_buf.iter_mut().enumerate() {
                *dst = samples[i * ch + c];
            }
            let mut eq = VoiceEq::new(self.sample_rate, self.voice_eq);
            eq.process(&mut mono_buf);
            for (b_idx, band) in self.residual_bands.iter().enumerate() {
                if b_idx.is_multiple_of(2) {
                    ctl.step((c as f32 + 0.5) / ch as f32)?;
                }
                if band.gain_db.abs() >= 0.05 {
                    let mut filter = Biquad::peaking(band.freq_hz, band.q, band.gain_db, sr);
                    for s in &mut mono_buf {
                        *s = filter.tick(*s);
                    }
                }
            }
            for (i, &v) in mono_buf.iter().enumerate() {
                samples[i * ch + c] = v * level_lin;
            }
        }
        ctl.step(1.0)?;
        Ok(())
    }

    /// Returns a processed copy of `target` matched to the reference spectrum.
    pub fn apply_to_buffer(&self, target: &AudioBuf, include_level: bool) -> Result<AudioBuf> {
        if target.sample_rate != self.sample_rate {
            return Err(CleanError::InvalidInput(format!(
                "sample rate mismatch: buffer is {} Hz, plan is {} Hz",
                target.sample_rate, self.sample_rate
            )));
        }
        let mut out = target.clone();
        self.apply_spectral_match(&mut out.samples, out.channels, include_level)?;
        Ok(out)
    }
}

fn validate_match_config(cfg: &MatchVoiceConfig) -> Result<()> {
    if !cfg.max_gain_db.is_finite() || cfg.max_gain_db < 0.0 || cfg.max_gain_db > 12.0 {
        return Err(CleanError::InvalidInput(
            "max_gain_db must be finite and in 0.0..=12.0".into(),
        ));
    }
    if !cfg.active_threshold_below_peak_db.is_finite() || cfg.active_threshold_below_peak_db <= 0.0
    {
        return Err(CleanError::InvalidInput(
            "active_threshold_below_peak_db must be positive and finite".into(),
        ));
    }
    if !cfg.min_active_db.is_finite() {
        return Err(CleanError::InvalidInput(
            "min_active_db must be finite".into(),
        ));
    }
    Ok(())
}

/// Analyzes active voice frames of `reference` and `target` and computes a [`MatchVoicePlan`].
pub fn analyze_match_voice(
    reference: &[f32],
    ref_channels: u16,
    target: &[f32],
    target_channels: u16,
    sample_rate: u32,
    config: &MatchVoiceConfig,
) -> Result<MatchVoicePlan> {
    analyze_match_voice_with_control(
        reference,
        ref_channels,
        target,
        target_channels,
        sample_rate,
        config,
        &mut CleanJobControl::none(),
    )
}

pub(crate) fn analyze_match_voice_with_control(
    reference: &[f32],
    ref_channels: u16,
    target: &[f32],
    target_channels: u16,
    sample_rate: u32,
    config: &MatchVoiceConfig,
    ctl: &mut CleanJobControl,
) -> Result<MatchVoicePlan> {
    let ref_frames = validate_interleaved(reference, ref_channels, sample_rate)?;
    let tgt_frames = validate_interleaved(target, target_channels, sample_rate)?;
    validate_match_config(config)?;
    ctl.check_cancelled()?;
    if ref_frames == 0 || tgt_frames == 0 {
        return Err(CleanError::InvalidInput(
            "reference and target audio must be non-empty".into(),
        ));
    }

    let ref_mono = downmix_mono(reference, ref_channels);
    let tgt_mono = downmix_mono(target, target_channels);

    let max_len = ref_mono.len().max(tgt_mono.len());
    let fft_size = if max_len >= 4096 {
        4096
    } else if max_len >= 2048 {
        2048
    } else if max_len >= 1024 {
        1024
    } else {
        512
    };

    ctl.stage(
        CleanStage::Analyzing,
        0.0,
        0.40,
        "Analyzing reference spectrum",
    )?;
    let ref_ltas = ctl
        .with_window(0.0, 0.40, |c| {
            compute_active_ltas(&ref_mono, sample_rate, fft_size, config, c)
        })?
        .ok_or_else(|| CleanError::InvalidInput("reference has no active voice frames".into()))?;
    ctl.stage(
        CleanStage::Analyzing,
        0.40,
        0.40,
        "Analyzing target spectrum",
    )?;
    let tgt_ltas = ctl
        .with_window(0.40, 0.40, |c| {
            compute_active_ltas(&tgt_mono, sample_rate, fft_size, config, c)
        })?
        .ok_or_else(|| CleanError::InvalidInput("target has no active voice frames".into()))?;

    ctl.stage(
        CleanStage::Planning,
        0.80,
        0.20,
        "Fitting corrective Voice EQ",
    )?;

    let nyquist_limit = 0.42 * sample_rate as f32;
    let centers: Vec<f32> = THIRD_OCTAVE_HZ
        .iter()
        .copied()
        .filter(|&fc| fc <= nyquist_limit)
        .collect();

    let ref_bands = integrate_third_octave(&ref_ltas.avg_power, fft_size, sample_rate, &centers);
    let tgt_bands = integrate_third_octave(&tgt_ltas.avg_power, fft_size, sample_rate, &centers);

    let ref_peak_band = ref_bands.iter().copied().fold(nv_dsp::SILENCE_DB, f32::max);
    let tgt_peak_band = tgt_bands.iter().copied().fold(nv_dsp::SILENCE_DB, f32::max);

    let mut active_mask = Vec::with_capacity(centers.len());
    let mut raw_diffs = Vec::with_capacity(centers.len());
    for i in 0..centers.len() {
        let is_active =
            ref_bands[i] >= ref_peak_band - 45.0 && tgt_bands[i] >= tgt_peak_band - 45.0;
        active_mask.push(is_active);
        raw_diffs.push(if is_active {
            ref_bands[i] - tgt_bands[i]
        } else {
            0.0
        });
    }

    if !active_mask.iter().any(|&a| a) {
        return Err(CleanError::InvalidInput(
            "reference and target share no active spectral bands".into(),
        ));
    }

    let max_gain = config.max_gain_db.clamp(0.0, 9.0);

    // Jointly fit VoiceEqParams + scalar level offset to the raw band differences.
    let (voice_eq, fitted_offset) = fit_voice_eq(
        &centers,
        &raw_diffs,
        &active_mask,
        sample_rate,
        max_gain,
        config.fit_frequencies,
    );
    let level_offset_db = fitted_offset.clamp(-12.0, 12.0);

    // Remove the fitted broadband offset to form the shape delta curve.
    let mut shaped_deltas: Vec<f32> = raw_diffs
        .iter()
        .zip(&active_mask)
        .map(|(&d, &active)| if active { d - level_offset_db } else { 0.0 })
        .collect();

    if config.smooth_bands {
        shaped_deltas = smooth_active_curve(&shaped_deltas, &active_mask);
    }
    for d in &mut shaped_deltas {
        *d = d.clamp(-max_gain, max_gain);
    }

    let bands: Vec<BandDelta> = (0..centers.len())
        .map(|i| BandDelta {
            center_hz: centers[i],
            reference_db: ref_bands[i],
            target_db: tgt_bands[i],
            delta_db: shaped_deltas[i],
            active: active_mask[i],
        })
        .collect();

    ctl.step(0.5)?;
    let spectral_error_before_db = rms_band_error(&bands, |_| 0.0);
    let spectral_error_after_voice_eq_db =
        rms_band_error(&bands, |fc| voice_eq.response_db(fc, sample_rate));

    let residual_bands = fit_residual_bands(&bands, &voice_eq, sample_rate, max_gain);
    ctl.step(1.0)?;

    Ok(MatchVoicePlan {
        sample_rate,
        max_gain_db: max_gain,
        reference_active_frames: ref_ltas.active_frames,
        target_active_frames: tgt_ltas.active_frames,
        reference_active_rms_db: ref_ltas.active_rms_db,
        target_active_rms_db: tgt_ltas.active_rms_db,
        level_offset_db,
        voice_eq,
        residual_bands,
        bands,
        spectral_error_before_db,
        spectral_error_after_voice_eq_db,
    })
}

/// Analyzes `reference` and `target` and returns both [`MatchVoicePlan`] and an offline
/// spectrally matched copy of `target`.
pub fn match_voice(
    reference: &[f32],
    ref_channels: u16,
    target: &[f32],
    target_channels: u16,
    sample_rate: u32,
    config: &MatchVoiceConfig,
) -> Result<(MatchVoicePlan, Vec<f32>)> {
    let plan = analyze_match_voice(
        reference,
        ref_channels,
        target,
        target_channels,
        sample_rate,
        config,
    )?;
    let mut out = target.to_vec();
    plan.apply_spectral_match(&mut out, target_channels, config.apply_level_match)?;
    Ok((plan, out))
}

struct ActiveLtas {
    avg_power: Vec<f64>,
    active_frames: usize,
    active_rms_db: f32,
}

fn compute_active_ltas(
    mono: &[f32],
    sample_rate: u32,
    fft_size: usize,
    config: &MatchVoiceConfig,
    ctl: &mut CleanJobControl,
) -> Result<Option<ActiveLtas>> {
    ctl.check_cancelled()?;
    let hann = hann_window(fft_size);
    let hop = (fft_size / 2).max(1);
    let bins = fft_size / 2 + 1;

    let mut frame_powers: Vec<Vec<f64>> = Vec::new();
    let mut frame_rms_dbs: Vec<f32> = Vec::new();
    let mut frame_mean_sq: Vec<f64> = Vec::new();

    if mono.len() < fft_size {
        let mut padded = vec![0.0f32; fft_size];
        padded[..mono.len()].copy_from_slice(mono);
        let mean_sq = mono
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / mono.len().max(1) as f64;
        let rms_db = nv_dsp::lin_to_db(mean_sq.sqrt() as f32);
        frame_rms_dbs.push(rms_db);
        frame_mean_sq.push(mean_sq);
        frame_powers.push(power_spectrum(&padded, &hann));
    } else {
        let total = ((mono.len() - fft_size) / hop + 1).max(1);
        let mut start = 0usize;
        let mut idx = 0usize;
        while start + fft_size <= mono.len() {
            if idx.is_multiple_of(8) {
                ctl.step(idx as f32 / total as f32)?;
            }
            let slice = &mono[start..start + fft_size];
            let mean_sq = slice
                .iter()
                .map(|&s| f64::from(s) * f64::from(s))
                .sum::<f64>()
                / fft_size as f64;
            let rms_db = nv_dsp::lin_to_db(mean_sq.sqrt() as f32);
            frame_rms_dbs.push(rms_db);
            frame_mean_sq.push(mean_sq);
            frame_powers.push(power_spectrum(slice, &hann));
            start += hop;
            idx += 1;
        }
    }

    if frame_rms_dbs.is_empty() {
        return Ok(None);
    }
    let mut sorted = frame_rms_dbs.clone();
    sorted.sort_by(f32::total_cmp);
    let p90_idx = ((sorted.len() - 1) as f64 * 0.90).round() as usize;
    let peak_db = sorted[p90_idx];
    if peak_db <= nv_dsp::SILENCE_DB + 1.0 {
        return Ok(None);
    }
    let gate_db = (peak_db - config.active_threshold_below_peak_db).max(config.min_active_db);

    let mut sum_power = vec![0.0f64; bins];
    let mut sum_sq = 0.0f64;
    let mut active_count = 0usize;

    for i in 0..frame_powers.len() {
        if frame_rms_dbs[i] >= gate_db {
            active_count += 1;
            sum_sq += frame_mean_sq[i];
            for (acc, &p) in sum_power.iter_mut().zip(&frame_powers[i]) {
                *acc += p;
            }
        }
    }

    if active_count == 0 {
        return Ok(None);
    }
    let inv = 1.0 / active_count as f64;
    for p in &mut sum_power {
        *p *= inv;
    }
    let _ = sample_rate;
    let active_rms_db = nv_dsp::lin_to_db((sum_sq * inv).sqrt() as f32);
    Ok(Some(ActiveLtas {
        avg_power: sum_power,
        active_frames: active_count,
        active_rms_db,
    }))
}

fn integrate_third_octave(
    power: &[f64],
    fft_size: usize,
    sample_rate: u32,
    centers: &[f32],
) -> Vec<f32> {
    let hz_per_bin = f64::from(sample_rate) / fft_size as f64;
    let half_band = 2.0f64.powf(1.0 / 6.0);
    let max_bin = power.len() - 1;

    centers
        .iter()
        .map(|&fc| {
            let f_lo = f64::from(fc) / half_band;
            let f_hi = f64::from(fc) * half_band;
            let k_lo = ((f_lo / hz_per_bin).ceil() as usize).clamp(1, max_bin);
            let k_hi = ((f_hi / hz_per_bin).floor() as usize).clamp(1, max_bin);

            let band_power = if k_lo <= k_hi {
                let sum: f64 = power[k_lo..=k_hi].iter().sum();
                sum / (k_hi - k_lo + 1) as f64
            } else {
                // Interpolate when band falls between two FFT bins (low frequencies).
                let exact = (f64::from(fc) / hz_per_bin).clamp(1.0, max_bin as f64);
                let b0 = (exact.floor() as usize).min(max_bin);
                let b1 = (b0 + 1).min(max_bin);
                let frac = exact - b0 as f64;
                power[b0] * (1.0 - frac) + power[b1] * frac
            };
            (10.0 * band_power.max(1.0e-24).log10()) as f32
        })
        .collect()
}

fn smooth_active_curve(raw: &[f32], active: &[bool]) -> Vec<f32> {
    let n = raw.len();
    let mut out = vec![0.0f32; n];
    for i in 0..n {
        if !active[i] {
            continue;
        }
        let mut num = 0.5 * raw[i];
        let mut den = 0.5f32;
        if i > 0 && active[i - 1] {
            num += 0.25 * raw[i - 1];
            den += 0.25;
        }
        if i + 1 < n && active[i + 1] {
            num += 0.25 * raw[i + 1];
            den += 0.25;
        }
        out[i] = num / den;
    }
    out
}

fn fit_voice_eq(
    centers: &[f32],
    raw_diffs: &[f32],
    active: &[bool],
    sample_rate: u32,
    max_gain_db: f32,
    fit_frequencies: bool,
) -> (VoiceEqParams, f32) {
    let w_lim = max_gain_db.min(6.0);
    let m_min = -(max_gain_db.min(9.0));
    let p_lim = max_gain_db.min(6.0);
    let a_lim = max_gain_db.min(6.0);

    // Initialize offset as median of active band differences.
    let mut active_diffs: Vec<f32> = raw_diffs
        .iter()
        .zip(active)
        .filter_map(|(&d, &on)| on.then_some(d))
        .collect();
    active_diffs.sort_by(f32::total_cmp);
    let mut offset = active_diffs
        .get(active_diffs.len() / 2)
        .copied()
        .unwrap_or(0.0);

    let mut params = VoiceEqParams::default();

    let loss = |p: &VoiceEqParams, off: f32| -> f64 {
        let mut err = 0.0f64;
        for i in 0..centers.len() {
            if !active[i] {
                continue;
            }
            let pred = f64::from(p.response_db(centers[i], sample_rate) + off);
            let diff = pred - f64::from(raw_diffs[i]);
            err += diff * diff;
        }
        // Tiny L2 regularization prevents drifting on bands with little sensitivity.
        let reg = 1.0e-3
            * (f64::from(p.warmth_db).powi(2)
                + f64::from(p.mud_cut_db).powi(2)
                + f64::from(p.presence_db).powi(2)
                + f64::from(p.air_db).powi(2));
        err + reg
    };

    let steps = [2.0f32, 1.0, 0.5, 0.25, 0.1, 0.05];
    for &step in &steps {
        for _ in 0..6 {
            let mut improved = false;

            // Update scalar offset analytically for current EQ params.
            let mut sum_res = 0.0f64;
            let mut count = 0usize;
            for i in 0..centers.len() {
                if active[i] {
                    sum_res +=
                        f64::from(raw_diffs[i] - params.response_db(centers[i], sample_rate));
                    count += 1;
                }
            }
            if count > 0 {
                offset = (sum_res / count as f64) as f32;
            }

            // Coordinate search on the 4 gains.
            for dir in [-step, step] {
                let mut cand = params;
                cand.warmth_db = (params.warmth_db + dir).clamp(-w_lim, w_lim);
                if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                    params = cand;
                    improved = true;
                }
            }
            for dir in [-step, step] {
                let mut cand = params;
                cand.mud_cut_db = (params.mud_cut_db + dir).clamp(m_min, 0.0);
                if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                    params = cand;
                    improved = true;
                }
            }
            for dir in [-step, step] {
                let mut cand = params;
                cand.presence_db = (params.presence_db + dir).clamp(-p_lim, p_lim);
                if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                    params = cand;
                    improved = true;
                }
            }
            for dir in [-step, step] {
                let mut cand = params;
                cand.air_db = (params.air_db + dir).clamp(-a_lim, a_lim);
                if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                    params = cand;
                    improved = true;
                }
            }

            if fit_frequencies {
                let f_step = step * 80.0;
                for dir in [-f_step, f_step] {
                    let mut cand = params;
                    cand.warmth_hz = (params.warmth_hz + dir * 0.25).clamp(100.0, 300.0);
                    if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                        params = cand;
                        improved = true;
                    }
                    let mut cand = params;
                    cand.mud_cut_hz = (params.mud_cut_hz + dir * 0.5).clamp(200.0, 600.0);
                    if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                        params = cand;
                        improved = true;
                    }
                    let mut cand = params;
                    cand.presence_hz = (params.presence_hz + dir * 2.0).clamp(2000.0, 6000.0);
                    if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                        params = cand;
                        improved = true;
                    }
                    let mut cand = params;
                    cand.air_hz = (params.air_hz + dir * 3.0).clamp(8000.0, 14000.0);
                    if loss(&cand, offset) + 1.0e-9 < loss(&params, offset) {
                        params = cand;
                        improved = true;
                    }
                }
            }

            if !improved {
                break;
            }
        }
    }

    // Recompute final exact offset for the converged EQ.
    let mut sum_res = 0.0f64;
    let mut count = 0usize;
    for i in 0..centers.len() {
        if active[i] {
            sum_res += f64::from(raw_diffs[i] - params.response_db(centers[i], sample_rate));
            count += 1;
        }
    }
    if count > 0 {
        offset = (sum_res / count as f64) as f32;
    }

    (params, offset)
}

fn fit_residual_bands(
    bands: &[BandDelta],
    voice_eq: &VoiceEqParams,
    sample_rate: u32,
    max_gain_db: f32,
) -> Vec<CorrectiveBand> {
    let sr = sample_rate as f32;
    let nyquist_limit = 0.42 * sr;
    let residuals: Vec<(f32, f32)> = bands
        .iter()
        .filter(|b| b.active)
        .map(|b| {
            (
                b.center_hz,
                b.delta_db - voice_eq.response_db(b.center_hz, sample_rate),
            )
        })
        .collect();
    if residuals.is_empty() {
        return Vec::new();
    }

    let mut anchors: Vec<CorrectiveBand> = RESIDUAL_ANCHOR_HZ
        .iter()
        .copied()
        .filter(|&f| f <= nyquist_limit)
        .map(|freq_hz| CorrectiveBand {
            freq_hz,
            q: 1.4,
            gain_db: 0.0,
        })
        .collect();

    let loss = |cands: &[CorrectiveBand]| -> f64 {
        let mut err = 0.0f64;
        for &(fc, target_res) in &residuals {
            let mut pred = 0.0f32;
            for b in cands {
                if b.gain_db != 0.0 {
                    pred += Biquad::peaking(b.freq_hz, b.q, b.gain_db, sr).response_db(fc, sr);
                }
            }
            let diff = f64::from(pred - target_res);
            err += diff * diff;
        }
        let reg: f64 = cands
            .iter()
            .map(|b| 0.01 * f64::from(b.gain_db).powi(2))
            .sum();
        err + reg
    };

    for &step in &[1.0f32, 0.5, 0.25, 0.1] {
        for idx in 0..anchors.len() {
            let fc = anchors[idx].freq_hz;
            let eq_here = voice_eq.response_db(fc, sample_rate);
            let min_g = (-max_gain_db - eq_here).min(0.0).max(-max_gain_db);
            let max_g = (max_gain_db - eq_here).max(0.0).min(max_gain_db);
            for _ in 0..4 {
                let cur_loss = loss(&anchors);
                let orig = anchors[idx].gain_db;
                let mut best_g = orig;
                let mut best_loss = cur_loss;
                for dir in [-step, step] {
                    anchors[idx].gain_db = (orig + dir).clamp(min_g, max_g);
                    let l = loss(&anchors);
                    if l + 1.0e-9 < best_loss {
                        best_loss = l;
                        best_g = anchors[idx].gain_db;
                    }
                }
                anchors[idx].gain_db = best_g;
                if (best_g - orig).abs() < 1.0e-6 {
                    break;
                }
            }
        }
    }

    anchors
        .into_iter()
        .filter(|b| b.gain_db.abs() >= 0.15)
        .collect()
}

fn rms_band_error(bands: &[BandDelta], mut pred_fn: impl FnMut(f32) -> f32) -> f32 {
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for b in bands {
        if b.active {
            let d = f64::from(b.delta_db - pred_fn(b.center_hz));
            sum_sq += d * d;
            count += 1;
        }
    }
    if count == 0 {
        0.0
    } else {
        (sum_sq / count as f64).sqrt() as f32
    }
}
