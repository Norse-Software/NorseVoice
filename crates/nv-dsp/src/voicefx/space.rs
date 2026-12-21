//! The room blocks of the voice effect (research 08, section 2.1): an echo with filtered
//! feedback and an eight-line feedback delay network (FDN) for the reverb. Both return only the
//! wet signal; the direct sound has latency 0.

use super::character::{SMOOTH_MS, Smooth, read_linear};
use crate::biquad::Biquad;

/// Echo: a delay line of up to [`Echo::MAX_MS`] with feedback through a band-pass, so the
/// repeats get darker and thinner like a real echo.
#[derive(Debug, Clone)]
pub(crate) struct Echo {
    line: Vec<f32>,
    mask: usize,
    pos: usize,
    pub(crate) delay: Smooth,
    pub(crate) feedback: Smooth,
    low: Biquad,
    high: Biquad,
}

impl Echo {
    pub(crate) const MAX_MS: f32 = 2000.0;

    pub(crate) fn new(sample_rate: f32) -> Self {
        let len = ((Self::MAX_MS * 0.001 * sample_rate) as usize + 4).next_power_of_two();
        Self {
            line: vec![0.0; len],
            mask: len - 1,
            pos: 0,
            // Delay changes glide over about 0.2 s, like tape, instead of clicking.
            delay: Smooth::new(0.3 * sample_rate, 200.0, sample_rate),
            feedback: Smooth::new(0.0, SMOOTH_MS, sample_rate),
            low: Biquad::highpass_first_order(200.0, sample_rate),
            high: Biquad::lowpass(4500.0, std::f32::consts::FRAC_1_SQRT_2, sample_rate),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.line.fill(0.0);
        self.pos = 0;
        self.delay.settle();
        self.feedback.settle();
        self.low.reset();
        self.high.reset();
    }

    /// The echoes of `x` (without `x` itself).
    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        let d = self.delay.next().clamp(1.0, (self.mask - 2) as f32);
        let y = read_linear(&self.line, self.mask, self.pos, d);
        let back = self.high.tick(self.low.tick(y));
        self.line[self.pos] = x + self.feedback.next() * back;
        self.pos = (self.pos + 1) & self.mask;
        y
    }
}

/// One delay line of the reverb.
#[derive(Debug, Clone)]
struct Line {
    buf: Vec<f32>,
    pos: usize,
    gain: f32,
    damp: f32,
}

impl Line {
    #[inline]
    fn read(&self) -> f32 {
        self.buf[self.pos]
    }

    #[inline]
    fn write(&mut self, v: f32) {
        self.buf[self.pos] = v;
        self.pos += 1;
        if self.pos == self.buf.len() {
            self.pos = 0;
        }
    }
}

/// A Schroeder all-pass for the diffusion in front of the network.
#[derive(Debug, Clone)]
struct AllPass {
    buf: Vec<f32>,
    pos: usize,
}

impl AllPass {
    const G: f32 = 0.6;

    #[inline]
    fn tick(&mut self, x: f32) -> f32 {
        let d = self.buf[self.pos];
        let v = x + Self::G * d;
        self.buf[self.pos] = v;
        self.pos += 1;
        if self.pos == self.buf.len() {
            self.pos = 0;
        }
        d - Self::G * v
    }
}

/// Reverb: pre-delay, two all-passes and eight delay lines mixed by a Hadamard matrix, each with
/// a damping low-pass and a gain for the decay time.
#[derive(Debug, Clone)]
pub(crate) struct Reverb {
    sample_rate: f32,
    lines: [Line; 8],
    diffusers: [AllPass; 2],
    predelay: Vec<f32>,
    pre_pos: usize,
    pre_len: usize,
    damp_coef: f32,
}

impl Reverb {
    /// Line lengths in ms: no two share a factor that would line up their echoes.
    const LINES_MS: [f32; 8] = [31.1, 37.3, 41.9, 47.3, 53.9, 59.3, 67.1, 73.7];
    const DIFFUSERS_MS: [f32; 2] = [5.3, 1.9];
    pub(crate) const MAX_PREDELAY_MS: f32 = 200.0;
    const DAMP_HZ: f32 = 5000.0;

    pub(crate) fn new(sample_rate: f32) -> Self {
        let samples = |ms: f32| ((ms * 0.001 * sample_rate).round() as usize).max(1);
        let lines = Self::LINES_MS.map(|ms| Line {
            buf: vec![0.0; samples(ms)],
            pos: 0,
            gain: 0.0,
            damp: 0.0,
        });
        let diffusers = Self::DIFFUSERS_MS.map(|ms| AllPass {
            buf: vec![0.0; samples(ms)],
            pos: 0,
        });
        let mut r = Self {
            sample_rate,
            lines,
            diffusers,
            predelay: vec![0.0; samples(Self::MAX_PREDELAY_MS) + 1],
            pre_pos: 0,
            pre_len: 0,
            damp_coef: (-std::f32::consts::TAU * Self::DAMP_HZ / sample_rate).exp(),
        };
        r.set(0.5, 20.0);
        r
    }

    /// Size 0 to 1 (decay 0.4 to 4 s) and pre-delay in ms.
    pub(crate) fn set(&mut self, size: f32, predelay_ms: f32) {
        let rt60 = 0.4 + 3.6 * size.clamp(0.0, 1.0);
        for l in &mut self.lines {
            let secs = l.buf.len() as f32 / self.sample_rate;
            l.gain = 10f32.powf(-3.0 * secs / rt60);
        }
        let max = self.predelay.len() - 1;
        self.pre_len = ((predelay_ms.max(0.0) * 0.001 * self.sample_rate) as usize).min(max);
    }

    pub(crate) fn reset(&mut self) {
        for l in &mut self.lines {
            l.buf.fill(0.0);
            l.pos = 0;
            l.damp = 0.0;
        }
        for d in &mut self.diffusers {
            d.buf.fill(0.0);
            d.pos = 0;
        }
        self.predelay.fill(0.0);
        self.pre_pos = 0;
    }

    /// The reverb of `x` (without `x` itself).
    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        let n = self.predelay.len();
        self.predelay[self.pre_pos] = x;
        let pre = self.predelay[(self.pre_pos + n - self.pre_len) % n];
        self.pre_pos = (self.pre_pos + 1) % n;
        let mut u = pre;
        for d in &mut self.diffusers {
            u = d.tick(u);
        }
        let mut v = [0.0f32; 8];
        for (o, l) in v.iter_mut().zip(&self.lines) {
            *o = l.read();
        }
        let out = (v[0] - v[1] + v[2] - v[3] + v[4] - v[5] + v[6] - v[7]) * 0.35;
        hadamard8(&mut v);
        let c = self.damp_coef;
        for (i, (l, o)) in self.lines.iter_mut().zip(v).enumerate() {
            l.damp = o * l.gain * (1.0 - c) + l.damp * c;
            let sign = if i % 2 == 0 { 0.5 } else { -0.5 };
            l.write(l.damp + sign * u);
            if l.damp.abs() < 1.0e-20 {
                l.damp = 0.0;
            }
        }
        out
    }
}

/// The 8 by 8 Hadamard transform, scaled to keep the energy (orthonormal).
#[inline]
fn hadamard8(v: &mut [f32; 8]) {
    let mut h = 1;
    while h < 8 {
        let mut i = 0;
        while i < 8 {
            for j in i..i + h {
                let (a, b) = (v[j], v[j + h]);
                v[j] = a + b;
                v[j + h] = a - b;
            }
            i += 2 * h;
        }
        h *= 2;
    }
    let s = 1.0 / 8f32.sqrt();
    for x in v.iter_mut() {
        *x *= s;
    }
}
