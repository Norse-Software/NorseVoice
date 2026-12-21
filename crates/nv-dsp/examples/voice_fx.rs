//! Voice effects, spike and listening samples (research 08, VX0).
//!
//! ```text
//! cargo run --release -p nv-dsp --example voice_fx
//! ```
//!
//! With no setup it measures on synthetic signals: the pitch tracker's accuracy, the latency of
//! every effect (an impulse, and a voiced vowel by cross-correlation) and the CPU time.
//!
//! Listening samples are made from real speech given by environment variables:
//!
//! * `NV_VOICE_WAV`: one or more 48 kHz WAV files (`:` between them; the first channel is used).
//! * `NV_VOICE_OUT`: the folder for the samples (16-bit mono WAV).
//! * `NV_VOICE_FROM` and `NV_VOICE_SECONDS`: the excerpt (default 0 and 12 s).
//!
//! For each input it writes the excerpt level-matched to −20 LUFS, our PSOLA at −4, +4, −9 and
//! +9 semitones with and without a formant shift, a phase vocoder for comparison (plain, and
//! with the formants kept by a cepstral envelope; offline only, about 43 ms of latency) and
//! every ready-made effect. Reference renders from other tools are made outside this program.

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/common/ringing.rs"]
mod ringing;

use common::white_noise;
use nv_dsp::{
    Meter, PitchTracker, Stage, VoiceEffect, VoiceFx, VoiceFxParams, VoiceFxSettings, db_to_lin,
};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex;
use std::f64::consts::PI;
use std::path::Path;
use std::time::Instant;

const SR: u32 = 48_000;

fn lufs(x: &[f32]) -> f32 {
    let mut m = Meter::new(1, SR).unwrap();
    m.process(x);
    m.read()[0].integrated_lufs
}

/// The effect's output lined up with its input.
fn render(s: VoiceFxSettings, x: &[f32], preroll: usize) -> Vec<f32> {
    let mut fx = VoiceFx::new(SR, s);
    let l = fx.latency();
    let mut y = x.to_vec();
    y.resize(x.len() + l, 0.0);
    y.chunks_mut(256).for_each(|b| fx.process(b));
    y.drain(..l + preroll);
    y
}

fn pitch(st: f32, formant: f32) -> VoiceFxSettings {
    VoiceFxSettings::custom(VoiceFxParams {
        pitch_st: st,
        formant_st: formant,
        ..VoiceFxParams::default()
    })
}

/// Pitch shift with a phase vocoder that moves bins (Laroche and Dolson), with the formants
/// kept by a cepstral envelope when `keep_formants`. Offline; for comparison only.
#[allow(clippy::needless_range_loop)]
fn phase_vocoder(x: &[f32], st: f32, keep_formants: bool) -> Vec<f32> {
    const N: usize = 2048;
    const H: usize = 512;
    const LIFTER: usize = 40;
    let r = 2f64.powf(f64::from(st) / 12.0);
    let mut planner = RealFftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(N);
    let inv = planner.plan_fft_inverse(N);
    let cep_fwd = planner.plan_fft_forward(N);
    let bins = N / 2 + 1;
    let win: Vec<f64> = (0..N)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / N as f64).cos())
        .collect();
    let mut last_phase = vec![0.0f64; bins];
    let mut syn_phase = vec![0.0f64; bins];
    let mut out = vec![0.0f64; x.len() + 2 * N];
    let mut frame = vec![0.0f64; N];
    let mut spec = fwd.make_output_vec();
    let mut cep_in = vec![0.0f64; N];
    let mut cep_out = cep_fwd.make_output_vec();
    // Real cepstrum of the log magnitude, liftered, back to a smooth envelope.
    let mut envelope = |mag: &[f64]| -> Vec<f64> {
        for (k, c) in cep_in.iter_mut().enumerate() {
            let kk = if k < bins { k } else { N - k };
            *c = (mag[kk] + 1e-9).ln();
        }
        cep_fwd.process(&mut cep_in, &mut cep_out).unwrap();
        let c: Vec<f64> = cep_out
            .iter()
            .take(LIFTER + 1)
            .enumerate()
            .map(|(q, v)| v.re / N as f64 * if q == 0 { 1.0 } else { 2.0 })
            .collect();
        (0..bins)
            .map(|k| {
                let w = 2.0 * PI * k as f64 / N as f64;
                c.iter()
                    .enumerate()
                    .map(|(q, v)| v * (w * q as f64).cos())
                    .sum::<f64>()
                    .exp()
            })
            .collect()
    };
    let mut pos = 0;
    while pos + N <= x.len() {
        for i in 0..N {
            frame[i] = f64::from(x[pos + i]) * win[i];
        }
        fwd.process(&mut frame, &mut spec).unwrap();
        let mag: Vec<f64> = spec.iter().map(|c| c.norm()).collect();
        let mut new_mag = vec![0.0f64; bins];
        let mut new_freq = vec![0.0f64; bins];
        for k in 0..bins {
            let ph = spec[k].arg();
            let expected = 2.0 * PI * k as f64 * H as f64 / N as f64;
            let mut d = ph - last_phase[k] - expected;
            last_phase[k] = ph;
            d -= 2.0 * PI * (d / (2.0 * PI)).round();
            let true_freq = (expected + d) / H as f64;
            let j = (k as f64 * r).round() as usize;
            if j < bins && mag[k] > new_mag[j] {
                new_mag[j] = mag[k];
                new_freq[j] = true_freq * r;
            }
        }
        if keep_formants {
            let env = envelope(&mag);
            for j in 0..bins {
                let src = j as f64 / r;
                let i = src.floor() as usize;
                let shifted = if i + 1 < bins {
                    let f = src - i as f64;
                    env[i] * (1.0 - f) + env[i + 1] * f
                } else {
                    env[bins - 1]
                };
                new_mag[j] *= env[j] / shifted.max(1e-12);
            }
        }
        for j in 0..bins {
            syn_phase[j] += new_freq[j] * H as f64;
            spec[j] = Complex::from_polar(new_mag[j], syn_phase[j]);
        }
        spec[0].im = 0.0;
        spec[bins - 1].im = 0.0;
        inv.process(&mut spec, &mut frame).unwrap();
        for i in 0..N {
            // Hann in and out at 4× overlap sums to 1.5.
            out[pos + i] += frame[i] * win[i] / (N as f64 * 1.5);
        }
        pos += H;
    }
    out.truncate(x.len());
    out.iter().map(|v| *v as f32).collect()
}

fn read_wav(path: &Path) -> Vec<f32> {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let u16_at = |i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
    assert_eq!(&b[..4], b"RIFF", "not a WAV file");
    let (mut at, mut channels, mut width) = (12, 1, 2);
    while at + 8 <= b.len() {
        let (id, size) = (&b[at..at + 4], u32_at(at + 4));
        let body = at + 8;
        if id == b"fmt " {
            channels = u16_at(body + 2);
            assert_eq!(u32_at(body + 4), 48_000, "needs 48 kHz");
            width = u16_at(body + 14) / 8;
            let float = u16_at(body) == 3 || (u16_at(body) == 0xfffe && u16_at(body + 24) == 3);
            width = if float { 0 } else { width };
        } else if id == b"data" {
            let data = &b[body..(body + size).min(b.len())];
            let step = channels * if width == 0 { 4 } else { width };
            return data
                .chunks_exact(step)
                .map(|f| match width {
                    0 => f32::from_le_bytes([f[0], f[1], f[2], f[3]]),
                    2 => f32::from(i16::from_le_bytes([f[0], f[1]])) / 32_768.0,
                    3 => i32::from_le_bytes([0, f[0], f[1], f[2]]) as f32 / 2_147_483_648.0,
                    4 => i32::from_le_bytes([f[0], f[1], f[2], f[3]]) as f32 / 2_147_483_648.0,
                    w => panic!("{w} bytes per sample is not supported"),
                })
                .collect();
        }
        at = body + size + size % 2;
    }
    panic!("no audio in {}", path.display());
}

/// 48 kHz 16-bit mono, with TPDF dither.
fn write_wav(path: &Path, x: &[f32]) {
    let size = x.len() as u32 * 2;
    let mut b = Vec::with_capacity(44 + x.len() * 2);
    b.extend(b"RIFF");
    b.extend((36 + size).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(48_000u32.to_le_bytes());
    b.extend(96_000u32.to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend(size.to_le_bytes());
    let d1 = white_noise(0.5, x.len(), 11);
    let d2 = white_noise(0.5, x.len(), 12);
    for (i, v) in x.iter().enumerate() {
        let s = (f64::from(*v) * 32_767.0 + f64::from(d1[i] + d2[i])).round() as i32;
        b.extend(&(s.clamp(-32_768, 32_767) as i16).to_le_bytes());
    }
    std::fs::write(path, b).expect("write WAV");
}

/// A short label for an input file: the second `_` field of its name, if it has one.
fn label(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("voice");
    stem.split('_').nth(1).unwrap_or(stem).to_string()
}

fn samples(path: &Path, dir: &Path, from_s: f64, secs: f64) {
    let all = read_wav(path);
    let sr = f64::from(SR);
    let start = ((from_s * sr) as usize).min(all.len());
    let preroll = start.min(SR as usize / 2);
    let end = (start + (secs * sr) as usize).min(all.len());
    let mut x = all[start - preroll..end].to_vec();
    let gain = db_to_lin(-20.0 - lufs(&x[preroll..]));
    x.iter_mut().for_each(|v| *v *= gain);
    let name = label(path);
    let dry = lufs(&x[preroll..]);
    // The pitch comparisons are level-matched to the original; the effects keep their own
    // loudness match, so their level is what the app would give.
    let save = |file: &str, y: &[f32]| {
        let diff = lufs(y) - dry;
        let matched: Vec<f32>;
        let out = if file.starts_with("fx_") {
            y
        } else {
            let g = db_to_lin(-diff);
            matched = y.iter().map(|v| v * g).collect();
            &matched
        };
        write_wav(&dir.join(format!("{name}_{file}.wav")), out);
        println!("{name}_{file:<28} {diff:>+6.2} LU before matching");
    };
    save("00_original", &x[preroll..]);
    for (st, formants) in [
        (-4.0, [0.0, -1.0]),
        (4.0, [0.0, 1.0]),
        (-9.0, [0.0, -5.0]),
        (9.0, [0.0, 6.0]),
    ] {
        let tag = |v: f32| {
            if v < 0.0 {
                format!("m{}", -v)
            } else {
                format!("p{v}")
            }
        };
        for f in formants {
            let y = render(pitch(st, f), &x, preroll);
            save(&format!("psola_{}_formant_{}", tag(st), tag(f)), &y);
        }
        let pv = phase_vocoder(&x, st, false);
        save(&format!("pv_{}", tag(st)), &pv[preroll..]);
        let pv = phase_vocoder(&x, st, true);
        save(&format!("pv_{}_formant_kept", tag(st)), &pv[preroll..]);
    }
    for e in VoiceEffect::READY {
        let y = render(VoiceFxSettings::effect(e), &x, preroll);
        save(&format!("fx_{}", e.id()), &y);
    }
    let mut monotone = VoiceEffect::Robot.params();
    monotone.flatten_pct = 100.0;
    let y = render(VoiceFxSettings::custom(monotone), &x, preroll);
    save("fx_robot-monotone", &y);
}

fn measure() {
    println!("Pitch tracker, band-limited pulse train, 120 Hz ± 12 semitones:");
    let mut worst = 0.0f64;
    for st in -12..=12 {
        let f0 = 120.0 * 2f64.powf(f64::from(st) / 12.0);
        let x: Vec<f32> = (0..19_200)
            .map(|i| {
                let t = i as f64 / f64::from(SR);
                let h = (5000.0 / f0).floor() as usize;
                ((1..=h)
                    .map(|k| (2.0 * PI * f0 * k as f64 * t).cos())
                    .sum::<f64>()
                    * 0.5
                    / h as f64) as f32
            })
            .collect();
        let mut t = PitchTracker::new(SR);
        t.process(&x);
        let hz = f64::from(t.pitch_hz().unwrap_or(0.0));
        worst = worst.max((hz / f0 - 1.0).abs());
    }
    println!("  worst error {:.3} %", worst * 100.0);
    println!("Latency (impulse after warm-up) and CPU (synthetic voice, blocks of 256):");
    let voice = ringing::voice(4.0);
    for e in VoiceEffect::ALL {
        let s = if e == VoiceEffect::Custom {
            VoiceFxSettings::custom(VoiceFxParams::default())
        } else {
            VoiceFxSettings::effect(e)
        };
        let mut fx = VoiceFx::new(SR, s);
        let mut imp = vec![0.0f32; 16_000];
        imp[12_000] = 0.5;
        imp.chunks_mut(128).for_each(|b| fx.process(b));
        let peak = imp
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map(|(i, _)| i as i64 - 12_000)
            .unwrap_or(0);
        let mut fx = VoiceFx::new(SR, s);
        let mut x = voice.clone();
        let t0 = Instant::now();
        x.chunks_mut(256).for_each(|b| fx.process(b));
        let cpu = t0.elapsed().as_secs_f64() / 4.0 * 100.0;
        println!(
            "  {:<14} reported {:>5} samples ({:>5.1} ms), impulse peak at {peak:>5}, CPU {cpu:.2} % of one core",
            e.name(),
            fx.latency(),
            fx.latency() as f64 / f64::from(SR) * 1000.0,
        );
    }
}

fn main() {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let (Some(paths), Some(dir)) = (var("NV_VOICE_WAV"), var("NV_VOICE_OUT")) else {
        measure();
        return;
    };
    let from = var("NV_VOICE_FROM")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    let secs = var("NV_VOICE_SECONDS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(12.0);
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("create the output folder");
    for p in paths.split(':') {
        samples(Path::new(p), dir, from, secs);
    }
}
