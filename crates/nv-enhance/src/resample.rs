//! Windowed-sinc (Kaiser) resampling with a polyphase table, adapted from the resampler in
//! `nv-export` (same project, same licence). The difference: any range of output samples can be
//! computed on its own, and the result is the same as resampling the whole signal at once. That
//! lets chunks on different threads resample their own piece, and lets a resumed job continue in
//! the middle of a file.
//!
//! The kernel is symmetric around the exact position `o * in_rate / out_rate`, so there is no
//! delay: a round trip 44.1 -> 48 -> 44.1 kHz lines up sample for sample.

/// One direction of resampling, `in_rate` to `out_rate`.
pub(crate) struct Resampler {
    in_g: u64,
    out_g: u64,
    half_in: i64,
    taps: usize,
    table: Vec<f32>,
}

impl Resampler {
    pub(crate) fn new(in_rate: u32, out_rate: u32) -> Self {
        const HALF: f64 = 32.0; // zero crossings on each side at the lower rate
        const BETA: f64 = 9.0;
        let g = gcd(u64::from(in_rate), u64::from(out_rate));
        let in_g = u64::from(in_rate) / g;
        let out_g = u64::from(out_rate) / g;
        let ratio = f64::from(out_rate) / f64::from(in_rate);
        let scale = ratio.min(1.0);
        let fc = 0.5 * scale * 0.97;
        let half_in = (HALF / scale).ceil() as i64;
        let taps = (2 * half_in) as usize;
        let i0 = bessel_i0(BETA);
        let mut table = vec![0f32; out_g as usize * taps];
        let mut tmp = vec![0f64; taps];
        for ph in 0..out_g as usize {
            let frac = ph as f64 / out_g as f64;
            let mut sum = 0.0;
            for (j, t) in tmp.iter_mut().enumerate() {
                // Tap j sits at input index centre - half_in + 1 + j.
                let d = (1 - half_in + j as i64) as f64 - frac;
                let x = d / half_in as f64;
                let w = if x.abs() >= 1.0 {
                    0.0
                } else {
                    bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0
                };
                let s = if d == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * std::f64::consts::PI * fc * d).sin() / (std::f64::consts::PI * d)
                };
                *t = s * w;
                sum += *t;
            }
            for (r, t) in table[ph * taps..(ph + 1) * taps].iter_mut().zip(&tmp) {
                *r = (t / sum) as f32;
            }
        }
        Resampler {
            in_g,
            out_g,
            half_in,
            taps,
            table,
        }
    }

    /// Output samples for `frames` input samples, rounded up so nothing at the end is lost.
    pub(crate) fn out_len(&self, frames: u64) -> u64 {
        (frames * self.out_g).div_ceil(self.in_g)
    }

    fn centre(&self, o: u64) -> (i64, usize) {
        let num = o * self.in_g;
        ((num / self.out_g) as i64, (num % self.out_g) as usize)
    }

    /// The input samples `[first, end)` that outputs `[o0, o1)` need (`o1 > o0`).
    pub(crate) fn input_span(&self, o0: u64, o1: u64) -> (i64, i64) {
        let (c0, _) = self.centre(o0);
        let (c1, _) = self.centre(o1 - 1);
        (c0 - self.half_in + 1, c1 + self.half_in + 1)
    }

    /// How many outputs (from output 0) can be computed from the input samples before `end`.
    pub(crate) fn outputs_before(&self, end: i64) -> u64 {
        // centre(o) + half_in + 1 <= end  <=>  o * in_g < (end - half_in) * out_g
        let x = end - self.half_in;
        if x <= 0 {
            return 0;
        }
        (x as u64 * self.out_g).div_ceil(self.in_g)
    }

    /// The first output whose span starts at or after input sample `first`.
    pub(crate) fn first_output_from(&self, first: i64) -> u64 {
        // centre(o) - half_in + 1 >= first  <=>  floor(o * in_g / out_g) >= first + half_in - 1
        let c = (first + self.half_in - 1).max(0) as u64;
        (c * self.out_g).div_ceil(self.in_g)
    }

    /// Computes outputs `[o0, o1)` into `out` (appended). `input[i]` is input sample
    /// `first + i`; the slice must cover [`Resampler::input_span`]. Samples outside the signal
    /// must already be zero in `input`.
    pub(crate) fn run(&self, input: &[f32], first: i64, o0: u64, o1: u64, out: &mut Vec<f32>) {
        out.reserve((o1 - o0) as usize);
        for o in o0..o1 {
            let (c, ph) = self.centre(o);
            let row = &self.table[ph * self.taps..(ph + 1) * self.taps];
            let start = (c - self.half_in + 1 - first) as usize;
            let acc: f32 = row
                .iter()
                .zip(&input[start..start + self.taps])
                .map(|(w, x)| w * x)
                .sum();
            out.push(acc);
        }
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..60 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < 1e-14 * sum {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    fn padded(x: &[f32], first: i64, end: i64) -> Vec<f32> {
        (first..end)
            .map(|i| {
                if i >= 0 && (i as usize) < x.len() {
                    x[i as usize]
                } else {
                    0.0
                }
            })
            .collect()
    }

    fn whole(r: &Resampler, x: &[f32], n_out: u64) -> Vec<f32> {
        let (a, b) = r.input_span(0, n_out);
        let mut out = Vec::new();
        r.run(&padded(x, a, b), a, 0, n_out, &mut out);
        out
    }

    #[test]
    fn pieces_equal_the_whole() {
        let r = Resampler::new(44_100, 48_000);
        let x: Vec<f32> = (0..10_000)
            .map(|i| ((i * 7919) % 1000) as f32 / 1000.0 - 0.5)
            .collect();
        let n = r.out_len(x.len() as u64);
        let all = whole(&r, &x, n);
        let mut pieces = Vec::new();
        for (o0, o1) in [(0, 1234), (1234, 1235), (1235, 7000), (7000, n)] {
            let (a, b) = r.input_span(o0, o1);
            r.run(&padded(&x, a, b), a, o0, o1, &mut pieces);
        }
        assert_eq!(all, pieces);
    }

    #[test]
    fn round_trip_keeps_timing_and_level() {
        let up = Resampler::new(44_100, 48_000);
        let down = Resampler::new(48_000, 44_100);
        let x: Vec<f32> = (0..44_100)
            .map(|i| (2.0 * std::f32::consts::PI * 997.0 * i as f32 / 44_100.0).sin() * 0.5)
            .collect();
        let n48 = up.out_len(x.len() as u64);
        assert_eq!(n48, 48_000);
        let y = whole(&up, &x, n48);
        let z = whole(&down, &y, x.len() as u64);
        assert_eq!(z.len(), x.len());
        let err = x[200..44_000]
            .iter()
            .zip(&z[200..44_000])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 2e-3, "max error {err}");
    }

    #[test]
    fn outputs_before_is_tight() {
        for (a, b) in [(44_100, 48_000), (48_000, 44_100), (48_000, 16_000)] {
            let r = Resampler::new(a, b);
            for end in [0i64, 10, 100, 4_801, 96_000] {
                let n = r.outputs_before(end);
                if n > 0 {
                    assert!(r.input_span(n - 1, n).1 <= end);
                }
                assert!(r.input_span(n, n + 1).1 > end);
            }
        }
    }

    #[test]
    fn first_output_from_is_tight() {
        for (a, b) in [(44_100, 48_000), (48_000, 44_100), (16_000, 48_000)] {
            let r = Resampler::new(a, b);
            for first in [0i64, 1, 77, 48_000, 123_457] {
                let o = r.first_output_from(first);
                assert!(r.input_span(o, o + 1).0 >= first);
                if o > 0 {
                    assert!(r.input_span(o - 1, o).0 < first);
                }
            }
        }
    }
}
