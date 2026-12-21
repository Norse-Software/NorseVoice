//! Pop guard: catches plosives ("p", "b") in real time (research 05, section 5.6).
//!
//! * The detector splits the input at 150 Hz. A pop is a low-band burst that rises more than
//!   10 dB within 5 ms, is above the threshold and is at least 6 dB louder than everything above
//!   150 Hz (the treble did not do the same, so it is not a vowel).
//! * The signal is delayed by 5 ms (the look-ahead), so the guard is fully in before the pop
//!   comes out.
//! * When it triggers, a 24 dB/octave high-pass at `freq_hz` (150–250 Hz) is blended in over
//!   1 ms, held for `hold_ms` (30–80 ms) after the last trigger and blended out over about 10 ms.
//!   The high-pass runs all the time, so blending in never starts a filter from rest.
//! * When it is not engaged the output is the input, delayed by [`POP_GUARD_LOOKAHEAD_MS`] and otherwise
//!   bit for bit the same.
//!
//! All methods are hypotheses (H) until they are tuned on our own recordings.

use crate::biquad::{BUTTERWORTH4_Q, Biquad};
use crate::{Fault, lin_to_db, time_coef};
use serde::{Deserialize, Serialize};

/// Look-ahead of the Pop guard in ms. Its latency is this many ms of samples.
pub const POP_GUARD_LOOKAHEAD_MS: f32 = 5.0;

/// Where the detector splits low from high.
const SPLIT_HZ: f32 = 150.0;
/// How much the low band must rise within the look-ahead window.
const RISE_DB: f32 = 10.0;
/// How much louder the low band must be than the band above it.
const DOMINANCE_DB: f32 = 6.0;
/// Release of the detector's peak envelopes (bridges the gaps between peaks of a 40 Hz wave).
const ENV_RELEASE_MS: f32 = 25.0;
/// Time to blend the high-pass in (linear).
const ATTACK_MS: f32 = 1.0;
/// Time constant to blend it out.
const RELEASE_MS: f32 = 10.0;
/// Levels below this count as this (the detector never divides by zero).
const FLOOR_DB: f32 = -100.0;

/// Parameters for [`PopGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PopGuardParams {
    /// Peak level of the low band (dBFS) a pop must reach.
    pub threshold_db: f32,
    /// Corner of the high-pass that is blended in, in Hz.
    pub freq_hz: f32,
    /// How long the high-pass stays in after the last trigger, in ms.
    pub hold_ms: f32,
}

impl Default for PopGuardParams {
    fn default() -> Self {
        Self {
            threshold_db: -30.0,
            freq_hz: 200.0,
            hold_ms: 50.0,
        }
    }
}

/// Real-time plosive guard for a mono channel. Latency [`POP_GUARD_LOOKAHEAD_MS`].
#[derive(Debug, Clone)]
pub struct PopGuard {
    sample_rate: f32,
    params: PopGuardParams,
    // Detector.
    split_low: Biquad,
    split_high: Biquad,
    env_release: f32,
    low_env: f32,
    high_env: f32,
    /// Low-band level in dB, one per sample over the look-ahead window (ring).
    history: Vec<f32>,
    hist_pos: usize,
    // Delay and the guard filter.
    delay: Vec<f32>,
    pos: usize,
    guard: [Biquad; 2],
    hold_samples: u32,
    hold_left: u32,
    attack_step: f32,
    release: f32,
    /// How far the high-pass is blended in, 0 to 1.
    mix: f32,
    // Meters.
    in_env: f32,
    out_env: f32,
    pops: u32,
    fault: Option<Fault>,
}

impl PopGuard {
    pub fn new(sample_rate: u32, params: PopGuardParams) -> Self {
        Self::with_lookahead(sample_rate, params, true)
    }

    /// Zero-lookahead plosive guard (`latency() == 0`) for the low-delay monitor path.
    ///
    /// Keeps the 5 ms low-band rise history detector without delaying the audio signal.
    pub fn new_zero_lookahead(sample_rate: u32, params: PopGuardParams) -> Self {
        Self::with_lookahead(sample_rate, params, false)
    }

    fn with_lookahead(sample_rate: u32, params: PopGuardParams, use_lookahead: bool) -> Self {
        let sr = sample_rate as f32;
        let lookahead = ((POP_GUARD_LOOKAHEAD_MS * 0.001 * sr).round() as usize).max(1);
        let delay_len = if use_lookahead { lookahead } else { 0 };
        let q = std::f32::consts::FRAC_1_SQRT_2;
        let mut g = Self {
            sample_rate: sr,
            params,
            split_low: Biquad::lowpass(SPLIT_HZ, q, sr),
            split_high: Biquad::highpass(SPLIT_HZ, q, sr),
            env_release: time_coef(ENV_RELEASE_MS, sr),
            low_env: 0.0,
            high_env: 0.0,
            history: vec![FLOOR_DB; lookahead],
            hist_pos: 0,
            delay: vec![0.0; delay_len],
            pos: 0,
            guard: [Biquad::highpass(params.freq_hz, 0.707, sr); 2],
            hold_samples: 0,
            hold_left: 0,
            attack_step: 1.0 / (ATTACK_MS * 0.001 * sr).max(1.0),
            release: time_coef(RELEASE_MS, sr),
            mix: 0.0,
            in_env: 0.0,
            out_env: 0.0,
            pops: 0,
            fault: None,
        };
        g.derive();
        g
    }

    /// True when constructed with [`PopGuard::new_zero_lookahead`] (`latency() == 0`).
    pub fn is_zero_lookahead(&self) -> bool {
        self.delay.is_empty()
    }

    pub fn params(&self) -> PopGuardParams {
        self.params
    }

    pub fn set_params(&mut self, params: PopGuardParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    /// Whether the guard is in right now (for a lamp).
    pub fn is_engaged(&self) -> bool {
        self.mix > 0.0
    }

    /// How many pops it has caught since it was made or reset.
    pub fn pops(&self) -> u32 {
        self.pops
    }

    /// Current reduction in dB (0 or negative), for a small meter.
    pub fn reduction_db(&self) -> f32 {
        if self.mix > 0.0 && self.in_env > 1.0e-6 {
            lin_to_db(self.out_env / self.in_env).min(0.0)
        } else {
            0.0
        }
    }

    fn derive(&mut self) {
        let p = &self.params;
        for (f, q) in self.guard.iter_mut().zip(BUTTERWORTH4_Q) {
            f.set_coefs(&Biquad::highpass(p.freq_hz, q, self.sample_rate));
        }
        let hold = if p.hold_ms.is_finite() {
            p.hold_ms
        } else {
            50.0
        };
        self.hold_samples = (hold.clamp(0.0, 1000.0) * 0.001 * self.sample_rate) as u32;
    }

    /// Runs one sample; returns the output and what was taken away.
    #[inline]
    fn tick(&mut self, x: f32) -> (f32, f32) {
        // Detector on the undelayed input.
        let lo = self.split_low.tick(x).abs();
        let hi = self.split_high.tick(x).abs();
        self.low_env = if lo > self.low_env {
            lo
        } else {
            lo + (self.low_env - lo) * self.env_release
        };
        self.high_env = if hi > self.high_env {
            hi
        } else {
            hi + (self.high_env - hi) * self.env_release
        };
        let low_db = lin_to_db(self.low_env).max(FLOOR_DB);
        let high_db = lin_to_db(self.high_env).max(FLOOR_DB);
        let past_db = self.history[self.hist_pos];
        self.history[self.hist_pos] = low_db;
        self.hist_pos += 1;
        if self.hist_pos == self.history.len() {
            self.hist_pos = 0;
        }
        if low_db - past_db > RISE_DB
            && low_db > self.params.threshold_db
            && low_db > high_db + DOMINANCE_DB
        {
            if self.hold_left == 0 {
                self.pops = self.pops.saturating_add(1);
            }
            self.hold_left = self.hold_samples.max(1);
        }
        if self.hold_left > 0 {
            self.hold_left -= 1;
            self.mix = (self.mix + self.attack_step).min(1.0);
        } else if self.mix > 0.0 {
            self.mix *= self.release;
            if self.mix < 1.0e-4 {
                self.mix = 0.0;
            }
        }

        // The delayed (or undelayed when zero-lookahead) signal, with the guard blended in.
        let d = if self.delay.is_empty() {
            x
        } else {
            let d = self.delay[self.pos];
            self.delay[self.pos] = x;
            self.pos += 1;
            if self.pos == self.delay.len() {
                self.pos = 0;
            }
            d
        };
        let first = self.guard[0].tick(d);
        let filtered = self.guard[1].tick(first);
        let out = if self.mix > 0.0 {
            d + self.mix * (filtered - d)
        } else {
            d
        };
        let a = d.abs();
        self.in_env = a.max(self.in_env * self.env_release);
        self.out_env = out.abs().max(self.out_env * self.env_release);
        (out, d - out)
    }

    fn run(&mut self, buf: &mut [f32]) {
        for x in buf {
            *x = self.tick(*x).0;
        }
    }

    /// Like [`crate::Stage::process`], and writes what the guard removes to `removed`
    /// ("Listen to what is removed"). `buf` gets the same output as `process` would give.
    /// `removed` must be at least as long as `buf`; extra samples are left alone.
    pub fn process_split(&mut self, buf: &mut [f32], removed: &mut [f32]) {
        let n = buf.len().min(removed.len());
        if !crate::all_finite(buf) {
            buf.fill(0.0);
            removed[..n].fill(0.0);
            self.reset_state();
            self.fault.get_or_insert(Fault::NonFiniteInput);
            return;
        }
        for (i, x) in buf.iter_mut().enumerate() {
            let (out, gone) = self.tick(*x);
            *x = out;
            if i < n {
                removed[i] = gone;
            }
        }
        if !crate::all_finite(buf) {
            buf.fill(0.0);
            removed[..n].fill(0.0);
            self.reset_state();
            self.fault.get_or_insert(Fault::NonFiniteOutput);
        }
    }

    fn reset_state(&mut self) {
        self.split_low.reset();
        self.split_high.reset();
        self.low_env = 0.0;
        self.high_env = 0.0;
        self.history.fill(FLOOR_DB);
        self.hist_pos = 0;
        self.delay.fill(0.0);
        self.pos = 0;
        for f in &mut self.guard {
            f.reset();
        }
        self.hold_left = 0;
        self.mix = 0.0;
        self.in_env = 0.0;
        self.out_env = 0.0;
        self.pops = 0;
    }

    fn latency_samples(&self) -> usize {
        self.delay.len()
    }
}

crate::guarded_stage!(PopGuard);
