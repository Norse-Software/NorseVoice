//! Look-ahead peak limiter that never lets a sample over the ceiling.
//!
//! Per frame (all channels linked) the gain a sample needs is `g = min(1, ceiling / peak)`.
//! That gain gets an exponential release, then a running minimum over the look-ahead window
//! (hold), then a running mean over the same window (a smooth attack). Every value inside the
//! mean is at most the gain the delayed sample needs, so the mean is too. A final clamp to the
//! ceiling catches float rounding, so the promise is exact: no output sample is ever above the
//! ceiling. Sample peak, not true peak (the plan: true peak is checked in the export).

use crate::{Fault, db_to_lin, guarded_stage, time_coef};
use serde::{Deserialize, Serialize};

/// Look-ahead of the limiter in ms (plan, section 6.2).
pub const LOOKAHEAD_MS: f32 = 1.5;

/// Parameters for [`Limiter`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimiterParams {
    /// Highest allowed sample level in dBFS.
    pub ceiling_db: f32,
    pub release_ms: f32,
}

impl Default for LimiterParams {
    fn default() -> Self {
        Self {
            ceiling_db: -1.0,
            release_ms: 50.0,
        }
    }
}

/// Look-ahead limiter for interleaved frames with `channels` channels (1 for a voice channel,
/// 2 for the mix bus). Latency [`LOOKAHEAD_MS`] in frames.
#[derive(Debug, Clone)]
pub struct Limiter {
    sample_rate: f32,
    channels: usize,
    params: LimiterParams,
    ceiling: f32,
    release: f32,
    /// Window length in frames (look-ahead + 1).
    window: usize,
    /// Delayed input, `(window - 1) * channels` samples, ring.
    delay: Vec<f32>,
    delay_pos: usize,
    /// Released gains, ring of `window` (for the running minimum).
    released: Vec<f32>,
    /// Held gains, ring of `window` (for the running mean).
    held: Vec<f32>,
    pos: usize,
    last_gain: f32,
    fault: Option<Fault>,
}

impl Limiter {
    /// `channels` is clamped to at least 1. The buffers given to `process` must hold whole frames;
    /// a trailing partial frame is left untouched.
    pub fn new(sample_rate: u32, channels: usize, params: LimiterParams) -> Self {
        let sr = sample_rate as f32;
        let lookahead = ((LOOKAHEAD_MS * 0.001 * sr).round() as usize).max(1);
        Self::with_lookahead_frames(sample_rate, channels, params, lookahead)
    }

    /// Zero-lookahead hard peak safety limiter (`latency() == 0`).
    ///
    /// Samples never exceed `ceiling_db` (hard-clamped at the ceiling with linked-channel gain
    /// reduction and smooth release), without adding look-ahead delay. Used on the low-delay
    /// monitoring branch (`ProcessedLowLatency`).
    pub fn new_zero_lookahead(sample_rate: u32, channels: usize, params: LimiterParams) -> Self {
        Self::with_lookahead_frames(sample_rate, channels, params, 0)
    }

    fn with_lookahead_frames(
        sample_rate: u32,
        channels: usize,
        params: LimiterParams,
        lookahead_frames: usize,
    ) -> Self {
        let sr = sample_rate as f32;
        let channels = channels.max(1);
        // A sample leaves the delay `window - 1` frames after it came in; then every gain in the
        // mean window was held over a window that contains it. With `lookahead_frames == 0`,
        // `window == 1` and `delay` is empty (`latency() == 0`).
        let window = lookahead_frames + 1;
        let mut l = Self {
            sample_rate: sr,
            channels,
            params,
            ceiling: 1.0,
            release: 0.0,
            window,
            delay: vec![0.0; (window - 1) * channels],
            delay_pos: 0,
            released: vec![1.0; window],
            held: vec![1.0; window],
            pos: 0,
            last_gain: 1.0,
            fault: None,
        };
        l.derive();
        l
    }

    /// True when constructed with [`Limiter::new_zero_lookahead`] (`latency() == 0`).
    pub fn is_zero_lookahead(&self) -> bool {
        self.window == 1
    }

    pub fn params(&self) -> LimiterParams {
        self.params
    }

    pub fn set_params(&mut self, params: LimiterParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Current gain in dB (0 or negative), for a meter.
    pub fn reduction_db(&self) -> f32 {
        crate::lin_to_db(self.held[self.pos.checked_sub(1).unwrap_or(self.window - 1)])
    }

    fn derive(&mut self) {
        self.ceiling = db_to_lin(self.params.ceiling_db).min(1.0e6);
        self.release = time_coef(self.params.release_ms, self.sample_rate);
    }

    fn run(&mut self, buf: &mut [f32]) {
        let ch = self.channels;
        let w = self.window;
        if w == 1 {
            for frame in buf.chunks_exact_mut(ch) {
                let peak = frame.iter().fold(0.0f32, |m, x| m.max(x.abs()));
                let need = if peak > self.ceiling {
                    self.ceiling / peak
                } else {
                    1.0
                };
                let rel = 1.0 + (self.last_gain - 1.0) * self.release;
                let g = need.min(rel);
                self.last_gain = g;
                self.released[0] = g;
                self.held[0] = g;
                for x in frame {
                    *x = (*x * g).clamp(-self.ceiling, self.ceiling);
                }
            }
            return;
        }
        for frame in buf.chunks_exact_mut(ch) {
            let peak = frame.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            let need = if peak > self.ceiling {
                self.ceiling / peak
            } else {
                1.0
            };
            // Release: rise slowly towards 1, fall at once.
            let rel = 1.0 + (self.last_gain - 1.0) * self.release;
            let g = need.min(rel);
            self.last_gain = g;
            self.released[self.pos] = g;
            let hold = self.released.iter().fold(1.0f32, |m, &x| m.min(x));
            self.held[self.pos] = hold;
            let mean = self.held.iter().sum::<f32>() / w as f32;
            // Swap the new frame in and the delayed one out.
            let dp = self.delay_pos;
            let d = &mut self.delay[dp * ch..(dp + 1) * ch];
            for (x, old) in frame.iter_mut().zip(d.iter_mut()) {
                let out = (*old * mean).clamp(-self.ceiling, self.ceiling);
                *old = *x;
                *x = out;
            }
            self.pos += 1;
            if self.pos == w {
                self.pos = 0;
            }
            self.delay_pos += 1;
            if self.delay_pos == w - 1 {
                self.delay_pos = 0;
            }
        }
    }

    fn reset_state(&mut self) {
        self.delay.fill(0.0);
        self.released.fill(1.0);
        self.held.fill(1.0);
        self.pos = 0;
        self.delay_pos = 0;
        self.last_gain = 1.0;
    }

    fn latency_samples(&self) -> usize {
        self.window - 1
    }
}

guarded_stage!(Limiter);
