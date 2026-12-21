//! Body (our bass enhancer) and Shine (our exciter). Our own names and our own simple designs
//! (research 05, section 5.1; D17.18 and D17.29).
//!
//! * **Body** takes a band around `freq_hz` (60–160 Hz), adds it back (a warm lift of up to
//!   +6 dB at the centre) and adds soft even harmonics of that band an octave up, so the lift is
//!   heard on small speakers too.
//! * **Shine** takes everything above `freq_hz` (3–12 kHz), saturates it gently (small signals
//!   pass straight, louder ones get harmonics), high-passes the result again and adds it back:
//!   up to about +4.6 dB of bright, airy top at 100 %.
//!
//! The amount is smoothed over about 20 ms, so moving it never clicks. At 0 % (once the
//! smoothing has reached 0) a stage returns at once: the output is the input, bit for bit.

use crate::biquad::Biquad;
use crate::{Fault, guarded_stage, time_coef};
use serde::{Deserialize, Serialize};

/// Smoothing time of the amount.
const AMOUNT_MS: f32 = 20.0;
const BUTTERWORTH_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Smoothed amount, 0 to 1.
#[derive(Debug, Clone, Copy)]
struct Amount {
    target: f32,
    current: f32,
    coef: f32,
}

impl Amount {
    fn new(pct: f32, sample_rate: f32) -> Self {
        let a = fraction(pct);
        Self {
            target: a,
            current: a,
            coef: time_coef(AMOUNT_MS, sample_rate),
        }
    }

    /// True when the stage does nothing (and may skip the block).
    fn idle(&self) -> bool {
        self.current == 0.0 && self.target == 0.0
    }

    #[inline]
    fn next(&mut self) -> f32 {
        if self.current != self.target {
            self.current = self.target + (self.current - self.target) * self.coef;
            if (self.current - self.target).abs() < 1.0e-6 {
                self.current = self.target;
            }
        }
        self.current
    }
}

fn fraction(pct: f32) -> f32 {
    if pct.is_finite() {
        (pct / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Parameters for [`Body`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BodyParams {
    /// 0 to 100 %.
    pub amount_pct: f32,
    /// Centre of the low band in Hz.
    pub freq_hz: f32,
}

impl Default for BodyParams {
    fn default() -> Self {
        Self {
            amount_pct: 20.0,
            freq_hz: 100.0,
        }
    }
}

/// Body, the bass enhancer, for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct Body {
    sample_rate: f32,
    params: BodyParams,
    amount: Amount,
    band: Biquad,
    harmonics_hp: Biquad,
    fault: Option<Fault>,
}

impl Body {
    /// Width of the low band.
    const Q: f32 = 0.8;
    /// Level of the even harmonics relative to the band.
    const HARMONICS: f32 = 0.5;

    pub fn new(sample_rate: u32, params: BodyParams) -> Self {
        let sr = sample_rate as f32;
        let mut b = Self {
            sample_rate: sr,
            params,
            amount: Amount::new(params.amount_pct, sr),
            band: Biquad::bandpass(params.freq_hz, Self::Q, sr),
            harmonics_hp: Biquad::highpass(params.freq_hz * 1.5, BUTTERWORTH_Q, sr),
            fault: None,
        };
        b.derive();
        b
    }

    pub fn params(&self) -> BodyParams {
        self.params
    }

    pub fn set_params(&mut self, params: BodyParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    fn derive(&mut self) {
        let (f, sr) = (self.params.freq_hz, self.sample_rate);
        self.amount.target = fraction(self.params.amount_pct);
        self.band.set_coefs(&Biquad::bandpass(f, Self::Q, sr));
        self.harmonics_hp
            .set_coefs(&Biquad::highpass(f * 1.5, BUTTERWORTH_Q, sr));
    }

    fn run(&mut self, buf: &mut [f32]) {
        if self.amount.idle() {
            return;
        }
        for x in buf {
            let a = self.amount.next();
            let band = self.band.tick(*x);
            // b·|b| is a soft square: its first new tone is the octave (even harmonic).
            let even = self.harmonics_hp.tick(2.0 * band * band.abs());
            *x += a * (band + Self::HARMONICS * even);
        }
        if self.amount.idle() {
            self.reset_state();
        }
    }

    fn reset_state(&mut self) {
        self.band.reset();
        self.harmonics_hp.reset();
        self.amount.current = self.amount.target;
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(Body);

/// Parameters for [`Shine`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShineParams {
    /// 0 to 100 %.
    pub amount_pct: f32,
    /// Where the top that is excited starts, in Hz.
    pub freq_hz: f32,
}

impl Default for ShineParams {
    fn default() -> Self {
        Self {
            amount_pct: 20.0,
            freq_hz: 6000.0,
        }
    }
}

/// Shine, the exciter, for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct Shine {
    sample_rate: f32,
    params: ShineParams,
    amount: Amount,
    pre: Biquad,
    post: Biquad,
    fault: Option<Fault>,
}

impl Shine {
    /// Drive of the saturator.
    const DRIVE: f32 = 3.0;
    /// Level of what is added at 100 %.
    const MIX: f32 = 0.7;

    pub fn new(sample_rate: u32, params: ShineParams) -> Self {
        let sr = sample_rate as f32;
        let mut s = Self {
            sample_rate: sr,
            params,
            amount: Amount::new(params.amount_pct, sr),
            pre: Biquad::highpass_first_order(params.freq_hz, sr),
            post: Biquad::highpass(params.freq_hz, BUTTERWORTH_Q, sr),
            fault: None,
        };
        s.derive();
        s
    }

    pub fn params(&self) -> ShineParams {
        self.params
    }

    pub fn set_params(&mut self, params: ShineParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    fn derive(&mut self) {
        let (f, sr) = (self.params.freq_hz, self.sample_rate);
        self.amount.target = fraction(self.params.amount_pct);
        self.pre.set_coefs(&Biquad::highpass_first_order(f, sr));
        self.post.set_coefs(&Biquad::highpass(f, BUTTERWORTH_Q, sr));
    }

    fn run(&mut self, buf: &mut [f32]) {
        if self.amount.idle() {
            return;
        }
        for x in buf {
            let a = self.amount.next();
            let top = self.pre.tick(*x);
            // Odd harmonics from the soft clip, even ones from h·|h|; both tiny for quiet input.
            // Filter only the nonlinear residual with `post` so the linear top path keeps <= 90°
            // phase shift and never cancels against `*x`.
            let sat = (Self::DRIVE * top).tanh() / Self::DRIVE + 0.5 * top * top.abs();
            let harmonics = self.post.tick(sat - top);
            *x += a * Self::MIX * (top + harmonics);
        }
        if self.amount.idle() {
            self.reset_state();
        }
    }

    fn reset_state(&mut self) {
        self.pre.reset();
        self.post.reset();
        self.amount.current = self.amount.target;
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(Shine);
