//! Real-time safety: after construction, processing and reading never allocate.
//!
//! `allocation-counter` replaces the global allocator in this test binary and counts every
//! allocation made inside `measure`. This file holds one test so that no other test thread
//! allocates at the same time.

mod common;
use common::*;
use nv_dsp::{
    AbChain, Chain, ChainSettings, GainPan, Limiter, LimiterParams, ListenStage, Meter,
    MixSettings, NoiseMethod, NoiseSuppressor, PopGuard, PopGuardParams, Preset, Slot, Stage,
    StageId,
};

const SR: u32 = 48_000;

#[test]
fn nothing_allocates_after_construction() {
    // The counter works: one Vec is one allocation.
    let control = allocation_counter::measure(|| {
        std::hint::black_box(vec![0u8; 16]);
    });
    assert_eq!(control.count_total, 1);

    // Everything that may allocate happens here, before `measure`.
    nv_dsp::prepare_audio_thread();
    let mut full = Preset::Radio.settings();
    for id in StageId::CHAIN {
        full.set_enabled(id, true);
    }
    let presets: Vec<(ChainSettings, MixSettings)> = Preset::ALL
        .iter()
        .map(|p| (p.settings(), MixSettings::for_target(&p.target())))
        .collect();
    let mut chain = Chain::new(SR, &full);
    let mut ab = AbChain::new(
        SR,
        &Preset::PodcastHost.settings(),
        &Preset::Radio.settings(),
    );
    let mut meter = Meter::new(2, SR).unwrap();
    let mut pan = GainPan::new(SR, -3.0, 0.3);
    let mut bus_limiter = Limiter::new(SR, 2, MixSettings::default().limiter.params);
    let mut low_chain = Chain::new_low_delay(SR, &full);
    let mut low_ab = AbChain::new_low_delay(
        SR,
        &Preset::PodcastHost.settings(),
        &Preset::Radio.settings(),
    );
    let mut hard_limiter = Limiter::new_zero_lookahead(SR, 2, LimiterParams::default());
    let mut zero_pop = PopGuard::new_zero_lookahead(SR, PopGuardParams::default());
    let mut band_gains = NoiseSuppressor::new(SR, 60.0).unwrap();
    let mut voice = white_noise(0.3, 48_000, 2);
    voice.extend(sine(1000.0, 3.0, SR, 0.5));
    voice.extend(sine(60.0, -6.0, SR, 0.05));
    voice.extend(sine(7000.0, -6.0, SR, 0.2));
    let mut bad = voice[..300].to_vec();
    bad[5] = f32::NAN;
    let mut bus = vec![0.0f32; 2 * 4096];
    let mut listen = vec![0.0f32; 4096];
    let mut ab_voice = voice.clone();
    let mut low_voice = voice.clone();
    let mut band_voice = voice.clone();

    let info = allocation_counter::measure(|| {
        for (i, block) in voice.chunks_mut(257).enumerate() {
            let n = block.len();
            chain.process_listen(block, &mut listen[..n]);
            let bus = &mut bus[..2 * n];
            bus.fill(0.0);
            pan.mix_into(block, bus);
            bus_limiter.process(bus);
            meter.process(bus);
            if i % 20 == 0 {
                let r = meter.read();
                std::hint::black_box(r);
                let _ = chain.latency();
                std::hint::black_box(chain.reduction());
            }
            // Every preset, with its mix limiter ceiling, and parameter changes by id.
            if i % 9 == 0 {
                let (s, mix) = &presets[(i / 9) % presets.len()];
                chain.apply(s);
                bus_limiter.set_params(mix.limiter.params);
                let mut edited = *s;
                let _ = edited.set("voice-eq.presence", 1.5);
                let _ = edited.set("body.amount", 300.0);
                let _ = edited.set("high-pass.slope", 24.0);
                edited.clamp_all();
                chain.apply(&edited);
            }
            if i == 30 {
                chain.set_listen(Some(ListenStage::DeEsser));
            }
            if i == 45 {
                chain.set_listen(Some(ListenStage::NoiseReduction));
            }
            if i == 60 {
                chain.set_listen(Some(ListenStage::PopGuard));
            }
            if i == 70 {
                chain.set_compare(true);
            }
            if i == 75 {
                chain.set_compare(false);
            }
            if i == 80 {
                chain.apply(&full);
            }
        }
        // A/B, switched back and forth, with Listen and Compare.
        for (i, block) in ab_voice.chunks_mut(300).enumerate() {
            match i % 40 {
                0 => ab.select(Slot::B),
                20 => ab.select(Slot::A),
                _ => {}
            }
            if i == 5 {
                ab.copy(Slot::A, Slot::B);
                ab.set_slot(Slot::B, &full);
                ab.set_listen(Some(ListenStage::DeEsser));
            }
            if i == 12 {
                ab.set_listen(Some(ListenStage::NoiseReduction));
            }
            if i == 18 {
                ab.set_compare(true);
            }
            if i == 25 {
                ab.set_compare(false);
                ab.set_listen(Some(ListenStage::PopGuard));
            }
            let n = block.len();
            ab.process_listen(block, &mut listen[..n]);
        }
        // Noise reduction by band gains, switched on and off.
        for (i, block) in band_voice.chunks_mut(257).enumerate() {
            if i % 40 == 0 {
                band_gains.set_method(NoiseMethod::BandGains);
            } else if i % 40 == 30 {
                band_gains.set_method(NoiseMethod::Blend);
            }
            let n = block.len();
            band_gains.process_split(block, &mut listen[..n]);
        }
        // Low-delay monitor chain, zero-lookahead pop guard, and zero-lookahead hard limiter.
        for (i, block) in low_voice.chunks_mut(257).enumerate() {
            let n = block.len();
            if i == 0 {
                low_ab.select(Slot::B);
            }
            if i % 10 == 0 {
                low_chain.apply(&presets[(i / 10) % presets.len()].0);
            }
            low_chain.process_listen(block, &mut listen[..n]);
            low_ab.process_listen(block, &mut listen[..n]);
            zero_pop.process(block);
            let bus = &mut bus[..2 * n];
            bus.fill(0.0);
            pan.mix_into(block, bus);
            hard_limiter.process(bus);
        }
        // The fault path does not allocate either.
        chain.process(&mut bad);
        low_chain.process(&mut bad);
        std::hint::black_box(chain.first_fault());
        meter.reset();
    });
    assert_eq!(
        info.count_total, 0,
        "{} allocations ({} bytes) in the audio path",
        info.count_total, info.bytes_total
    );
}
