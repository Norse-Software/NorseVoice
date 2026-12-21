//! Noise gate with hysteresis and hold. It turns the signal down by `range_db` when closed,
//! it never cuts it off (plan, section 6.2: 10 dB down, not all the way off).

use crate::{Fault, db_to_lin, guarded_stage, time_coef};
use serde::{Deserialize, Serialize};

/// Parameters for [`Gate`]. Levels are sample peak in dBFS (peak envelope).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateParams {
    /// The gate opens when the envelope rises above this.
    pub threshold_db: f32,
    /// The gate closes only when the envelope falls below `threshold_db - hysteresis_db`.
    pub hysteresis_db: f32,
    /// How much a closed gate turns the signal down, in dB (positive number).
    pub range_db: f32,
    /// Time to open, in ms.
    pub attack_ms: f32,
    /// How long the gate stays open after the envelope fell below the close level, in ms.
    pub hold_ms: f32,
    /// Time to close, in ms.
    pub release_ms: f32,
}

impl Default for GateParams {
    fn default() -> Self {
        Self {
            threshold_db: -50.0,
            hysteresis_db: 6.0,
            range_db: 10.0,
            attack_ms: 1.0,
            hold_ms: 100.0,
            release_ms: 150.0,
        }
    }
}

/// Noise gate for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct Gate {
    sample_rate: f32,
    params: GateParams,
    // Derived.
    open_lin: f32,
    close_lin: f32,
    floor: f32,
    attack: f32,
    release: f32,
    hold_samples: u32,
    env_release: f32,
    // State.
    env: f32,
    open: bool,
    hold_left: u32,
    gain: f32,
    fault: Option<Fault>,
}

impl Gate {
    /// Release of the peak envelope that drives the open/close decision.
    const ENV_RELEASE_MS: f32 = 20.0;

    pub fn new(sample_rate: u32, params: GateParams) -> Self {
        let mut gate = Self {
            sample_rate: sample_rate as f32,
            params,
            open_lin: 0.0,
            close_lin: 0.0,
            floor: 0.0,
            attack: 0.0,
            release: 0.0,
            hold_samples: 0,
            env_release: time_coef(Self::ENV_RELEASE_MS, sample_rate as f32),
            env: 0.0,
            open: false,
            hold_left: 0,
            gain: 0.0,
            fault: None,
        };
        gate.derive();
        gate.gain = gate.floor;
        gate
    }

    pub fn params(&self) -> GateParams {
        self.params
    }

    pub fn set_params(&mut self, params: GateParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    /// Whether the gate is open right now (for tests and a UI lamp).
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// How much the gate turns the signal down right now, in dB (0 or negative).
    pub fn reduction_db(&self) -> f32 {
        crate::lin_to_db(self.gain).min(0.0)
    }

    fn derive(&mut self) {
        let p = &self.params;
        self.open_lin = db_to_lin(p.threshold_db);
        self.close_lin = db_to_lin(p.threshold_db - p.hysteresis_db.max(0.0));
        self.floor = db_to_lin(-p.range_db.max(0.0));
        self.attack = time_coef(p.attack_ms, self.sample_rate);
        self.release = time_coef(p.release_ms, self.sample_rate);
        self.hold_samples = (p.hold_ms.max(0.0) * 0.001 * self.sample_rate) as u32;
    }

    fn run(&mut self, buf: &mut [f32]) {
        for x in buf {
            let a = x.abs();
            self.env = if a > self.env {
                a
            } else {
                a + (self.env - a) * self.env_release
            };
            if self.open {
                if self.env >= self.close_lin {
                    self.hold_left = self.hold_samples;
                } else if self.hold_left > 0 {
                    self.hold_left -= 1;
                } else {
                    self.open = false;
                }
            } else if self.env > self.open_lin {
                self.open = true;
                self.hold_left = self.hold_samples;
            }
            let (target, coef) = if self.open {
                (1.0, self.attack)
            } else {
                (self.floor, self.release)
            };
            self.gain = target + (self.gain - target) * coef;
            *x *= self.gain;
        }
    }

    fn reset_state(&mut self) {
        self.env = 0.0;
        self.open = false;
        self.hold_left = 0;
        self.gain = self.floor;
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(Gate);
