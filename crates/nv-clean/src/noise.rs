//! Noise floor estimation over non-speech 500 ms windows (research 05, section 5.6).

use crate::audio::{validate_interleaved, validate_tracks};
use crate::error::Result;
use crate::job::CleanJobControl;
use serde::{Deserialize, Serialize};

/// Window length used for noise floor estimation (research 05, section 5.6: 500 ms).
pub const NOISE_FLOOR_WINDOW_MS: f64 = 500.0;

/// Summary of the estimated background noise floor and active speech level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NoiseFloorProfile {
    /// Estimated noise floor in dBFS (10th percentile of inactive 500 ms windows).
    pub noise_floor_db: f32,
    /// Estimated active speech level in dBFS (90th percentile of 500 ms windows).
    pub active_level_db: f32,
    /// Total number of 500 ms windows evaluated.
    pub window_count: usize,
    /// Number of windows classified as inactive (pauses / background).
    pub inactive_window_count: usize,
}

/// Estimates the noise floor and active level of an interleaved buffer.
pub fn estimate_profile(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
) -> Result<NoiseFloorProfile> {
    estimate_profile_with_control(samples, channels, sample_rate, &mut CleanJobControl::none())
}

pub(crate) fn estimate_profile_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    ctl: &mut CleanJobControl,
) -> Result<NoiseFloorProfile> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    let ch = channels as usize;
    let win_frames =
        ((NOISE_FLOOR_WINDOW_MS * 0.001 * f64::from(sample_rate)).round() as usize).max(1);
    let levels = window_rms_interleaved(samples, ch, frames, win_frames, ctl)?;
    Ok(profile_from_windows(&levels))
}

/// Estimates the noise floor in dBFS of an interleaved buffer.
pub fn estimate_noise_floor_db(samples: &[f32], channels: u16, sample_rate: u32) -> Result<f32> {
    Ok(estimate_profile(samples, channels, sample_rate)?.noise_floor_db)
}

pub(crate) fn estimate_noise_floor_db_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    ctl: &mut CleanJobControl,
) -> Result<f32> {
    Ok(estimate_profile_with_control(samples, channels, sample_rate, ctl)?.noise_floor_db)
}

/// Estimates the noise floor across multiple equal-length mono tracks.
///
/// Each 500 ms window takes the loudest track's RMS, so a window counts as inactive only when
/// every talking track is quiet.
pub fn estimate_noise_floor_tracks_db(tracks: &[&[f32]], sample_rate: u32) -> Result<f32> {
    estimate_noise_floor_tracks_db_with_control(tracks, sample_rate, &mut CleanJobControl::none())
}

pub(crate) fn estimate_noise_floor_tracks_db_with_control(
    tracks: &[&[f32]],
    sample_rate: u32,
    ctl: &mut CleanJobControl,
) -> Result<f32> {
    let frames = validate_tracks(tracks, sample_rate)?;
    let win_frames =
        ((NOISE_FLOOR_WINDOW_MS * 0.001 * f64::from(sample_rate)).round() as usize).max(1);
    let levels = window_rms_tracks(tracks, frames, win_frames, ctl)?;
    Ok(profile_from_windows(&levels).noise_floor_db)
}

fn window_rms_interleaved(
    samples: &[f32],
    channels: usize,
    frames: usize,
    win_frames: usize,
    ctl: &mut CleanJobControl,
) -> Result<Vec<f32>> {
    ctl.check_cancelled()?;
    if frames == 0 {
        return Ok(Vec::new());
    }
    if frames <= win_frames {
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        return Ok(vec![nv_dsp::lin_to_db(rms)]);
    }
    let hop = (win_frames / 2).max(1);
    let total = (frames - win_frames) / hop + 1;
    let mut out = Vec::with_capacity(total);
    let mut start = 0;
    let mut idx = 0usize;
    while start + win_frames <= frames {
        if idx.is_multiple_of(8) {
            ctl.step(idx as f32 / total.max(1) as f32)?;
        }
        let slice = &samples[start * channels..(start + win_frames) * channels];
        let sum_sq: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
        out.push(nv_dsp::lin_to_db(rms));
        start += hop;
        idx += 1;
    }
    Ok(out)
}

fn window_rms_tracks(
    tracks: &[&[f32]],
    frames: usize,
    win_frames: usize,
    ctl: &mut CleanJobControl,
) -> Result<Vec<f32>> {
    ctl.check_cancelled()?;
    if frames == 0 {
        return Ok(Vec::new());
    }
    if frames <= win_frames {
        let mut max_db = nv_dsp::SILENCE_DB;
        for t in tracks {
            let sum_sq: f64 = t.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let rms = (sum_sq / t.len() as f64).sqrt() as f32;
            max_db = max_db.max(nv_dsp::lin_to_db(rms));
        }
        return Ok(vec![max_db]);
    }
    let hop = (win_frames / 2).max(1);
    let total = (frames - win_frames) / hop + 1;
    let mut out = Vec::with_capacity(total);
    let mut start = 0;
    let mut idx = 0usize;
    while start + win_frames <= frames {
        if idx.is_multiple_of(8) {
            ctl.step(idx as f32 / total.max(1) as f32)?;
        }
        let mut max_db = nv_dsp::SILENCE_DB;
        for t in tracks {
            let slice = &t[start..start + win_frames];
            let sum_sq: f64 = slice.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
            max_db = max_db.max(nv_dsp::lin_to_db(rms));
        }
        out.push(max_db);
        start += hop;
        idx += 1;
    }
    Ok(out)
}

fn profile_from_windows(levels: &[f32]) -> NoiseFloorProfile {
    if levels.is_empty() {
        return NoiseFloorProfile {
            noise_floor_db: nv_dsp::SILENCE_DB,
            active_level_db: nv_dsp::SILENCE_DB,
            window_count: 0,
            inactive_window_count: 0,
        };
    }
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    let active_level_db = percentile(&sorted, 0.90);

    // Separate voice-inactive windows: anything at least 15 dB below the active speech level
    // (or exact silence when active speech is present). If the signal has uniform level
    // (pure room noise or continuous speech with no pauses), fall back to all windows.
    let cutoff = active_level_db - 15.0;
    let inactive: Vec<f32> = sorted.iter().copied().filter(|&db| db < cutoff).collect();

    let (noise_floor_db, inactive_window_count) = if !inactive.is_empty() {
        (percentile(&inactive, 0.10), inactive.len())
    } else {
        (percentile(&sorted, 0.10), sorted.len())
    };

    NoiseFloorProfile {
        noise_floor_db,
        active_level_db,
        window_count: sorted.len(),
        inactive_window_count,
    }
}

fn percentile(sorted: &[f32], q: f64) -> f32 {
    if sorted.is_empty() {
        return nv_dsp::SILENCE_DB;
    }
    let idx = ((sorted.len() - 1) as f64 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[idx]
}
