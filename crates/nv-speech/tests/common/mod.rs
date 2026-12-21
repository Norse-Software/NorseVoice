//! Shared helpers: synthetic voice-like signals, fake words and temporary folders.
#![allow(dead_code)]

use nv_speech::Word;
use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

pub const RATE: u32 = 16_000;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A folder under the system temp folder, removed on drop.
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(name: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nv-speech-test-{name}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// xorshift noise in -1..1.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32
    }
}

/// Gain of a simple resonance at `f` for a formant at `fc` with bandwidth `bw`.
fn formant(f: f64, fc: f64, bw: f64) -> f64 {
    1.0 / (1.0 + ((f - fc) / bw).powi(2))
}

/// A vowel-like sound: harmonics of `f0` shaped by formants at 700 and 1200 Hz (an "a"), with
/// peak level about `amp`.
pub fn vowel(f0: f64, seconds: f64, amp: f32) -> Vec<f32> {
    let n = (seconds * f64::from(RATE)).round() as usize;
    let mut harmonics = Vec::new();
    let mut k = 1.0;
    while k * f0 < 4000.0 {
        let f = k * f0;
        let g = formant(f, 700.0, 130.0) + 0.7 * formant(f, 1200.0, 150.0) + 0.05;
        harmonics.push((f, g));
        k += 1.0;
    }
    let norm: f64 = harmonics.iter().map(|h| h.1).sum();
    (0..n)
        .map(|i| {
            let t = i as f64 / f64::from(RATE);
            let s: f64 = harmonics
                .iter()
                .map(|(f, g)| g * (2.0 * PI * f * t).sin())
                .sum();
            (s / norm) as f32 * amp
        })
        .collect()
}

/// White noise at RMS `rms`.
pub fn noise(seconds: f64, rms: f32, seed: u64) -> Vec<f32> {
    let n = (seconds * f64::from(RATE)).round() as usize;
    let mut r = Rng(seed | 1);
    // Uniform noise in -1..1 has RMS 1/sqrt(3).
    let k = rms * 3.0f32.sqrt();
    (0..n).map(|_| r.next() * k).collect()
}

pub fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// Writes `src` into `dst` from `at` seconds on (adding).
pub fn mix_at(dst: &mut [f32], src: &[f32], at: f64) {
    let start = (at * f64::from(RATE)).round() as usize;
    for (i, s) in src.iter().enumerate() {
        if let Some(d) = dst.get_mut(start + i) {
            *d += s;
        }
    }
}

/// A word as the recogniser would give it (raw times also as start/end).
pub fn word(id: u32, text: &str, start: f64, end: f64) -> Word {
    Word {
        id,
        text: text.to_owned(),
        start,
        end,
        raw_start: start,
        raw_end: end,
        p: 0.9,
        segment: 0,
        filler: false,
        low: false,
    }
}
