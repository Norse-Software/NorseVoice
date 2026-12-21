//! Gain (input gain, fader) and pan. Changes are smoothed over about 10 ms, so a moving fader
//! never clicks.

use crate::{Fault, db_to_lin, guarded_stage, time_coef};

/// Smoothing time for gain and pan changes.
const SMOOTH_MS: f32 = 10.0;

/// Smoothed gain for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct Gain {
    gain_db: f32,
    target: f32,
    current: f32,
    coef: f32,
    fault: Option<Fault>,
}

impl Gain {
    pub fn new(sample_rate: u32, gain_db: f32) -> Self {
        let lin = db_to_lin(gain_db);
        Self {
            gain_db,
            target: lin,
            current: lin,
            coef: time_coef(SMOOTH_MS, sample_rate as f32),
            fault: None,
        }
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    pub fn set_gain_db(&mut self, gain_db: f32) {
        self.gain_db = gain_db;
        self.target = db_to_lin(gain_db);
    }

    fn run(&mut self, buf: &mut [f32]) {
        if self.current == self.target {
            if self.current != 1.0 {
                for x in buf {
                    *x *= self.current;
                }
            }
            return;
        }
        for x in buf {
            self.current = smooth(self.current, self.target, self.coef);
            *x *= self.current;
        }
    }

    fn reset_state(&mut self) {
        self.current = self.target;
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(Gain);

#[inline]
fn smooth(current: f32, target: f32, coef: f32) -> f32 {
    let next = target + (current - target) * coef;
    // Snap the last tiny step so the fast path above is reached.
    if (next - target).abs() <= 1.0e-6 * target.abs().max(1.0e-3) {
        target
    } else {
        next
    }
}

/// Fader and pan: takes one processed mono channel to an interleaved stereo bus.
///
/// Pan uses the constant-power law: in the middle each side gets −3 dB, so a voice keeps its
/// loudness wherever it is panned. Latency 0.
#[derive(Debug, Clone)]
pub struct GainPan {
    gain_db: f32,
    pan: f32,
    coef: f32,
    target: [f32; 2],
    current: [f32; 2],
    fault: Option<Fault>,
}

impl GainPan {
    /// `pan` is −1.0 (left) to 1.0 (right).
    pub fn new(sample_rate: u32, gain_db: f32, pan: f32) -> Self {
        let mut g = Self {
            gain_db,
            pan: 0.0,
            coef: time_coef(SMOOTH_MS, sample_rate as f32),
            target: [0.0; 2],
            current: [0.0; 2],
            fault: None,
        };
        g.set(gain_db, pan);
        g.current = g.target;
        g
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    pub fn pan(&self) -> f32 {
        self.pan
    }

    pub fn set(&mut self, gain_db: f32, pan: f32) {
        self.gain_db = gain_db;
        self.pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let theta = (self.pan + 1.0) * std::f32::consts::FRAC_PI_4;
        let g = db_to_lin(gain_db);
        self.target = [g * theta.cos(), g * theta.sin()];
    }

    /// Writes `mono` to `stereo` (interleaved L/R, `2 * mono.len()` samples).
    pub fn process_into(&mut self, mono: &[f32], stereo: &mut [f32]) {
        self.run(mono, stereo, false);
    }

    /// Adds `mono` to the stereo bus `stereo` (interleaved L/R, `2 * mono.len()` samples).
    pub fn mix_into(&mut self, mono: &[f32], stereo: &mut [f32]) {
        self.run(mono, stereo, true);
    }

    /// The first fault since [`GainPan::clear_fault`]: a block with NaN or infinity is
    /// left out of the bus (written as silence by `process_into`).
    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }

    pub fn clear_fault(&mut self) {
        self.fault = None;
    }

    fn run(&mut self, mono: &[f32], stereo: &mut [f32], add: bool) {
        let n = mono.len().min(stereo.len() / 2);
        let stereo = &mut stereo[..2 * n];
        if !crate::all_finite(&mono[..n]) {
            self.fault.get_or_insert(Fault::NonFiniteInput);
            if !add {
                stereo.fill(0.0);
            }
            return;
        }
        for (x, out) in mono.iter().zip(stereo.as_chunks_mut::<2>().0) {
            self.current[0] = smooth(self.current[0], self.target[0], self.coef);
            self.current[1] = smooth(self.current[1], self.target[1], self.coef);
            let l = x * self.current[0];
            let r = x * self.current[1];
            if add {
                out[0] += l;
                out[1] += r;
            } else {
                out[0] = l;
                out[1] = r;
            }
        }
    }
}
