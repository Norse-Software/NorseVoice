//! Soft crossfades and boundary fades at edit cut points.

use std::f64::consts::{FRAC_PI_2, PI};

use crate::audio::Audio;
use crate::error::ExportError;

/// Default transition length across an edit cut boundary, in milliseconds
/// (5 ms on each side of the cut).
pub const DEFAULT_CUT_FADE_MS: f64 = 10.0;

/// Number of frames corresponding to `fade_ms` at `sample_rate`.
pub fn crossfade_frames(sample_rate: u32, fade_ms: f64) -> usize {
    if !fade_ms.is_finite() || fade_ms <= 0.0 {
        return 0;
    }
    (sample_rate as f64 * (fade_ms / 1000.0)).round() as usize
}

/// Join audio segments sequentially with an equal-power crossfade across each overlap.
///
/// Each adjacent pair overlaps by `fade_ms` (clamped to the shorter segment). When
/// `segments` includes 5 ms handles past/before a cut boundary and `fade_ms` is
/// [`DEFAULT_CUT_FADE_MS`] (10 ms), the resulting length equals the sum of the core
/// pieces and the crossfade is centred on the cut.
pub fn crossfade_join(segments: &[&Audio], fade_ms: f64) -> Result<Audio, ExportError> {
    let first = segments
        .first()
        .ok_or_else(|| ExportError::InvalidInput("no audio segments to join".into()))?;
    let rate = first.sample_rate;
    let channels = first.channels;
    let ch = channels as usize;
    for seg in &segments[1..] {
        if seg.sample_rate != rate || seg.channels != channels {
            return Err(ExportError::InvalidInput(format!(
                "segment format mismatch: expected {rate} Hz / {channels} ch, got {} Hz / {} ch",
                seg.sample_rate, seg.channels
            )));
        }
    }
    if segments.len() == 1 {
        return Ok((*first).clone());
    }

    let desired = crossfade_frames(rate, fade_ms);
    let mut samples = first.samples.clone();
    for seg in &segments[1..] {
        let out_frames = samples.len() / ch;
        let seg_frames = seg.frames();
        let overlap = desired.min(out_frames).min(seg_frames);
        if overlap > 0 {
            let start_frame = out_frames - overlap;
            for i in 0..overlap {
                let t = (i as f64 + 0.5) / overlap as f64;
                let angle = t * FRAC_PI_2;
                let g_out = angle.cos() as f32;
                let g_in = angle.sin() as f32;
                let out_base = (start_frame + i) * ch;
                let seg_base = i * ch;
                for c in 0..ch {
                    samples[out_base + c] =
                        samples[out_base + c] * g_out + seg.samples[seg_base + c] * g_in;
                }
            }
        }
        samples.extend_from_slice(&seg.samples[overlap * ch..]);
    }
    Audio::new(rate, channels, samples)
}

/// Apply a soft raised-cosine fade-out and fade-in around edit cut boundaries in place.
///
/// For each frame index `k` in `cut_frames`, the `fade_ms / 2` region before `k` fades
/// smoothly to zero and the `fade_ms / 2` region starting at `k` fades smoothly back to
/// unity, preventing clicks without changing the total frame count.
pub fn fade_cut_boundaries(audio: &mut Audio, cut_frames: &[usize], fade_ms: f64) {
    let total = crossfade_frames(audio.sample_rate, fade_ms);
    let half = total / 2;
    let frames = audio.frames();
    if half == 0 || frames == 0 || cut_frames.is_empty() {
        return;
    }

    let mut cuts: Vec<usize> = cut_frames
        .iter()
        .copied()
        .filter(|&k| k > 0 && k < frames)
        .collect();
    cuts.sort_unstable();
    cuts.dedup();

    let ch = audio.channels as usize;
    for k in cuts {
        let left_start = k.saturating_sub(half);
        let left_len = k - left_start;
        for i in 0..left_len {
            let t = (i + 1) as f64 / left_len as f64;
            let gain = (0.5 * (1.0 + (PI * t).cos())) as f32;
            let base = (left_start + i) * ch;
            for s in &mut audio.samples[base..base + ch] {
                *s *= gain;
            }
        }

        let right_end = (k + half).min(frames);
        let right_len = right_end - k;
        for i in 0..right_len {
            let t = i as f64 / right_len as f64;
            let gain = (0.5 * (1.0 - (PI * t).cos())) as f32;
            let base = (k + i) * ch;
            for s in &mut audio.samples[base..base + ch] {
                *s *= gain;
            }
        }
    }
}
