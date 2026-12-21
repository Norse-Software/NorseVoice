//! De-esser: a split-band compressor on a band about one octave wide around `freq_hz`
//! (research 05, section 5.6).
//!
//! * The band is a 0 dB band-pass; `x - band` is exactly the matching notch, so
//!   `out = x + (g - 1) * band` turns down only the band and gives back the input unchanged when
//!   nothing is too sharp (`g = 1`).
//! * The detector compares the band with the whole signal (both RMS), so the threshold is
//!   relative: a bright voice is not turned down all the time, and the de-esser works the same
//!   at any input level. A band quieter than −50 dBFS is never touched, and the whole-signal
//!   reference never counts as quieter than −60 dBFS, so the onset of a tone is not mistaken
//!   for an "s".
//! * "Listen to what is removed" ([`DeEsser::process_split`]) gives `in - out`, the part that is
//!   taken away. It is a second output: the processed signal is the same with or without it.

use crate::biquad::Biquad;
use crate::{Fault, db_to_lin, guarded_stage, time_coef};
use serde::{Deserialize, Serialize};

/// Q of a band one octave wide.
const OCTAVE_Q: f32 = std::f32::consts::SQRT_2;
/// Above this threshold overshoot, each dB over gives this much reduction (4:1).
const SLOPE: f32 = 0.75;
/// The band is never turned down when it is quieter than this (dBFS RMS).
const FLOOR_DB: f32 = -50.0;
/// Mean square of −60 dBFS, added to the whole-signal detector: the reference never falls
/// below a quiet room, so the first few samples of a tone (when both detectors are near zero
/// and the onset click is mostly treble) do not look sibilant.
const REFERENCE_FLOOR_MS: f32 = 1.0e-6;

/// Parameters for [`DeEsser`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeEsserParams {
    /// Centre of the band in Hz.
    pub freq_hz: f32,
    /// Level of the band relative to the whole signal (dB, RMS) above which it is turned down.
    pub threshold_db: f32,
    /// The most the band is turned down, in dB (positive number).
    pub max_reduction_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
}

impl Default for DeEsserParams {
    fn default() -> Self {
        Self {
            freq_hz: 6500.0,
            threshold_db: -12.0,
            max_reduction_db: 6.0,
            attack_ms: 1.0,
            release_ms: 60.0,
        }
    }
}

/// De-esser for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct DeEsser {
    sample_rate: f32,
    params: DeEsserParams,
    band: Biquad,
    attack: f32,
    release: f32,
    detector: f32,
    band_ms: f32,
    full_ms: f32,
    reduction_db: f32,
    fault: Option<Fault>,
}

impl DeEsser {
    const RMS_MS: f32 = 5.0;

    pub fn new(sample_rate: u32, params: DeEsserParams) -> Self {
        let sr = sample_rate as f32;
        let mut d = Self {
            sample_rate: sr,
            params,
            band: Biquad::bandpass(params.freq_hz, OCTAVE_Q, sr),
            attack: 0.0,
            release: 0.0,
            detector: time_coef(Self::RMS_MS, sr),
            band_ms: 0.0,
            full_ms: 0.0,
            reduction_db: 0.0,
            fault: None,
        };
        d.derive();
        d
    }

    pub fn params(&self) -> DeEsserParams {
        self.params
    }

    pub fn set_params(&mut self, params: DeEsserParams) {
        if params != self.params {
            self.params = params;
            self.band.set_coefs(&Biquad::bandpass(
                params.freq_hz,
                OCTAVE_Q,
                self.sample_rate,
            ));
            self.derive();
        }
    }

    /// Current reduction of the band in dB (0 or negative).
    pub fn reduction_db(&self) -> f32 {
        self.reduction_db
    }

    fn derive(&mut self) {
        self.attack = time_coef(self.params.attack_ms, self.sample_rate);
        self.release = time_coef(self.params.release_ms, self.sample_rate);
    }

    /// One sample; returns what is taken away (`in - out`).
    #[inline]
    fn tick(&mut self, x: &mut f32) -> f32 {
        let band = self.band.tick(*x);
        let c = self.detector;
        self.band_ms = band * band + (self.band_ms - band * band) * c;
        self.full_ms = *x * *x + (self.full_ms - *x * *x) * c;
        let target = if self.band_ms > 1.0e-12 {
            let band_db = 10.0 * self.band_ms.log10();
            let rel_db = band_db - 10.0 * (self.full_ms + REFERENCE_FLOOR_MS).log10();
            let over = rel_db - self.params.threshold_db;
            if band_db > FLOOR_DB && over > 0.0 {
                -(over * SLOPE).min(self.params.max_reduction_db.max(0.0))
            } else {
                0.0
            }
        } else {
            0.0
        };
        let coef = if target < self.reduction_db {
            self.attack
        } else {
            self.release
        };
        self.reduction_db = target + (self.reduction_db - target) * coef;
        if self.reduction_db > -1.0e-4 {
            self.reduction_db = 0.0;
        }
        if self.reduction_db < 0.0 {
            let gone = (1.0 - db_to_lin(self.reduction_db)) * band;
            *x -= gone;
            gone
        } else {
            0.0
        }
    }

    fn run(&mut self, buf: &mut [f32]) {
        for x in buf {
            self.tick(x);
        }
    }

    /// Like [`crate::Stage::process`], and writes what the de-esser removes (`in - out`) to
    /// `removed`, for "Listen to what is removed". `buf` gets exactly what `process` would give.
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
            let gone = self.tick(x);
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
        self.band.reset();
        self.band_ms = 0.0;
        self.full_ms = 0.0;
        self.reduction_db = 0.0;
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(DeEsser);
