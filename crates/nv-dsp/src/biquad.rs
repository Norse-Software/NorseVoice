//! A second-order IIR filter (transposed direct form II, f64 inside).
//!
//! Coefficients follow the RBJ Audio EQ Cookbook, the same formulas PipeWire's `bq_highpass`
//! uses, so a session high-pass sounds like the D7 studio's. Shelves use the cookbook's shelf
//! slope S = 1 (the steepest slope without a bump).

use std::f64::consts::PI;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

/// Q values of the two sections of a 4th order Butterworth filter (24 dB/octave).
pub(crate) const BUTTERWORTH4_Q: [f32; 2] = [0.541_196_1, 1.306_563];

impl Biquad {
    fn from_raw(b: [f64; 3], a: [f64; 3]) -> Self {
        Self {
            b0: b[0] / a[0],
            b1: b[1] / a[0],
            b2: b[2] / a[0],
            a1: a[1] / a[0],
            a2: a[2] / a[0],
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Clamps a corner frequency to a range the formulas handle at this sample rate.
    fn clamp_freq(freq: f32, sample_rate: f32) -> f64 {
        let f = if freq.is_finite() { freq } else { 1000.0 };
        f64::from(f.clamp(1.0, 0.45 * sample_rate))
    }

    /// `(sin w0, cos w0, alpha)` for a corner frequency and a Q.
    fn prepare(freq: f32, q: f32, sample_rate: f32) -> (f64, f64, f64) {
        let w0 = 2.0 * PI * Self::clamp_freq(freq, sample_rate) / f64::from(sample_rate);
        let (sin, cos) = w0.sin_cos();
        let q = if q.is_finite() { q.max(0.1) } else { 0.707 };
        (sin, cos, sin / (2.0 * f64::from(q)))
    }

    pub(crate) fn highpass(freq: f32, q: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(freq, q, sample_rate);
        Self::from_raw(
            [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        )
    }

    /// First-order high-pass (6 dB/octave), whose phase stays in [0, +90°] so parallel summing
    /// with the dry signal never cancels.
    pub(crate) fn highpass_first_order(freq: f32, sample_rate: f32) -> Self {
        let w0 = 2.0 * PI * Self::clamp_freq(freq, sample_rate) / f64::from(sample_rate);
        let k = (w0 * 0.5).tan();
        Self::from_raw([1.0, -1.0, 0.0], [1.0 + k, k - 1.0, 0.0])
    }

    pub(crate) fn lowpass(freq: f32, q: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(freq, q, sample_rate);
        Self::from_raw(
            [(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        )
    }

    /// Band-pass with 0 dB gain at the centre. `x - bandpass(x)` is exactly the matching notch,
    /// which the de-esser relies on.
    pub(crate) fn bandpass(center: f32, q: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(center, q, sample_rate);
        Self::from_raw([alpha, 0.0, -alpha], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
    }

    /// Bell (peaking) filter: `gain_db` at `center`, exactly (the cookbook pre-warps `w0`).
    pub(crate) fn peaking(center: f32, q: f32, gain_db: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(center, q, sample_rate);
        let a = Self::amp(gain_db);
        Self::from_raw(
            [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
            [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
        )
    }

    /// Low shelf: `gain_db` at DC, half of it (in dB) at `freq`.
    pub(crate) fn low_shelf(freq: f32, gain_db: f32, sample_rate: f32) -> Self {
        let (sin, cos, _) = Self::prepare(freq, 0.707, sample_rate);
        let a = Self::amp(gain_db);
        let beta = 2.0 * a.sqrt() * Self::shelf_alpha(sin, a);
        Self::from_raw(
            [
                a * ((a + 1.0) - (a - 1.0) * cos + beta),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - beta),
            ],
            [
                (a + 1.0) + (a - 1.0) * cos + beta,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - beta,
            ],
        )
    }

    /// High shelf: `gain_db` at the Nyquist frequency, half of it (in dB) at `freq`.
    pub(crate) fn high_shelf(freq: f32, gain_db: f32, sample_rate: f32) -> Self {
        let (sin, cos, _) = Self::prepare(freq, 0.707, sample_rate);
        let a = Self::amp(gain_db);
        let beta = 2.0 * a.sqrt() * Self::shelf_alpha(sin, a);
        Self::from_raw(
            [
                a * ((a + 1.0) + (a - 1.0) * cos + beta),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - beta),
            ],
            [
                (a + 1.0) - (a - 1.0) * cos + beta,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - beta,
            ],
        )
    }

    /// `10^(gain/40)`, the cookbook's `A`.
    fn amp(gain_db: f32) -> f64 {
        let g = if gain_db.is_finite() {
            gain_db.clamp(-48.0, 48.0)
        } else {
            0.0
        };
        10f64.powf(f64::from(g) / 40.0)
    }

    /// The cookbook's shelf alpha for slope S = 1.
    fn shelf_alpha(sin: f64, a: f64) -> f64 {
        const S: f64 = 1.0;
        sin / 2.0 * ((a + 1.0 / a) * (1.0 / S - 1.0) + 2.0).sqrt()
    }

    /// Magnitude response in dB at `freq` (for the curve in the Advanced view).
    pub(crate) fn response_db(&self, freq: f32, sample_rate: f32) -> f32 {
        let w = 2.0 * PI * f64::from(freq) / f64::from(sample_rate);
        let (s1, c1) = w.sin_cos();
        let (s2, c2) = (2.0 * w).sin_cos();
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = -(self.b1 * s1 + self.b2 * s2);
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = -(self.a1 * s1 + self.a2 * s2);
        let num = num_re * num_re + num_im * num_im;
        let den = (den_re * den_re + den_im * den_im).max(1.0e-30);
        (10.0 * (num / den).max(1.0e-30).log10()) as f32
    }

    /// New coefficients, same state (no click when a parameter moves).
    pub(crate) fn set_coefs(&mut self, other: &Self) {
        self.b0 = other.b0;
        self.b1 = other.b1;
        self.b2 = other.b2;
        self.a1 = other.a1;
        self.a2 = other.a2;
    }

    pub(crate) fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        let x = f64::from(x);
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        // Flush denormals so a long silence never slows the CPU down.
        if self.z1.abs() < 1.0e-30 {
            self.z1 = 0.0;
        }
        if self.z2.abs() < 1.0e-30 {
            self.z2 = 0.0;
        }
        y as f32
    }
}
