//! Phase 14: noise suppression with an amount.

mod common;
use common::*;
use nv_dsp::{NoiseSuppressor, Stage, UnsupportedRate};

const SR: u32 = 48_000;

/// A voice-like test signal: a harmonic buzz around 140 Hz with a slow vibrato, in syllables.
fn buzz(seconds: f64) -> Vec<f32> {
    let n = (seconds * f64::from(SR)) as usize;
    let mut phase = 0.0f64;
    (0..n)
        .map(|i| {
            let t = i as f64 / f64::from(SR);
            let f0 = 140.0 + 15.0 * (2.0 * std::f64::consts::PI * 3.0 * t).sin();
            phase += 2.0 * std::f64::consts::PI * f0 / f64::from(SR);
            let mut v = 0.0;
            for h in 1..=12 {
                v += (phase * h as f64).sin() / h as f64;
            }
            let syllable = (2.0 * std::f64::consts::PI * 2.0 * t).sin().max(0.0);
            (0.15 * v * syllable) as f32
        })
        .collect()
}

#[test]
fn only_48_khz() {
    assert_eq!(
        NoiseSuppressor::new(44_100, 50.0).unwrap_err(),
        UnsupportedRate(44_100)
    );
    assert!(NoiseSuppressor::new(SR, 50.0).is_ok());
}

#[test]
fn latency_is_two_frames() {
    let ns = NoiseSuppressor::new(SR, 100.0).unwrap();
    assert_eq!(ns.latency(), 960);
}

#[test]
fn zero_percent_is_the_input_delayed() {
    let input = {
        let mut x = buzz(1.0);
        for (v, n) in x.iter_mut().zip(white_noise(0.05, 48_000, 7)) {
            *v += n;
        }
        x
    };
    for block in [480, 128, 37, 1000] {
        let mut ns = NoiseSuppressor::new(SR, 0.0).unwrap();
        let lat = ns.latency();
        let mut out = input.clone();
        in_blocks(&mut out, block, |b| ns.process(b));
        assert!(out[..lat].iter().all(|&v| v == 0.0));
        assert_eq!(&out[lat..], &input[..input.len() - lat], "block {block}");
    }
}

#[test]
fn hundred_percent_takes_white_noise_with_a_voice_down_10_db() {
    // The plan's test: a voice plus white noise, at several noise levels. The noise is measured
    // where the voice pauses.
    for amp in [0.003f32, 0.01, 0.02, 0.05] {
        let mut ns = NoiseSuppressor::new(SR, 100.0).unwrap();
        let voice = buzz(4.0);
        let noise = white_noise(amp, voice.len(), 11);
        let mut out: Vec<f32> = voice.iter().zip(&noise).map(|(v, n)| v + n).collect();
        in_blocks(&mut out, 512, |b| ns.process(b));
        let lat = ns.latency();
        // Syllables are the positive half of a 2 Hz sine, so the second half of every 0.5 s
        // is a pause. The first second is skipped while the network settles.
        let mut gap_in = Vec::new();
        let mut gap_out = Vec::new();
        for k in 2..8 {
            let start = k * 24_000 + 13_000;
            let end = k * 24_000 + 23_000;
            gap_in.extend_from_slice(&noise[start..end]);
            gap_out.extend_from_slice(&out[start + lat..end + lat]);
        }
        let drop = rms_db(&gap_in) - rms_db(&gap_out);
        eprintln!("noise at {:.1} dB RMS: {drop:.1} dB less", rms_db(&noise));
        assert!(drop >= 10.0, "noise {amp}: only {drop:.1} dB less");
    }
}

#[test]
fn log_white_noise_alone() {
    // RNNoise is trained on speech with noise. On white noise with no voice at all it is
    // erratic (from 1 dB to over 20 dB less, depending on the level), so this only logs.
    for amp in [0.003f32, 0.03, 0.1] {
        let mut ns = NoiseSuppressor::new(SR, 100.0).unwrap();
        let input = white_noise(amp, 3 * 48_000, 3);
        let mut out = input.clone();
        in_blocks(&mut out, 256, |b| ns.process(b));
        let lat = ns.latency();
        let before = rms_db(&input[48_000..input.len() - lat]);
        let after = rms_db(&out[48_000 + lat..]);
        eprintln!("white noise alone: {before:.1} dB in, {after:.1} dB out");
        assert!(after.is_finite() && after <= before + 0.5);
    }
}

#[test]
fn delay_lines_up_with_the_reported_latency() {
    // At 100 % a clean voice-like signal mostly passes; its best match with the input is at
    // the reported latency.
    let mut ns = NoiseSuppressor::new(SR, 100.0).unwrap();
    let input = buzz(3.0);
    let mut out = input.clone();
    in_blocks(&mut out, 300, |b| ns.process(b));
    let a = &input[48_000..120_000];
    let best = (0..2000)
        .max_by(|&x, &y| {
            let c = |lag: usize| -> f64 {
                a.iter()
                    .zip(&out[48_000 + lag..])
                    .map(|(p, q)| f64::from(*p) * f64::from(*q))
                    .sum()
            };
            c(x).total_cmp(&c(y))
        })
        .unwrap();
    eprintln!("best lag {best}");
    assert!(best.abs_diff(ns.latency()) <= 2, "best lag {best}");
}

#[test]
fn nan_gives_silence_and_a_fault() {
    let mut ns = NoiseSuppressor::new(SR, 100.0).unwrap();
    let mut buf = vec![0.1f32; 480];
    buf[100] = f32::NAN;
    ns.process(&mut buf);
    assert!(buf.iter().all(|&v| v == 0.0));
    assert!(ns.fault().is_some());
    let mut good = white_noise(0.1, 4800, 1);
    ns.process(&mut good);
    assert!(good.iter().all(|v| v.is_finite()));
    ns.clear_fault();
    assert!(ns.fault().is_none());
}

#[test]
fn listen_gives_delayed_in_minus_out_and_identical_denoised_output() {
    let voice = buzz(2.5);
    let noise = white_noise(0.02, voice.len(), 19);
    let input: Vec<f32> = voice.iter().zip(&noise).map(|(v, n)| v + n).collect();

    for amount_pct in [0.0f32, 50.0, 100.0] {
        let mut plain = NoiseSuppressor::new(SR, amount_pct).unwrap();
        let mut out_plain = input.clone();
        in_blocks(&mut out_plain, 137, |b| plain.process(b));

        let mut split = NoiseSuppressor::new(SR, amount_pct).unwrap();
        let mut out_split = input.clone();
        let mut removed = vec![0.0f32; input.len()];
        for (o, r) in out_split.chunks_mut(137).zip(removed.chunks_mut(137)) {
            split.process_split(o, r);
        }

        assert_eq!(
            out_split, out_plain,
            "amount {amount_pct}: main output differs"
        );
        let lat = split.latency();
        assert_eq!(lat, 960);
        // Before the 20 ms latency, both output and removed residual are zero.
        assert!(out_split[..lat].iter().all(|&v| v == 0.0));
        assert!(removed[..lat].iter().all(|&v| v == 0.0));
        // After the 20 ms latency, out + removed == input delayed by 960 samples.
        for i in lat..input.len() {
            let recon = out_split[i] + removed[i];
            assert!(
                (recon - input[i - lat]).abs() < 1e-6,
                "amount {amount_pct} sample {i}: {recon} vs {}",
                input[i - lat]
            );
        }
        if amount_pct == 0.0 {
            assert!(removed.iter().all(|&v| v == 0.0));
        } else {
            // After settling, the residual carries non-trivial removed noise energy.
            assert!(
                rms_db(&removed[SR as usize..]) > -55.0,
                "amount {amount_pct}: residual too quiet ({:.1} dB)",
                rms_db(&removed[SR as usize..])
            );
        }
    }

    // Non-finite input zeroes both output and removed residual and raises a fault.
    let mut ns = NoiseSuppressor::new(SR, 100.0).unwrap();
    let mut warmup = input[..2000].to_vec();
    let mut rem = vec![0.0f32; warmup.len()];
    ns.process_split(&mut warmup, &mut rem);
    let mut bad = vec![0.1f32; 480];
    bad[100] = f32::NAN;
    let mut rem_bad = vec![1.0f32; 480];
    ns.process_split(&mut bad, &mut rem_bad);
    assert!(bad.iter().all(|&v| v == 0.0));
    assert!(rem_bad.iter().all(|&v| v == 0.0));
    assert!(ns.fault().is_some());
}
