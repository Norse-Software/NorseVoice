//! Room tone capture, noise profile estimation, and seamless crossfaded gap filling
//! (research 05, sections 5.6 and 6.3).

use crate::audio::{AudioBuf, slice_peak_db, slice_rms_db, validate_interleaved};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use nv_record::edits::{Op, SilenceFill};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::f64::consts::FRAC_PI_2;
use std::path::Path;

/// File name for a take's captured room tone inside the take folder.
pub const ROOM_TONE_FILE: &str = "room-tone.wav";
/// Default fallback capture length when extracting room tone from a take (seconds).
pub const DEFAULT_CAPTURE_SECONDS: f64 = 2.0;
/// Recommended length for a dedicated pre-recording room tone capture (seconds).
pub const DEDICATED_CAPTURE_SECONDS: f64 = 10.0;
/// Default crossfade length for room tone seams and loop wraps (research 05, 5.6 & 6.3: 50 ms).
pub const DEFAULT_CROSSFADE_MS: f64 = 50.0;

/// Acoustic summary of a captured room tone clip.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RoomToneProfile {
    /// RMS level in dBFS.
    pub rms_db: f32,
    /// Sample peak level in dBFS.
    pub peak_db: f32,
    /// Crest factor (`peak_db - rms_db`) in dB.
    pub crest_factor_db: f32,
    /// Mean DC offset of the captured samples.
    pub dc_offset: f32,
}

/// Captured room tone ready for seamless looping and gap replacement.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomTone {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of channels (`>= 1`).
    pub channels: u16,
    /// Interleaved 32-bit float samples.
    pub samples: Vec<f32>,
    /// Source frame range `[from, to)` when extracted automatically from a take.
    pub source_range: Option<(u64, u64)>,
    /// Measured level and DC profile.
    pub profile: RoomToneProfile,
}

impl RoomTone {
    /// Wraps a dedicated quiet recording (e.g., 10 seconds before a take starts).
    pub fn from_recording(samples: Vec<f32>, channels: u16, sample_rate: u32) -> Result<Self> {
        let frames = validate_interleaved(&samples, channels, sample_rate)?;
        if frames == 0 {
            return Err(CleanError::NoRoomTone(
                "room tone recording is empty".into(),
            ));
        }
        let profile = compute_profile(&samples);
        Ok(Self {
            sample_rate,
            channels,
            samples,
            source_range: None,
            profile,
        })
    }

    /// Automatically finds the cleanest, quietest contiguous segment of `duration_s` seconds
    /// inside an interleaved recording.
    pub fn capture_from_take(
        samples: &[f32],
        channels: u16,
        sample_rate: u32,
        duration_s: f64,
    ) -> Result<Self> {
        Self::capture_from_take_with_control(
            samples,
            channels,
            sample_rate,
            duration_s,
            &mut CleanJobControl::none(),
        )
    }

    pub(crate) fn capture_from_take_with_control(
        samples: &[f32],
        channels: u16,
        sample_rate: u32,
        duration_s: f64,
        ctl: &mut CleanJobControl,
    ) -> Result<Self> {
        let frames = validate_interleaved(samples, channels, sample_rate)?;
        if !duration_s.is_finite() || duration_s <= 0.0 {
            return Err(CleanError::InvalidInput(
                "duration_s must be positive and finite".into(),
            ));
        }
        let target_frames = (duration_s * f64::from(sample_rate)).round() as usize;
        if target_frames == 0 || frames < target_frames {
            return Err(CleanError::NoRoomTone(format!(
                "recording has {frames} frames, need at least {target_frames} frames ({duration_s}s)"
            )));
        }
        let ch = channels as usize;
        let block_frames = ((0.05 * f64::from(sample_rate)).round() as usize)
            .max(1)
            .min(target_frames);
        let n_blocks = frames / block_frames;
        let k_blocks = (target_frames / block_frames).max(1);

        ctl.stage(
            CleanStage::Analyzing,
            0.0,
            0.60,
            "Scanning blocks for quietest room tone",
        )?;
        let best_start = if n_blocks <= k_blocks || k_blocks == 0 {
            0
        } else {
            let mut block_sum_sq = Vec::with_capacity(n_blocks);
            let mut block_peak = Vec::with_capacity(n_blocks);
            for b in 0..n_blocks {
                if b.is_multiple_of(32) {
                    ctl.step(b as f32 / n_blocks as f32)?;
                }
                let s = &samples[b * block_frames * ch..(b + 1) * block_frames * ch];
                let mut sq = 0.0f64;
                let mut pk = 0.0f32;
                for &v in s {
                    sq += f64::from(v) * f64::from(v);
                    pk = pk.max(v.abs());
                }
                block_sum_sq.push(sq);
                block_peak.push(pk);
            }

            let mut prefix_sq = Vec::with_capacity(n_blocks + 1);
            prefix_sq.push(0.0f64);
            for &sq in &block_sum_sq {
                prefix_sq.push(prefix_sq.last().copied().unwrap_or(0.0) + sq);
            }

            ctl.stage(
                CleanStage::Planning,
                0.60,
                0.35,
                "Selecting cleanest segment",
            )?;
            // Sliding maximum peak over k_blocks using a monotonic deque.
            let mut dq: VecDeque<usize> = VecDeque::new();
            let mut best_block = 0usize;
            let mut best_score = f64::INFINITY;
            let denom = (k_blocks * block_frames * ch) as f64;

            for i in 0..n_blocks {
                if i.is_multiple_of(64) {
                    ctl.step(i as f32 / n_blocks as f32)?;
                }
                while dq.back().is_some_and(|&b| block_peak[b] <= block_peak[i]) {
                    dq.pop_back();
                }
                dq.push_back(i);
                if i + 1 >= k_blocks {
                    let win_start = i + 1 - k_blocks;
                    while dq.front().is_some_and(|&f| f < win_start) {
                        dq.pop_front();
                    }
                    let max_pk = f64::from(block_peak[*dq.front().expect("window non-empty")]);
                    let sq = prefix_sq[i + 1] - prefix_sq[win_start];
                    let rms = (sq / denom).sqrt();
                    let score = rms + 0.1 * max_pk;
                    if score < best_score {
                        best_score = score;
                        best_block = win_start;
                    }
                }
            }
            (best_block * block_frames).min(frames - target_frames)
        };

        ctl.check_cancelled()?;
        let best_end = best_start + target_frames;
        let captured = samples[best_start * ch..best_end * ch].to_vec();
        let profile = compute_profile(&captured);
        Ok(Self {
            sample_rate,
            channels,
            samples: captured,
            source_range: Some((best_start as u64, best_end as u64)),
            profile,
        })
    }

    /// Loads a room tone WAV file from disk.
    pub fn load_wav(path: &Path) -> Result<Self> {
        let buf = AudioBuf::read_wav(path)?;
        if buf.frames() == 0 {
            return Err(CleanError::NoRoomTone("room tone WAV is empty".into()));
        }
        let profile = compute_profile(&buf.samples);
        Ok(Self {
            sample_rate: buf.sample_rate,
            channels: buf.channels,
            samples: buf.samples,
            source_range: None,
            profile,
        })
    }

    /// Saves the room tone clip as a 32-bit float WAV file.
    pub fn save_wav(&self, path: &Path) -> Result<()> {
        let buf = AudioBuf::new(self.sample_rate, self.channels, self.samples.clone())?;
        buf.write_wav_f32(path)
    }

    /// Number of frames in the captured room tone clip.
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }

    /// Duration in seconds.
    pub fn duration_s(&self) -> f64 {
        self.frames() as f64 / f64::from(self.sample_rate)
    }

    /// Renders `frames` interleaved frames of seamlessly looped room tone, starting at an offset
    /// derived from `seed` and crossfading wrap points over `crossfade_ms`.
    pub fn render_loop(&self, frames: usize, crossfade_ms: f64, seed: u64) -> Result<Vec<f32>> {
        self.render_loop_for_channels(frames, self.channels, crossfade_ms, seed)
    }

    fn render_loop_for_channels(
        &self,
        frames: usize,
        out_channels: u16,
        crossfade_ms: f64,
        seed: u64,
    ) -> Result<Vec<f32>> {
        if !crossfade_ms.is_finite() || crossfade_ms < 0.0 {
            return Err(CleanError::InvalidInput(
                "crossfade_ms must be non-negative and finite".into(),
            ));
        }
        let src_frames = self.frames();
        if src_frames == 0 {
            return Err(CleanError::NoRoomTone("room tone is empty".into()));
        }
        if out_channels != self.channels && self.channels != 1 {
            return Err(CleanError::InvalidInput(format!(
                "cannot map {}-channel room tone to {out_channels} channels",
                self.channels
            )));
        }
        let out_ch = out_channels as usize;
        let src_ch = self.channels as usize;
        if frames == 0 {
            return Ok(Vec::new());
        }

        let xfade_frames = ((crossfade_ms * 0.001 * f64::from(self.sample_rate)).round() as usize)
            .min(src_frames / 4);
        let stride = src_frames - xfade_frames;
        let mut pos = (splitmix64(seed) % src_frames as u64) as usize;
        let mut out = vec![0.0f32; frames * out_ch];

        for frame_out in out.chunks_exact_mut(out_ch) {
            if xfade_frames > 0 && pos >= stride {
                let k = pos - stride;
                let theta = ((k as f64 + 0.5) / xfade_frames as f64) * FRAC_PI_2;
                let fade_out = theta.cos() as f32;
                let fade_in = theta.sin() as f32;
                for (c, dst) in frame_out.iter_mut().enumerate() {
                    let sc = if src_ch == 1 { 0 } else { c };
                    let tail = self.samples[pos * src_ch + sc];
                    let head = self.samples[k * src_ch + sc];
                    *dst = tail * fade_out + head * fade_in;
                }
            } else {
                for (c, dst) in frame_out.iter_mut().enumerate() {
                    let sc = if src_ch == 1 { 0 } else { c };
                    *dst = self.samples[pos * src_ch + sc];
                }
            }

            pos += 1;
            if pos >= src_frames {
                pos = xfade_frames;
            }
        }
        Ok(out)
    }

    /// Replaces `[from_frame, to_frame)` inside `audio` with seamlessly looped room tone,
    /// applying an equal-power crossfade of `crossfade_ms` at boundaries inside the buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_range_in_place(
        &self,
        audio: &mut [f32],
        channels: u16,
        sample_rate: u32,
        from_frame: u64,
        to_frame: u64,
        crossfade_ms: f64,
        seed: u64,
    ) -> Result<()> {
        let total_frames = validate_interleaved(audio, channels, sample_rate)?;
        if sample_rate != self.sample_rate {
            return Err(CleanError::InvalidInput(format!(
                "sample rate mismatch: audio is {sample_rate} Hz, room tone is {} Hz",
                self.sample_rate
            )));
        }
        if from_frame > to_frame || to_frame > total_frames as u64 {
            return Err(CleanError::InvalidInput(format!(
                "range [{from_frame}, {to_frame}) out of bounds for {total_frames} frames"
            )));
        }
        if from_frame == to_frame {
            return Ok(());
        }
        let from = from_frame as usize;
        let to = to_frame as usize;
        let gap_frames = to - from;
        let tone = self.render_loop_for_channels(gap_frames, channels, crossfade_ms, seed)?;
        let ch = channels as usize;
        let max_xfade =
            ((crossfade_ms * 0.001 * f64::from(sample_rate)).round() as usize).min(gap_frames / 2);
        let left_xfade = if from > 0 { max_xfade } else { 0 };
        let right_xfade = if to < total_frames { max_xfade } else { 0 };

        for i in 0..gap_frames {
            let dst_base = (from + i) * ch;
            let src_base = i * ch;
            if i < left_xfade {
                let theta = ((i as f64 + 0.5) / left_xfade as f64) * FRAC_PI_2;
                let fade_out = theta.cos() as f32;
                let fade_in = theta.sin() as f32;
                for c in 0..ch {
                    audio[dst_base + c] =
                        audio[dst_base + c] * fade_out + tone[src_base + c] * fade_in;
                }
            } else if i >= gap_frames - right_xfade {
                let k = i - (gap_frames - right_xfade);
                let theta = ((k as f64 + 0.5) / right_xfade as f64) * FRAC_PI_2;
                let fade_out = theta.cos() as f32;
                let fade_in = theta.sin() as f32;
                for c in 0..ch {
                    audio[dst_base + c] =
                        tone[src_base + c] * fade_out + audio[dst_base + c] * fade_in;
                }
            } else {
                audio[dst_base..dst_base + ch].copy_from_slice(&tone[src_base..src_base + ch]);
            }
        }
        Ok(())
    }

    /// Replaces multiple `(from_frame, to_frame)` gaps in place using distinct deterministic seeds.
    pub fn fill_gaps_in_place(
        &self,
        audio: &mut [f32],
        channels: u16,
        sample_rate: u32,
        ranges: &[(u64, u64)],
        crossfade_ms: f64,
        seed: u64,
    ) -> Result<()> {
        self.fill_gaps_in_place_with_control(
            audio,
            channels,
            sample_rate,
            ranges,
            crossfade_ms,
            seed,
            &mut CleanJobControl::none(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fill_gaps_in_place_with_control(
        &self,
        audio: &mut [f32],
        channels: u16,
        sample_rate: u32,
        ranges: &[(u64, u64)],
        crossfade_ms: f64,
        seed: u64,
        ctl: &mut CleanJobControl,
    ) -> Result<()> {
        let total = ranges.len().max(1);
        for (idx, &(from, to)) in ranges.iter().enumerate() {
            ctl.step(idx as f32 / total as f32)?;
            self.fill_range_in_place(
                audio,
                channels,
                sample_rate,
                from,
                to,
                crossfade_ms,
                seed.wrapping_add(idx as u64)
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15),
            )?;
        }
        ctl.step(1.0)?;
        Ok(())
    }
}

/// Builds non-destructive [`nv_record::edits::Op::Silence`] entries filled with
/// [`SilenceFill::RoomTone`] for `track`.
pub fn silence_ops_with_room_tone(track: &str, ranges: &[(u64, u64)]) -> Vec<Op> {
    ranges
        .iter()
        .filter(|&&(from, to)| from < to)
        .map(|&(from, to)| Op::Silence {
            track: track.to_string(),
            from,
            to,
            fill: SilenceFill::RoomTone,
        })
        .collect()
}

fn compute_profile(samples: &[f32]) -> RoomToneProfile {
    let rms_db = slice_rms_db(samples);
    let peak_db = slice_peak_db(samples);
    let sum: f64 = samples.iter().map(|&s| f64::from(s)).sum();
    let dc_offset = if samples.is_empty() {
        0.0
    } else {
        (sum / samples.len() as f64) as f32
    };
    RoomToneProfile {
        rms_db,
        peak_db,
        crest_factor_db: (peak_db - rms_db).max(0.0),
        dc_offset,
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
