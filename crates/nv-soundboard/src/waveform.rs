//! Compact min/max waveform peak thumbnails for the soundboard pad trim inspector.

use crate::decode::{DecodeLimits, decode_file_with_limits};
use crate::error::{Result, SoundboardError};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Default number of min/max bins in a pad waveform thumbnail.
pub const DEFAULT_THUMB_POINTS: usize = 128;

/// Maximum number of min/max bins allowed in a pad waveform thumbnail.
pub const MAX_THUMB_POINTS: usize = 2048;

/// A single min/max amplitude bin in a [`WaveformThumb`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaveformBin {
    /// Minimum sample value within this bin's frame range.
    pub min: f32,
    /// Maximum sample value within this bin's frame range.
    pub max: f32,
}

/// Compact min/max peak thumbnail for rendering a pad waveform and trim handles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct WaveformThumb {
    /// Total duration of the analyzed clip in milliseconds.
    pub duration_ms: u64,
    /// Sample rate in Hz of the analyzed clip.
    pub sample_rate: u32,
    /// Total frame count in the analyzed clip.
    pub total_frames: u64,
    /// Min/max peak bins across the clip (`bins.len() == points.min(total_frames)`).
    pub bins: Vec<WaveformBin>,
}

impl WaveformThumb {
    /// Computes a [`WaveformThumb`] with `points` min/max bins from interleaved `f32` audio.
    ///
    /// If `total_frames < points`, produces `total_frames` bins so every bin covers at least one
    /// real frame.
    pub fn compute(
        samples: &[f32],
        channels: u16,
        sample_rate: u32,
        points: usize,
    ) -> Result<Self> {
        if channels == 0 {
            return Err(SoundboardError::InvalidAudio(
                "channels must be >= 1".to_owned(),
            ));
        }
        if sample_rate == 0 {
            return Err(SoundboardError::InvalidAudio(
                "sample_rate must be >= 1 Hz".to_owned(),
            ));
        }
        if points == 0 || points > MAX_THUMB_POINTS {
            return Err(SoundboardError::InvalidAudio(format!(
                "thumbnail points ({points}) must be within 1..={MAX_THUMB_POINTS}"
            )));
        }
        let ch = usize::from(channels);
        if !samples.len().is_multiple_of(ch) {
            return Err(SoundboardError::InvalidAudio(format!(
                "interleaved sample count {} is not divisible by {ch} channels",
                samples.len()
            )));
        }
        if samples.is_empty() {
            return Err(SoundboardError::InvalidAudio(
                "audio buffer is empty".to_owned(),
            ));
        }
        if samples.iter().any(|s| !s.is_finite()) {
            return Err(SoundboardError::InvalidAudio(
                "audio buffer contains non-finite (NaN/Inf) samples".to_owned(),
            ));
        }

        let total_frames = samples.len() / ch;
        let bin_count = points.min(total_frames);
        let mut bins = Vec::with_capacity(bin_count);

        for b in 0..bin_count {
            let start_frame = (b * total_frames) / bin_count;
            let end_frame = (((b + 1) * total_frames) / bin_count)
                .max(start_frame + 1)
                .min(total_frames);
            let slice = &samples[start_frame * ch..end_frame * ch];
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            for &s in slice {
                if s < min_v {
                    min_v = s;
                }
                if s > max_v {
                    max_v = s;
                }
            }
            bins.push(WaveformBin {
                min: min_v,
                max: max_v,
            });
        }

        let duration_ms = (total_frames as u64)
            .saturating_mul(1_000)
            .div_ceil(u64::from(sample_rate))
            .max(1);

        Ok(Self {
            duration_ms,
            sample_rate,
            total_frames: total_frames as u64,
            bins,
        })
    }

    /// Computes a [`WaveformThumb`] with [`DEFAULT_THUMB_POINTS`] (`128`) bins.
    pub fn compute_default(samples: &[f32], channels: u16, sample_rate: u32) -> Result<Self> {
        Self::compute(samples, channels, sample_rate, DEFAULT_THUMB_POINTS)
    }

    /// Decodes an audio file to 48 kHz stereo and computes its waveform thumbnail.
    pub fn from_file(path: &Path, points: usize) -> Result<Self> {
        let decoded = decode_file_with_limits(path, DecodeLimits::default())?;
        Self::compute(
            &decoded.samples,
            decoded.channels,
            decoded.sample_rate,
            points,
        )
    }
}
