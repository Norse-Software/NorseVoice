//! Phase 13: high-pass, gate, compressor, de-esser, limiter, gain/pan, the chain and presets.
//! The new stages of research 05 (S11) are in `tests/strip.rs`.

mod common;
use common::*;
use nv_dsp::{
    Chain, ChainSettings, Compressor, CompressorParams, DeEsser, DeEsserParams, Fault, Gain,
    GainPan, Gate, GateParams, HighPass, HighPassParams, Limiter, LimiterParams, Preset, Stage,
    StageId,
};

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

// High-pass.

#[test]
fn high_pass_takes_30_hz_down_at_least_12_db() {
    let mut hp = HighPass::new(SR, HighPassParams::default());
    let x = sine(30.0, -10.0, SR, 2.0);
    let y = run(&mut hp, x.clone(), 256);
    let drop = tail_rms_db(&x, 1.0) - tail_rms_db(&y, 1.0);
    assert!(drop >= 12.0, "30 Hz only {drop:.2} dB down");
    assert_eq!(hp.latency(), 0);
}

#[test]
fn high_pass_keeps_speech_and_is_3_db_down_at_the_corner() {
    let mut hp = HighPass::new(SR, HighPassParams::default());
    let x = sine(1000.0, -10.0, SR, 1.0);
    let y = run(&mut hp, x.clone(), 100);
    assert!((tail_rms_db(&x, 0.5) - tail_rms_db(&y, 0.5)).abs() < 0.05);
    let mut hp = HighPass::new(SR, HighPassParams::default());
    let x = sine(80.0, -10.0, SR, 2.0);
    let y = run(&mut hp, x.clone(), 100);
    let drop = tail_rms_db(&x, 1.0) - tail_rms_db(&y, 1.0);
    assert!((drop - 3.01).abs() < 0.1, "corner {drop:.2} dB");
}

#[test]
fn high_pass_works_at_other_rates() {
    for sr in [16_000, 44_100, 96_000] {
        let mut hp = HighPass::new(sr, HighPassParams::default());
        let x = sine(30.0, -10.0, sr, 2.0);
        let mut y = x.clone();
        hp.process(&mut y);
        let n = sr as usize;
        assert!(rms_db(&x[n..]) - rms_db(&y[n..]) >= 12.0, "{sr}");
    }
}

// Gate.

fn gate_params() -> GateParams {
    GateParams {
        threshold_db: -40.0,
        hysteresis_db: 6.0,
        range_db: 10.0,
        attack_ms: 1.0,
        hold_ms: 50.0,
        release_ms: 20.0,
    }
}

#[test]
fn gate_opens_above_threshold() {
    let mut g = Gate::new(SR, gate_params());
    let x = sine(1000.0, -30.0, SR, 0.5);
    let y = run(&mut g, x.clone(), 64);
    assert!(g.is_open());
    assert!((tail_rms_db(&x, 0.2) - tail_rms_db(&y, 0.2)).abs() < 0.05);
}

#[test]
fn gate_has_hysteresis() {
    // −43 dB is between the close level (−46) and the open level (−40).
    let between = sine(1000.0, -43.0, SR, 1.0);
    // Coming from silence, the gate stays closed and turns the signal down by the range.
    let mut g = Gate::new(SR, gate_params());
    let y = run(&mut g, between.clone(), 64);
    assert!(!g.is_open());
    let down = tail_rms_db(&between, 0.5) - tail_rms_db(&y, 0.5);
    assert!((down - 10.0).abs() < 0.1, "closed gate: {down:.2} dB");
    // Coming from a loud passage, it stays open at the same level.
    let mut g = Gate::new(SR, gate_params());
    let _ = run(&mut g, sine(1000.0, -30.0, SR, 0.5), 64);
    let y = run(&mut g, between.clone(), 64);
    assert!(g.is_open());
    assert!((tail_rms_db(&between, 0.5) - tail_rms_db(&y, 0.5)).abs() < 0.05);
    // Below the close level it closes (after the hold) but never cuts off completely.
    let y = run(&mut g, sine(1000.0, -60.0, SR, 1.0), 64);
    assert!(!g.is_open());
    let out = tail_rms_db(&y, 0.5);
    assert!((out - (-63.01 - 10.0)).abs() < 0.1, "{out:.2}");
}

#[test]
fn gate_holds_before_closing() {
    let mut g = Gate::new(SR, gate_params());
    let _ = run(&mut g, sine(1000.0, -30.0, SR, 0.3), 64);
    // 30 ms of silence: the envelope falls below the close level quickly, but the 50 ms hold
    // keeps the gate open.
    let _ = run(&mut g, vec![0.0; 1440], 64);
    assert!(g.is_open());
    let _ = run(&mut g, vec![0.0; 4800], 64);
    assert!(!g.is_open());
}

// Compressor.

fn hard_compressor(ratio: f32) -> CompressorParams {
    CompressorParams {
        threshold_db: -20.0,
        ratio,
        knee_db: 0.0,
        attack_ms: 5.0,
        release_ms: 50.0,
        auto_makeup: false,
        makeup_db: 0.0,
    }
}

#[test]
fn compressor_ratio_is_right_within_half_a_db() {
    for ratio in [2.0f32, 3.0, 4.0, 8.0] {
        for in_rms in [-15.0f64, -10.0, -5.0] {
            let p = hard_compressor(ratio);
            let mut c = Compressor::new(SR, p);
            // A sine's RMS is 3.01 dB under its peak.
            let x = sine(1000.0, in_rms + 3.0103, SR, 1.0);
            let y = run(&mut c, x, 128);
            let out = tail_rms_db(&y, 0.5);
            let expect = -20.0 + (in_rms + 20.0) / f64::from(ratio);
            assert!(
                (out - expect).abs() <= 0.5,
                "ratio {ratio}, in {in_rms}: out {out:.2}, expected {expect:.2}"
            );
        }
    }
}

#[test]
fn compressor_leaves_quiet_signals_alone_and_adds_makeup() {
    let mut c = Compressor::new(SR, hard_compressor(3.0));
    let x = sine(1000.0, -30.0, SR, 1.0);
    let y = run(&mut c, x.clone(), 128);
    assert!((tail_rms_db(&x, 0.5) - tail_rms_db(&y, 0.5)).abs() < 0.01);
    let p = CompressorParams {
        auto_makeup: false,
        makeup_db: 6.0,
        ..hard_compressor(3.0)
    };
    let mut c = Compressor::new(SR, p);
    let y = run(&mut c, x.clone(), 128);
    assert!((tail_rms_db(&y, 0.5) - tail_rms_db(&x, 0.5) - 6.0).abs() < 0.01);
    // Auto makeup: half the reduction a 0 dB signal gets, 6.67 dB for 3:1 at −20 dB.
    assert!((CompressorParams::default().makeup() - 6.6667).abs() < 0.01);
}

#[test]
fn compressor_soft_knee_is_smooth() {
    let p = CompressorParams {
        knee_db: 6.0,
        ..hard_compressor(3.0)
    };
    // Continuous at both knee edges, and on the hard curve outside.
    assert!((p.curve(-23.0) + 23.0).abs() < 1e-4);
    assert!((p.curve(-17.0) - (-20.0 + 3.0 / 3.0)).abs() < 1e-4);
    assert!((p.curve(-30.0) + 30.0).abs() < 1e-6);
    assert!((p.curve(-5.0) - (-20.0 + 15.0 / 3.0)).abs() < 1e-6);
    let mut last = p.curve(-40.0);
    for i in 1..400 {
        let v = p.curve(-40.0 + i as f32 * 0.1);
        assert!(v > last);
        last = v;
    }
}

// De-esser.

#[test]
fn de_esser_turns_down_sharp_sounds_only() {
    let p = DeEsserParams {
        freq_hz: 7000.0,
        max_reduction_db: 10.0,
        ..DeEsserParams::default()
    };
    let mut d = DeEsser::new(SR, p);
    let s = sine(7000.0, -10.0, SR, 1.0);
    let y = run(&mut d, s.clone(), 128);
    let down = tail_rms_db(&s, 0.5) - tail_rms_db(&y, 0.5);
    assert!(down >= 6.0, "7 kHz only {down:.2} dB down");
    // A low voice sound passes bit for bit once the onset has passed (the onset click itself
    // is broadband and may be touched for a few ms).
    let mut d = DeEsser::new(SR, p);
    let v = sine(300.0, -10.0, SR, 1.0);
    let y = run(&mut d, v.clone(), 128);
    let settled = SR as usize / 10;
    assert_eq!(y[settled..], v[settled..]);
    assert!((tail_rms_db(&y, 0.9) - tail_rms_db(&v, 0.9)).abs() < 0.05);
    assert_eq!(d.latency(), 0);
}

// Limiter.

#[test]
fn limiter_never_goes_over_the_ceiling() {
    for ceiling in [-1.0f32, -6.0, 0.0] {
        for block in [1, 64, 97, 1024] {
            let mut l = Limiter::new(
                SR,
                1,
                LimiterParams {
                    ceiling_db: ceiling,
                    release_ms: 50.0,
                },
            );
            let mut x = white_noise(4.0, 48_000, 5);
            // Single-sample spikes, steps and a loud sine.
            x[1000] = 100.0;
            x[1001] = -100.0;
            x[20_000..20_100].fill(8.0);
            x.extend(sine(100.0, 20.0, SR, 0.5));
            let y = run(&mut l, x, block);
            let c = nv_dsp::db_to_lin(ceiling);
            let over = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(over <= c, "ceiling {ceiling}, block {block}: {over} > {c}");
        }
    }
}

#[test]
fn limiter_passes_quiet_signals_unchanged_after_its_latency() {
    let mut l = Limiter::new(SR, 1, LimiterParams::default());
    let lat = l.latency();
    assert_eq!(lat, 72, "1.5 ms at 48 kHz");
    let x = sine(1000.0, -6.0, SR, 0.5);
    let y = run(&mut l, x.clone(), 100);
    assert!(y[..lat].iter().all(|&v| v == 0.0));
    assert_eq!(&y[lat..], &x[..x.len() - lat]);
}

#[test]
fn limiter_brings_a_loud_sine_to_the_ceiling() {
    let mut l = Limiter::new(SR, 1, LimiterParams::default());
    let y = run(&mut l, sine(1000.0, 6.0, SR, 1.0), 256);
    let p = peak_db(&y[24_000..]);
    assert!(p <= -1.0 && p > -1.5, "peak {p:.2}");
}

#[test]
fn stereo_limiter_is_linked() {
    let mut l = Limiter::new(SR, 2, LimiterParams::default());
    let loud = sine(1000.0, 6.0, SR, 1.0);
    let quiet = sine(1000.0, -20.0, SR, 1.0);
    let y = run(&mut l, interleave(&[&loud, &quiet]), 256);
    let left: Vec<f32> = y.iter().step_by(2).copied().collect();
    let right: Vec<f32> = y.iter().skip(1).step_by(2).copied().collect();
    let lp = peak_db(&left[24_000..]);
    let rp = peak_db(&right[24_000..]);
    // The same gain on both sides: the quiet side goes down by as much as the loud one.
    assert!(
        ((6.0 - lp) - (-20.0 - rp)).abs() < 0.1,
        "L {lp:.2}, R {rp:.2}"
    );
    assert!(lp <= -1.0);
}

// Gain and pan.

#[test]
fn gain_is_exact_and_smoothed() {
    let mut g = Gain::new(SR, 6.0);
    let x = sine(1000.0, -20.0, SR, 0.5);
    let y = run(&mut g, x.clone(), 64);
    assert!((rms_db(&y) - rms_db(&x) - 6.0).abs() < 1e-3);
    // A jump to −60 dB takes some milliseconds, not one sample.
    g.set_gain_db(-60.0);
    let mut ones = vec![1.0f32; 4800];
    g.process(&mut ones);
    assert!(ones[0] > 1.5, "first sample {}", ones[0]);
    let last = f64::from(ones[4799]).log10() * 20.0;
    assert!((last + 60.0).abs() < 1.0, "after 100 ms {last:.2} dB");
    let mut unity = Gain::new(SR, 0.0);
    let y = run(&mut unity, x.clone(), 64);
    assert_eq!(y, x);
}

#[test]
fn pan_is_constant_power() {
    let x = vec![1.0f32; 1000];
    let mut stereo = vec![0.0f32; 2000];
    let mut gp = GainPan::new(SR, 0.0, 0.0);
    gp.process_into(&x, &mut stereo);
    assert!((stereo[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    assert!((stereo[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    let mut gp = GainPan::new(SR, 0.0, -1.0);
    gp.process_into(&x, &mut stereo);
    assert!((stereo[0] - 1.0).abs() < 1e-6 && stereo[1].abs() < 1e-6);
    // mix_into adds two channels to one bus.
    let mut bus = vec![0.0f32; 2000];
    GainPan::new(SR, 0.0, -1.0).mix_into(&x, &mut bus);
    GainPan::new(SR, -6.0, 1.0).mix_into(&x, &mut bus);
    assert!((bus[0] - 1.0).abs() < 1e-6);
    assert!((bus[1] - nv_dsp::db_to_lin(-6.0)).abs() < 1e-5);
    // NaN is left out of the bus.
    let mut bad = x.clone();
    bad[3] = f32::NAN;
    let mut gp = GainPan::new(SR, 0.0, 0.0);
    gp.mix_into(&bad, &mut bus);
    assert!(bus.iter().all(|v| v.is_finite()));
    assert_eq!(gp.fault(), Some(Fault::NonFiniteInput));
}

// Faults.

fn every_stage() -> Vec<Box<dyn Stage>> {
    let eq = nv_dsp::VoiceEqParams {
        warmth_db: 2.0,
        mud_cut_db: -3.0,
        presence_db: 2.0,
        air_db: 1.0,
        ..Default::default()
    };
    vec![
        Box::new(Gain::new(SR, 3.0)),
        Box::new(HighPass::new(SR, HighPassParams::default())),
        Box::new(nv_dsp::PopGuard::new(SR, Default::default())),
        Box::new(Gate::new(SR, GateParams::default())),
        Box::new(Compressor::new(SR, CompressorParams::default())),
        Box::new(DeEsser::new(SR, DeEsserParams::default())),
        Box::new(nv_dsp::VoiceEq::new(SR, eq)),
        Box::new(nv_dsp::Body::new(SR, Default::default())),
        Box::new(nv_dsp::Shine::new(SR, Default::default())),
        Box::new(Limiter::new(SR, 1, LimiterParams::default())),
        Box::new(nv_dsp::NoiseSuppressor::new(SR, 50.0).unwrap()),
    ]
}

#[test]
fn nan_or_inf_gives_silence_and_a_fault_in_every_stage() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for mut s in every_stage() {
            let _ = run(s.as_mut(), sine(1000.0, -10.0, SR, 0.1), 64);
            let mut x = sine(1000.0, -10.0, SR, 0.01);
            x[7] = bad;
            s.process(&mut x);
            assert!(x.iter().all(|&v| v == 0.0));
            assert_eq!(s.fault(), Some(Fault::NonFiniteInput));
            // It goes on with good input (the breaker decides whether to turn it off).
            let y = run(s.as_mut(), sine(1000.0, -10.0, SR, 0.2), 64);
            assert!(y.iter().all(|v| v.is_finite()));
            assert_eq!(
                s.fault(),
                Some(Fault::NonFiniteInput),
                "the fault is sticky"
            );
            s.clear_fault();
            assert_eq!(s.fault(), None);
        }
    }
}

#[test]
fn empty_blocks_are_fine() {
    for mut s in every_stage() {
        s.process(&mut []);
        assert_eq!(s.fault(), None);
    }
}

// Chain and presets.

#[test]
fn bypass_all_passes_the_input_bit_for_bit() {
    let mut chain = Chain::new(SR, &ChainSettings::preset(Preset::Off));
    assert_eq!(chain.latency(), 0);
    let x = white_noise(0.5, 10_000, 9);
    let mut y = x.clone();
    in_blocks(&mut y, 123, |b| chain.process(b));
    assert_eq!(y, x);
    assert_eq!(ChainSettings::default(), ChainSettings::bypass_all());
    // Every stage on with neutral values is not the same as off, but Off is.
    let mut listen = vec![1.0f32; 10_000];
    let mut y = x.clone();
    chain.set_listen(Some(nv_dsp::ListenStage::DeEsser));
    in_blocks(&mut y, 123, |b| {
        let n = b.len();
        chain.process_listen(b, &mut listen[..n]);
    });
    assert_eq!(y, x);
}

#[test]
fn podcast_host_filters_and_compresses_and_the_mix_limiter_holds() {
    let settings = Preset::PodcastHost.settings();
    let mut chain = Chain::new(SR, &settings);
    for id in [
        StageId::HighPass,
        StageId::PopGuard,
        StageId::NoiseReduction,
        StageId::Gate,
        StageId::Compressor,
        StageId::DeEsser,
        StageId::VoiceEq,
        StageId::Body,
    ] {
        assert!(chain.is_active(id), "{id:?}");
    }
    assert!(!chain.is_active(StageId::Shine));
    // Pop guard 5 ms + noise reduction 20 ms.
    assert_eq!(chain.latency(), 240 + 960);
    assert!((chain.latency_ms() - 25.0).abs() < 1e-3);
    // Loud input never goes over the target's ceiling after the mix limiter.
    let target = Preset::PodcastHost.target();
    let mut limiter = Limiter::new(SR, 1, target.mix_limiter());
    let mut x = sine(200.0, 0.0, SR, 1.0);
    x.extend(white_noise(1.0, 24_000, 4));
    in_blocks(&mut x, 256, |b| {
        chain.process(b);
        limiter.process(b);
    });
    assert!(peak_db(&x) <= -1.0 + 1e-6);
    // Rumble is taken down.
    let mut s = settings;
    s.noise_reduction.enabled = false;
    s.gate.enabled = false;
    let mut chain = Chain::new(SR, &s);
    let mut rumble = sine(30.0, -30.0, SR, 2.0);
    in_blocks(&mut rumble, 256, |b| chain.process(b));
    // −33 dB RMS in; the compressor's makeup adds 6.7 dB, the filter takes away more than 12.
    assert!(tail_rms_db(&rumble, 1.0) < -33.0 + 6.7 - 12.0 + 3.0);
}

#[test]
fn chain_latency_follows_the_stages_and_the_rate() {
    let mut s = ChainSettings::bypass_all();
    s.noise_reduction.enabled = true;
    let chain = Chain::new(SR, &s);
    assert_eq!(chain.latency(), 960);
    s.pop_guard.enabled = true;
    let chain = Chain::new(SR, &s);
    assert_eq!(chain.latency(), 960 + 240);
    assert_eq!(chain.max_latency(), 960 + 240);
    // At 44.1 kHz there is no noise reduction, and it is not counted.
    let chain = Chain::new(44_100, &s);
    assert!(!chain.noise_reduction_available());
    assert!(!chain.is_active(StageId::NoiseReduction));
    assert_eq!(
        chain.latency(),
        (nv_dsp::POP_GUARD_LOOKAHEAD_MS * 0.001 * 44_100.0).round() as usize
    );
}

#[test]
fn chain_reports_which_stage_faulted_and_can_turn_it_off() {
    let mut settings = Preset::PodcastHost.settings();
    let mut chain = Chain::new(SR, &settings);
    let mut x = sine(1000.0, -10.0, SR, 0.01);
    x[3] = f32::NAN;
    chain.process(&mut x);
    assert!(x.iter().all(|&v| v == 0.0));
    assert_eq!(
        chain.first_fault(),
        Some((StageId::Trim, Fault::NonFiniteInput))
    );
    chain.clear_fault(StageId::Trim);
    assert_eq!(chain.first_fault(), None);
    // The breaker turns a stage off through the settings.
    settings.set_enabled(StageId::Compressor, false);
    chain.apply(&settings);
    assert!(!chain.is_active(StageId::Compressor));
    assert_eq!(StageId::Compressor.name(), "compressor");
    assert_eq!(StageId::from_name("voice-eq"), Some(StageId::VoiceEq));
    for id in StageId::ALL {
        assert_eq!(StageId::from_name(id.name()), Some(id));
    }
}

#[test]
fn the_chain_order_is_the_one_of_section_5_1() {
    let names: Vec<_> = StageId::CHAIN.iter().map(|s| s.label()).collect();
    assert_eq!(
        names,
        [
            "Trim",
            "High-pass",
            "Pop guard",
            "Noise reduction",
            "Gate",
            "Compressor",
            "De-esser",
            "Voice EQ",
            "Body",
            "Shine"
        ]
    );
    assert_eq!(StageId::ALL.last(), Some(&StageId::MixLimiter));
}

#[test]
fn switching_presets_is_seamless() {
    let mut chain = Chain::new(SR, &Preset::Radio.settings());
    let mut x = sine(1000.0, -20.0, SR, 0.5);
    in_blocks(&mut x, 256, |b| chain.process(b));
    chain.apply_preset(Preset::Off);
    let x = sine(1000.0, -20.0, SR, 0.1);
    let mut y = x.clone();
    chain.process(&mut y);
    assert_eq!(y, x);
    chain.apply_preset(Preset::VoiceOver);
    let mut y = sine(1000.0, -20.0, SR, 0.5);
    chain.process(&mut y);
    assert!(y.iter().all(|v| v.is_finite() && v.abs() < 1.0));
}
