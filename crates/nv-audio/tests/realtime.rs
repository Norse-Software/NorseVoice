//! Real-time safety: the engine's audio processing path never allocates on the heap after setup.
//!
//! `allocation-counter` replaces the global allocator in this test binary and counts every
//! allocation inside `measure`. This file holds one test so no other test thread allocates
//! concurrently.

use nv_audio::fake::{FakeBackend, FakeMonitorSink};
use nv_audio::{
    AudioProcessor, DspUpdate, InlinePadId, LoopbackTap, MonitorBridge, MonitorControl,
    MonitorMode, MonitorSink, RecorderTap, SAMPLE_RATE, SOUNDBOARD_MAX_VOICES, SoundboardControl,
    SoundboardMixer, VoiceSource, generate_log_chirp, proto::SoundboardPlayMode,
};
use nv_dsp::{ChainSettings, ListenStage, Preset, Slot, StageId, VoiceEffect, VoiceFxSettings};
use nv_ipc::VoiceFxOnFault;
use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn audio_processing_path_makes_zero_heap_allocations() {
    // Control: verify the allocation counter catches a real heap allocation.
    let control = allocation_counter::measure(|| {
        std::hint::black_box(vec![0u8; 16]);
    });
    assert_eq!(control.count_total, 1);

    // Everything that may allocate happens before `measure`.
    nv_dsp::prepare_audio_thread();

    let mut processor = AudioProcessor::new(SAMPLE_RATE, 2).unwrap();
    let presets: Vec<ChainSettings> = Preset::ALL
        .iter()
        .map(|p| {
            let mut s = p.settings();
            for id in StageId::CHAIN {
                s.set_enabled(id, true);
            }
            s
        })
        .collect();

    let (mut tx, mut rx) = rtrb::RingBuffer::<DspUpdate>::new(128);

    // Build two interleaved test blocks: one clean 2-channel signal (exceeding CHUNK_FRAMES to
    // exercise multi-chunk loops) and one containing NaN to exercise the fault path.
    let total_frames = 4096;
    let mut audio: Vec<f32> = (0..total_frames)
        .flat_map(|n| {
            let s = (0.1 * (TAU * 1000.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
            [s, s * 0.5]
        })
        .collect();
    let raw = audio.clone();
    let mut bad = vec![0.05f32; 2 * 300];
    bad[10] = f32::NAN;

    // Pre-seed initial updates into the lock-free ring.
    tx.push(DspUpdate::SetChain {
        channel: 0,
        settings: presets[0],
        slot: Some(Slot::A),
    })
    .unwrap();
    tx.push(DspUpdate::SetChain {
        channel: 1,
        settings: presets[1],
        slot: Some(Slot::A),
    })
    .unwrap();

    let (mut rec_tap, mut raw_rx, mut proc_rx, rec_paused, _rec_active) =
        RecorderTap::new_ring(2, 4096, std::thread::current());

    let (mon_tx, mon_rx) = rtrb::RingBuffer::<f32>::new(total_frames * 4);
    let mut mon_bridge = MonitorBridge::new(SAMPLE_RATE, 2);
    mon_bridge.attach_for_test(MonitorMode::ProcessedLowLatency, -12.0, mon_tx);
    let (mut pr_tx, pr_rx) = rtrb::RingBuffer::<f32>::new(total_frames * 4);
    for n in 0..512 {
        let s = (0.2 * (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
        pr_tx.push(s).unwrap();
        pr_tx.push(s).unwrap();
    }
    drop(pr_tx);
    mon_bridge.apply_control(MonitorControl::StartPreroll {
        ring_rx: pr_rx,
        gain: 1.0,
    });
    let mut mon_sink = FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, mon_rx);
    let mut mon_out_buf = vec![0.0f32; 512 * 2];
    let loud = vec![0.95f32; 512 * 2];

    let chirp = generate_log_chirp(SAMPLE_RATE, 200.0, 6000.0, 100.0, -12.0);
    let (lb_tx, _lb_rx) = rtrb::RingBuffer::<f32>::new(chirp.len() * 2 + 1024);
    let (mut lb_tap, _lb_done) = LoopbackTap::new(&chirp, 8192, lb_tx);

    // Preallocate soundboard mixer, retired-resource return ring, RAM clips, rtrb streaming clip,
    // and pre-built triggers (covering trigger, retrigger, 5ms/150ms fades, voice steal, rtrb pull,
    // and cue-only mixing).
    let (mut sb_ctrl_tx, sb_ctrl_rx) = rtrb::RingBuffer::<SoundboardControl>::new(64);
    let (sb_ret_tx, mut sb_ret_rx) = rtrb::RingBuffer::new(128);
    let mut sb_mixer = SoundboardMixer::with_channels(SAMPLE_RATE, sb_ctrl_rx, sb_ret_tx);
    let sb_ram: Arc<[f32]> = Arc::from(vec![0.25f32; 4800 * 2]);
    let sb_head: Arc<[f32]> = Arc::from(vec![0.15f32; 128 * 2]);
    let (mut sb_stream_tx, sb_stream_rx) = rtrb::RingBuffer::<f32>::new(2048 * 2);
    for _ in 0..1024 {
        sb_stream_tx.push(0.2).unwrap();
        sb_stream_tx.push(-0.2).unwrap();
    }
    let sb_stream_stop = Arc::new(AtomicBool::new(false));
    // The live "Norse Voice Mix" ring (D17.54): every block's routed part is pushed in there.
    let (vm_tx, _vm_rx) = rtrb::RingBuffer::<f32>::new(1 << 16);
    sb_ctrl_tx
        .push(SoundboardControl::SetVoiceMixTap(Some(vm_tx)))
        .unwrap();
    sb_ctrl_tx
        .push(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("hit"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: 5,
            fade_out_ms: 150,
            duration_ms: Some(100),
            source: VoiceSource::Ram {
                samples: Arc::clone(&sb_ram),
            },
        })
        .unwrap();
    sb_ctrl_tx
        .push(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("cue"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: true,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: 5,
            fade_out_ms: 150,
            duration_ms: Some(100),
            source: VoiceSource::Ram {
                samples: Arc::clone(&sb_ram),
            },
        })
        .unwrap();
    sb_ctrl_tx
        .push(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("stream"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: 5,
            fade_out_ms: 150,
            duration_ms: Some(32_000),
            source: VoiceSource::Stream {
                head: Arc::clone(&sb_head),
                ring_rx: sb_stream_rx,
                stop_flag: Arc::clone(&sb_stream_stop),
            },
        })
        .unwrap();
    let mut sb_extra_triggers: Vec<SoundboardControl> =
        Vec::with_capacity(SOUNDBOARD_MAX_VOICES + 2);
    // Retrigger "hit" smoothly, then fill all 16 voices and trigger one more to force voice steal.
    sb_extra_triggers.push(SoundboardControl::Trigger {
        pad_id: InlinePadId::new("hit"),
        mode: SoundboardPlayMode::OneShot,
        cue_only: false,
        to_voice_mix: true,
        gain_lin: 0.9,
        fade_in_ms: 5,
        fade_out_ms: 150,
        duration_ms: Some(100),
        source: VoiceSource::Ram {
            samples: Arc::clone(&sb_ram),
        },
    });
    for i in 0..SOUNDBOARD_MAX_VOICES {
        let id = format!("v-{i}");
        sb_extra_triggers.push(SoundboardControl::Trigger {
            pad_id: InlinePadId::new(&id),
            mode: SoundboardPlayMode::OneShot,
            cue_only: i % 2 == 0,
            to_voice_mix: true,
            gain_lin: 0.1,
            fade_in_ms: 5,
            fade_out_ms: 150,
            duration_ms: Some(100),
            source: VoiceSource::Ram {
                samples: Arc::clone(&sb_ram),
            },
        });
    }
    let mut sb_mix_buf = vec![0.0f32; 512 * 2];
    let mut sb_mon_buf = vec![0.0f32; 512 * 2];

    let info = allocation_counter::measure(|| {
        // Odd block size (257 frames = 514 interleaved samples) and multi-chunk processing.
        for (i, block) in audio.chunks_mut(257 * 2).enumerate() {
            while let Ok(update) = rx.pop() {
                processor.apply_update(update);
            }
            if i % 4 == 0 {
                let s = presets[(i / 4) % presets.len()];
                processor.apply_update(DspUpdate::SetChain {
                    channel: 0,
                    settings: s,
                    slot: None,
                });
                processor.apply_update(DspUpdate::SetParam {
                    channel: 0,
                    param: "voice-eq.presence",
                    value: 1.5,
                    slot: None,
                });
                processor.apply_update(DspUpdate::SetParam {
                    channel: 1,
                    param: "trim.gain",
                    value: -3.0,
                    slot: None,
                });
                processor.apply_update(DspUpdate::SetParam {
                    channel: 0,
                    param: "noise-reduction.amount",
                    value: 45.0,
                    slot: None,
                });
            }
            match i % 6 {
                1 => processor.apply_update(DspUpdate::SelectSlot {
                    channel: 0,
                    slot: Slot::B,
                }),
                3 => processor.apply_update(DspUpdate::CopySlot {
                    channel: 0,
                    from: Slot::A,
                    to: Slot::B,
                }),
                4 => processor.apply_update(DspUpdate::SetBypass {
                    channel: 1,
                    bypass: true,
                }),
                5 => {
                    processor.apply_update(DspUpdate::SetBypass {
                        channel: 1,
                        bypass: false,
                    });
                    processor.apply_update(DspUpdate::SelectSlot {
                        channel: 0,
                        slot: Slot::A,
                    });
                }
                _ => {}
            }
            // Voice effects (D17.56): switching on, between effects, a new amount, and off.
            let fx = match i % 5 {
                0 => Some(VoiceFxSettings::effect(VoiceEffect::Giant)),
                1 => Some(VoiceFxSettings::effect_at(VoiceEffect::Giant, 80.0)),
                2 => Some(VoiceFxSettings::effect(VoiceEffect::Cave)),
                4 => Some(VoiceFxSettings::off()),
                _ => None,
            };
            if let Some(settings) = fx {
                for channel in 0..2 {
                    processor.apply_update(DspUpdate::SetVoiceFx {
                        channel,
                        settings,
                        on_fault: VoiceFxOnFault::Mute,
                        mute: false,
                    });
                }
            }

            processor.process_in_place(block);
            if let Some(ch) = processor.channel_mut(0) {
                std::hint::black_box(ch.take_fx_latency_change());
                std::hint::black_box(ch.take_fx_fault());
            }
            let readings = processor.read_meter();
            std::hint::black_box(readings);
            let ch0 = processor.channel(0).unwrap();
            std::hint::black_box((ch0.latency(), ch0.chain().reduction()));
        }

        // Also verify `process_and_meter_with_monitor` + recording tap + monitor output ring
        // across > CHUNK_FRAMES (1024), including ListenStage and soft-start/feedback paths.
        processor.apply_update(DspUpdate::SetListen {
            channel: 0,
            stage: Some(ListenStage::DeEsser),
        });
        let _ = lb_tap.on_tick(&raw, 2);
        let _ = lb_tap.on_tick(&raw, 2);
        processor.raw_aligned(&raw, |r| rec_tap.push_raw(r));
        let mut raw_offset = 0usize;
        processor.process_and_meter_with_monitor(&raw, |processed, mon_processed| {
            rec_tap.push_processed(processed);
            let raw_chunk = &raw[raw_offset..raw_offset + processed.len()];
            let _ = mon_bridge.process(raw_chunk, mon_processed);
            raw_offset += processed.len();
        });
        std::hint::black_box(processor.read_meter());

        // Clear ListenStage so ProcessedLowLatency exercises the full low-delay monitor chain
        // + zero-lookahead hard limiter (zero allocations).
        processor.apply_update(DspUpdate::SetListen {
            channel: 0,
            stage: None,
        });
        processor.process_and_meter_with_monitor(&loud, |_processed, mon_processed| {
            let _ = mon_bridge.process(&loud, mon_processed);
        });

        // Consumer pull from monitor ring (including underrun zero-pad) must not allocate.
        while mon_sink.pull_into(&mut mon_out_buf) > 0 {
            std::hint::black_box(&mon_out_buf);
        }
        // Trigger one underrun pull and one loud feedback-guard pass + soft-start/disable.
        let _ = mon_sink.pull_into(&mut mon_out_buf);
        let _ = mon_bridge.process(&loud, &loud);
        mon_bridge.disable();
        let _ = mon_bridge.process(&loud, &loud);
        std::hint::black_box(mon_bridge.dropped_frames());
        std::hint::black_box(mon_sink.underruns());

        // Drain the lock-free recording rings, then verify paused path and overflow path.
        if let Ok(chunk) = raw_rx.read_chunk(raw_rx.slots()) {
            chunk.commit_all();
        }
        if let Ok(chunk) = proc_rx.read_chunk(proc_rx.slots()) {
            chunk.commit_all();
        }
        rec_paused.store(true, Ordering::Relaxed);
        rec_tap.push_raw(&raw);
        rec_tap.push_processed(&raw);
        rec_paused.store(false, Ordering::Relaxed);
        // Overflow ring intentionally to exercise drop counting without allocating.
        rec_tap.push_raw(&raw);
        rec_tap.push_raw(&raw);
        std::hint::black_box(rec_tap.dropped_frames());
        // Room again: the lost sound is told to the writer before the sound that follows it.
        rec_tap.push_lost(480);
        if let Ok(chunk) = raw_rx.read_chunk(raw_rx.slots()) {
            chunk.commit_all();
        }
        rec_tap.push_raw(&raw[..64]);

        // Fault path (NaN input) and meter reset must not allocate either.
        processor.process_in_place(&mut bad);
        if let Some((stage, _fault)) = processor.channel(0).unwrap().first_fault() {
            processor.channel_mut(0).unwrap().clear_fault(stage);
        }
        processor.reset_meter();

        // Soundboard audio path: initial trigger + Cue-only + rtrb stream head->ring pull.
        std::hint::black_box(sb_mixer.process(&mut sb_mix_buf, &mut sb_mon_buf));
        // Retrigger + fill MAX_VOICES (16) + voice steal + Stop (150 ms fade-out) + SetMix.
        while let Some(ctrl) = sb_extra_triggers.pop() {
            std::hint::black_box(sb_mixer.apply_control(ctrl));
        }
        std::hint::black_box(sb_mixer.process(&mut sb_mix_buf, &mut sb_mon_buf));
        std::hint::black_box(sb_mixer.apply_control(SoundboardControl::Stop {
            pad_id: InlinePadId::new("hit"),
            fade_out_ms: Some(150),
        }));
        std::hint::black_box(sb_mixer.apply_control(SoundboardControl::SetMix {
            gain_db: -3.0,
            mute: false,
            duck_db: -6.0,
        }));
        std::hint::black_box(sb_mixer.process(&mut sb_mix_buf, &mut sb_mon_buf));
        std::hint::black_box(sb_mixer.apply_control(SoundboardControl::StopAll { fade_out_ms: 0 }));
        std::hint::black_box(sb_mixer.process(&mut sb_mix_buf, &mut sb_mon_buf));
    });

    while let Ok(retired) = sb_ret_rx.pop() {
        drop(retired);
    }
    drop(sb_stream_tx);
    drop(sb_mixer);

    assert_eq!(
        info.count_total, 0,
        "expected zero heap allocations on audio path, got {} ({} bytes)",
        info.count_total, info.bytes_total
    );
    assert_eq!(info.bytes_total, 0);
}
