//! Measurements for a metallic or ringing colour on a voice, by comparing a processed signal with
//! the dry one. Both must be 48 kHz mono and lined up (the reported latency already removed).
//!
//! | Number | Finds | Does not find |
//! |---|---|---|
//! | `echo_db`, `echo_ms` | a second copy of the voice at a fixed delay | copies whose delay follows the pitch |
//! | `ripple_db` | fast ups and downs across frequency in the average response | anything that changes over time |
//! | `hnr_low`, `hnr_high` | a pitch-following comb: the voice gets more periodic than it was | whether that sounds bad; noise removed between harmonics raises it too |
//! | `valley_db` | deeper gaps between harmonics (same cause, seen in the spectrum) | the same |
//! | `flutter_db` | band gains that jump from frame to frame, gate chatter | constant colour |
//! | `pause_db` | pauses lower or higher against the speech | what the noise sounds like |
//! | `lag` | the processed copy is early or late | |
#![allow(dead_code)]

use std::f64::consts::PI;

const SR: f64 = 48_000.0;
type C = (f64, f64);

/// In-place FFT, power-of-two length. `inverse` is not scaled.
pub fn fft(buf: &mut [C], inverse: bool) {
    let n = buf.len();
    assert!(n.is_power_of_two());
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if i < j {
            buf.swap(i, j);
        }
    }
    let sign = if inverse { 2.0 } else { -2.0 };
    let mut len = 2;
    while len <= n {
        let tw: Vec<C> = (0..len / 2)
            .map(|k| {
                let a = sign * PI * k as f64 / len as f64;
                (a.cos(), a.sin())
            })
            .collect();
        for block in buf.chunks_mut(len) {
            let (a, b) = block.split_at_mut(len / 2);
            for ((x, y), w) in a.iter_mut().zip(b).zip(&tw) {
                let v = (y.0 * w.0 - y.1 * w.1, y.0 * w.1 + y.1 * w.0);
                *y = (x.0 - v.0, x.1 - v.1);
                *x = (x.0 + v.0, x.1 + v.1);
            }
        }
        len <<= 1;
    }
}

fn hann(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * (i as f64 + 0.5) / n as f64).cos())
        .collect()
}

/// Spectrum of `x[at..at + win.len()]`, windowed and zero-padded to `nfft`.
fn spectrum(x: &[f32], at: usize, win: &[f64], nfft: usize) -> Vec<C> {
    let mut b = vec![(0.0, 0.0); nfft];
    for (i, w) in win.iter().enumerate() {
        b[i].0 = f64::from(x[at + i]) * w;
    }
    fft(&mut b, false);
    b
}

fn power(c: C) -> f64 {
    c.0 * c.0 + c.1 * c.1
}

fn db(p: f64) -> f64 {
    10.0 * p.max(1e-30).log10()
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[derive(Debug, Clone, Copy)]
pub struct Colour {
    /// Delay of the strongest copy against the dry signal, in samples. 0 is right.
    pub lag: i64,
    /// The strongest other copy more than 2.5 ms from it: level against it, and distance.
    pub echo_db: f64,
    pub echo_ms: f64,
    pub ripple_db: f64,
    /// Change of the harmonics-to-noise ratio in voiced frames, 100 Hz-1 kHz and 1-6 kHz.
    pub hnr_low: f64,
    pub hnr_high: f64,
    /// Change of the depth of the gaps between harmonics, 300 Hz-4 kHz.
    pub valley_db: f64,
    pub flutter_db: f64,
    /// Change of the pause level against the speech level.
    pub pause_db: f64,
}

pub fn measure(dry: &[f32], out: &[f32]) -> Colour {
    let n = dry.len().min(out.len());
    let (dry, out) = (&dry[..n], &out[..n]);
    let (lag, echo_db, echo_ms, ripple_db) = fixed_copies(dry, out);
    let (hnr_low, hnr_high, valley_db) = periodicity(dry, out);
    let (flutter_db, pause_db) = envelopes(dry, out);
    Colour {
        lag,
        echo_db,
        echo_ms,
        ripple_db,
        hnr_low,
        hnr_high,
        valley_db,
        flutter_db,
        pause_db,
    }
}

const N: usize = 16_384;

/// Power of `dry` and its cross spectrum with `out`, summed over the signal.
fn welch(dry: &[f32], out: &[f32]) -> (Vec<f64>, Vec<C>) {
    let win = hann(N);
    let mut sxx = vec![0.0; N];
    let mut sxy = vec![(0.0, 0.0); N];
    for at in (0..dry.len().saturating_sub(N)).step_by(N / 4) {
        let x = spectrum(dry, at, &win, N);
        let y = spectrum(out, at, &win, N);
        for k in 0..N {
            sxx[k] += power(x[k]);
            sxy[k].0 += y[k].0 * x[k].0 + y[k].1 * x[k].1;
            sxy[k].1 += y[k].1 * x[k].0 - y[k].0 * x[k].1;
        }
    }
    (sxx, sxy)
}

/// What is lost in each sixth of an octave when `out` is added to `dry`, against a sum where both
/// are in phase: `(frequency, dB)`, 0 dB where the phases agree. 60 Hz to 8 kHz.
pub fn phase_loss(dry: &[f32], out: &[f32]) -> Vec<(f64, f64)> {
    let (sxx, sxy) = welch(dry, out);
    let bin = SR / N as f64;
    let mut f = 60.0;
    let mut loss = Vec::new();
    while f < 8000.0 {
        let next = f * 2f64.powf(1.0 / 6.0);
        let bins = (f / bin).ceil() as usize..=(next / bin) as usize;
        let power = bins.clone().map(|k| sxx[k]).sum::<f64>().max(1e-30);
        let re = bins.clone().map(|k| sxy[k].0).sum::<f64>() / power;
        let im = bins.map(|k| sxy[k].1).sum::<f64>() / power;
        let together = re.hypot(im) + 1.0;
        loss.push((
            f * 2f64.powf(1.0 / 12.0),
            20.0 * ((re + 1.0).hypot(im) / together).log10(),
        ));
        f = next;
    }
    loss
}

/// Average transfer function (Welch) and its impulse response.
fn fixed_copies(dry: &[f32], out: &[f32]) -> (i64, f64, f64, f64) {
    let (sxx, sxy) = welch(dry, out);
    let bin = SR / N as f64;
    let max = sxx.iter().copied().fold(0.0, f64::max);
    // Positive frequencies only, so the impulse response is an envelope.
    let mut h = vec![(0.0, 0.0); N];
    let (lo, hi) = (150.0, 8000.0);
    for (k, v) in h.iter_mut().enumerate().take(N / 2) {
        let f = k as f64 * bin;
        if (lo..hi).contains(&f) {
            let w = (PI * (f - lo) / (hi - lo)).sin().powi(2);
            let d = sxx[k] + 1e-7 * max;
            *v = (w * sxy[k].0 / d, w * sxy[k].1 / d);
        }
    }
    // Ripple: the response against its own average over +-120 Hz.
    let mag: Vec<f64> = (0..N / 2)
        .map(|k| db(power(sxy[k]) / (sxx[k] * sxx[k]).max(1e-60)))
        .collect();
    let w = (120.0 / bin) as usize;
    let (mut sum, mut count) = (0.0, 0);
    for k in (300.0 / bin) as usize..(4000.0 / bin) as usize {
        if sxx[k] > 1e-6 * max {
            let mean = mag[k - w..=k + w].iter().sum::<f64>() / (2 * w + 1) as f64;
            sum += (mag[k] - mean).powi(2);
            count += 1;
        }
    }
    let ripple = (sum / f64::from(count.max(1))).sqrt();

    fft(&mut h, true);
    let at = |lag: i64| power(h[lag.rem_euclid(N as i64) as usize]);
    let range = -4096i64..=4096;
    let best = |skip: Option<i64>| {
        range
            .clone()
            .filter(|l| skip.is_none_or(|s| (l - s).abs() > 120))
            .max_by(|a, b| at(*a).total_cmp(&at(*b)))
            .unwrap()
    };
    let main = best(None);
    let second = best(Some(main));
    (
        main,
        db(at(second) / at(main).max(1e-60)),
        (second - main) as f64 / 48.0,
        ripple,
    )
}

/// Pitch lag of the dry frame at `at` and how periodic it is, or `None` when unvoiced.
pub fn pitch(x: &[f32], at: usize) -> Option<(usize, f64)> {
    let win = hann(PITCH_WINDOW);
    let s = spectrum(x, at, &win, PITCH_FFT);
    let r = autocorrelation(&s, 80.0, 1000.0);
    let best = (120..=600).max_by(|a, b| r[*a].total_cmp(&r[*b]))?;
    // The shortest lag that is nearly as good, so it does not land an octave down.
    let lag = (120..=best)
        .find(|&l| r[l] > 0.93 * r[best] && r[l] >= r[l - 1] && r[l] >= r[l + 1])
        .unwrap_or(best);
    (r[lag] > 0.75).then_some((lag, r[lag]))
}

const PITCH_WINDOW: usize = 1920;
const PITCH_FFT: usize = 4096;

/// Autocorrelation of one band of a spectrum, 1.0 at lag 0, with the window's own taper removed.
fn autocorrelation(s: &[C], lo: f64, hi: f64) -> Vec<f64> {
    let bin = SR / PITCH_FFT as f64;
    let mut p: Vec<C> = s
        .iter()
        .enumerate()
        .map(|(k, &c)| {
            let f = k.min(PITCH_FFT - k) as f64 * bin;
            if (lo..hi).contains(&f) {
                (power(c), 0.0)
            } else {
                (0.0, 0.0)
            }
        })
        .collect();
    fft(&mut p, true);
    let n = PITCH_WINDOW as f64;
    (0..=640)
        .map(|l| {
            // Autocorrelation of a Hann window.
            let t = l as f64 / n;
            let taper =
                (1.0 - t) * (2.0 + (2.0 * PI * t).cos()) / 3.0 + (2.0 * PI * t).sin() / (2.0 * PI);
            p[l].0 / p[0].0.max(1e-30) / taper
        })
        .collect()
}

fn hnr(s: &[C], lag: usize, lo: f64, hi: f64) -> f64 {
    let r = autocorrelation(s, lo, hi);
    let r = r[lag - 2..=lag + 2]
        .iter()
        .copied()
        .fold(0.0, f64::max)
        .clamp(0.01, 0.999);
    10.0 * (r / (1.0 - r)).log10()
}

/// Mean level of the harmonics over the gaps between them, in dB.
fn valley(s: &[C], f0: f64) -> f64 {
    let bin = SR / s.len() as f64;
    let mean = |f: f64| {
        let (a, b) = ((f - 0.12 * f0) / bin, (f + 0.12 * f0) / bin);
        let r = a.round() as usize..=b.round() as usize;
        let n = r.clone().count() as f64;
        r.map(|k| power(s[k])).sum::<f64>() / n
    };
    let (mut sum, mut n) = (0.0, 0.0);
    let mut k = (300.0 / f0).ceil();
    while (k + 1.0) * f0 < 4000.0 {
        sum += db(mean(k * f0)) - db(mean((k + 0.5) * f0));
        n += 1.0;
        k += 1.0;
    }
    sum / n
}

fn periodicity(dry: &[f32], out: &[f32]) -> (f64, f64, f64) {
    const LONG: usize = 4096;
    let short = hann(PITCH_WINDOW);
    let long = hann(LONG);
    let loud = rms(dry) * 0.5;
    let (mut low, mut high, mut gaps) = (Vec::new(), Vec::new(), Vec::new());
    for at in (LONG..dry.len().saturating_sub(LONG)).step_by(480) {
        if rms(&dry[at..at + PITCH_WINDOW]) < loud {
            continue;
        }
        let Some((lag, _)) = pitch(dry, at) else {
            continue;
        };
        let d = spectrum(dry, at, &short, PITCH_FFT);
        let o = spectrum(out, at, &short, PITCH_FFT);
        low.push(hnr(&o, lag, 100.0, 1000.0) - hnr(&d, lag, 100.0, 1000.0));
        high.push(hnr(&o, lag, 1000.0, 6000.0) - hnr(&d, lag, 1000.0, 6000.0));
        let start = at + PITCH_WINDOW / 2 - LONG / 2;
        let f0 = SR / lag as f64;
        gaps.push(
            valley(&spectrum(out, start, &long, LONG), f0)
                - valley(&spectrum(dry, start, &long, LONG), f0),
        );
    }
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    (mean(&low), mean(&high), mean(&gaps))
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

fn envelopes(dry: &[f32], out: &[f32]) -> (f64, f64) {
    const N: usize = 1024;
    let win = hann(N);
    let bin = SR / N as f64;
    let edges = [
        100.0, 300.0, 500.0, 700.0, 1000.0, 1400.0, 2000.0, 2800.0, 4000.0, 5600.0, 8000.0,
        11_000.0,
    ];
    let bands = |s: &[C]| -> Vec<f64> {
        edges
            .windows(2)
            .map(|e| {
                let r = (e[0] / bin).round() as usize..(e[1] / bin).round() as usize;
                r.map(|k| power(s[k])).sum::<f64>()
            })
            .collect()
    };
    // Levels per frame, for the pauses.
    let starts: Vec<usize> = (4800..dry.len().saturating_sub(N)).step_by(480).collect();
    let level = |x: &[f32], at: usize| rms(&x[at..at + N]).powi(2);
    let mut order = starts.clone();
    order.sort_by(|a, b| level(dry, *a).total_cmp(&level(dry, *b)));
    let quiet = &order[order.len() / 50..order.len() * 15 / 100];
    let loud = &order[order.len() * 6 / 10..];
    let contrast = |x: &[f32]| {
        db(median(quiet.iter().map(|&a| level(x, a)).collect()))
            - db(median(loud.iter().map(|&a| level(x, a)).collect()))
    };
    let speech = level(dry, order[order.len() * 4 / 10]);

    // How much each band's gain moves from one frame to the next, beyond the common gain.
    let mut previous: Option<Vec<f64>> = None;
    let (mut sum, mut n) = (0.0, 0.0);
    for &at in &starts {
        if level(dry, at) < speech {
            previous = None;
            continue;
        }
        let d = bands(&spectrum(dry, at, &win, N));
        let o = bands(&spectrum(out, at, &win, N));
        let mut g: Vec<f64> = o.iter().zip(&d).map(|(o, d)| db(*o) - db(*d)).collect();
        let mean = g.iter().sum::<f64>() / g.len() as f64;
        g.iter_mut().for_each(|v| *v -= mean);
        if let Some(p) = &previous {
            for (a, b) in g.iter().zip(p) {
                sum += (a - b).powi(2);
                n += 1.0;
            }
        }
        previous = Some(g);
    }
    (
        (sum / f64::max(n, 1.0)).sqrt(),
        contrast(out) - contrast(dry),
    )
}

/// The known fault at a fixed delay: `x` plus a copy `delay` samples later at `level`.
pub fn fixed_comb(x: &[f32], delay: usize, level: f32) -> Vec<f32> {
    (0..x.len())
        .map(|i| x[i] + level * if i >= delay { x[i - delay] } else { 0.0 })
        .collect()
}

/// The known fault that follows the pitch: in voiced frames, plus a copy one pitch period late.
pub fn pitch_comb(x: &[f32], level: f32) -> Vec<f32> {
    const HOP: usize = 480;
    let mut y = x.to_vec();
    let win = hann(2 * HOP);
    for at in (960..x.len().saturating_sub(PITCH_WINDOW)).step_by(HOP) {
        // The frame in the middle of the window the pitch is taken from.
        let Some((lag, _)) = pitch(x, at - HOP) else {
            continue;
        };
        for (i, w) in win.iter().enumerate() {
            y[at + i] += level * *w as f32 * x[at + i - lag];
        }
    }
    y
}

/// A synthetic voice in syllables, with pauses, breath and a little room noise.
pub fn voice(seconds: f64) -> Vec<f32> {
    let n = (seconds * SR) as usize;
    let noise = super::white_noise(1.0, n, 5);
    let mut phase = 0.0f64;
    (0..n)
        .map(|i| {
            let t = i as f64 / SR;
            let f0 = 120.0 + 18.0 * (2.0 * PI * 0.9 * t).sin();
            phase += 2.0 * PI * f0 / SR;
            let cycle = t % 0.8;
            let env = if cycle < 0.5 {
                (PI * cycle / 0.5).sin()
            } else {
                0.0
            };
            let v: f64 = (1..=40)
                .map(|h| (phase * f64::from(h)).sin() / f64::from(h))
                .sum();
            let noise = f64::from(noise[i]);
            (env * (0.15 * v + 0.01 * noise) + 0.0006 * noise) as f32
        })
        .collect()
}
