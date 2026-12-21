//! CPU time per second of audio (plan, phase 14). It only logs; it is never a limit in CI,
//! because test builds are unoptimised and CI machines differ. Run it with
//! `cargo test -p nv-dsp --release --test bench -- --nocapture` for real numbers.

mod common;
#[path = "common/ringing.rs"]
mod ringing;
use common::*;
use nv_dsp::{
    Chain, ChainSettings, Compressor, CompressorParams, DeEsser, DeEsserParams, Gate, GateParams,
    HighPass, HighPassParams, Limiter, LimiterParams, Meter, NoiseSuppressor, Stage,
};
use std::time::Instant;

const SR: u32 = 48_000;
const BLOCK: usize = 256;

fn time_per_second_of_audio(name: &str, seconds: f64, mut f: impl FnMut(&mut [f32])) {
    let mut x = white_noise(0.2, (seconds * f64::from(SR)) as usize, 1);
    let start = Instant::now();
    for block in x.chunks_mut(BLOCK) {
        f(block);
    }
    let per_s = start.elapsed().as_secs_f64() / seconds;
    eprintln!(
        "{name:<28} {:>8.3} ms CPU per s of audio ({:.2} % of one core)",
        per_s * 1000.0,
        per_s * 100.0
    );
    std::hint::black_box(&x);
}

#[test]
fn log_cpu_time_per_second_of_audio() {
    let profile = if cfg!(debug_assertions) {
        "debug build, numbers are high"
    } else {
        "release build"
    };
    eprintln!("CPU time at 48 kHz, mono, blocks of {BLOCK} ({profile}):");
    nv_dsp::prepare_audio_thread();
    let secs = 1.0;
    let mut s: Vec<(&str, Box<dyn Stage>)> = vec![
        (
            "high-pass",
            Box::new(HighPass::new(SR, HighPassParams::default())),
        ),
        ("gate", Box::new(Gate::new(SR, GateParams::default()))),
        (
            "compressor",
            Box::new(Compressor::new(SR, CompressorParams::default())),
        ),
        (
            "pop guard",
            Box::new(nv_dsp::PopGuard::new(SR, Default::default())),
        ),
        (
            "voice eq (4 bands)",
            Box::new(nv_dsp::VoiceEq::new(
                SR,
                nv_dsp::Preset::Radio.settings().voice_eq.params,
            )),
        ),
        ("body", Box::new(nv_dsp::Body::new(SR, Default::default()))),
        (
            "shine",
            Box::new(nv_dsp::Shine::new(SR, Default::default())),
        ),
        (
            "de-esser",
            Box::new(DeEsser::new(SR, DeEsserParams::default())),
        ),
        (
            "limiter",
            Box::new(Limiter::new(SR, 1, LimiterParams::default())),
        ),
        (
            "noise suppression 100 %",
            Box::new(NoiseSuppressor::new(SR, 100.0).unwrap()),
        ),
    ];
    for (name, stage) in &mut s {
        time_per_second_of_audio(name, secs, |b| stage.process(b));
    }
    for preset in [nv_dsp::Preset::Natural, nv_dsp::Preset::Radio] {
        let mut chain = Chain::new(SR, &ChainSettings::preset(preset));
        let name = format!("chain \"{}\"", preset.name());
        time_per_second_of_audio(&name, secs, |b| chain.process(b));
    }
    let mut meter = Meter::new(1, SR).unwrap();
    time_per_second_of_audio("meter (1 channel)", secs, |b| meter.process(b));
}

/// The voice effect on a synthetic voice (the pitch shifter works harder on voiced sound than
/// on noise), research 08, VX0.
#[test]
fn log_voice_effect_cpu_time_per_second_of_audio() {
    use nv_dsp::{VoiceEffect, VoiceFx, VoiceFxParams, VoiceFxSettings};
    let secs = 4.0;
    let voice = ringing::voice(secs);
    eprintln!("Voice effect CPU time at 48 kHz, mono, blocks of {BLOCK}, synthetic voice:");
    let run = |name: &str, s: VoiceFxSettings| {
        let mut fx = VoiceFx::new(SR, s);
        let mut x = voice.clone();
        let start = Instant::now();
        for block in x.chunks_mut(BLOCK) {
            fx.process(block);
        }
        let per_s = start.elapsed().as_secs_f64() / secs;
        eprintln!(
            "voice fx {name:<20} {:>8.3} ms CPU per s of audio ({:.2} % of one core)",
            per_s * 1000.0,
            per_s * 100.0
        );
        std::hint::black_box(&x);
    };
    run("off", VoiceFxSettings::off());
    run("neutral", VoiceFxSettings::custom(VoiceFxParams::default()));
    for e in VoiceEffect::READY {
        run(e.name(), VoiceFxSettings::effect(e));
    }
    let mut t = nv_dsp::PitchTracker::new(SR);
    let start = Instant::now();
    for block in voice.chunks(BLOCK) {
        t.process(block);
    }
    let per_s = start.elapsed().as_secs_f64() / secs;
    eprintln!(
        "pitch tracker (YIN) alone    {:>8.3} ms CPU per s of audio ({:.2} % of one core)",
        per_s * 1000.0,
        per_s * 100.0
    );
}
