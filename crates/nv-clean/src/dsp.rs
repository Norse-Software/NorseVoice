//! Internal offline DSP primitives (FFT, biquad filters, spectral flatness, periodicity).

use std::f64::consts::PI;

/// Second-order IIR biquad filter in transposed direct form II (`f64` internal state).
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

/// Q values for a 4th-order Butterworth cascade (24 dB/octave).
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

    fn prepare(freq: f32, q: f32, sample_rate: f32) -> (f64, f64, f64) {
        let clamped_f = if freq.is_finite() {
            f64::from(freq.clamp(1.0, 0.45 * sample_rate))
        } else {
            1000.0
        };
        let w0 = 2.0 * PI * clamped_f / f64::from(sample_rate);
        let (sin, cos) = w0.sin_cos();
        let q = if q.is_finite() { q.max(0.1) } else { 0.707 };
        (sin, cos, sin / (2.0 * f64::from(q)))
    }

    pub(crate) fn lowpass(freq: f32, q: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(freq, q, sample_rate);
        Self::from_raw(
            [(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        )
    }

    pub(crate) fn highpass(freq: f32, q: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(freq, q, sample_rate);
        Self::from_raw(
            [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0],
            [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
        )
    }

    pub(crate) fn peaking(center: f32, q: f32, gain_db: f32, sample_rate: f32) -> Self {
        let (_, cos, alpha) = Self::prepare(center, q, sample_rate);
        let a = 10f64.powf(f64::from(gain_db.clamp(-48.0, 48.0)) / 40.0);
        Self::from_raw(
            [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
            [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
        )
    }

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

    #[inline]
    pub(crate) fn tick(&mut self, x: f32) -> f32 {
        let x = f64::from(x);
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if self.z1.abs() < 1.0e-30 {
            self.z1 = 0.0;
        }
        if self.z2.abs() < 1.0e-30 {
            self.z2 = 0.0;
        }
        y as f32
    }
}

/// Downmixes interleaved samples to mono by averaging channels per frame.
pub(crate) fn downmix_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    if ch == 1 {
        return samples.to_vec();
    }
    let inv = 1.0 / ch as f32;
    samples
        .chunks_exact(ch)
        .map(|frame| frame.iter().copied().sum::<f32>() * inv)
        .collect()
}

/// Builds a periodic Hann window of length `n`.
pub(crate) fn hann_window(n: usize) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    (0..n)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f64 / n as f64).cos()))
        .collect()
}

/// Computes a one-sided power spectrum (`n / 2 + 1` bins) of a real windowed frame.
///
/// `frame.len()` and `window.len()` must equal `n`, where `n` is a power of two >= 2.
pub(crate) fn power_spectrum(frame: &[f32], window: &[f64]) -> Vec<f64> {
    let n = frame.len();
    debug_assert!(n.is_power_of_two() && n >= 2);
    debug_assert_eq!(n, window.len());

    let mut re = vec![0.0f64; n];
    let mut im = vec![0.0f64; n];
    let win_energy: f64 = window.iter().map(|&w| w * w).sum::<f64>().max(1.0e-30);
    for ((r, &x), &w) in re.iter_mut().zip(frame).zip(window) {
        *r = f64::from(x) * w;
    }

    fft_in_place(&mut re, &mut im);

    let bins = n / 2 + 1;
    let scale = 1.0 / (win_energy * n as f64);
    let mut power = Vec::with_capacity(bins);
    for k in 0..bins {
        let mag2 = re[k] * re[k] + im[k] * im[k];
        // Double non-DC, non-Nyquist bins for one-sided power conservation.
        let factor = if k == 0 || k == n / 2 { 1.0 } else { 2.0 };
        power.push(mag2 * factor * scale);
    }
    power
}

/// Iterative radix-2 Cooley-Tukey FFT in place. `re.len()` must be a power of two.
fn fft_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert_eq!(n, im.len());
    debug_assert!(n.is_power_of_two());

    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        let angle_step = -2.0 * PI / len as f64;
        let (w_step_im, w_step_re) = angle_step.sin_cos();
        for start in (0..n).step_by(len) {
            let mut w_re = 1.0f64;
            let mut w_im = 0.0f64;
            for k in 0..half {
                let i1 = start + k;
                let i2 = i1 + half;
                let t_re = w_re * re[i2] - w_im * im[i2];
                let t_im = w_re * im[i2] + w_im * re[i2];
                re[i2] = re[i1] - t_re;
                im[i2] = im[i1] - t_im;
                re[i1] += t_re;
                im[i1] += t_im;
                let next_re = w_re * w_step_re - w_im * w_step_im;
                w_im = w_re * w_step_im + w_im * w_step_re;
                w_re = next_re;
            }
        }
        len <<= 1;
    }
}

/// Spectral flatness (geometric mean / arithmetic mean) in `[0.0, 1.0]` over `[low_hz, high_hz]`.
pub(crate) fn spectral_flatness(
    power: &[f64],
    fft_size: usize,
    sample_rate: u32,
    low_hz: f32,
    high_hz: f32,
) -> f32 {
    let hz_per_bin = f64::from(sample_rate) / fft_size as f64;
    let k_lo = ((f64::from(low_hz) / hz_per_bin).ceil() as usize).clamp(1, power.len() - 1);
    let k_hi = ((f64::from(high_hz) / hz_per_bin).floor() as usize).clamp(k_lo, power.len() - 1);
    let slice = &power[k_lo..=k_hi];
    if slice.is_empty() {
        return 0.0;
    }
    let eps = 1.0e-24;
    let mut sum_log = 0.0f64;
    let mut sum_lin = 0.0f64;
    for &p in slice {
        let v = p.max(eps);
        sum_log += v.ln();
        sum_lin += v;
    }
    let n = slice.len() as f64;
    let arith = sum_lin / n;
    if arith <= eps * 10.0 {
        return 0.0;
    }
    let geom = (sum_log / n).exp();
    (geom / arith).clamp(0.0, 1.0) as f32
}

/// Fraction of spectral power above `split_hz` in `[0.0, 1.0]`.
pub(crate) fn high_band_ratio(
    power: &[f64],
    fft_size: usize,
    sample_rate: u32,
    split_hz: f32,
) -> f32 {
    let hz_per_bin = f64::from(sample_rate) / fft_size as f64;
    let split_bin = ((f64::from(split_hz) / hz_per_bin).round() as usize).clamp(1, power.len() - 1);
    let total: f64 = power.iter().skip(1).sum();
    if total <= 1.0e-24 {
        return 0.0;
    }
    let hi: f64 = power[split_bin..].iter().sum();
    (hi / total).clamp(0.0, 1.0) as f32
}

/// Maximum normalized autocorrelation in the human pitch lag range (`70..=400 Hz`), in `[0.0, 1.0]`.
pub(crate) fn voiced_periodicity(frame: &[f32], sample_rate: u32) -> f32 {
    let n = frame.len();
    if n < 16 {
        return 0.0;
    }
    let min_lag = ((f64::from(sample_rate) / 400.0).floor() as usize).max(2);
    let max_lag = ((f64::from(sample_rate) / 70.0).ceil() as usize).min(n / 2);
    if min_lag >= max_lag {
        return 0.0;
    }

    let mean = frame.iter().map(|&x| f64::from(x)).sum::<f64>() / n as f64;
    let centered: Vec<f64> = frame.iter().map(|&x| f64::from(x) - mean).collect();

    let mut prefix_sq = Vec::with_capacity(n + 1);
    prefix_sq.push(0.0f64);
    for &x in &centered {
        prefix_sq.push(prefix_sq.last().copied().unwrap_or(0.0) + x * x);
    }
    let total_e = prefix_sq[n];
    if total_e <= 1.0e-18 {
        return 0.0;
    }

    let mut best = 0.0f64;
    for lag in min_lag..=max_lag {
        let len = n - lag;
        let e1 = prefix_sq[len];
        let e2 = prefix_sq[n] - prefix_sq[lag];
        let denom = (e1 * e2).sqrt();
        if denom <= 1.0e-18 {
            continue;
        }
        let dot: f64 = centered[..len]
            .iter()
            .zip(&centered[lag..])
            .map(|(&a, &b)| a * b)
            .sum();
        let r = (dot / denom).clamp(0.0, 1.0);
        if r > best {
            best = r;
        }
    }
    best as f32
}

/// One-pole exponential time constant coefficient for `ms` at `sample_rate`.
pub(crate) fn time_coef(ms: f32, sample_rate: f32) -> f32 {
    let samples = ms * 0.001 * sample_rate;
    if samples <= 1.0e-3 {
        0.0
    } else {
        (-1.0 / samples).exp()
    }
}

/// Applies a zero-phase (forward + backward) 2nd-order Butterworth high-pass filter
/// (total 24 dB/octave) to `buf`.
pub(crate) fn zero_phase_highpass_24db(buf: &mut [f32], freq_hz: f32, sample_rate: f32) {
    if buf.is_empty() {
        return;
    }
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let mut fwd = Biquad::highpass(freq_hz, q, sample_rate);
    for x in buf.iter_mut() {
        *x = fwd.tick(*x);
    }
    let mut bwd = Biquad::highpass(freq_hz, q, sample_rate);
    for x in buf.iter_mut().rev() {
        *x = bwd.tick(*x);
    }
}
