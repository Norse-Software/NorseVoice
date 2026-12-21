//! Voice effects (research 08, VX0–VX2): pitch tracking, PSOLA, latency, Off, bypass, block
//! sizes, NaN, formants, the ready-made effects, their loudness and their TOML.

mod common;
#[path = "common/ringing.rs"]
mod ringing;

use common::*;
use nv_dsp::{
    FX_PARAMS, Fault, Meter, PitchTracker, PresetError, Stage, VOICE_EFFECT_SCHEMA, VoiceEffect,
    VoiceEffectPreset, VoiceFx, VoiceFxParams, VoiceFxSettings, fx_param,
};
use std::f64::consts::PI;

const SR: u32 = 48_000;

/// A band-limited pulse train (all harmonics up to 5 kHz, equal level) at `f0`.
fn pulse_train(f0: f64, seconds: f64) -> Vec<f32> {
    let n = (seconds * f64::from(SR)) as usize;
    let harmonics = (5000.0 / f0).floor() as usize;
    let scale = 0.5 / harmonics as f64;
    (0..n)
        .map(|i| {
            let t = i as f64 / f64::from(SR);
            let s: f64 = (1..=harmonics)
                .map(|h| (2.0 * PI * f0 * h as f64 * t).cos())
                .sum();
            (s * scale) as f32
        })
        .collect()
}

/// A synthetic vowel: an impulse train at `f0` through resonators at `formants` (Hz).
fn vowel(f0: f64, formants: &[(f64, f64)], seconds: f64) -> Vec<f32> {
    let sr = f64::from(SR);
    let n = (seconds * sr) as usize;
    let period = sr / f0;
    let mut x: Vec<f64> = (0..n)
        .map(|i| {
            let k = (i as f64 / period).floor();
            if (i as f64 - k * period) < 1.0 {
                1.0
            } else {
                0.0
            }
        })
        .collect();
    for &(f, bw) in formants {
        let r = (-PI * bw / sr).exp();
        let a1 = -2.0 * r * (2.0 * PI * f / sr).cos();
        let a2 = r * r;
        let g = 1.0 - r;
        let (mut y1, mut y2) = (0.0, 0.0);
        for v in &mut x {
            let y = g * *v - a1 * y1 - a2 * y2;
            y2 = y1;
            y1 = y;
            *v = y;
        }
    }
    let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    x.iter().map(|v| (0.3 * v / peak) as f32).collect()
}

/// Runs `x` through `fx` in blocks of `block` and returns the output (same length).
fn run(fx: &mut VoiceFx, x: &[f32], block: usize) -> Vec<f32> {
    let mut y = x.to_vec();
    in_blocks(&mut y, block, |b| fx.process(b));
    y
}

fn fresh(settings: VoiceFxSettings) -> VoiceFx {
    VoiceFx::new(SR, settings)
}

/// Integrated loudness of a mono signal.
fn lufs(x: &[f32]) -> f32 {
    let mut m = Meter::new(1, SR).unwrap();
    m.process(x);
    m.read()[0].integrated_lufs
}

// VX0: pitch tracking.

#[test]
fn the_pitch_tracker_finds_120_hz_plus_minus_an_octave_within_one_percent() {
    for st in -12..=12 {
        let f0 = 120.0 * 2f64.powf(f64::from(st) / 12.0);
        let x = pulse_train(f0, 0.4);
        let mut t = PitchTracker::new(SR);
        t.process(&x);
        let hz = t
            .pitch_hz()
            .unwrap_or_else(|| panic!("{f0:.1} Hz: no pitch"));
        let err = (f64::from(hz) / f0 - 1.0).abs();
        assert!(
            err < 0.01,
            "{f0:.1} Hz: found {hz:.2} Hz ({:.2} %)",
            err * 100.0
        );
    }
}

#[test]
fn the_pitch_tracker_calls_noise_and_silence_unvoiced() {
    let mut t = PitchTracker::new(SR);
    t.process(&white_noise(0.3, 24_000, 3));
    assert_eq!(t.pitch_hz(), None);
    let mut t = PitchTracker::new(SR);
    t.process(&vec![0.0; 24_000]);
    assert_eq!(t.pitch_hz(), None);
}

#[test]
fn psola_moves_the_pitch_by_the_ratio() {
    for st in [-9.0f32, -4.0, 4.0, 9.0] {
        let p = VoiceFxParams {
            pitch_st: st,
            ..VoiceFxParams::default()
        };
        let mut fx = fresh(VoiceFxSettings::custom(p));
        let y = run(&mut fx, &pulse_train(120.0, 1.0), 256);
        let mut t = PitchTracker::new(SR);
        t.process(&y[24_000..40_000]);
        let want = 120.0 * 2f32.powf(st / 12.0);
        let hz = t.pitch_hz().unwrap_or_else(|| panic!("{st} st: no pitch"));
        assert!(
            (hz / want - 1.0).abs() < 0.02,
            "{st} st: {hz:.1} Hz, want {want:.1}"
        );
    }
}

// VX1: latency, Off, bypass, block sizes, NaN.

#[test]
fn off_is_the_input_bit_for_bit_with_no_latency() {
    let x = ringing::voice(1.0);
    let mut fx = fresh(VoiceFxSettings::off());
    assert_eq!(fx.latency(), 0);
    let y = run(&mut fx, &x, 177);
    assert!(x.iter().zip(&y).all(|(a, b)| a.to_bits() == b.to_bits()));

    // On, then Off again: once the fade is over, bit for bit again.
    let mut fx = fresh(VoiceFxSettings::effect(VoiceEffect::Robot));
    assert_eq!(fx.latency(), VoiceFx::latency_for(SR));
    run(&mut fx, &x, 256);
    fx.set_settings(VoiceFxSettings::off());
    run(&mut fx, &x[..4800], 256);
    assert!(!fx.is_running());
    assert_eq!(fx.latency(), 0);
    let y = run(&mut fx, &x, 99);
    assert!(x.iter().zip(&y).all(|(a, b)| a.to_bits() == b.to_bits()));
}

/// Where the impulse at `at` comes out, and how big.
fn impulse_response(fx: &mut VoiceFx, at: usize, len: usize) -> (usize, f32) {
    let mut x = vec![0.0f32; len];
    x[at] = 0.5;
    let y = run(fx, &x, 128);
    let (i, v) = y
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap();
    (i - at, *v)
}

#[test]
fn the_reported_latency_is_the_measured_one() {
    let l = VoiceFx::latency_for(SR);
    assert_eq!(l, 1200, "25 ms at 48 kHz");
    // Neutral values: a clean delay.
    let mut fx = fresh(VoiceFxSettings::custom(VoiceFxParams::default()));
    assert_eq!(fx.latency(), l);
    let (lag, v) = impulse_response(&mut fx, 12_000, 16_000);
    assert_eq!(lag, l);
    assert_eq!(v, 0.5);
    // Bypassed: the same delay.
    let mut s = VoiceFxSettings::effect(VoiceEffect::Giant);
    s.bypass = true;
    let mut fx = fresh(s);
    assert_eq!(fx.latency(), l);
    assert_eq!(impulse_response(&mut fx, 12_000, 16_000), (l, 0.5));
    // Through the pitch shifter (an impulse is unvoiced: it passes at the same place).
    let mut fx = fresh(VoiceFxSettings::effect(VoiceEffect::Deeper));
    let (lag, _) = impulse_response(&mut fx, 12_000, 16_000);
    assert!(lag.abs_diff(l) <= 2, "lag {lag}");
    // A voiced signal through the pitch shifter, by cross-correlation.
    let p = VoiceFxParams {
        formant_st: 0.5,
        ..VoiceFxParams::default()
    };
    let mut fx = fresh(VoiceFxSettings::custom(p));
    let x = ringing::voice(2.0);
    let y = run(&mut fx, &x, 256);
    let best = (l - 200..l + 200)
        .max_by(|&a, &b| {
            let c = |lag: usize| -> f64 {
                (24_000..72_000)
                    .map(|i| f64::from(x[i]) * f64::from(y[i + lag]))
                    .sum()
            };
            c(a).total_cmp(&c(b))
        })
        .unwrap();
    eprintln!("voiced lag {best} (reported {l})");
    assert!(best.abs_diff(l) <= 100, "voiced lag {best}");
}

#[test]
fn the_latency_stays_constant_while_switching_and_bypassing() {
    let l = VoiceFx::latency_for(SR);
    let x = ringing::voice(0.5);
    let mut fx = fresh(VoiceFxSettings::effect(VoiceEffect::Robot));
    for e in VoiceEffect::READY.into_iter().chain([VoiceEffect::Custom]) {
        let mut s = VoiceFxSettings::effect(e);
        fx.set_settings(s);
        assert_eq!(fx.latency(), l, "{e:?}");
        run(&mut fx, &x[..2400], 256);
        assert_eq!(fx.latency(), l, "{e:?}");
        s.bypass = true;
        fx.set_settings(s);
        run(&mut fx, &x[..2400], 256);
        assert_eq!(fx.latency(), l, "{e:?} bypassed");
    }
    // Bypassed after a switch: exactly the delayed input.
    let mut s = VoiceFxSettings::effect(VoiceEffect::Echo);
    s.bypass = true;
    fx.set_settings(s);
    let y = run(&mut fx, &x, 256);
    let tail = 12_000;
    for i in tail..x.len() {
        assert_eq!(y[i], x[i - l], "sample {i}");
    }
}

#[test]
fn the_output_does_not_depend_on_the_block_size() {
    let x = ringing::voice(1.5);
    for e in VoiceEffect::READY {
        let s = VoiceFxSettings::effect(e);
        let reference = run(&mut fresh(s), &x, 1024);
        for block in [1, 7, 256] {
            let y = run(&mut fresh(s), &x, block);
            assert!(
                reference
                    .iter()
                    .zip(&y)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{e:?}, blocks of {block}"
            );
        }
    }
}

#[test]
fn nan_gives_silence_and_a_fault_and_the_effect_recovers() {
    let mut fx = fresh(VoiceFxSettings::effect(VoiceEffect::Cave));
    let x = ringing::voice(0.5);
    run(&mut fx, &x, 256);
    let mut bad = x[..300].to_vec();
    bad[17] = f32::NAN;
    fx.process(&mut bad);
    assert!(bad.iter().all(|v| *v == 0.0));
    assert_eq!(fx.fault(), Some(Fault::NonFiniteInput));
    let mut inf = x[..300].to_vec();
    inf[0] = f32::INFINITY;
    fx.process(&mut inf);
    assert_eq!(fx.fault(), Some(Fault::NonFiniteInput));
    fx.clear_fault();
    let y = run(&mut fx, &x, 256);
    assert!(y.iter().all(|v| v.is_finite()));
    assert!(rms_db(&y[12_000..]) > -60.0);
    assert_eq!(fx.fault(), None);
    // Loud input never runs away (feedback paths are bounded).
    for e in VoiceEffect::READY {
        let mut fx = fresh(VoiceFxSettings::effect(e));
        let mut loud = white_noise(1.0, 48_000, 9);
        fx.process(&mut loud);
        assert_eq!(fx.fault(), None, "{e:?}");
        assert!(peak_db(&loud) < 12.0, "{e:?}: {:.1} dB", peak_db(&loud));
    }
}

#[test]
fn switching_effects_never_clicks() {
    // A sine through effects that keep it a smooth tone; every switch dips to the dry voice and
    // back, so no step may be larger than the tones' own slope allows (with margin).
    let x = sine(150.0, -12.0, SR, 3.0);
    let slope = 2.0 * std::f32::consts::PI * 200.0 / SR as f32 * 0.251;
    let order = [
        VoiceEffect::Deeper,
        VoiceEffect::Echo,
        VoiceEffect::Higher,
        VoiceEffect::Custom,
        VoiceEffect::Disguise,
        VoiceEffect::Deeper,
    ];
    let mut fx = fresh(VoiceFxSettings::custom(VoiceFxParams::default()));
    let mut y = x.clone();
    for (i, block) in y.chunks_mut(4800).enumerate() {
        let e = order[i % order.len()];
        let mut s = VoiceFxSettings::effect(e);
        s.bypass = i % 4 == 3;
        fx.set_settings(s);
        fx.process(block);
    }
    let (at, worst) = y
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .enumerate()
        .fold((0, 0.0f32), |m, (i, d)| if d > m.1 { (i, d) } else { m });
    assert!(worst < 3.0 * slope, "step {worst} at {at} vs slope {slope}");
}

// VX1: formants.

/// Formant frequencies from LPC (order 10 at 12 kHz), from frames of the signal.
#[allow(clippy::needless_range_loop)]
fn lpc_formants(x: &[f32]) -> Vec<f64> {
    // Low-pass at 5 kHz (windowed sinc) and keep every 4th sample.
    let taps = 63;
    let fc = 5000.0 / f64::from(SR);
    let h: Vec<f64> = (0..taps)
        .map(|i| {
            let m = i as f64 - (taps - 1) as f64 / 2.0;
            let sinc = if m == 0.0 {
                2.0 * fc
            } else {
                (2.0 * PI * fc * m).sin() / (PI * m)
            };
            sinc * (0.54 - 0.46 * (2.0 * PI * i as f64 / (taps - 1) as f64).cos())
        })
        .collect();
    let d: Vec<f64> = (taps..x.len())
        .step_by(4)
        .map(|i| (0..taps).map(|k| h[k] * f64::from(x[i - k])).sum())
        .collect();
    let rate = f64::from(SR) / 4.0;
    let frame = 480;
    let order = 10;
    let mut spectrum = vec![0.0f64; 5000];
    for start in (0..d.len() - frame).step_by(frame / 2) {
        let w: Vec<f64> = (0..frame)
            .map(|i| {
                d[start + i] * (0.54 - 0.46 * (2.0 * PI * i as f64 / (frame - 1) as f64).cos())
            })
            .collect();
        let r: Vec<f64> = (0..=order)
            .map(|k| (k..frame).map(|i| w[i] * w[i - k]).sum())
            .collect();
        // Levinson-Durbin.
        let mut a = vec![0.0f64; order + 1];
        a[0] = 1.0;
        let mut e = r[0];
        for i in 1..=order {
            let acc: f64 = (1..i).map(|j| a[j] * r[i - j]).sum();
            let k = -(r[i] + acc) / e;
            let prev = a.clone();
            for j in 1..i {
                a[j] = prev[j] + k * prev[i - j];
            }
            a[i] = k;
            e *= 1.0 - k * k;
        }
        for (f, s) in spectrum.iter_mut().enumerate() {
            let w = 2.0 * PI * f as f64 / rate;
            let (re, im) = a.iter().enumerate().fold((0.0, 0.0), |(re, im), (j, c)| {
                (re + c * (w * j as f64).cos(), im - c * (w * j as f64).sin())
            });
            *s += -(re * re + im * im).ln();
        }
    }
    (201..4999)
        .filter(|&f| spectrum[f] > spectrum[f - 1] && spectrum[f] >= spectrum[f + 1])
        .map(|f| f as f64)
        .collect()
}

#[test]
fn the_formant_shift_moves_the_lpc_peaks_as_expected() {
    let formants = [(600.0, 80.0), (1700.0, 100.0)];
    let x = vowel(100.0, &formants, 1.5);
    let dry = lpc_formants(&x[24_000..]);
    assert!(
        (dry[0] / 600.0 - 1.0).abs() < 0.05 && (dry[1] / 1700.0 - 1.0).abs() < 0.05,
        "LPC on the dry vowel: {dry:?}"
    );
    for st in [-3.0f32, 3.0] {
        let p = VoiceFxParams {
            formant_st: st,
            ..VoiceFxParams::default()
        };
        let mut fx = fresh(VoiceFxSettings::custom(p));
        let y = run(&mut fx, &x, 256);
        let wet = lpc_formants(&y[24_000..]);
        let beta = 2f64.powf(f64::from(st) / 12.0);
        for (k, (f, _)) in formants.iter().enumerate() {
            let want = f * beta;
            assert!(
                (wet[k] / want - 1.0).abs() < 0.05,
                "{st} st, formant {k}: {:.0} Hz, want {want:.0} ({wet:?})",
                wet[k]
            );
        }
        // The pitch stays where it was.
        let mut t = PitchTracker::new(SR);
        t.process(&y[48_000..64_000]);
        let hz = t.pitch_hz().expect("voiced");
        assert!((hz / 100.0 - 1.0).abs() < 0.02, "{st} st: pitch {hz}");
    }
}

// VX2: the effects, loudness and TOML.

/// The synthetic voice through three vowel resonances, plus a little breath, at −20 LUFS: a
/// spectrum closer to speech than the bare pulse train.
fn speech_like(seconds: f64) -> Vec<f32> {
    let sr = f64::from(SR);
    let mut x: Vec<f64> = ringing::voice(seconds)
        .iter()
        .map(|v| f64::from(*v))
        .collect();
    let mut sum = vec![0.0f64; x.len()];
    for (f, bw, gain) in [
        (600.0, 100.0, 1.0),
        (1400.0, 120.0, 0.6),
        (2600.0, 160.0, 0.35),
    ] {
        let r = (-PI * bw / sr).exp();
        let a1 = -2.0 * r * (2.0 * PI * f / sr).cos();
        let a2 = r * r;
        let (mut y1, mut y2) = (0.0, 0.0);
        for (i, v) in x.iter().enumerate() {
            let y = (1.0 - r) * v - a1 * y1 - a2 * y2;
            y2 = y1;
            y1 = y;
            sum[i] += gain * y;
        }
    }
    let breath = white_noise(1.0, x.len(), 21);
    for (i, v) in x.iter_mut().enumerate() {
        *v = sum[i] + 0.002 * f64::from(breath[i]);
    }
    let y: Vec<f32> = x.iter().map(|v| *v as f32).collect();
    let g = 10f32.powf((-20.0 - lufs(&y)) / 20.0);
    y.iter().map(|v| v * g).collect()
}

#[test]
fn every_ready_effect_is_within_one_lu_of_the_dry_voice() {
    let x = speech_like(8.0);
    let l = VoiceFx::latency_for(SR);
    let dry = lufs(&x);
    let mut worst = Vec::new();
    for e in VoiceEffect::READY {
        let mut fx = fresh(VoiceFxSettings::effect(e));
        let mut padded = x.clone();
        padded.resize(x.len() + l, 0.0);
        let y = run(&mut fx, &padded, 256);
        let d = lufs(&y[l..]) - dry;
        eprintln!("{:<14} {d:+.2} LU", e.name());
        worst.push((e, d));
    }
    for (e, d) in worst {
        assert!(d.abs() <= 1.0, "{e:?}: {d:+.2} LU");
    }
}

#[test]
fn the_effects_have_names_ids_macros_and_sane_values() {
    for e in VoiceEffect::ALL {
        assert_eq!(VoiceEffect::from_id(e.id()), Some(e));
        assert!(!e.name().is_empty() && !e.description().is_empty());
        for a in [0.0, 25.0, 50.0, 75.0, 100.0, f32::NAN] {
            let mut p = e.params_at(a);
            assert!(p.clamp_all_report().is_empty(), "{e:?} at {a}");
        }
    }
    for e in VoiceEffect::READY {
        assert!(e.macro_label().is_some(), "{e:?}");
        assert_ne!(e.params(), VoiceFxParams::default(), "{e:?}");
    }
    assert_eq!(VoiceEffect::Off.params(), VoiceFxParams::default());
    let d = VoiceEffect::Disguise.description();
    assert!(d.contains("harder to recognise") && d.contains("not a privacy tool"));
    assert_eq!(VoiceEffect::Deeper.params().pitch_st, -4.0);
    assert_eq!(VoiceEffect::Tiny.params().formant_st, 6.0);
    assert!(VoiceEffect::Giant.params_at(100.0).pitch_st < VoiceEffect::Giant.params().pitch_st);
}

#[test]
fn the_parameter_metadata_is_complete_and_consistent() {
    let mut ids = std::collections::HashSet::new();
    let defaults = VoiceFxParams::default();
    for i in FX_PARAMS {
        assert!(ids.insert(i.id), "duplicate {}", i.id);
        assert_eq!(i.id, format!("voice-fx.{}", i.key));
        assert!(i.min < i.max && i.step > 0.0);
        assert!(i.default >= i.min && i.default <= i.max, "{}", i.id);
        assert_eq!(defaults.get(i.id), Some(i.default), "{}", i.id);
        assert_eq!(fx_param(i.key), Some(i));
        let mut p = VoiceFxParams::default();
        assert_eq!(p.set(i.id, i.max + 1000.0), Ok(i.max));
        assert_eq!(p.get(i.key), Some(i.max));
        assert_eq!(p.set(i.id, i.min - 1000.0), Ok(i.min));
        assert!(p.set(i.id, f32::NAN).is_err());
    }
    assert_eq!(ids.len(), 24);
    assert!(VoiceFxParams::default().set("voice-fx.nope", 1.0).is_err());
    assert_eq!(
        fx_param("voice-fx.bits").map(|i| i.clamp(9.4)),
        Some(9.0),
        "bits snap to whole numbers"
    );
}

#[test]
fn every_effect_round_trips_through_toml_byte_for_byte() {
    for e in VoiceEffect::ALL {
        let p = e.to_preset();
        let text = p.to_toml();
        let loaded =
            VoiceEffectPreset::from_toml(&text).unwrap_or_else(|err| panic!("{e:?}: {err}"));
        assert!(loaded.clamped.is_empty(), "{e:?}: {:?}", loaded.clamped);
        assert_eq!(loaded.effect, p);
        assert_eq!(loaded.effect.to_toml(), text, "{e:?}");
    }
    let text = VoiceEffect::Robot.to_preset().to_toml();
    for line in [
        "schema = 1",
        "id = \"robot\"",
        "name = \"Robot\"",
        "[params]",
        "ring_hz = 50.0",
        "ring_mix_pct = 100.0",
    ] {
        assert!(
            text.lines().any(|l| l == line),
            "missing {line:?} in\n{text}"
        );
    }
}

#[test]
fn toml_refuses_unknown_keys_and_other_schemas_and_clamps_values() {
    let good = VoiceEffectPreset {
        schema: VOICE_EFFECT_SCHEMA,
        id: "my-robot".into(),
        name: "My robot".into(),
        params: VoiceEffect::Robot.params(),
    }
    .to_toml();
    let unknown = good.replace("[params]", "colour = \"red\"\n[params]\nwobble = 3.0");
    match VoiceEffectPreset::from_toml(&unknown) {
        Err(PresetError::UnknownKeys(k)) => {
            assert_eq!(k, vec!["colour".to_string(), "params.wobble".to_string()])
        }
        other => panic!("{other:?}"),
    }
    let newer = good.replace("schema = 1", "schema = 2");
    assert_eq!(
        VoiceEffectPreset::from_toml(&newer),
        Err(PresetError::Schema(2))
    );
    let no_schema = good.replace("schema = 1\n", "");
    assert!(matches!(
        VoiceEffectPreset::from_toml(&no_schema),
        Err(PresetError::Parse(_))
    ));
    let bad_id = good.replace("id = \"my-robot\"", "id = \"My Robot\"");
    assert!(matches!(
        VoiceEffectPreset::from_toml(&bad_id),
        Err(PresetError::BadId(_))
    ));
    let wild = good
        .replace("ring_hz = 50.0", "ring_hz = 99999.0")
        .replace("pitch_st = 0.0", "pitch_st = -40.0")
        .replace("bits = 24.0", "bits = nan");
    let loaded = VoiceEffectPreset::from_toml(&wild).unwrap();
    assert_eq!(loaded.effect.params.ring_hz, 1000.0);
    assert_eq!(loaded.effect.params.pitch_st, -12.0);
    assert_eq!(loaded.effect.params.bits, 24.0);
    let mut c = loaded.clamped.clone();
    c.sort();
    assert_eq!(
        c,
        vec!["voice-fx.bits", "voice-fx.pitch", "voice-fx.ring-freq"]
    );
    // A missing value takes its default.
    let partial = "schema = 1\nid = \"x\"\nname = \"X\"\n[params]\npitch_st = 3.0\n";
    let loaded = VoiceEffectPreset::from_toml(partial).unwrap();
    assert_eq!(loaded.effect.params.pitch_st, 3.0);
    assert_eq!(loaded.effect.params.mix_pct, 100.0);
}

/// Your own effect with the echo (or the room, or the comb) turned to 0 and up again much later
/// must not play what was said before it was turned off.
#[test]
fn an_echo_turned_up_again_never_plays_old_speech() {
    let echo = VoiceFxParams {
        echo_mix_pct: 60.0,
        echo_ms: 400.0,
        echo_feedback_pct: 40.0,
        ..VoiceFxParams::default()
    };
    let room = VoiceFxParams {
        space_mix_pct: 60.0,
        ..VoiceFxParams::default()
    };
    let comb = VoiceFxParams {
        comb_feedback_pct: 70.0,
        comb_ms: 20.0,
        ..VoiceFxParams::default()
    };
    for (name, on) in [("echo", echo), ("room", room), ("comb", comb)] {
        let mut fx = fresh(VoiceFxSettings::custom(on));
        run(&mut fx, &vowel(120.0, &[(700.0, 80.0)], 1.5), 480);
        fx.set_settings(VoiceFxSettings::custom(VoiceFxParams::default()));
        let quiet = vec![0.0; SR as usize * 3];
        run(&mut fx, &quiet, 480);
        fx.set_settings(VoiceFxSettings::custom(on));
        let out = run(&mut fx, &quiet, 480);
        let peak = out.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(peak < 1.0e-4, "{name}: old speech comes back at {peak}");
    }
}

/// 44.1, 48 and 96 kHz and awkward block sizes: 25 ms, finite, the same whatever the block, and
/// no slow denormal tail that never ends.
#[test]
fn other_sample_rates_and_odd_blocks_work() {
    for rate in [44_100u32, 48_000, 96_000] {
        let latency = VoiceFx::latency_for(rate);
        assert_eq!(latency, (0.025 * rate as f32).round() as usize);
        let x: Vec<f32> = (0..rate as usize / 2)
            .map(|i| {
                let t = i as f64 / f64::from(rate);
                let s: f64 = (1..=12)
                    .map(|h| (2.0 * PI * 130.0 * f64::from(h) * t).cos() / f64::from(h))
                    .sum();
                (0.15 * s) as f32
            })
            .chain(std::iter::repeat_n(0.0, rate as usize / 10))
            .collect();
        for effect in VoiceEffect::READY {
            let s = VoiceFxSettings::effect_at(effect, 100.0);
            let go = |block: usize| {
                let mut fx = VoiceFx::new(rate, s);
                assert_eq!(fx.latency(), latency);
                let y = run(&mut fx, &x, block);
                assert_eq!(fx.fault(), None, "{effect:?} at {rate} Hz");
                y
            };
            let whole = go(4096);
            assert!(whole.iter().all(|v| v.is_finite() && v.abs() < 4.0));
            let loud = whole[rate as usize / 4..rate as usize / 2]
                .iter()
                .fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(loud > 0.01, "{effect:?} at {rate} Hz is silent");
            for block in [1, 333] {
                assert_eq!(whole, go(block), "{effect:?} at {rate} Hz, block {block}");
            }
        }
        // The pitch really moves at this rate too.
        let up = VoiceFxParams {
            pitch_st: 7.0,
            ..VoiceFxParams::default()
        };
        let y = run(
            &mut VoiceFx::new(rate, VoiceFxSettings::custom(up)),
            &x,
            512,
        );
        let mut tracker = PitchTracker::new(rate);
        tracker.process(&y[..rate as usize / 2]);
        let f0 = tracker.pitch_hz().expect("voiced");
        let want = 130.0 * 2f32.powf(7.0 / 12.0);
        assert!(
            (f0 / want - 1.0).abs() < 0.03,
            "{f0} Hz at {rate} Hz, not {want}"
        );
    }
}
