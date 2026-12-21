//! Synthetic test signals and measurements shared by the tests.
#![allow(dead_code)]

use std::f64::consts::PI;

pub fn db_to_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Mono sine with peak `peak_db` dBFS.
pub fn sine(freq: f64, peak_db: f64, sample_rate: u32, seconds: f64) -> Vec<f32> {
    let n = (seconds * f64::from(sample_rate)).round() as usize;
    let a = db_to_lin(peak_db);
    (0..n)
        .map(|i| (a * (2.0 * PI * freq * i as f64 / f64::from(sample_rate)).sin()) as f32)
        .collect()
}

/// Deterministic white noise, uniform in [-amp, amp].
pub fn white_noise(amp: f32, n: usize, seed: u32) -> Vec<f32> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((s >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * amp
        })
        .collect()
}

/// Interleaves equal-length channels.
pub fn interleave(channels: &[&[f32]]) -> Vec<f32> {
    let n = channels[0].len();
    let mut out = Vec::with_capacity(n * channels.len());
    for i in 0..n {
        for c in channels {
            out.push(c[i]);
        }
    }
    out
}

pub fn rms_db(x: &[f32]) -> f64 {
    let ms = x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len() as f64;
    10.0 * ms.log10()
}

pub fn peak_db(x: &[f32]) -> f64 {
    let p = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    20.0 * f64::from(p).log10()
}

/// Feeds `x` through `f` in blocks of `block` samples (odd sizes catch framing bugs).
pub fn in_blocks(x: &mut [f32], block: usize, mut f: impl FnMut(&mut [f32])) {
    for chunk in x.chunks_mut(block) {
        f(chunk);
    }
}
