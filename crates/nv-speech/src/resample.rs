//! A small streaming resampler (windowed sinc, polyphase table) for mono `f32`.
//!
//! Sample rates are whole numbers, so the ratio is rational: `out/in = L/M` after dividing by the
//! greatest common divisor. Output sample `k` sits at input position `k·M/L`, which has one of `L`
//! fractional phases; each phase has its own precomputed filter. 48 kHz to 16 kHz is `L = 1`,
//! `M = 3`: one filter, every third input position. The low-pass sits at 90 % of the lower
//! Nyquist frequency, with 16 zero crossings on each side and a Blackman window.

use std::f64::consts::PI;

/// Zero crossings of the sinc on each side of the centre.
const ZERO_CROSSINGS: f64 = 16.0;
/// Cut-off as a fraction of the lower of the two Nyquist frequencies.
const CUTOFF: f64 = 0.9;

/// Streaming sample-rate converter for one mono channel.
#[derive(Clone, Debug)]
pub struct Resampler {
    /// Output step numerator (`out / gcd`).
    l: u64,
    /// Input step (`in / gcd`).
    m: u64,
    /// Filter half length in input samples.
    half: i64,
    /// `l` phases of `2 * half` taps.
    table: Vec<f32>,
    /// Input not yet fully used; `buf[0]` is input sample `buf_start`.
    buf: Vec<f32>,
    buf_start: i64,
    /// Input samples pushed so far.
    consumed: u64,
    /// Index of the next output sample.
    next_out: u64,
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl Resampler {
    /// A converter from `in_rate` to `out_rate` (both in Hz, non-zero).
    pub fn new(in_rate: u32, out_rate: u32) -> Resampler {
        let (i, o) = (u64::from(in_rate.max(1)), u64::from(out_rate.max(1)));
        let g = gcd(i, o);
        let (l, m) = (o / g, i / g);
        if l == m {
            return Resampler {
                l: 1,
                m: 1,
                half: 0,
                table: Vec::new(),
                buf: Vec::new(),
                buf_start: 0,
                consumed: 0,
                next_out: 0,
            };
        }
        // Cut-off in cycles per input sample times two (1.0 = input Nyquist).
        let fc = (l as f64 / m as f64).min(1.0) * CUTOFF;
        let half = (ZERO_CROSSINGS / fc).ceil() as i64;
        let taps = (2 * half) as usize;
        let mut table = vec![0.0f32; l as usize * taps];
        for p in 0..l as usize {
            let frac = p as f64 / l as f64;
            let row = &mut table[p * taps..(p + 1) * taps];
            let mut sum = 0.0f64;
            let mut tmp = vec![0.0f64; taps];
            for (j, v) in tmp.iter_mut().enumerate() {
                // Tap j reads input base - half + 1 + j; its distance from x = base + frac is t.
                let t = frac + half as f64 - 1.0 - j as f64;
                let x = fc * t;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                let w = t / half as f64; // -1 ..= 1
                let win = if w.abs() >= 1.0 {
                    0.0
                } else {
                    let a = PI * (w + 1.0); // 0 ..= 2π across the window
                    0.42 - 0.5 * a.cos() + 0.08 * (2.0 * a).cos()
                };
                *v = fc * sinc * win;
                sum += *v;
            }
            for (dst, v) in row.iter_mut().zip(tmp) {
                *dst = (v / sum) as f32;
            }
        }
        Resampler {
            l,
            m,
            half,
            table,
            buf: Vec::new(),
            buf_start: 0,
            consumed: 0,
            next_out: 0,
        }
    }

    /// True when the rates are equal and samples pass through untouched.
    pub fn is_passthrough(&self) -> bool {
        self.l == self.m
    }

    /// Output samples for `n_in` input samples: `ceil(n_in · out / in)`.
    pub fn output_len(&self, n_in: u64) -> u64 {
        (n_in * self.l).div_ceil(self.m)
    }

    fn sample(&self, i: i64) -> f32 {
        let k = i - self.buf_start;
        if k < 0 || k as usize >= self.buf.len() {
            0.0
        } else {
            self.buf[k as usize]
        }
    }

    fn one(&self, k: u64) -> f32 {
        let pos = k * self.m;
        let base = (pos / self.l) as i64;
        let phase = (pos % self.l) as usize;
        let taps = (2 * self.half) as usize;
        let row = &self.table[phase * taps..(phase + 1) * taps];
        let first = base - self.half + 1;
        let lo = first - self.buf_start;
        if lo >= 0 && (lo as usize) + taps <= self.buf.len() {
            let s = &self.buf[lo as usize..lo as usize + taps];
            s.iter().zip(row).map(|(a, b)| a * b).sum()
        } else {
            row.iter()
                .enumerate()
                .map(|(j, c)| self.sample(first + j as i64) * c)
                .sum()
        }
    }

    /// Feeds `input` and appends every output sample that is complete to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_passthrough() {
            out.extend_from_slice(input);
            self.consumed += input.len() as u64;
            return;
        }
        self.buf.extend_from_slice(input);
        self.consumed += input.len() as u64;
        loop {
            let base = (self.next_out * self.m / self.l) as i64;
            if base + self.half >= self.consumed as i64 {
                break;
            }
            out.push(self.one(self.next_out));
            self.next_out += 1;
        }
        // Drop input no later output can reach.
        let first_needed = (self.next_out * self.m / self.l) as i64 - self.half + 1;
        let drop = (first_needed - self.buf_start).clamp(0, self.buf.len() as i64);
        if drop > 0 {
            self.buf.drain(..drop as usize);
            self.buf_start += drop;
        }
    }

    /// Flushes the tail (treating input past the end as silence) so the total output length is
    /// [`Resampler::output_len`] of everything pushed.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        if self.is_passthrough() {
            return;
        }
        let total = self.output_len(self.consumed);
        while self.next_out < total {
            out.push(self.one(self.next_out));
            self.next_out += 1;
        }
        self.buf.clear();
    }

    /// Converts a whole buffer in one go.
    pub fn convert(samples: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
        let mut r = Resampler::new(in_rate, out_rate);
        let mut out = Vec::with_capacity(r.output_len(samples.len() as u64) as usize);
        r.process(samples, &mut out);
        r.finish(&mut out);
        out
    }
}
