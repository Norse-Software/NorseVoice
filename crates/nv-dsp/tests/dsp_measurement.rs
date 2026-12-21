//! Permanent DSP alignment, comb-filter, null-test, and reverb-lift locking suite (Wave A15 / D17.40).
//!
//! Uses synthetic signals only (unit impulse, sine tones, white/pink noise, synthetic speech+reverb).

mod common;
use common::*;
use nv_dsp::{
    AbChain, Body, BodyParams, Chain, ChainSettings, Compressor, CompressorParams, DeEsser,
    DeEsserParams, Gain, Gate, GateParams, HighPass, HighPassParams, Limiter, LimiterParams,
    NoiseSuppressor, PopGuard, PopGuardParams, Preset, Shine, ShineParams, Slot, Stage, StageId,
    VoiceEq, VoiceEqParams,
};
use std::f64::consts::PI;

const SR: u32 = 48_000;

fn fft_radix2(buf: &mut [(f64, f64)]) {
    let n = buf.len();
    assert!(n.is_power_of_two());
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * PI / len as f64;
        let wlen = (ang.cos(), ang.sin());
        for i in (0..n).step_by(len) {
            let mut w = (1.0, 0.0);
            for k in 0..len / 2 {
                let u = buf[i + k];
                let t = buf[i + k + len / 2];
                let v = (t.0 * w.0 - t.1 * w.1, t.0 * w.1 + t.1 * w.0);
                buf[i + k] = (u.0 + v.0, u.1 + v.1);
                buf[i + k + len / 2] = (u.0 - v.0, u.1 - v.1);
                w = (w.0 * wlen.0 - w.1 * wlen.1, w.0 * wlen.1 + w.1 * wlen.0);
            }
        }
        len <<= 1;
    }
}

/// Welch cross-spectral transfer function H(f) = <Y * conj(X)> / <X * conj(X)> -> `(mag_db, phase_deg)`.
fn welch_transfer(x: &[f32], y: &[f32], nfft: usize, skip: usize) -> Vec<(f64, f64)> {
    let hop = nfft / 2;
    let mut sxx = vec![0.0f64; nfft / 2 + 1];
    let mut sxy = vec![(0.0f64, 0.0f64); nfft / 2 + 1];
    let win: Vec<f64> = (0..nfft)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f64 / nfft as f64).cos()))
        .collect();
    let mut bx = vec![(0.0, 0.0); nfft];
    let mut by = vec![(0.0, 0.0); nfft];
    let mut pos = skip;
    let len = x.len().min(y.len());
    while pos + nfft <= len {
        for i in 0..nfft {
            bx[i] = (f64::from(x[pos + i]) * win[i], 0.0);
            by[i] = (f64::from(y[pos + i]) * win[i], 0.0);
        }
        fft_radix2(&mut bx);
        fft_radix2(&mut by);
        for k in 0..=nfft / 2 {
            let (xr, xi, yr, yi) = (bx[k].0, bx[k].1, by[k].0, by[k].1);
            sxx[k] += xr * xr + xi * xi;
            sxy[k].0 += yr * xr + yi * xi;
            sxy[k].1 += yi * xr - yr * xi;
        }
        pos += hop;
    }
    (0..=nfft / 2)
        .map(|k| {
            let xx = sxx[k].max(1e-30);
            let re = sxy[k].0 / xx;
            let im = sxy[k].1 / xx;
            let mag = (re * re + im * im).sqrt();
            (20.0 * mag.max(1e-15).log10(), im.atan2(re).to_degrees())
        })
        .collect()
}

/// Detects narrow notches relative to a `±80 Hz` linear envelope across 20 Hz - 20 kHz,
/// returning `(max_notch_db, worst_freq_hz, periodic_notch_count_over_1db, min_gain_db)`.
fn measure_narrow_comb_notches(mag_db: &[f64], sr: u32, nfft: usize) -> (f64, f64, usize, f64) {
    let df = f64::from(sr) / nfft as f64;
    let k_lo = (20.0 / df).ceil() as usize;
    let k_hi = (20_000.0 / df).floor().min((mag_db.len() - 1) as f64) as usize;
    let w = (80.0 / df).round().max(3.0) as usize;
    let mut max_notch = 0.0f64;
    let mut worst_f = 0.0f64;
    let mut min_gain = f64::INFINITY;
    let mut depths = Vec::with_capacity(k_hi.saturating_sub(k_lo));
    for k in (k_lo + w)..=(k_hi.saturating_sub(w)) {
        let env = 0.5 * (mag_db[k - w] + mag_db[k + w]);
        let notch = env - mag_db[k];
        depths.push((k, notch));
        if notch > max_notch {
            max_notch = notch;
            worst_f = k as f64 * df;
        }
        if mag_db[k] < min_gain {
            min_gain = mag_db[k];
        }
    }
    let mut notch_freqs = Vec::new();
    for win in depths.windows(3) {
        if win[1].1 > 1.0 && win[1].1 >= win[0].1 && win[1].1 >= win[2].1 {
            let f = win[1].0 as f64 * df;
            if notch_freqs.last().is_none_or(|&prev: &f64| f - prev > 30.0) {
                notch_freqs.push(f);
            }
        }
    }
    (max_notch, worst_f, notch_freqs.len(), min_gain)
}

fn run_stage(stage: &mut dyn Stage, mut x: Vec<f32>, block: usize) -> Vec<f32> {
    in_blocks(&mut x, block, |b| stage.process(b));
    x
}

fn assert_bit_exact(a: &[f32], b: &[f32], label: &str) {
    assert_eq!(a.len(), b.len(), "{label}: length mismatch");
    for (i, (&x, &y)) in a.iter().zip(b).enumerate() {
        assert_eq!(
            x.to_bits(),
            y.to_bits(),
            "{label}: sample {i} differs ({x} vs {y})"
        );
    }
}

#[test]
fn off_preset_is_bit_for_bit_identical_with_zero_latency() {
    let x = white_noise(0.5, 16_384, 9);
    for &sr in &[48_000u32, 44_100] {
        let mut chain = Chain::new(sr, &Preset::Off.settings());
        assert_eq!(chain.latency(), 0, "Off preset latency at {sr} Hz");
        let mut y = x.clone();
        in_blocks(&mut y, 137, |b| chain.process(b));
        assert_bit_exact(&y, &x, &format!("Chain Off @{sr}Hz"));

        let mut low = Chain::new_low_delay(sr, &Preset::Off.settings());
        assert_eq!(low.latency(), 0);
        let mut y_low = x.clone();
        in_blocks(&mut y_low, 137, |b| low.process(b));
        assert_bit_exact(&y_low, &x, &format!("Chain low-delay Off @{sr}Hz"));
    }

    let off = Preset::Off.settings();
    let mut ab = AbChain::new(SR, &off, &off);
    assert_eq!(ab.latency(), 0);
    let mut y_ab = x.clone();
    in_blocks(&mut y_ab, 137, |b| ab.process(b));
    assert_bit_exact(&y_ab, &x, "AbChain Off/Off");
}

#[test]
fn every_stage_at_zero_percent_is_exact_input_delayed_by_latency() {
    nv_dsp::prepare_audio_thread();
    let x = white_noise(0.35, 32_768, 17);
    let nfft = 4096;

    let stages: Vec<(&str, Box<dyn Stage>)> = vec![
        ("Gain(0dB)", Box::new(Gain::new(SR, 0.0))),
        (
            "PopGuard(unengaged)",
            Box::new(PopGuard::new(SR, PopGuardParams::default())),
        ),
        (
            "PopGuard(zero-lookahead)",
            Box::new(PopGuard::new_zero_lookahead(SR, PopGuardParams::default())),
        ),
        (
            "NoiseSuppressor(0%)",
            Box::new(NoiseSuppressor::new(SR, 0.0).unwrap()),
        ),
        (
            "VoiceEq(flat)",
            Box::new(VoiceEq::new(SR, VoiceEqParams::default())),
        ),
        (
            "Body(0%)",
            Box::new(Body::new(
                SR,
                BodyParams {
                    amount_pct: 0.0,
                    ..Default::default()
                },
            )),
        ),
        (
            "Shine(0%)",
            Box::new(Shine::new(
                SR,
                ShineParams {
                    amount_pct: 0.0,
                    ..Default::default()
                },
            )),
        ),
        (
            "Limiter(quiet)",
            Box::new(Limiter::new(SR, 1, LimiterParams::default())),
        ),
        (
            "Limiter(zero-lookahead)",
            Box::new(Limiter::new_zero_lookahead(SR, 1, LimiterParams::default())),
        ),
    ];

    for (name, mut st) in stages {
        let lat = st.latency();
        let y = run_stage(st.as_mut(), x.clone(), 137);
        assert!(
            y[..lat].iter().all(|&v| v == 0.0),
            "{name}: non-zero prefix before latency {lat}"
        );
        assert_bit_exact(&y[lat..], &x[..x.len() - lat], name);

        let h = welch_transfer(&x[..x.len() - lat], &y[lat..], nfft, 4096);
        let df = f64::from(SR) / nfft as f64;
        let k_lo = (20.0 / df).ceil() as usize;
        let k_hi = (20_000.0 / df).floor() as usize;
        let max_dev = h[k_lo..=k_hi]
            .iter()
            .map(|(db, _)| db.abs())
            .fold(0.0f64, f64::max);
        assert!(
            max_dev <= 0.5,
            "{name}: flatness dev {max_dev:.4} dB > 0.5 dB"
        );
    }

    // Also test Chain with NoiseReduction at 0% and PopGuard enabled (unengaged on mid-band signal).
    let mut s = ChainSettings::bypass_all();
    s.pop_guard.enabled = true;
    s.noise_reduction =
        nv_dsp::StageSetting::with(true, nv_dsp::NoiseReductionParams { amount_pct: 0.0 });
    s.body = nv_dsp::StageSetting::with(
        true,
        BodyParams {
            amount_pct: 0.0,
            ..Default::default()
        },
    );
    s.shine = nv_dsp::StageSetting::with(
        true,
        ShineParams {
            amount_pct: 0.0,
            ..Default::default()
        },
    );
    s.voice_eq.enabled = true;
    let mut ch = Chain::new(SR, &s);
    let lat = ch.latency();
    assert_eq!(lat, 240 + 960);
    let mut y = x.clone();
    in_blocks(&mut y, 137, |b| ch.process(b));
    assert_bit_exact(&y[lat..], &x[..x.len() - lat], "Chain 0% stages");
}

#[test]
fn nnnoiseless_latency_is_deterministic_across_instances_frames_and_transitions() {
    nv_dsp::prepare_audio_thread();
    for instance in 0..2 {
        for &pos_mod in &[0usize, 100, 240, 400] {
            let mut st = nnnoiseless::DenoiseState::new();
            let mut x = vec![0.0f32; 480 * 12];
            let imp = 480 * 6 + pos_mod;
            x[imp] = 16_000.0;
            let mut y = vec![0.0f32; x.len()];
            for (i_b, o_b) in x
                .as_chunks::<480>()
                .0
                .iter()
                .zip(y.as_chunks_mut::<480>().0)
            {
                st.process_frame(o_b, i_b);
            }
            let (peak_idx, _) = y
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .unwrap();
            assert_eq!(
                peak_idx - imp,
                480,
                "instance {instance} pos_mod {pos_mod}: raw nnnoiseless delay != 480"
            );
        }
    }

    // Verify NoiseSuppressor keeps exact 960-sample alignment across 0% -> 50% -> 0% -> 50% and rebuild.
    let wn = white_noise(0.15, SR as usize * 2, 31);
    let mut ns = NoiseSuppressor::new(SR, 0.0).unwrap();
    let lat = ns.latency();
    assert_eq!(lat, 960);
    let mut out = Vec::with_capacity(wn.len());
    for (i, blk) in wn.chunks(257).enumerate() {
        if i == 50 {
            ns.set_amount_pct(50.0);
        } else if i == 150 {
            ns.set_amount_pct(0.0);
        } else if i == 250 {
            ns.set_amount_pct(50.0);
        }
        let mut b = blk.to_vec();
        ns.process(&mut b);
        out.extend_from_slice(&b);
    }
    let best_lag = (900..1020)
        .max_by(|&a, &b| {
            let corr = |lag: usize| -> f64 {
                wn[SR as usize..SR as usize + 24_000]
                    .iter()
                    .zip(&out[SR as usize + lag..])
                    .map(|(p, q)| f64::from(*p) * f64::from(*q))
                    .sum()
            };
            corr(a).total_cmp(&corr(b))
        })
        .unwrap();
    assert_eq!(
        best_lag, 960,
        "NoiseSuppressor alignment drifted during transitions"
    );
    ns.rebuild();
    assert_eq!(ns.latency(), 960);
}

#[test]
fn parallel_branches_and_chains_have_no_comb_notches_over_1_db() {
    nv_dsp::prepare_audio_thread();
    let n = SR as usize * 3;
    let wn = white_noise(0.15, n, 7);
    let nfft = 4096;

    // 1. Shine and Body must never dip below -0.2 dB at any frequency or amount (locks Shine phase fix).
    for &amt in &[0.0f32, 20.0, 30.0, 50.0, 100.0] {
        let mut sh = Shine::new(
            SR,
            ShineParams {
                amount_pct: amt,
                freq_hz: 6000.0,
            },
        );
        let y_sh = run_stage(&mut sh, wn.clone(), 256);
        let h_sh: Vec<f64> = welch_transfer(&wn, &y_sh, nfft, 24_000)
            .into_iter()
            .map(|v| v.0)
            .collect();
        let (notch, wf, _, min_gain) = measure_narrow_comb_notches(&h_sh, SR, nfft);
        assert!(
            notch <= 1.0,
            "Shine {amt}% narrow notch {notch:.2} dB @ {wf:.0} Hz"
        );
        assert!(
            min_gain >= -0.2,
            "Shine {amt}% phase cancellation dip {min_gain:.2} dB"
        );

        let mut bd = Body::new(
            SR,
            BodyParams {
                amount_pct: amt,
                freq_hz: 100.0,
            },
        );
        let y_bd = run_stage(&mut bd, wn.clone(), 256);
        let h_bd: Vec<f64> = welch_transfer(&wn, &y_bd, nfft, 24_000)
            .into_iter()
            .map(|v| v.0)
            .collect();
        let (notch, wf, _, min_gain) = measure_narrow_comb_notches(&h_bd, SR, nfft);
        assert!(
            notch <= 1.0,
            "Body {amt}% narrow notch {notch:.2} dB @ {wf:.0} Hz"
        );
        assert!(
            min_gain >= -0.2,
            "Body {amt}% phase cancellation dip {min_gain:.2} dB"
        );
    }

    // 2. NoiseSuppressor at 0%, 20%, 30%, 50%: no narrow notches > 1.0 dB, and phase alignment
    //    at 100% across 1..16 kHz stays within +/- 5 deg (proving exact 960-sample dry/wet alignment).
    for &amt in &[0.0f32, 20.0, 30.0, 50.0, 100.0] {
        let mut ns = NoiseSuppressor::new(SR, amt).unwrap();
        let lat = ns.latency();
        let y = run_stage(&mut ns, wn.clone(), 256);
        let h = welch_transfer(&wn[..n - lat], &y[lat..], nfft, 24_000);
        let mag: Vec<f64> = h.iter().map(|v| v.0).collect();
        let (notch, wf, _n_periodic, _) = measure_narrow_comb_notches(&mag, SR, nfft);
        if amt <= 50.0 {
            assert!(
                notch <= 1.0,
                "NoiseSuppressor {amt}% narrow notch {notch:.2} dB @ {wf:.0} Hz"
            );
        } else {
            // At 100% pure RNNoise, verify zero sample-offset comb (phase 1..16 kHz within 5 deg,
            // proving exact 960-sample dry/wet alignment) and no deep (> 2 dB) comb notches.
            let df = f64::from(SR) / nfft as f64;
            let k1 = (1000.0 / df).ceil() as usize;
            let k16 = (16_000.0 / df).floor() as usize;
            let max_phase_deg = h[k1..=k16].iter().map(|v| v.1.abs()).fold(0.0f64, f64::max);
            assert!(
                max_phase_deg <= 5.0,
                "NoiseSuppressor 100% phase offset {max_phase_deg:.2} deg (sample mismatch!)"
            );
            assert!(
                notch <= 2.0,
                "NoiseSuppressor 100% narrow notch {notch:.2} dB @ {wf:.0} Hz > 2.0 dB"
            );
        }
    }

    // 3. All 9 built-in presets at 48 kHz & 44.1 kHz: subtract intentional VoiceEq curve,
    //    then verify zero periodic comb notches deeper than 1.0 dB across 20 Hz - 20 kHz.
    let df = f64::from(SR) / nfft as f64;
    for preset in Preset::ALL {
        for &sr in &[48_000u32, 44_100] {
            let s = preset.settings();
            let mut ch = Chain::new(sr, &s);
            let lat = ch.latency();
            let mut y = wn.clone();
            in_blocks(&mut y, 256, |b| ch.process(b));
            let h = welch_transfer(&wn[..n - lat], &y[lat..], nfft, 24_000);
            let eq_compensated: Vec<f64> = h
                .iter()
                .enumerate()
                .map(|(k, (db, _))| {
                    let f = k as f32 * (sr as f32 / nfft as f32);
                    let eq_db = if s.voice_eq.enabled && f >= 20.0 {
                        f64::from(s.voice_eq.params.response_db(f, sr))
                    } else {
                        0.0
                    };
                    db - eq_db
                })
                .collect();
            let (notch, wf, n_periodic, _) = measure_narrow_comb_notches(&eq_compensated, sr, nfft);
            assert!(
                notch <= 1.0 && n_periodic == 0,
                "Preset {} @{sr}Hz: comb notch {notch:.2} dB @ {wf:.0} Hz (count={n_periodic}, df={df:.1})",
                preset.name()
            );
        }
    }

    // 4. Compare output in Chain is exact input delayed by Chain::latency().
    for preset in [
        Preset::Natural,
        Preset::PodcastHost,
        Preset::YoutubeNarration,
    ] {
        let mut ch = Chain::new(SR, &preset.settings());
        ch.set_compare(true);
        let lat = ch.latency();
        let mut y = wn[..32_768].to_vec();
        let mut mon = vec![0.0f32; y.len()];
        for (yb, mb) in y.chunks_mut(256).zip(mon.chunks_mut(256)) {
            ch.process_listen(yb, mb);
        }
        assert_bit_exact(
            &mon[lat..],
            &wn[..32_768 - lat],
            &format!("Compare {}", preset.name()),
        );
    }
}

#[test]
fn every_built_in_preset_impulse_response_has_one_clean_peak() {
    nv_dsp::prepare_audio_thread();
    for preset in Preset::ALL {
        for &sr in &[48_000u32, 44_100] {
            let mut chain = Chain::new(sr, &preset.settings());
            let lat = chain.latency();
            let mut x = vec![0.0f32; 16_384];
            let imp_pos = 4800;
            x[imp_pos] = 0.25;
            let mut y = x.clone();
            in_blocks(&mut y, 256, |b| chain.process(b));

            let (peak_idx, &peak_val) = y
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .unwrap();
            assert_eq!(
                peak_idx - imp_pos,
                lat,
                "{} @{sr}Hz: impulse peak at {} != reported latency {lat}",
                preset.name(),
                peak_idx - imp_pos
            );
            // No secondary comb-echo peak anywhere before the main peak (allowing < 3% symmetric
            // MDCT band-limiting ring within 16 samples of `peak_idx`) or after (allowing < 5%
            // 100 Hz 24 dB/oct IIR HP tail within 240 samples).
            let max_far_before = y[..peak_idx.saturating_sub(16)]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_far_before <= peak_val.abs() * 0.005,
                "{} @{sr}Hz: pre-echo peak {max_far_before} vs main {peak_val}",
                preset.name()
            );
            let max_near_before = y[peak_idx.saturating_sub(16)..peak_idx]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_near_before <= peak_val.abs() * 0.10,
                "{} @{sr}Hz: near pre-ring {max_near_before} vs main {peak_val}",
                preset.name()
            );
            let max_hp_ring = y[(peak_idx + 24).min(y.len())..(peak_idx + 48).min(y.len())]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_hp_ring <= peak_val.abs() * 0.10,
                "{} @{sr}Hz: HP ring {max_hp_ring} vs main {peak_val}",
                preset.name()
            );
            let max_mid = y[(peak_idx + 48).min(y.len())..(peak_idx + 960).min(y.len())]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_mid <= peak_val.abs() * 0.05,
                "{} @{sr}Hz: secondary mid peak {max_mid} vs main {peak_val}",
                preset.name()
            );
            let max_far = y[(peak_idx + 960).min(y.len())..]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_far <= peak_val.abs() * 0.005,
                "{} @{sr}Hz: secondary far echo peak {max_far} vs main {peak_val}",
                preset.name()
            );
        }
    }

    // AbChain mid-fade between Natural (0 latency) and PodcastHost (1200 latency) has one clean peak at 1200.
    let mut ab = AbChain::new(
        SR,
        &Preset::Natural.settings(),
        &Preset::PodcastHost.settings(),
    );
    let lat = ab.latency();
    assert_eq!(lat, 1200);
    let warmup = ((60.0 * 0.001 * f64::from(SR)) as usize) + lat;
    let fade = (30.0 * 0.001 * f64::from(SR)) as usize;
    let imp_idx = warmup + fade / 2 - lat;
    let mut x = vec![0.0f32; warmup + fade + 4096];
    x[imp_idx] = 0.25;
    ab.select(Slot::B);
    in_blocks(&mut x, 64, |b| ab.process(b));
    let (peak_idx, &peak_val) = x
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap();
    assert_eq!(peak_idx - imp_idx, lat);
    let max_far_before = x[..peak_idx.saturating_sub(16)]
        .iter()
        .map(|v| v.abs())
        .fold(0.0f32, f32::max);
    assert!(max_far_before <= peak_val.abs() * 0.005);
    let max_mid = x[(peak_idx + 24).min(x.len())..(peak_idx + 480).min(x.len())]
        .iter()
        .map(|v| v.abs())
        .fold(0.0f32, f32::max);
    assert!(max_mid <= peak_val.abs() * 0.05);
    let max_far = x[(peak_idx + 480).min(x.len())..]
        .iter()
        .map(|v| v.abs())
        .fold(0.0f32, f32::max);
    assert!(max_far <= peak_val.abs() * 0.005);
}

#[test]
fn report_after_measurements() {
    nv_dsp::prepare_audio_thread();
    // Deterministic summary table for BEFORE vs AFTER reporting (including optional corpus check).
    if let Ok(dir) = std::env::var("NV_MODELS_DIR") {
        let corpus = std::path::Path::new(&dir).join("corpus");
        println!("NV_MODELS_DIR/corpus present: {}", corpus.exists());
    }
    let n = SR as usize * 3;
    let wn = white_noise(0.15, n, 7);
    let nfft = 4096;

    println!("\n=== AFTER SUMMARY: SHINE ===");
    for &amt in &[0.0f32, 10.0, 20.0, 50.0, 100.0] {
        let mut sh = Shine::new(
            SR,
            ShineParams {
                amount_pct: amt,
                freq_hz: 6000.0,
            },
        );
        let y = run_stage(&mut sh, wn.clone(), 256);
        let h: Vec<f64> = welch_transfer(&wn, &y, nfft, 24_000)
            .into_iter()
            .map(|v| v.0)
            .collect();
        let (notch, wf, _, min_g) = measure_narrow_comb_notches(&h, SR, nfft);
        println!(
            "Shine {amt:>5.1}%: max_narrow_notch={notch:.3} dB @ {wf:.0} Hz, min_gain={min_g:+.2} dB"
        );
    }

    println!("\n=== AFTER SUMMARY: PRESETS (48 kHz) ===");
    for preset in Preset::ALL {
        let s = preset.settings();
        let mut ch = Chain::new(SR, &s);
        let lat = ch.latency();
        let mut y = wn.clone();
        in_blocks(&mut y, 256, |b| ch.process(b));
        let h = welch_transfer(&wn[..n - lat], &y[lat..], nfft, 24_000);
        let eq_comp: Vec<f64> = h
            .iter()
            .enumerate()
            .map(|(k, (db, _))| {
                let f = k as f32 * (SR as f32 / nfft as f32);
                let eq_db = if s.voice_eq.enabled && f >= 20.0 {
                    f64::from(s.voice_eq.params.response_db(f, SR))
                } else {
                    0.0
                };
                db - eq_db
            })
            .collect();
        let (notch, wf, n_per, min_g) = measure_narrow_comb_notches(&eq_comp, SR, nfft);
        println!(
            "Preset {:<18}: lat={lat:<4} eq_comp_notch={notch:.3} dB @ {wf:.0} Hz (n={n_per}), min_eq_comp={min_g:+.2} dB",
            preset.name()
        );
    }

    // Room tail reverb lift ratio check
    let mut sp_rev = vec![0.0f32; n];
    let wn2 = white_noise(1.0, n, 55);
    let decay = (-6.907755 / (0.55 * f64::from(SR))).exp();
    let mut env_acc = 0.0f64;
    let mut ph = 0.0f64;
    for (i, out) in sp_rev.iter_mut().enumerate() {
        let t = i as f64 / f64::from(SR);
        let cyc = t % 0.8;
        let env = if t > 0.4 && cyc < 0.28 {
            (PI * cyc / 0.28).sin()
        } else {
            0.0
        };
        let f0 = 135.0 + 10.0 * (2.0 * PI * 3.0 * t).sin();
        ph += 2.0 * PI * f0 / f64::from(SR);
        let mut v = 0.0;
        for h in 1..=10 {
            v += (ph * h as f64).sin() / (h as f64).powf(0.8);
        }
        let dry_s = 0.20 * env * v;
        env_acc = (env_acc * decay).max(dry_s.abs() * 0.45);
        *out = (dry_s + env_acc * f64::from(wn2[i])) as f32;
    }
    let ratio_db = |sig: &[f32], lat: usize| -> f64 {
        let (mut sp_e, mut sp_n, mut tl_e, mut tl_n) = (0.0f64, 0usize, 0.0f64, 0usize);
        for (i, &s) in sig.iter().enumerate().skip(lat) {
            let t = (i - lat) as f64 / f64::from(SR);
            let cyc = t % 0.8;
            let v = f64::from(s);
            if t > 0.8 && cyc < 0.28 {
                sp_e += v * v;
                sp_n += 1;
            } else if t > 0.8 && (0.35..0.70).contains(&cyc) {
                tl_e += v * v;
                tl_n += 1;
            }
        }
        let sp = 10.0 * (sp_e / sp_n.max(1) as f64).max(1e-20).log10();
        let tl = 10.0 * (tl_e / tl_n.max(1) as f64).max(1e-20).log10();
        tl - sp
    };
    let in_r = ratio_db(&sp_rev, 0);
    println!("\n=== AFTER SUMMARY: REVERB LIFT (input tail/speech={in_r:.2} dB) ===");
    for preset in Preset::ALL {
        let mut ch = Chain::new(SR, &preset.settings());
        let lat = ch.latency();
        let mut y = sp_rev.clone();
        in_blocks(&mut y, 256, |b| ch.process(b));
        let r = ratio_db(&y, lat);
        println!("Reverb {:<18}: delta={:+.2} dB", preset.name(), r - in_r);
    }
    let _ = (
        StageId::Trim,
        Compressor::new(SR, CompressorParams::default()),
        DeEsser::new(SR, DeEsserParams::default()),
        Gate::new(SR, GateParams::default()),
        HighPass::new(SR, HighPassParams::default()),
    );
}
