//! Phase S11 (research 05, section 10): Pop guard, de-esser with Listen, Voice EQ, Body, Shine,
//! A/B and the presets with the mix limiter, all with synthetic signals.

mod common;
use common::*;
use nv_dsp::{
    AB_FADE_MS, AbChain, Body, BodyParams, Chain, ChainSettings, DeEsser, DeEsserParams, GainPan,
    LISTEN_TIMEOUT_S, Limiter, ListenStage, MixSettings, POP_GUARD_LOOKAHEAD_MS, PopGuard,
    PopGuardParams, Preset, Shine, ShineParams, Slot, Stage, StageId, VoiceEq, VoiceEqParams,
};
use std::f64::consts::PI;

const SR: u32 = 48_000;

fn run(stage: &mut dyn Stage, mut x: Vec<f32>, block: usize) -> Vec<f32> {
    in_blocks(&mut x, block, |b| stage.process(b));
    x
}

/// RMS of the last `seconds` of `x`.
fn tail_rms_db(x: &[f32], seconds: f64) -> f64 {
    let n = (seconds * f64::from(SR)) as usize;
    rms_db(&x[x.len() - n..])
}

/// A Hann-windowed sine burst of `ms` milliseconds at `peak_db`, between silences.
fn burst(freq: f64, ms: f64, peak_db: f64, before_ms: f64, after_ms: f64) -> Vec<f32> {
    let sr = f64::from(SR);
    let pre = (before_ms * 0.001 * sr) as usize;
    let len = (ms * 0.001 * sr) as usize;
    let post = (after_ms * 0.001 * sr) as usize;
    let a = db_to_lin(peak_db);
    let mut x = vec![0.0f32; pre];
    x.extend((0..len).map(|i| {
        let w = (PI * i as f64 / len as f64).sin().powi(2);
        (a * w * (2.0 * PI * freq * i as f64 / sr).sin()) as f32
    }));
    x.extend(std::iter::repeat_n(0.0, post));
    x
}

fn energy_db(x: &[f32]) -> f64 {
    let e: f64 = x.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    10.0 * e.max(1e-30).log10()
}

// De-esser.

fn radio_de_esser() -> DeEsserParams {
    Preset::Radio.settings().de_esser.params
}

#[test]
fn de_esser_damps_7_khz_at_least_6_db_and_leaves_1_khz() {
    let p = radio_de_esser();
    assert_eq!(p.freq_hz, 7000.0);
    let mut d = DeEsser::new(SR, p);
    let s = sine(7000.0, -12.0, SR, 1.0);
    let y = run(&mut d, s.clone(), 128);
    let down = tail_rms_db(&s, 0.5) - tail_rms_db(&y, 0.5);
    assert!(down >= 6.0, "7 kHz only {down:.2} dB down");
    assert!(d.reduction_db() <= -6.0);
    // The reduction does not depend on the level (the detector is relative).
    let mut d = DeEsser::new(SR, p);
    let quiet = sine(7000.0, -36.0, SR, 1.0);
    let y = run(&mut d, quiet.clone(), 128);
    let down_quiet = tail_rms_db(&quiet, 0.5) - tail_rms_db(&y, 0.5);
    assert!((down - down_quiet).abs() < 0.5);
    // 1 kHz stays within ±0.5 dB.
    let mut d = DeEsser::new(SR, p);
    let v = sine(1000.0, -12.0, SR, 1.0);
    let y = run(&mut d, v.clone(), 128);
    let change = tail_rms_db(&y, 0.5) - tail_rms_db(&v, 0.5);
    assert!(change.abs() <= 0.5, "1 kHz moved {change:.2} dB");
}

#[test]
fn de_esser_listen_gives_in_minus_out_and_the_same_output() {
    let p = radio_de_esser();
    let mut x = sine(1000.0, -12.0, SR, 0.5);
    x.extend(sine(7000.0, -12.0, SR, 0.5));
    let mut plain = DeEsser::new(SR, p);
    let y = run(&mut plain, x.clone(), 100);
    let mut split = DeEsser::new(SR, p);
    let mut out = x.clone();
    let mut removed = vec![0.0f32; x.len()];
    for (o, r) in out.chunks_mut(100).zip(removed.chunks_mut(100)) {
        split.process_split(o, r);
    }
    assert_eq!(out, y, "Listen never changes the processed signal");
    for i in 0..x.len() {
        assert!((removed[i] - (x[i] - out[i])).abs() < 1e-6);
    }
    // There is something to hear in the sharp half, and nothing in the 1 kHz half.
    assert!(rms_db(&removed[x.len() / 2..]) > -30.0);
    assert!(removed[..SR as usize / 4].iter().all(|&v| v == 0.0));
}

#[test]
fn chain_listen_keeps_the_recorded_signal_and_times_out() {
    let settings = Preset::Radio.settings();
    let mut x = sine(300.0, -12.0, SR, 0.5);
    x.extend(sine(7000.0, -12.0, SR, 0.5));
    let mut plain = Chain::new(SR, &settings);
    let mut a = x.clone();
    in_blocks(&mut a, 256, |b| plain.process(b));
    let mut listening = Chain::new(SR, &settings);
    listening.set_listen(Some(ListenStage::DeEsser));
    let mut b = x.clone();
    let mut listen = vec![0.0f32; x.len()];
    for (blk, l) in b.chunks_mut(256).zip(listen.chunks_mut(256)) {
        listening.process_listen(blk, l);
    }
    assert_eq!(a, b, "the main output (mixed and recorded) is the same");
    assert!(rms_db(&listen[x.len() / 2..]) > -40.0, "Listen has the 's'");
    assert_eq!(listening.listen(), Some(ListenStage::DeEsser));
    // Pop guard Listen works through the chain too (high-pass off, so the pop reaches it).
    let mut s = settings;
    s.high_pass.enabled = false;
    listening.apply(&s);
    listening.set_listen(Some(ListenStage::PopGuard));
    let mut pop = burst(60.0, 20.0, -6.0, 50.0, 100.0);
    let mut l = vec![0.0f32; pop.len()];
    listening.process_listen(&mut pop, &mut l);
    assert!(energy_db(&l) > -20.0, "the pop is in the Listen output");
    // After 30 s of audio Listen is off by itself.
    let mut silence = vec![0.0f32; 4800];
    let mut l = vec![1.0f32; 4800];
    for _ in 0..(LISTEN_TIMEOUT_S * 10) {
        listening.process_listen(&mut silence, &mut l);
    }
    assert_eq!(listening.listen(), None);
    listening.process_listen(&mut silence, &mut l);
    assert!(l.iter().all(|&v| v == 0.0));

    // Noise reduction Listen works through the chain, leaves the recorded output identical,
    // and outputs zero when noise reduction is disabled or at 44.1 kHz.
    let mut nr_s = Preset::Radio.settings();
    nr_s.noise_reduction.params.amount_pct = 100.0;
    let mut plain_nr = Chain::new(SR, &nr_s);
    let mut listen_nr = Chain::new(SR, &nr_s);
    listen_nr.set_listen(Some(ListenStage::NoiseReduction));
    let mut sig = sine(200.0, -18.0, SR, 0.5);
    let nr_noise = white_noise(0.03, sig.len(), 31);
    for (s, n) in sig.iter_mut().zip(&nr_noise) {
        *s += n;
    }
    let mut ref_out = sig.clone();
    in_blocks(&mut ref_out, 256, |b| plain_nr.process(b));
    let mut got_out = sig.clone();
    let mut nr_l = vec![0.0f32; sig.len()];
    for (blk, l) in got_out.chunks_mut(256).zip(nr_l.chunks_mut(256)) {
        listen_nr.process_listen(blk, l);
    }
    assert_eq!(got_out, ref_out, "NR Listen never changes recorded output");
    assert!(
        rms_db(&nr_l[SR as usize / 4..]) > -55.0,
        "NR Listen has removed noise"
    );

    let mut off_chain = Chain::new(44_100, &nr_s);
    off_chain.set_listen(Some(ListenStage::NoiseReduction));
    let mut x44 = white_noise(0.03, 4096, 3);
    let mut l44 = vec![1.0f32; 4096];
    off_chain.process_listen(&mut x44, &mut l44);
    assert!(l44.iter().all(|&v| v == 0.0));
}

#[test]
fn listen_stages_and_ab_compare_only_affect_monitoring_never_recorded_mix() {
    // Rich test signal: 300 Hz speech-like tone, 60 Hz pop burst, 7 kHz sibilance, and noise.
    let mut x = sine(300.0, -14.0, SR, 0.4);
    x.extend(burst(60.0, 20.0, -6.0, 40.0, 60.0));
    x.extend(sine(7000.0, -10.0, SR, 0.4));
    let noise = white_noise(0.02, x.len(), 73);
    for (s, n) in x.iter_mut().zip(&noise) {
        *s += n;
    }

    let mut a = Preset::Radio.settings();
    a.high_pass.enabled = false; // let 60 Hz pop reach PopGuard
    a.noise_reduction.params.amount_pct = 100.0;

    // 1. Standalone Chain: PopGuard Listen, NoiseReduction Listen, DeEsser Listen, and Compare
    //    must produce bit-for-bit identical recorded mix as plain Chain::process.
    let mut ref_chain = Chain::new(SR, &a);
    let mut ref_mix = x.clone();
    in_blocks(&mut ref_mix, 193, |blk| ref_chain.process(blk));

    for mode in [
        Some(ListenStage::PopGuard),
        Some(ListenStage::NoiseReduction),
        Some(ListenStage::DeEsser),
        None,
    ] {
        let mut ch = Chain::new(SR, &a);
        let mut mix = x.clone();
        let mut mon = vec![0.0f32; x.len()];
        match mode {
            Some(stage) => ch.set_listen(Some(stage)),
            None => ch.set_compare(true),
        }
        for (blk, m) in mix.chunks_mut(193).zip(mon.chunks_mut(193)) {
            ch.process_listen(blk, m);
        }
        assert_eq!(mix, ref_mix, "Chain mode {mode:?} altered recorded mix");
        match mode {
            Some(ListenStage::PopGuard) => {
                assert!(energy_db(&mon) > -20.0, "PopGuard Listen was silent");
            }
            Some(ListenStage::NoiseReduction) => {
                assert!(
                    rms_db(&mon[SR as usize / 4..]) > -55.0,
                    "NoiseReduction Listen was silent"
                );
            }
            Some(ListenStage::DeEsser) => {
                assert!(
                    rms_db(&mon[x.len() * 2 / 3..]) > -40.0,
                    "DeEsser Listen was silent"
                );
            }
            None => {
                let lat = ch.latency();
                assert_eq!(&mon[lat..], &x[..x.len() - lat], "Compare not dry+aligned");
            }
        }
    }

    // 2. AbChain: Slot A (no latency, e.g. VoiceOver without NR/Pop) vs Slot B (full Radio with
    //    PopGuard + NoiseReduction = 1200 samples latency). Switching A -> B mid-stream while
    //    toggling DeEsser/NR/PopGuard Listen and Compare must NEVER alter the recorded mix!
    let mut b = Preset::VoiceOver.settings();
    b.noise_reduction.enabled = false;
    b.pop_guard.enabled = false;
    let mut ref_ab = AbChain::new(SR, &b, &a);
    let mut ref_ab_mix = x.clone();
    for (i, blk) in ref_ab_mix.chunks_mut(193).enumerate() {
        if i == 30 {
            ref_ab.select(Slot::B);
        }
        ref_ab.process(blk);
    }

    let mut mon_ab = AbChain::new(SR, &b, &a);
    let mut got_ab_mix = x.clone();
    let mut mon = vec![0.0f32; x.len()];
    let mut saw_compare_aligned = false;
    let mut saw_listen_signal = false;
    for (i, (blk, m)) in got_ab_mix
        .chunks_mut(193)
        .zip(mon.chunks_mut(193))
        .enumerate()
    {
        match i {
            5 => mon_ab.set_listen(Some(ListenStage::DeEsser)),
            15 => {
                mon_ab.set_compare(true);
                assert!(mon_ab.compare());
            }
            25 => {
                mon_ab.set_compare(false);
                mon_ab.set_listen(Some(ListenStage::NoiseReduction));
            }
            30 => mon_ab.select(Slot::B),
            60 => mon_ab.set_listen(Some(ListenStage::PopGuard)),
            90 => mon_ab.set_compare(true),
            120 => mon_ab.set_listen(Some(ListenStage::DeEsser)),
            _ => {}
        }
        mon_ab.process_listen(blk, m);
        if i == 20 {
            let start = i * 193;
            let lat = mon_ab.latency();
            assert_eq!(lat, 1200);
            assert_eq!(m, &x[start - lat..start - lat + m.len()]);
            saw_compare_aligned = true;
        }
        if i == 100 {
            let start = i * 193;
            let lat = mon_ab.latency();
            assert_eq!(m, &x[start - lat..start - lat + m.len()]);
        }
        if i >= 125 && energy_db(m) > -50.0 {
            saw_listen_signal = true;
        }
    }
    assert!(saw_compare_aligned);
    assert!(saw_listen_signal);
    assert_eq!(
        got_ab_mix, ref_ab_mix,
        "AbChain Listen/Compare altered the recorded mix"
    );
}

// Pop guard.

#[test]
fn pop_guard_catches_a_60_hz_burst_by_at_least_10_db() {
    let x = burst(60.0, 20.0, -6.0, 100.0, 300.0);
    let mut g = PopGuard::new(SR, PopGuardParams::default());
    let lat = g.latency();
    assert_eq!(
        lat,
        (POP_GUARD_LOOKAHEAD_MS * 0.001 * SR as f32).round() as usize
    );
    let y = run(&mut g, x.clone(), 64);
    // Compare the burst with what comes out where it lands after the look-ahead.
    let down = energy_db(&x) - energy_db(&y);
    assert!(down >= 10.0, "60 Hz burst only {down:.1} dB down");
    assert_eq!(g.pops(), 1);
    assert!(!g.is_engaged(), "it lets go after the hold");
}

#[test]
fn pop_guard_leaves_speech_at_300_hz_alone() {
    // Three "syllables" at 300 Hz with fast onsets.
    let mut x = Vec::new();
    for _ in 0..3 {
        x.extend(burst(300.0, 120.0, -6.0, 60.0, 0.0));
    }
    x.extend(std::iter::repeat_n(0.0, 1000));
    let mut g = PopGuard::new(SR, PopGuardParams::default());
    let y = run(&mut g, x.clone(), 64);
    assert_eq!(g.pops(), 0);
    let lat = g.latency();
    // The output is the input, delayed, bit for bit.
    assert_eq!(&y[lat..], &x[..x.len() - lat]);
    let change = energy_db(&y) - energy_db(&x[..x.len() - lat]);
    assert!(change.abs() <= 0.5);
}

#[test]
fn pop_guard_in_a_chain_reports_its_latency() {
    let mut s = ChainSettings::bypass_all();
    s.pop_guard.enabled = true;
    let chain = Chain::new(SR, &s);
    assert_eq!(chain.latency(), 240);
    assert!((chain.latency_ms() - POP_GUARD_LOOKAHEAD_MS).abs() < 1e-3);
}

// Voice EQ.

/// Gain of the EQ at `freq` in dB, measured with a sine.
fn eq_gain_db(p: VoiceEqParams, freq: f64) -> f64 {
    let mut eq = VoiceEq::new(SR, p);
    let secs = (40.0 / freq).max(0.5);
    let x = sine(freq, -12.0, SR, secs);
    let y = run(&mut eq, x.clone(), 256);
    tail_rms_db(&y, secs / 2.0) - tail_rms_db(&x, secs / 2.0)
}

#[test]
fn each_eq_control_moves_its_band_by_the_set_db() {
    for gain in [-6.0f32, -3.0, 2.5, 6.0] {
        // Bells: exactly the set gain at the centre (within ±0.3 dB, S11).
        let p = VoiceEqParams {
            presence_db: gain,
            ..VoiceEqParams::default()
        };
        let g = eq_gain_db(p, 3500.0);
        assert!(
            (g - f64::from(gain)).abs() <= 0.3,
            "Presence {gain}: {g:.2}"
        );
        let mud = gain.min(0.0);
        if mud < 0.0 {
            let p = VoiceEqParams {
                mud_cut_db: mud,
                ..VoiceEqParams::default()
            };
            let g = eq_gain_db(p, 350.0);
            assert!((g - f64::from(mud)).abs() <= 0.3, "Mud cut {mud}: {g:.2}");
        }
        // Shelves: the set gain on the shelf (±0.5 dB) and half of it at the corner.
        let p = VoiceEqParams {
            warmth_db: gain,
            ..VoiceEqParams::default()
        };
        let g = eq_gain_db(p, 30.0);
        assert!((g - f64::from(gain)).abs() <= 0.5, "Warmth {gain}: {g:.2}");
        let g = eq_gain_db(p, 180.0);
        assert!(
            (g - f64::from(gain) / 2.0).abs() <= 0.3,
            "Warmth corner: {g:.2}"
        );
        let p = VoiceEqParams {
            air_db: gain,
            ..VoiceEqParams::default()
        };
        let g = eq_gain_db(p, 20_000.0);
        assert!((g - f64::from(gain)).abs() <= 0.5, "Air {gain}: {g:.2}");
        let g = eq_gain_db(p, 11_000.0);
        assert!(
            (g - f64::from(gain) / 2.0).abs() <= 0.3,
            "Air corner: {g:.2}"
        );
    }
}

#[test]
fn eq_bands_are_readable_and_the_curve_matches() {
    let p = Preset::PodcastHost.settings().voice_eq.params;
    let bands = p.bands();
    let labels: Vec<_> = bands.iter().map(|b| b.label).collect();
    assert_eq!(labels, ["Warmth", "Mud cut", "Presence", "Air"]);
    assert_eq!(bands[1].freq_hz, 350.0);
    assert_eq!(bands[1].q, Some(1.2));
    assert_eq!(bands[0].q, None);
    // The drawn curve is what the filter does.
    for f in [100.0f32, 350.0, 1000.0, 3500.0, 12_000.0] {
        let drawn = p.response_db(f, SR);
        let measured = eq_gain_db(p, f64::from(f));
        assert!(
            (f64::from(drawn) - measured).abs() < 0.2,
            "{f} Hz: {drawn} vs {measured}"
        );
    }
}

#[test]
fn a_flat_eq_is_bit_exact() {
    let mut eq = VoiceEq::new(SR, VoiceEqParams::default());
    let x = white_noise(0.5, 10_000, 3);
    assert_eq!(run(&mut eq, x.clone(), 99), x);
}

// Body and Shine.

#[test]
fn body_and_shine_are_bypass_exact_at_0_percent() {
    let x = white_noise(0.5, 20_000, 5);
    let mut body = Body::new(
        SR,
        BodyParams {
            amount_pct: 0.0,
            ..Default::default()
        },
    );
    assert_eq!(run(&mut body, x.clone(), 77), x);
    let mut shine = Shine::new(
        SR,
        ShineParams {
            amount_pct: 0.0,
            ..Default::default()
        },
    );
    assert_eq!(run(&mut shine, x.clone(), 77), x);
    // Turned up and back down, they are exact again once the smoothing is done.
    body.set_params(BodyParams {
        amount_pct: 80.0,
        ..Default::default()
    });
    shine.set_params(ShineParams {
        amount_pct: 80.0,
        ..Default::default()
    });
    assert_ne!(run(&mut body, x.clone(), 77), x);
    assert_ne!(run(&mut shine, x.clone(), 77), x);
    body.set_params(BodyParams {
        amount_pct: 0.0,
        ..Default::default()
    });
    shine.set_params(ShineParams {
        amount_pct: 0.0,
        ..Default::default()
    });
    let _ = run(&mut body, x.clone(), 77);
    let _ = run(&mut shine, x.clone(), 77);
    assert_eq!(run(&mut body, x.clone(), 77), x);
    assert_eq!(run(&mut shine, x.clone(), 77), x);
}

#[test]
fn body_lifts_the_low_band_and_shine_the_top() {
    let gain = |stage: &mut dyn Stage, f: f64| {
        let x = sine(f, -20.0, SR, 1.0);
        let y = run(stage, x.clone(), 256);
        tail_rms_db(&y, 0.5) - tail_rms_db(&x, 0.5)
    };
    let p = BodyParams {
        amount_pct: 100.0,
        freq_hz: 100.0,
    };
    let lift = gain(&mut Body::new(SR, p), 100.0);
    assert!((4.0..=7.0).contains(&lift), "Body at 100 Hz: {lift:.2}");
    let far = gain(&mut Body::new(SR, p), 3000.0);
    assert!(far.abs() < 0.5, "Body at 3 kHz: {far:.2}");
    let p = ShineParams {
        amount_pct: 100.0,
        freq_hz: 5000.0,
    };
    let top = gain(&mut Shine::new(SR, p), 12_000.0);
    assert!((2.0..=6.0).contains(&top), "Shine at 12 kHz: {top:.2}");
    let low = gain(&mut Shine::new(SR, p), 300.0);
    assert!(low.abs() < 0.5, "Shine at 300 Hz: {low:.2}");
}

// A/B.

fn max_step(x: &[f32]) -> f32 {
    x.windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

#[test]
fn ab_switch_makes_no_step_larger_than_the_crossfade_allows() {
    let a = Preset::Natural.settings();
    let mut b = Preset::VoiceOver.settings();
    b.trim_db = 6.0;
    // The steady step of each slot alone on the same signal.
    let x = sine(220.0, -12.0, SR, 2.0);
    let steady = |s: &ChainSettings| {
        let mut ab = AbChain::new(SR, &a, &b);
        ab.set_slot(Slot::A, s);
        let mut y = x.clone();
        in_blocks(&mut y, 256, |blk| ab.process(blk));
        let skip = SR as usize / 2;
        (max_step(&y[skip..]), y)
    };
    let (step_a, ya) = steady(&a);
    let (step_b, yb) = steady(&b);
    let skip = SR as usize / 2;
    let peak = ya[skip..]
        .iter()
        .chain(&yb[skip..])
        .fold(0.0f32, |m, v| m.max(v.abs()));
    let fade_len = AB_FADE_MS * 0.001 * SR as f32;
    let allowed = step_a.max(step_b) + 2.0 * peak / fade_len;

    let mut ab = AbChain::new(SR, &a, &b);
    assert_eq!(ab.latency(), Chain::new(SR, &b).latency(), "compensated");
    let mut y = x.clone();
    let mut switched_at = None;
    for (i, blk) in y.chunks_mut(256).enumerate() {
        if i == 100 {
            ab.select(Slot::B);
            assert!(ab.is_switching());
            switched_at = Some(i * 256);
        }
        ab.process(blk);
    }
    assert!(!ab.is_switching());
    assert_eq!(ab.selected(), Slot::B);
    let from = switched_at.unwrap() - 256;
    let step = max_step(&y[from..]);
    assert!(
        step <= allowed * 1.01,
        "step {step} over the allowed {allowed}"
    );
    // The end sounds like B alone (same level, same delay).
    let tail = SR as usize / 4;
    let n = y.len();
    let diff = rms_db(&y[n - tail..]) - rms_db(&yb[n - tail..]);
    assert!(diff.abs() < 0.5, "B after the switch is {diff:.2} dB off");
    // A hard switch would step far more than the crossfade.
    let mut hard = Chain::new(SR, &a);
    let mut h = x.clone();
    for (i, blk) in h.chunks_mut(256).enumerate() {
        if i == 100 {
            hard.apply(&b);
        }
        hard.process(blk);
    }
    assert!(max_step(&h[from..]) > step);
}

#[test]
fn ab_copy_and_switch_back() {
    let a = Preset::PodcastHost.settings();
    let b = Preset::Radio.settings();
    let mut ab = AbChain::new(SR, &a, &b);
    assert_eq!(ab.selected(), Slot::A);
    ab.copy(Slot::A, Slot::B);
    assert_eq!(ab.slot(Slot::B), &a);
    ab.set_slot(Slot::B, &b);
    // Switch and switch back at once: it ends on A and never jumps.
    let mut x = sine(440.0, -12.0, SR, 1.0);
    for (i, blk) in x.chunks_mut(256).enumerate() {
        if i == 20 {
            ab.select(Slot::B);
        }
        if i == 21 {
            ab.select(Slot::A);
        }
        ab.process(blk);
    }
    assert_eq!(ab.selected(), Slot::A);
    assert!(!ab.is_switching());
    assert!(x.iter().all(|v| v.is_finite()));
    // Bypass in both slots is bit for bit.
    let off = Preset::Off.settings();
    let mut ab = AbChain::new(SR, &off, &off);
    let x = white_noise(0.5, 10_000, 8);
    let mut y = x.clone();
    in_blocks(&mut y, 1000, |blk| ab.process(blk));
    assert_eq!(y, x);
}

// Presets and the mix limiter.

#[test]
fn every_preset_keeps_the_mix_limiter_ceiling() {
    for preset in Preset::ALL {
        let mix = MixSettings::for_target(&preset.target());
        let ceiling = nv_dsp::db_to_lin(mix.limiter.params.ceiling_db);
        let mut chain = Chain::new(SR, &preset.settings());
        let mut pan = GainPan::new(SR, 6.0, 0.0);
        let mut limiter = Limiter::new(SR, 2, mix.limiter.params);
        let mut x = sine(150.0, 0.0, SR, 0.5);
        x.extend(white_noise(1.0, 24_000, 11));
        x.extend(burst(60.0, 20.0, 0.0, 10.0, 10.0));
        x.extend(sine(7000.0, -3.0, SR, 0.3));
        let mut peak = 0.0f32;
        for blk in x.chunks_mut(256) {
            chain.process(blk);
            let mut bus = vec![0.0f32; 2 * blk.len()];
            pan.process_into(blk, &mut bus);
            limiter.process(&mut bus);
            peak = bus.iter().fold(peak, |m, v| m.max(v.abs()));
        }
        assert!(
            peak <= ceiling,
            "{}: peak {peak} over the ceiling {ceiling}",
            preset.id()
        );
        assert!(chain.first_fault().is_none());
    }
}

#[test]
fn presets_have_the_values_of_section_5_3() {
    use nv_dsp::{HighPassSlope, LoudnessTarget};
    assert_eq!(Preset::VOICES.len(), 8);
    let r = Preset::Radio.settings();
    assert_eq!(r.high_pass.params.freq_hz, 100.0);
    assert_eq!(r.high_pass.params.slope, HighPassSlope::Db24);
    assert!(r.pop_guard.enabled);
    assert_eq!(r.noise_reduction.params.amount_pct, 20.0);
    assert_eq!(
        (r.gate.params.threshold_db, r.gate.params.range_db),
        (-50.0, 12.0)
    );
    let c = r.compressor.params;
    assert_eq!(
        (c.ratio, c.threshold_db, c.attack_ms, c.release_ms),
        (4.0, -24.0, 5.0, 80.0)
    );
    assert_eq!(
        (
            r.de_esser.params.freq_hz,
            r.de_esser.params.max_reduction_db
        ),
        (7000.0, 8.0)
    );
    assert_eq!(
        (r.body.params.amount_pct, r.shine.params.amount_pct),
        (25.0, 20.0)
    );
    let eq = r.voice_eq.params;
    assert_eq!((eq.warmth_db, eq.warmth_hz), (2.0, 150.0));
    assert_eq!(
        (eq.mud_cut_db, eq.mud_cut_hz, eq.mud_cut_q),
        (-3.0, 300.0, 1.4)
    );
    assert_eq!((eq.presence_db, eq.presence_hz), (3.0, 4000.0));
    assert_eq!((eq.air_db, eq.air_hz), (2.0, 12_000.0));
    assert_eq!(Preset::Radio.target().meter_mark_lufs(), Some(-23.0));
    let n = Preset::Natural.settings();
    assert!(n.high_pass.enabled && n.compressor.enabled);
    for id in [
        StageId::PopGuard,
        StageId::NoiseReduction,
        StageId::Gate,
        StageId::DeEsser,
        StageId::Body,
        StageId::Shine,
    ] {
        assert!(!n.is_enabled(id), "Natural has {id:?} off");
    }
    assert_eq!(Preset::Natural.target(), LoudnessTarget::FollowExport);
    assert_eq!(Preset::NoisyRoom.settings().gate.params.hold_ms, 150.0);
    assert_eq!(Preset::Audiobook.target().peak_ceiling_db(), -3.5);
    assert_eq!(
        Preset::PodcastHost.target().summary(),
        "\u{2212}16 LUFS (\u{2212}19 mono), \u{2264} \u{2212}1 dBTP"
    );
    for p in Preset::ALL {
        assert_eq!(Preset::from_id(p.id()), Some(p));
        for word in [
            "RØDE",
            "Rode",
            "APHEX",
            "Big Bottom",
            "Aural",
            "VoxLab",
            "Broadcast",
        ] {
            assert!(!p.name().contains(word) && !p.style().contains(word));
        }
    }
    assert_eq!(Preset::Off.settings(), ChainSettings::bypass_all());
}

#[test]
fn low_delay_limiter_pop_guard_and_chain_have_zero_latency_and_protect_ceiling() {
    use nv_dsp::LimiterParams;

    // 1. Hard limiter without lookahead: 0 latency, never exceeds -1 dBFS, passes quiet audio bit-exact.
    let mut hard = Limiter::new_zero_lookahead(SR, 2, LimiterParams::default());
    assert_eq!(hard.latency(), 0);
    assert!(hard.is_zero_lookahead());
    let ceil = db_to_lin(-1.0) as f32;
    let quiet = sine(1000.0, -20.0, SR, 0.1);
    let mut quiet_out = quiet.clone();
    in_blocks(&mut quiet_out, 128, |b| hard.process(b));
    assert_eq!(quiet_out, quiet);

    let mut loud = sine(440.0, 6.0, SR, 0.2);
    loud[0] = 4.0;
    loud[1] = -3.5;
    in_blocks(&mut loud, 128, |b| hard.process(b));
    let max_abs = loud.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    assert!(
        max_abs <= ceil + 1e-6,
        "hard limiter let {max_abs} over ceiling {ceil}"
    );

    // 2. Pop guard without lookahead: 0 latency, still catches 60 Hz pop burst and preserves 300 Hz speech.
    let mut pg = PopGuard::new_zero_lookahead(SR, PopGuardParams::default());
    assert_eq!(pg.latency(), 0);
    assert!(pg.is_zero_lookahead());
    let pop = burst(60.0, 20.0, -4.0, 50.0, 100.0);
    let mut pop_out = pop.clone();
    in_blocks(&mut pop_out, 128, |b| pg.process(b));
    assert!(
        pg.pops() >= 1,
        "zero-lookahead pop guard must still catch 60 Hz pop"
    );
    assert!(energy_db(&pop_out) < energy_db(&pop) - 6.0);

    let speech = burst(300.0, 40.0, -10.0, 50.0, 50.0);
    let mut speech_out = speech.clone();
    let mut pg_speech = PopGuard::new_zero_lookahead(SR, PopGuardParams::default());
    in_blocks(&mut speech_out, 128, |b| pg_speech.process(b));
    assert_eq!(pg_speech.pops(), 0);
    assert!((energy_db(&speech_out) - energy_db(&speech)).abs() < 0.2);

    // 3. Low-delay Chain & AbChain: latency() == 0, skips denoiser, keeps EQ/comp/gate/de-esser active,
    //    while full Chain::new keeps PopGuard + NoiseReduction latency unchanged.
    let mut full_settings = Preset::Radio.settings();
    for id in StageId::CHAIN {
        full_settings.set_enabled(id, true);
    }
    let full_chain = Chain::new(SR, &full_settings);
    assert_eq!(full_chain.latency(), 240 + 960);

    let mut low_chain = Chain::new_low_delay(SR, &full_settings);
    assert!(low_chain.is_low_delay());
    assert_eq!(low_chain.latency(), 0);
    assert_eq!(low_chain.max_latency(), 0);
    assert!(!low_chain.noise_reduction_available());
    assert!(!low_chain.is_active(StageId::NoiseReduction));
    assert!(low_chain.is_active(StageId::PopGuard));
    assert!(low_chain.is_active(StageId::VoiceEq));
    assert!(low_chain.is_active(StageId::Compressor));
    assert!(low_chain.is_active(StageId::Gate));
    assert!(low_chain.is_active(StageId::DeEsser));

    // Processing a signal on low_chain runs EQ/compressor/de-esser immediately with 0 delay.
    let mut s = sine(7000.0, -12.0, SR, 0.2);
    in_blocks(&mut s, 128, |b| low_chain.process(b));
    assert!(low_chain.reduction().de_esser_db < -1.0);
    assert_eq!(low_chain.latency(), 0);

    let mut low_ab = AbChain::new_low_delay(SR, &full_settings, &Preset::PodcastHost.settings());
    assert!(low_ab.is_low_delay());
    assert_eq!(low_ab.latency(), 0);
    low_ab.select(Slot::B);
    let mut ab_sig = sine(300.0, -18.0, SR, 0.2);
    in_blocks(&mut ab_sig, 128, |b| low_ab.process(b));
    assert_eq!(low_ab.latency(), 0);
}
