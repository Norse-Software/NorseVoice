//! Real-time safety of the voice effect: after construction, processing, switching effects,
//! bypassing and setting values never allocate (research 08, 5.4).
//!
//! `allocation-counter` counts every allocation inside `measure`. One test in this file, so no
//! other test thread allocates at the same time.

mod common;
#[path = "common/ringing.rs"]
mod ringing;

use common::*;
use nv_dsp::{Stage, VoiceEffect, VoiceFx, VoiceFxParams, VoiceFxSettings};

const SR: u32 = 48_000;

#[test]
fn the_voice_effect_never_allocates_after_construction() {
    let control = allocation_counter::measure(|| {
        std::hint::black_box(vec![0u8; 16]);
    });
    assert_eq!(control.count_total, 1);

    let mut fx = VoiceFx::new(SR, VoiceFxSettings::off());
    let mut voice = ringing::voice(3.0);
    voice.extend(white_noise(0.3, 24_000, 4));
    let mut bad = voice[..300].to_vec();
    bad[5] = f32::NAN;
    let settings: Vec<VoiceFxSettings> = VoiceEffect::ALL
        .iter()
        .map(|&e| VoiceFxSettings::effect_at(e, 30.0))
        .collect();
    let every = VoiceFxParams {
        pitch_st: -5.0,
        formant_st: 3.0,
        flatten_pct: 50.0,
        ring_mix_pct: 50.0,
        comb_feedback_pct: 40.0,
        low_cut_hz: 200.0,
        high_cut_hz: 5000.0,
        bass_db: 3.0,
        mid_db: 4.0,
        squash_pct: 50.0,
        drive_pct: 50.0,
        bits: 10.0,
        rate_hz: 11_025.0,
        echo_mix_pct: 30.0,
        space_mix_pct: 30.0,
        mix_pct: 80.0,
        ..VoiceFxParams::default()
    };

    let info = allocation_counter::measure(|| {
        for (i, block) in voice.chunks_mut(257).enumerate() {
            if i % 23 == 0 {
                let mut s = settings[(i / 23) % settings.len()];
                s.bypass = i % 3 == 0;
                fx.set_settings(s);
            }
            if i % 31 == 0 {
                let mut p = every;
                let _ = p.set("voice-fx.pitch", (i % 24) as f32 - 12.0);
                p.clamp_all();
                fx.set_settings(VoiceFxSettings::custom(p));
            }
            fx.process(block);
            std::hint::black_box(fx.latency());
            std::hint::black_box(fx.pitch_hz());
        }
        fx.process(&mut bad);
        fx.clear_fault();
        fx.process(&mut []);
        fx.reset();
    });
    assert_eq!(info.count_total, 0, "{info:?}");
}
