//! Synthetic test signals and measurements (research 06, phase E2). There is no TTS, so the
//! "speech" is built from formant-filtered glottal pulse trains with syllable envelopes and a
//! few fricative noise bursts. Noise: pink noise, 50 Hz hum with harmonics, and reverb from
//! exponentially decaying noise (RT60 0.4 s).
#![allow(dead_code)]

use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use realfft::RealFftPlanner;

pub const SR: u32 = 48_000;

/// A small deterministic random generator (xorshift64*).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in [-1, 1).
    pub fn bipolar(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
    pub fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.unit()
    }
}

/// Klatt's digital resonator, normalised to unity gain at DC.
#[derive(Clone, Copy)]
struct Resonator {
    a: f64,
    b: f64,
    c: f64,
    y1: f64,
    y2: f64,
}

impl Resonator {
    fn new(freq: f64, bw: f64, sr: f64) -> Self {
        let mut r = Resonator {
            a: 0.0,
            b: 0.0,
            c: 0.0,
            y1: 0.0,
            y2: 0.0,
        };
        r.set(freq, bw, sr);
        r
    }
    fn set(&mut self, freq: f64, bw: f64, sr: f64) {
        let t = 1.0 / sr;
        self.c = -(-2.0 * PI * bw * t).exp();
        self.b = 2.0 * (-PI * bw * t).exp() * (2.0 * PI * freq * t).cos();
        self.a = 1.0 - self.b - self.c;
    }
    fn tick(&mut self, x: f64) -> f64 {
        let y = self.a * x + self.b * self.y1 + self.c * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Vowel formants (F1, F2, F3) in Hz.
const VOWELS: [(f64, f64, f64); 6] = [
    (730.0, 1090.0, 2440.0), // a
    (530.0, 1840.0, 2480.0), // e
    (270.0, 2290.0, 3010.0), // i
    (570.0, 840.0, 2410.0),  // o
    (300.0, 870.0, 2240.0),  // u
    (660.0, 1720.0, 2410.0), // ae
];

/// "Speech-like" mono audio at 48 kHz, made like a cascade formant synthesiser: a glottal
/// pulse train with jitter and shimmer, a glottal low-pass (-12 dB per octave), four formants
/// in series with glides between syllables and lip radiation (+6 dB per octave). Syllables last
/// 120 to 320 ms, some start with a fricative (high-passed noise 15 dB below the vowels), and
/// there are short gaps and longer phrase pauses. Peak -9 dBFS.
pub fn speech_like(seconds: f64, seed: u64) -> Vec<f32> {
    let sr = f64::from(SR);
    let n = (seconds * sr) as usize;
    let mut out = vec![0.0f64; n];
    let mut fric = vec![0.0f64; n];
    let mut rng = Rng::new(seed);
    let mut t = (0.15 * sr) as usize;
    let mut syllable = 0;
    let mut glottal = [Resonator::new(0.0, 100.0, sr); 2];
    let mut formants = [
        Resonator::new(500.0, 60.0, sr),
        Resonator::new(1500.0, 90.0, sr),
        Resonator::new(2500.0, 150.0, sr),
        Resonator::new(3500.0, 250.0, sr),
    ];
    let mut prev_v = VOWELS[0];
    let (mut rad_prev, mut hp_prev) = (0.0f64, 0.0f64);
    while t < n {
        let len = (rng.range(0.12, 0.32) * sr) as usize;
        let v = VOWELS[(rng.next_u64() % VOWELS.len() as u64) as usize];
        let f0_start = rng.range(95.0, 170.0);
        let f0_end = f0_start * rng.range(0.85, 1.15);
        let fric_len = if rng.unit() < 0.4 {
            (rng.range(0.04, 0.09) * sr) as usize
        } else {
            0
        };
        let mut next_pulse = 0usize;
        for i in 0..len {
            let idx = t + i;
            if idx >= n {
                break;
            }
            let x = i as f64 / len as f64;
            if i % 32 == 0 {
                // Formants glide from the previous vowel over the first 30 %.
                let g = (x / 0.3).min(1.0);
                let f = |a: f64, b: f64| a + (b - a) * g;
                formants[0].set(f(prev_v.0, v.0), 60.0, sr);
                formants[1].set(f(prev_v.1, v.1), 90.0, sr);
                formants[2].set(f(prev_v.2, v.2), 150.0, sr);
            }
            // Raised-cosine syllable envelope with a quicker attack.
            let env = if x < 0.15 {
                0.5 - 0.5 * (PI * x / 0.15).cos()
            } else {
                0.5 + 0.5 * (PI * (x - 0.15) / 0.85).cos()
            };
            // Glottal pulses with 1 % jitter and 1 dB shimmer.
            let pulse = if i >= next_pulse {
                let f0 = (f0_start + (f0_end - f0_start) * x) * (1.0 + 0.01 * rng.bipolar());
                next_pulse = i + (sr / f0) as usize;
                10f64.powf(0.05 * rng.bipolar())
            } else {
                0.0
            };
            let mut src = pulse;
            for g in &mut glottal {
                src = g.tick(src);
            }
            let mut voiced = src;
            for f in &mut formants {
                voiced = f.tick(voiced);
            }
            // Lip radiation: first difference.
            let radiated = voiced - rad_prev;
            rad_prev = voiced;
            out[idx] += radiated * env;
            if i < fric_len {
                // Fricative: high-passed noise with its own envelope.
                let w = rng.bipolar();
                let hp = w - hp_prev;
                hp_prev = w;
                fric[idx] += hp * (PI * i as f64 / fric_len as f64).sin();
            }
        }
        prev_v = v;
        t += len;
        syllable += 1;
        // Gaps between syllables, longer pauses between phrases.
        let gap = if syllable % 7 == 0 {
            rng.range(0.35, 0.6)
        } else {
            rng.range(0.02, 0.08)
        };
        t += (gap * sr) as usize;
    }
    // Fricatives 15 dB below the vowels (RMS over the samples where each sounds).
    let active_rms = |v: &[f64]| {
        let (e, k) = v
            .iter()
            .filter(|x| **x != 0.0)
            .fold((0.0, 0usize), |(e, k), x| (e + x * x, k + 1));
        if k == 0 { 0.0 } else { (e / k as f64).sqrt() }
    };
    let (rv, rf) = (active_rms(&out), active_rms(&fric));
    let g = if rf > 0.0 {
        rv / rf * 10f64.powf(-15.0 / 20.0)
    } else {
        0.0
    };
    for (o, f) in out.iter_mut().zip(&fric) {
        *o += f * g;
    }
    let peak = out.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let scale = if peak > 0.0 { 0.35 / peak } else { 0.0 };
    out.iter().map(|v| (v * scale) as f32).collect()
}

/// Pink noise (Paul Kellet's filter) with RMS 1.
pub fn pink_noise(n: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
        (0.0f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let mut v: Vec<f64> = (0..n)
        .map(|_| {
            let w = rng.bipolar();
            b0 = 0.99886 * b0 + w * 0.0555179;
            b1 = 0.99332 * b1 + w * 0.0750759;
            b2 = 0.96900 * b2 + w * 0.1538520;
            b3 = 0.86650 * b3 + w * 0.3104856;
            b4 = 0.55000 * b4 + w * 0.5329522;
            b5 = -0.7616 * b5 - w * 0.0168980;
            let p = b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362;
            b6 = w * 0.115926;
            p
        })
        .collect();
    normalise_rms(&mut v);
    v.into_iter().map(|x| x as f32).collect()
}

/// Mains hum at 50 Hz with odd and even harmonics, RMS 1.
pub fn hum(n: usize) -> Vec<f32> {
    let sr = f64::from(SR);
    let mut v: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / sr;
            (1..=8)
                .map(|h| (2.0 * PI * 50.0 * h as f64 * t + h as f64).sin() / h as f64)
                .sum()
        })
        .collect();
    normalise_rms(&mut v);
    v.into_iter().map(|x| x as f32).collect()
}

fn normalise_rms(v: &mut [f64]) {
    let rms = (v.iter().map(|x| x * x).sum::<f64>() / v.len().max(1) as f64).sqrt();
    if rms > 0.0 {
        for x in v.iter_mut() {
            *x /= rms;
        }
    }
}

/// Room reverb: the dry signal plus a tail of exponentially decaying noise with the given RT60,
/// scaled so the tail has `wet_db` of the dry energy. Same length as the input.
pub fn reverb(x: &[f32], rt60: f64, wet_db: f64, seed: u64) -> Vec<f32> {
    let sr = f64::from(SR);
    let m = (rt60 * sr) as usize;
    let mut rng = Rng::new(seed);
    // 60 dB down after rt60: amplitude exp(-6.91 t / rt60). Starts 5 ms after the direct sound.
    let pre = (0.005 * sr) as usize;
    let mut h: Vec<f64> = (0..m)
        .map(|i| {
            if i < pre {
                0.0
            } else {
                rng.bipolar() * (-6.91 * i as f64 / (rt60 * sr)).exp()
            }
        })
        .collect();
    let e: f64 = h.iter().map(|v| v * v).sum();
    let g = 10f64.powf(wet_db / 20.0) / e.sqrt();
    for v in &mut h {
        *v *= g;
    }
    let wet = fft_convolve(x, &h);
    x.iter().zip(&wet).map(|(&d, &w)| d + w as f32).collect()
}

/// Linear convolution truncated to `x.len()`.
fn fft_convolve(x: &[f32], h: &[f64]) -> Vec<f64> {
    let n = (x.len() + h.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let mut a = vec![0.0f64; n];
    for (d, &s) in a.iter_mut().zip(x) {
        *d = f64::from(s);
    }
    let mut b = vec![0.0f64; n];
    b[..h.len()].copy_from_slice(h);
    let mut fa = fwd.make_output_vec();
    let mut fb = fwd.make_output_vec();
    fwd.process(&mut a, &mut fa).unwrap();
    fwd.process(&mut b, &mut fb).unwrap();
    for (p, q) in fa.iter_mut().zip(&fb) {
        *p *= q;
    }
    let mut y = vec![0.0f64; n];
    inv.process(&mut fa, &mut y).unwrap();
    y.truncate(x.len());
    for v in &mut y {
        *v /= n as f64;
    }
    y
}

/// The noisy test take: reverberant speech plus pink noise and hum at the given SNR (dB,
/// against the dry speech). Returns (clean dry speech, noisy).
pub fn noisy_speech(seconds: f64, snr_db: f64, seed: u64) -> (Vec<f32>, Vec<f32>) {
    let clean = speech_like(seconds, seed);
    let n = clean.len();
    let wet = reverb(&clean, 0.4, -15.0, seed + 1);
    let pink = pink_noise(n, seed + 2);
    let mains = hum(n);
    let speech_rms = rms(&clean);
    let noise_rms = speech_rms * 10f64.powf(-snr_db / 20.0);
    let noisy = wet
        .iter()
        .zip(&pink)
        .zip(&mains)
        .map(|((&s, &p), &h)| s + (noise_rms * (0.9 * f64::from(p) + 0.43 * f64::from(h))) as f32)
        .collect();
    (clean, noisy)
}

pub fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Scale-invariant signal-to-distortion ratio in dB.
pub fn si_sdr(reference: &[f32], estimate: &[f32]) -> f64 {
    assert_eq!(reference.len(), estimate.len());
    let dot: f64 = reference
        .iter()
        .zip(estimate)
        .map(|(&r, &e)| f64::from(r) * f64::from(e))
        .sum();
    let rr: f64 = reference.iter().map(|&r| f64::from(r).powi(2)).sum();
    let alpha = dot / rr;
    let (mut target, mut noise) = (0.0, 0.0);
    for (&r, &e) in reference.iter().zip(estimate) {
        let t = alpha * f64::from(r);
        target += t * t;
        noise += (f64::from(e) - t).powi(2);
    }
    10.0 * (target / noise).log10()
}

/// The lag (in samples, within ±`max_lag`) at which `b` best matches `a`; 0 means aligned.
pub fn xcorr_lag(a: &[f32], b: &[f32], max_lag: i64) -> i64 {
    let n = a.len().min(b.len()) as i64;
    let mut best = (0i64, f64::MIN);
    for lag in -max_lag..=max_lag {
        let mut acc = 0.0f64;
        for i in 0..n {
            let j = i + lag;
            if j >= 0 && j < n {
                acc += f64::from(a[i as usize]) * f64::from(b[j as usize]);
            }
        }
        if acc > best.1 {
            best = (lag, acc);
        }
    }
    best.0
}

/// Energy ratio in dB of `a - b` against `a`.
pub fn diff_db(a: &[f32], b: &[f32]) -> f64 {
    assert_eq!(a.len(), b.len());
    let e: f64 = a.iter().map(|&v| f64::from(v).powi(2)).sum();
    let d: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
        .sum();
    if d == 0.0 {
        return f64::NEG_INFINITY;
    }
    10.0 * (d / e).log10()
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

/// One channel out of interleaved samples.
pub fn channel(x: &[f32], channels: usize, c: usize) -> Vec<f32> {
    x.iter().skip(c).step_by(channels).copied().collect()
}

pub enum Fmt {
    F32,
    I24,
    I16,
}

pub fn write_wav(path: &Path, rate: u32, channels: u16, samples: &[f32], fmt: Fmt) {
    let (bits, sample_format) = match fmt {
        Fmt::F32 => (32, hound::SampleFormat::Float),
        Fmt::I24 => (24, hound::SampleFormat::Int),
        Fmt::I16 => (16, hound::SampleFormat::Int),
    };
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate,
        bits_per_sample: bits,
        sample_format,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for &s in samples {
        match fmt {
            Fmt::F32 => w.write_sample(s).unwrap(),
            Fmt::I24 => w
                .write_sample((f64::from(s).clamp(-1.0, 1.0) * 8_388_607.0).round() as i32)
                .unwrap(),
            Fmt::I16 => w
                .write_sample((f64::from(s).clamp(-1.0, 1.0) * 32_767.0).round() as i16)
                .unwrap(),
        }
    }
    w.finalize().unwrap();
}

/// (rate, channels, interleaved samples as f32, decoded like the crate decodes them).
pub fn read_wav(path: &Path) -> (u32, u16, Vec<f32>) {
    let mut r = hound::WavReader::open(path).unwrap();
    let spec = r.spec();
    let v = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => r.samples::<f32>().map(Result::unwrap).collect(),
        (hound::SampleFormat::Int, 24) => r
            .samples::<i32>()
            .map(|s| s.unwrap() as f32 / 8_388_608.0)
            .collect(),
        (hound::SampleFormat::Int, 16) => r
            .samples::<i16>()
            .map(|s| s.unwrap() as f32 / 32_768.0)
            .collect(),
        other => panic!("unexpected format {other:?}"),
    };
    (spec.sample_rate, spec.channels, v)
}

/// A temporary folder under `std::env::temp_dir()` (honours `TMPDIR`), removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "nv-enhance-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    /// Names of the files in the folder, sorted.
    pub fn files(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
