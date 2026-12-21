//! Compressor: RMS detector, soft knee, attack/release on the gain, optional automatic makeup.

use crate::{Fault, db_to_lin, guarded_stage, time_coef};
use serde::{Deserialize, Serialize};

/// Parameters for [`Compressor`]. Levels are RMS in dBFS.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressorParams {
    pub threshold_db: f32,
    /// Ratio, 1.0 or more (1.0 does nothing).
    pub ratio: f32,
    /// Width of the soft knee in dB (0 is a hard knee).
    pub knee_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    /// Automatic makeup gain: half of the reduction a 0 dBFS RMS signal would get.
    pub auto_makeup: bool,
    /// Makeup gain in dB when `auto_makeup` is off.
    pub makeup_db: f32,
}

impl Default for CompressorParams {
    /// The plan's "Podcast" compressor: 3:1 at −20 dB, attack 10 ms, release 120 ms, auto makeup.
    fn default() -> Self {
        Self {
            threshold_db: -20.0,
            ratio: 3.0,
            knee_db: 6.0,
            attack_ms: 10.0,
            release_ms: 120.0,
            auto_makeup: true,
            makeup_db: 0.0,
        }
    }
}

impl CompressorParams {
    /// Static curve: output level for an input level (both dB), without makeup.
    pub fn curve(&self, level_db: f32) -> f32 {
        let t = self.threshold_db;
        let r = self.ratio.max(1.0);
        let w = self.knee_db.max(0.0);
        let over = level_db - t;
        if 2.0 * over < -w {
            level_db
        } else if 2.0 * over <= w {
            let k = over + w / 2.0;
            level_db + (1.0 / r - 1.0) * k * k / (2.0 * w)
        } else {
            t + over / r
        }
    }

    /// The makeup gain in dB that is applied.
    pub fn makeup(&self) -> f32 {
        if self.auto_makeup {
            -0.5 * self.curve_reduction(0.0)
        } else {
            self.makeup_db
        }
    }

    fn curve_reduction(&self, level_db: f32) -> f32 {
        self.curve(level_db) - level_db
    }
}

/// Compressor for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct Compressor {
    sample_rate: f32,
    params: CompressorParams,
    attack: f32,
    release: f32,
    detector: f32,
    makeup_db: f32,
    // State.
    mean_square: f32,
    reduction_db: f32,
    fault: Option<Fault>,
}

impl Compressor {
    /// Time constant of the RMS detector.
    const RMS_MS: f32 = 10.0;

    pub fn new(sample_rate: u32, params: CompressorParams) -> Self {
        let sr = sample_rate as f32;
        let mut c = Self {
            sample_rate: sr,
            params,
            attack: 0.0,
            release: 0.0,
            detector: time_coef(Self::RMS_MS, sr),
            makeup_db: 0.0,
            mean_square: 0.0,
            reduction_db: 0.0,
            fault: None,
        };
        c.derive();
        c
    }

    pub fn params(&self) -> CompressorParams {
        self.params
    }

    pub fn set_params(&mut self, params: CompressorParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    /// Current gain reduction in dB (0 or negative), for a meter.
    pub fn reduction_db(&self) -> f32 {
        self.reduction_db
    }

    fn derive(&mut self) {
        self.attack = time_coef(self.params.attack_ms, self.sample_rate);
        self.release = time_coef(self.params.release_ms, self.sample_rate);
        self.makeup_db = self.params.makeup();
    }

    fn run(&mut self, buf: &mut [f32]) {
        for x in buf {
            self.mean_square = *x * *x + (self.mean_square - *x * *x) * self.detector;
            let level_db = if self.mean_square > 1.0e-12 {
                10.0 * self.mean_square.log10()
            } else {
                -120.0
            };
            let target = self.params.curve_reduction(level_db);
            let coef = if target < self.reduction_db {
                self.attack
            } else {
                self.release
            };
            self.reduction_db = target + (self.reduction_db - target) * coef;
            *x *= db_to_lin(self.reduction_db + self.makeup_db);
        }
    }

    fn reset_state(&mut self) {
        self.mean_square = 0.0;
        self.reduction_db = 0.0;
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(Compressor);
