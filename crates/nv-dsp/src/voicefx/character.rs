//! The character blocks of the voice effect (research 08, section 2.1): ring modulation, a
//! feedback comb, an oversampled saturator and bit and rate reduction. All have latency 0.

use crate::biquad::{BUTTERWORTH4_Q, Biquad};
use crate::time_coef;

/// Smoothing of the voice effect's continuous values.
pub(crate) const SMOOTH_MS: f32 = 20.0;

/// A value that glides to its target (one pole).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Smooth {
    pub(crate) current: f32,
    pub(crate) target: f32,
    coef: f32,
}

impl Smooth {
    pub(crate) fn new(value: f32, ms: f32, sample_rate: f32) -> Self {
        Self {
            current: value,
            target: value,
            coef: time_coef(ms, sample_rate),
        }
    }

    /// True when the value is 0 and stays there.
    #[inline]
    pub(crate) fn is_zero(&self) -> bool {
        self.current == 0.0 && self.target == 0.0
    }

    #[inline]
    pub(crate) fn next(&mut self) -> f32 {
        if self.current != self.target {
            self.current = self.target + (self.current - self.target) * self.coef;
            if (self.current - self.target).abs() < 1.0e-6 {
                self.current = self.target;
            }
        }
        self.current
    }

    pub(crate) fn settle(&mut self) {
        self.current = self.target;
    }
}

/// Ring modulation: the voice times a sine. `mix` 1 is the full effect.
#[derive(Debug, Clone)]
pub(crate) struct RingMod {
    phase: f32,
    pub(crate) freq: Smooth,
    pub(crate) mix: Smooth,
    inv_rate: f32,
}

impl RingMod {
    pub(crate) fn new(sample_rate: f32) -> Self {
        Self {
            phase: 0.0,
            freq: Smooth::new(50.0, SMOOTH_MS, sample_rate),
            mix: Smooth::new(0.0, SMOOTH_MS, sample_rate),
            inv_rate: 1.0 / sample_rate,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.phase = 0.0;
        self.freq.settle();
        self.mix.settle();
    }

    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        if self.mix.is_zero() {
            return x;
        }
        let m = self.mix.next();
        self.phase += self.freq.next() * self.inv_rate;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        let carrier = (std::f32::consts::TAU * self.phase).sin();
        x * (1.0 - m + m * carrier)
    }
}

/// A feedback comb: `y = x + g * y[n - d]`, scaled so the average power stays the same.
#[derive(Debug, Clone)]
pub(crate) struct Comb {
    line: Vec<f32>,
    mask: usize,
    pos: usize,
    pub(crate) delay: Smooth,
    pub(crate) feedback: Smooth,
    /// The line holds sound: cleared when the comb is turned off, so it never comes back.
    used: bool,
}

impl Comb {
    /// The longest comb delay.
    pub(crate) const MAX_MS: f32 = 30.0;

    pub(crate) fn new(sample_rate: f32) -> Self {
        let len = ((Self::MAX_MS * 0.001 * sample_rate) as usize + 4).next_power_of_two();
        Self {
            line: vec![0.0; len],
            mask: len - 1,
            pos: 0,
            delay: Smooth::new(240.0, 50.0, sample_rate),
            feedback: Smooth::new(0.0, SMOOTH_MS, sample_rate),
            used: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.line.fill(0.0);
        self.used = false;
        self.pos = 0;
        self.delay.settle();
        self.feedback.settle();
    }

    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        if self.feedback.is_zero() {
            if self.used {
                self.reset();
            }
            return x;
        }
        self.used = true;
        let g = self.feedback.next();
        let d = self.delay.next().clamp(1.0, (self.mask - 2) as f32);
        let back = read_linear(&self.line, self.mask, self.pos, d);
        let y = x + g * back;
        self.line[self.pos] = y;
        self.pos = (self.pos + 1) & self.mask;
        y * (1.0 - g * g).sqrt()
    }
}

/// Reads `delay` samples behind `pos` (the next write position), linearly interpolated.
#[inline]
pub(crate) fn read_linear(line: &[f32], mask: usize, pos: usize, delay: f32) -> f32 {
    let di = delay as usize;
    let f = delay - di as f32;
    let a = line[(pos + line.len() - di) & mask];
    let b = line[(pos + line.len() - di - 1) & mask];
    a + f * (b - a)
}

/// Soft saturation (tanh) at twice the sample rate, so the harmonics alias far less.
#[derive(Debug, Clone)]
pub(crate) struct Saturator {
    up: [Biquad; 2],
    down: [Biquad; 2],
    pub(crate) drive: Smooth,
}

impl Saturator {
    /// Drive at 100 %, in dB.
    pub(crate) const MAX_DRIVE_DB: f32 = 30.0;

    pub(crate) fn new(sample_rate: f32) -> Self {
        let lp = |q| Biquad::lowpass(0.45 * sample_rate, q, 2.0 * sample_rate);
        Self {
            up: [lp(BUTTERWORTH4_Q[0]), lp(BUTTERWORTH4_Q[1])],
            down: [lp(BUTTERWORTH4_Q[0]), lp(BUTTERWORTH4_Q[1])],
            drive: Smooth::new(0.0, SMOOTH_MS, sample_rate),
        }
    }

    pub(crate) fn reset(&mut self) {
        for b in self.up.iter_mut().chain(self.down.iter_mut()) {
            b.reset();
        }
        self.drive.settle();
    }

    #[inline]
    fn shape(x: f32, g: f32, k: f32) -> f32 {
        (g * x).tanh() * k
    }

    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        if self.drive.is_zero() {
            return x;
        }
        let d = self.drive.next();
        let g = crate::db_to_lin(d * Self::MAX_DRIVE_DB);
        // Small signals come out a little louder, loud ones are held: the preset's output trim
        // evens the loudness out.
        let k = 1.0 / g.sqrt();
        let [u0, u1] = &mut self.up;
        let a = u1.tick(u0.tick(2.0 * x));
        let b = u1.tick(u0.tick(0.0));
        let [d0, d1] = &mut self.down;
        let y = d1.tick(d0.tick(Self::shape(a, g, k)));
        let _ = d1.tick(d0.tick(Self::shape(b, g, k)));
        y
    }
}

/// Bit reduction and a lower sample rate (sample and hold).
#[derive(Debug, Clone)]
pub(crate) struct Crusher {
    /// Quantisation steps per unit, 0 for off.
    pub(crate) steps: f32,
    /// Hold rate as a fraction of the sample rate, 1 or more for off.
    pub(crate) rate: f32,
    acc: f32,
    held: f32,
}

impl Crusher {
    pub(crate) fn new() -> Self {
        Self {
            steps: 0.0,
            rate: 1.0,
            acc: 1.0,
            held: 0.0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.acc = 1.0;
        self.held = 0.0;
    }

    pub(crate) fn active(&self) -> bool {
        self.steps > 0.0 || self.rate < 1.0
    }

    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        let mut y = x;
        if self.rate < 1.0 {
            self.acc += self.rate;
            if self.acc >= 1.0 {
                self.acc -= 1.0;
                self.held = y;
            }
            y = self.held;
        }
        if self.steps > 0.0 {
            y = (y * self.steps).round() / self.steps;
        }
        y
    }
}
