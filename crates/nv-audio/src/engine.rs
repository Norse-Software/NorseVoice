//! The engine's main loop: reads [`Command`]s, runs one meter thread per open device, writes
//! [`Report`]s.
//!
//! Each meter thread wakes once per tick (1/[`nv_ipc::MAX_METER_RATE`] s), takes what the capture
//! has gathered, and writes one meter line. That is the engine's only timer, and the engine only
//! exists while someone looks at a meter. The audio callback itself (in the PipeWire backend)
//! only copies samples into a lock-free ring; nothing is computed or written there.

use crate::backend::{AudioBackend, AudioError, Capture, Format, MonitorSink};
use crate::dsp::{AudioProcessor, DspOutbox, DspUpdate};
use crate::loopback::{EngineLoopback, LoopbackResult, LoopbackTap};
use crate::monitor::{
    DEFAULT_MONITOR_LEVEL_DB, DEFAULT_MONITOR_QUANTUM, LOWER_DELAY_QUANTUM, LatencyBreakdown,
    MONITOR_RING_FRAMES, MonitorBridge, MonitorConfig, MonitorControl, MonitorMode, OutputInfo,
    lower_delay_fallback_warning, no_realtime_warning, quantum_warning,
};
use crate::playback::{EditedAudioSource, EnginePlayback, PlaybackConfig};
use crate::proto::{Command, MAX_LINE, PROTOCOL, PlaybackStatus, RecordingTrackSpec, Report};
use crate::recorder::{DeviceAudioInput, DeviceMix, EngineRecorder, RecorderConfig, RecorderTap};
use crate::soundboard::{
    DEFAULT_FADE_OUT_MS, EngineSoundboard, InlinePadId, RecordingSoundboard, SoundboardControl,
};
use crate::voice_mix::{EngineVoiceMix, VoiceMixTap};
use nv_record::{Caller, LocalClock, PreRoll, ResumeOptions};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One meter tick.
pub const TICK: Duration = Duration::from_nanos(1_000_000_000 / nv_ipc::MAX_METER_RATE as u64);

/// Capacity of the lock-free live DSP update queue per open session.
const DSP_RING_CAPACITY: usize = 256;

/// Capacity of the lock-free recording tap handoff queue per open session.
const TAP_RING_CAPACITY: usize = 8;

/// Capacity of the lock-free monitor control queue per open session.
const MONITOR_CTRL_CAPACITY: usize = 32;

/// Maximum wait for a newly opened capture to report its stream format before starting recording.
const FORMAT_WAIT: Duration = Duration::from_millis(500);

/// Where reports go (the engine's standard output). Shared by the meter threads; one line is
/// written whole under the lock.
type Out<W> = Arc<Mutex<W>>;

/// Writes one report. `false` when the service is gone (the pipe is closed).
fn report<W: Write>(out: &Mutex<W>, r: &Report) -> bool {
    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
    nv_ipc::send(&mut *w, r).is_ok()
}

struct Session {
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    feedback_tripped: Arc<AtomicBool>,
    realtime_active: Arc<AtomicBool>,
    actual_quantum: Arc<AtomicU32>,
    format: Arc<Mutex<Option<Format>>>,
    monitor_dsp_latency_ms_x100: Arc<AtomicU32>,
    /// Its strips, read by the recorder's mix.
    mix: Arc<DeviceMix>,
    dsp: DspOutbox,
    tap_tx: rtrb::Producer<RecorderTap>,
    monitor_tx: rtrb::Producer<MonitorControl>,
    loopback_tx: rtrb::Producer<LoopbackTap>,
    /// Hands the meter thread its tap into the live "Norse Voice Mix".
    voice_mix_tx: rtrb::Producer<VoiceMixTap>,
    monitor_sink: Option<Box<dyn MonitorSink>>,
    monitor_config: MonitorConfig,
    thread: JoinHandle<()>,
}

impl Session {
    /// Sends a live DSP update. A full ring (the audio thread is behind) keeps the newest value
    /// per target and waits a few ticks for room, then leaves the rest for the next command.
    fn send_dsp(&mut self, update: DspUpdate) {
        self.dsp.send(update);
        let deadline = Instant::now() + TICK * 4;
        while self.dsp.waiting() > 0
            && Instant::now() < deadline
            && !self.ended.load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(2));
            self.dsp.flush();
        }
        if self.dsp.waiting() > 0 {
            eprintln!(
                "norse-voice-engine: the audio thread is behind; {} DSP update(s) wait for the \
                 next command",
                self.dsp.waiting()
            );
        }
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.join();
        drop(self.monitor_sink.take());
    }

    fn wait_format(&self) -> Option<Format> {
        let deadline = Instant::now() + FORMAT_WAIT;
        loop {
            if let Some(f) = *self.format.lock().unwrap_or_else(|e| e.into_inner()) {
                return Some(f);
            }
            if self.ended.load(Ordering::SeqCst) || Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Removes the sessions whose capture ended. Returns their device ids.
fn reap_ended_sessions(sessions: &mut HashMap<String, Session>) -> Vec<String> {
    let ended: Vec<String> = sessions
        .iter()
        .filter(|(_, s)| s.ended.load(Ordering::SeqCst))
        .map(|(k, _)| k.clone())
        .collect();
    for k in &ended {
        if let Some(s) = sessions.remove(k) {
            s.finish();
        }
    }
    ended
}

/// Puts `device` into the live mix: its meter thread gets a tap. False while the mix is off, or
/// when the device is in already.
fn attach_voice_mix(voice_mix: &mut EngineVoiceMix, device: &str, session: &mut Session) -> bool {
    let Some(tap) = voice_mix.add_device(device, Arc::clone(&session.mix)) else {
        return false;
    };
    if session.voice_mix_tx.push(tap).is_err() {
        voice_mix.remove_device(device);
        return false;
    }
    true
}

/// Tells the service how the "Norse Voice Mix" source is now.
fn report_voice_mix<W: Write>(out: &Mutex<W>, voice_mix: &EngineVoiceMix) {
    let snap = voice_mix.snapshot();
    report(
        out,
        &Report::VoiceMix {
            on: snap.on,
            node: snap.node,
            devices: snap.devices,
            error: snap.error,
            underruns: snap.underruns,
            dropped: snap.dropped,
        },
    );
}

/// Removes ended sessions and lets the live mix go of them (telling the service when it changed).
fn reap_sessions<W: Write>(
    sessions: &mut HashMap<String, Session>,
    voice_mix: &mut EngineVoiceMix,
    out: &Mutex<W>,
) {
    let mut changed = voice_mix.reap();
    for device in reap_ended_sessions(sessions) {
        changed |= voice_mix.remove_device(&device);
    }
    if changed {
        report_voice_mix(out, voice_mix);
    }
}

fn collect_device_inputs(sessions: &HashMap<String, Session>) -> Vec<DeviceAudioInput> {
    let mut devices = Vec::new();
    for (name, session) in sessions {
        if session.ended.load(Ordering::SeqCst) {
            continue;
        }
        if let Some(fmt) = session.wait_format() {
            devices.push(DeviceAudioInput {
                device: name.clone(),
                rate: fmt.rate,
                channels: fmt.channels,
                mix: Arc::clone(&session.mix),
            });
        }
    }
    devices
}

/// Runs the engine until `input` ends (the service closed it) or the service stops reading.
/// Writes [`Report::Ready`] first. Returns the exit code.
pub fn run<W: Write + Send + 'static>(
    backend: Box<dyn AudioBackend>,
    input: impl BufRead,
    out: W,
) -> i32 {
    run_with_recorder_config(backend, input, out, RecorderConfig::default())
}

/// Runs the engine with custom [`RecorderConfig`] (used by tests to inject free-space checks or
/// sync intervals).
pub fn run_with_recorder_config<W: Write + Send + 'static>(
    mut backend: Box<dyn AudioBackend>,
    mut input: impl BufRead,
    out: W,
    mut rec_config: RecorderConfig,
) -> i32 {
    let out: Out<W> = Arc::new(Mutex::new(out));
    let info = backend.info();
    if !report(
        &out,
        &Report::Ready {
            protocol: PROTOCOL,
            backend: info.name.to_owned(),
            version: info.version,
        },
    ) {
        return 0;
    }
    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut recorder = EngineRecorder::new();
    let mut playback = EnginePlayback::new();
    let mut loopback: Option<EngineLoopback> = None;
    let mut soundboard = EngineSoundboard::new();
    let mut voice_mix = EngineVoiceMix::new();
    let mut was_recording = false;
    let gone = Arc::new(AtomicBool::new(false));
    let follow_enabled = Arc::new(AtomicBool::new(false));
    loop {
        playback.reap_if_finished();
        reap_sessions(&mut sessions, &mut voice_mix, &out);
        reconcile_post_recording(
            backend.as_mut(),
            &mut recorder,
            &mut soundboard,
            &mut was_recording,
            &out,
        );
        soundboard.maintain();
        if let Some(lb) = loopback.as_mut()
            && lb.reap_if_finished().is_some()
        {
            loopback = None;
        }
        for session in sessions.values_mut() {
            session.dsp.flush();
        }
        let cmd: Command = match nv_ipc::recv_limited(&mut input, MAX_LINE) {
            Ok(Some(c)) => c,
            Ok(None) => break, // the service closed our input: stop
            Err(e) => {
                eprintln!("norse-voice-engine: a command could not be read ({e}); stopping");
                break;
            }
        };
        if gone.load(Ordering::SeqCst) {
            break;
        }
        playback.reap_if_finished();
        reap_sessions(&mut sessions, &mut voice_mix, &out);
        reconcile_post_recording(
            backend.as_mut(),
            &mut recorder,
            &mut soundboard,
            &mut was_recording,
            &out,
        );
        soundboard.maintain();
        if let Some(lb) = loopback.as_mut()
            && lb.reap_if_finished().is_some()
        {
            loopback = None;
        }
        match cmd {
            Command::Open { device, target } => {
                if sessions
                    .get(&device)
                    .is_some_and(|s| !s.ended.load(Ordering::SeqCst))
                {
                    continue; // open already
                }
                if let Some(old) = sessions.remove(&device) {
                    old.finish();
                }
                match backend.open(&target) {
                    Err(e) => {
                        report(
                            &out,
                            &Report::Closed {
                                device,
                                error: Some(e.0),
                            },
                        );
                    }
                    Ok(capture) => {
                        report(
                            &out,
                            &Report::Opened {
                                device: device.clone(),
                                node: capture.node(),
                            },
                        );
                        match start(
                            device.clone(),
                            capture,
                            Arc::clone(&out),
                            Arc::clone(&gone),
                            Arc::clone(&follow_enabled),
                        ) {
                            Ok(mut s) => {
                                if attach_voice_mix(&mut voice_mix, &device, &mut s) {
                                    report_voice_mix(&out, &voice_mix);
                                }
                                sessions.insert(device, s);
                            }
                            Err(e) => {
                                report(
                                    &out,
                                    &Report::Closed {
                                        device,
                                        error: Some(format!("no thread for the meter: {e}")),
                                    },
                                );
                            }
                        }
                    }
                }
            }
            Command::Close { device } => {
                recorder.device_closed(&device);
                if voice_mix.remove_device(&device) {
                    report_voice_mix(&out, &voice_mix);
                }
                if let Some(s) = sessions.remove(&device) {
                    s.finish();
                }
                report(
                    &out,
                    &Report::Closed {
                        device,
                        error: None,
                    },
                );
            }
            Command::StartRecording {
                dir,
                name,
                tracks,
                count_in_secs,
                auto_pause,
                rf64_limit,
                by,
            } => {
                stop_active_playback(&mut playback, &mut sessions);
                let devices = collect_device_inputs(&sessions);
                let mut cfg = rec_config.clone();
                cfg.auto_pause = auto_pause.into();
                let rate = devices.first().map_or(crate::SAMPLE_RATE, |d| d.rate);
                let sb_rec = take_soundboard_for_recording(&mut soundboard, backend.as_mut());
                let out_clone = Arc::clone(&out);
                match recorder.start_with_soundboard(
                    by,
                    dir,
                    name,
                    rate,
                    devices,
                    tracks,
                    count_in_secs.unwrap_or(0.0),
                    rf64_limit,
                    cfg,
                    sb_rec,
                    move |r| report(&out_clone, r),
                ) {
                    Ok(taps) => {
                        was_recording = true;
                        for (dev, tap) in taps {
                            if let Some(session) = sessions.get_mut(&dev)
                                && session.tap_tx.push(tap).is_err()
                            {
                                eprintln!("norse-voice-engine: recording tap queue full for {dev}");
                            }
                        }
                    }
                    Err(e) => {
                        let out_clone = Arc::clone(&out);
                        let _ = soundboard.resume_after_recording(backend.as_mut(), move |r| {
                            report(&out_clone, r)
                        });
                        report(&out, &Report::RecordingError { message: e.0 });
                    }
                }
            }
            Command::ContinueRecording {
                dir,
                tracks,
                auto_pause,
                rf64_limit,
                allow_edited,
                by,
            } => {
                stop_active_playback(&mut playback, &mut sessions);
                let devices = collect_device_inputs(&sessions);
                let mut cfg = rec_config.clone();
                cfg.auto_pause = auto_pause.into();
                let rate = devices.first().map_or(crate::SAMPLE_RATE, |d| d.rate);
                let sb_rec = take_soundboard_for_recording(&mut soundboard, backend.as_mut());
                let out_clone = Arc::clone(&out);
                match recorder.continue_take_with_preroll_and_soundboard(
                    LocalClock,
                    by,
                    &dir,
                    rate,
                    devices,
                    tracks,
                    rf64_limit,
                    allow_edited,
                    0.0,
                    cfg,
                    sb_rec,
                    move |r| report(&out_clone, r),
                ) {
                    Ok((taps, _)) => {
                        was_recording = true;
                        for (dev, tap) in taps {
                            if let Some(session) = sessions.get_mut(&dev)
                                && session.tap_tx.push(tap).is_err()
                            {
                                eprintln!("norse-voice-engine: recording tap queue full for {dev}");
                            }
                        }
                    }
                    Err(e) => {
                        let out_clone = Arc::clone(&out);
                        let _ = soundboard.resume_after_recording(backend.as_mut(), move |r| {
                            report(&out_clone, r)
                        });
                        report(&out, &Report::RecordingError { message: e.0 });
                    }
                }
            }
            Command::ContinueRecordingWithPreroll {
                dir,
                tracks,
                auto_pause,
                rf64_limit,
                allow_edited,
                preroll_secs,
                by,
            } => {
                stop_active_playback(&mut playback, &mut sessions);
                let devices = collect_device_inputs(&sessions);
                let mut cfg = rec_config.clone();
                cfg.auto_pause = auto_pause.into();
                let rate = devices.first().map_or(crate::SAMPLE_RATE, |d| d.rate);
                let sb_rec = take_soundboard_for_recording(&mut soundboard, backend.as_mut());
                let out_clone = Arc::clone(&out);
                match recorder.continue_take_with_preroll_and_soundboard(
                    LocalClock,
                    by,
                    &dir,
                    rate,
                    devices,
                    tracks.clone(),
                    rf64_limit,
                    allow_edited,
                    preroll_secs,
                    cfg,
                    sb_rec,
                    move |r| report(&out_clone, r),
                ) {
                    Ok((taps, preroll)) => {
                        was_recording = true;
                        for (dev, tap) in taps {
                            if let Some(session) = sessions.get_mut(&dev)
                                && session.tap_tx.push(tap).is_err()
                            {
                                eprintln!("norse-voice-engine: recording tap queue full for {dev}");
                            }
                        }
                        if let Some(pr) = preroll {
                            start_preroll_playback(
                                backend.as_mut(),
                                &mut sessions,
                                &mut playback,
                                &out,
                                &dir,
                                &tracks,
                                rate,
                                pr,
                            );
                        }
                    }
                    Err(e) => {
                        let out_clone = Arc::clone(&out);
                        let _ = soundboard.resume_after_recording(backend.as_mut(), move |r| {
                            report(&out_clone, r)
                        });
                        report(&out, &Report::RecordingError { message: e.0 });
                    }
                }
            }
            Command::PauseRecording { by } => {
                stop_active_playback(&mut playback, &mut sessions);
                if let Err(e) = recorder.pause(by) {
                    report(&out, &Report::RecordingError { message: e.0 });
                }
            }
            Command::ResumeRecording {
                by,
                pick_up_from,
                preroll_secs,
            } => {
                stop_active_playback(&mut playback, &mut sessions);
                let opts = ResumeOptions {
                    pick_up_from,
                    preroll_secs,
                };
                match recorder.resume(by, opts) {
                    Ok(resumed) => {
                        if let Some(pr) = resumed.preroll
                            && let Some(dir) = recorder.active_dir().map(Path::to_path_buf)
                        {
                            let tracks = recorder.active_tracks().to_vec();
                            let rate = recorder.active_rate().max(crate::SAMPLE_RATE);
                            start_preroll_playback(
                                backend.as_mut(),
                                &mut sessions,
                                &mut playback,
                                &out,
                                &dir,
                                &tracks,
                                rate,
                                pr,
                            );
                        }
                    }
                    Err(e) => {
                        report(&out, &Report::RecordingError { message: e.0 });
                    }
                }
            }
            Command::StopRecording { by } => {
                stop_active_playback(&mut playback, &mut sessions);
                if let Err(e) = recorder.stop(by) {
                    report(&out, &Report::RecordingError { message: e.0 });
                }
                was_recording = false;
                let out_clone = Arc::clone(&out);
                let _ = soundboard
                    .resume_after_recording(backend.as_mut(), move |r| report(&out_clone, r));
            }
            Command::RecordMarker { label } => {
                if let Err(e) = recorder.add_marker(&label) {
                    report(&out, &Report::RecordingError { message: e.0 });
                }
            }
            Command::TransmitterDropout {
                device,
                tx,
                dropped,
                track,
            } => {
                if let Err(e) = recorder.transmitter_dropout(&device, &tx, dropped, track) {
                    report(&out, &Report::RecordingError { message: e.0 });
                }
            }
            Command::SetAutoPause { config } => {
                rec_config.auto_pause = config.into();
                recorder.set_auto_pause(config);
            }
            Command::PlayEdited {
                dir,
                tracks,
                from_edited,
                to_edited,
                level_db,
                cut_fade_ms,
                headphones_confirmed,
                sink,
                speed,
                muted,
                raw,
            } => {
                handle_play_edited(
                    backend.as_mut(),
                    &mut sessions,
                    &mut recorder,
                    &mut playback,
                    &out,
                    dir,
                    tracks,
                    from_edited,
                    to_edited,
                    level_db,
                    cut_fade_ms,
                    headphones_confirmed,
                    sink,
                    speed,
                    muted,
                    raw,
                );
            }
            Command::ScrubEdited {
                dir,
                tracks,
                frame_edited,
                speed,
                level_db,
                cut_fade_ms,
                headphones_confirmed,
                sink,
                muted,
            } => {
                handle_scrub_edited(
                    backend.as_mut(),
                    &mut sessions,
                    &mut recorder,
                    &mut playback,
                    &out,
                    dir,
                    tracks,
                    frame_edited,
                    speed,
                    level_db,
                    cut_fade_ms,
                    headphones_confirmed,
                    sink,
                    muted,
                );
            }
            Command::SetStripMix {
                device,
                channel,
                gain_db,
                pan,
                mute,
            } => {
                if let Some(session) = sessions.get(&device) {
                    session.mix.set_strip(channel, gain_db, pan, mute);
                }
            }
            Command::SetMixFader { gain_db } => rec_config.mix_fader.set(gain_db),
            Command::SetMixLimiter { params, enabled } => {
                rec_config.mix_limiter.set(enabled, params);
                for session in sessions.values_mut() {
                    session.send_dsp(DspUpdate::SetMixLimiter { params });
                }
            }
            Command::PausePlayback => {
                if let Err(e) = playback.pause() {
                    report(
                        &out,
                        &Report::PlaybackState {
                            state: PlaybackStatus::Stopped,
                            dir: None,
                            frame: 0,
                            total_frames: 0,
                            rate: 0,
                            range_from: None,
                            range_to: None,
                            raw: false,
                            error: Some(e.0),
                            warnings: Vec::new(),
                        },
                    );
                }
            }
            Command::ResumePlayback => {
                if let Err(e) = playback.resume() {
                    report(
                        &out,
                        &Report::PlaybackState {
                            state: PlaybackStatus::Stopped,
                            dir: None,
                            frame: 0,
                            total_frames: 0,
                            rate: 0,
                            range_from: None,
                            range_to: None,
                            raw: false,
                            error: Some(e.0),
                            warnings: Vec::new(),
                        },
                    );
                } else {
                    stop_active_live_monitors(&mut sessions, &out, None);
                }
            }
            Command::StopPlayback => {
                stop_active_playback(&mut playback, &mut sessions);
            }
            Command::MeasureLoopback { device, config } => {
                if let Some(mut old) = loopback.take() {
                    old.cancel_and_join();
                }
                stop_active_playback(&mut playback, &mut sessions);
                stop_active_live_monitors(&mut sessions, &out, None);
                loopback = handle_measure_loopback(
                    backend.as_mut(),
                    &mut sessions,
                    device.as_deref(),
                    &config,
                    &out,
                );
            }
            Command::CancelLoopback => {
                if let Some(mut lb) = loopback.take() {
                    lb.cancel_and_join();
                }
            }
            Command::SoundboardOpen { sink } => {
                let out_clone = Arc::clone(&out);
                if let Err(e) =
                    soundboard.open_lease(backend.as_mut(), sink, recorder.is_active(), move |r| {
                        report(&out_clone, r)
                    })
                {
                    report(
                        &out,
                        &Report::SoundboardError {
                            pad_id: None,
                            message: e.0,
                        },
                    );
                }
            }
            Command::SoundboardClose => {
                soundboard.close_lease(recorder.is_active());
            }
            Command::SoundboardLoadBank { bank_id, pads } => {
                let out_clone = Arc::clone(&out);
                soundboard.load_bank(bank_id, pads, move |r| report(&out_clone, r));
            }
            Command::SoundboardPutPad { pad } => {
                let out_clone = Arc::clone(&out);
                soundboard.put_pad(pad, move |r| report(&out_clone, r));
            }
            Command::SoundboardPlay {
                pad_id,
                cue_only,
                gain_db,
                mode,
            } => match soundboard.prepare_play(&pad_id, cue_only, gain_db, mode) {
                Ok((ctrl, marker_label)) => {
                    dispatch_soundboard_control(
                        backend.as_mut(),
                        &mut recorder,
                        &mut soundboard,
                        ctrl,
                        marker_label,
                        true,
                        Some(pad_id),
                        &out,
                    );
                }
                Err(e) => {
                    report(
                        &out,
                        &Report::SoundboardError {
                            pad_id: Some(pad_id),
                            message: e.0,
                        },
                    );
                }
            },
            Command::SoundboardRelease { pad_id, fade_ms } => {
                let ctrl = SoundboardControl::Release {
                    pad_id: InlinePadId::new(&pad_id),
                    fade_out_ms: fade_ms,
                };
                dispatch_soundboard_control(
                    backend.as_mut(),
                    &mut recorder,
                    &mut soundboard,
                    ctrl,
                    None,
                    false,
                    Some(pad_id),
                    &out,
                );
            }
            Command::SoundboardStop { pad_id, fade_ms } => {
                let ctrl = SoundboardControl::Stop {
                    pad_id: InlinePadId::new(&pad_id),
                    fade_out_ms: fade_ms,
                };
                dispatch_soundboard_control(
                    backend.as_mut(),
                    &mut recorder,
                    &mut soundboard,
                    ctrl,
                    None,
                    false,
                    Some(pad_id),
                    &out,
                );
            }
            Command::SoundboardStopAll { fade_ms } => {
                let ctrl = SoundboardControl::StopAll {
                    fade_out_ms: fade_ms.unwrap_or(DEFAULT_FADE_OUT_MS),
                };
                dispatch_soundboard_control(
                    backend.as_mut(),
                    &mut recorder,
                    &mut soundboard,
                    ctrl,
                    None,
                    false,
                    None,
                    &out,
                );
            }
            Command::SoundboardSetMix {
                gain_db,
                mute,
                duck_db,
            } => {
                let ctrl = SoundboardControl::SetMix {
                    gain_db,
                    mute,
                    duck_db,
                };
                dispatch_soundboard_control(
                    backend.as_mut(),
                    &mut recorder,
                    &mut soundboard,
                    ctrl,
                    None,
                    false,
                    None,
                    &out,
                );
            }
            Command::SetMonitor {
                device,
                enabled,
                mode,
                level_db,
                headphones_confirmed,
                sink,
                lower_delay,
            } => {
                if enabled {
                    stop_active_playback(&mut playback, &mut sessions);
                }
                let rep = handle_set_monitor(
                    backend.as_mut(),
                    &mut sessions,
                    &out,
                    device,
                    enabled,
                    mode,
                    level_db,
                    headphones_confirmed,
                    sink,
                    lower_delay,
                );
                report(&out, &rep);
            }
            Command::ResetMonitorFeedback { device } => {
                if let Some(session) = sessions.get_mut(&device) {
                    session.feedback_tripped.store(false, Ordering::Release);
                    session.monitor_config.enabled = false;
                    session.monitor_sink.take();
                    let _ = session.monitor_tx.push(MonitorControl::ResetFeedback);
                }
            }
            Command::SetFollowAudio { enabled } => {
                follow_enabled.store(enabled, Ordering::Relaxed);
            }
            Command::SetVoiceMix { on } => {
                if on {
                    // The service hears it at once when the node goes away: this loop only
                    // looks when the next command comes.
                    let told = Arc::clone(&out);
                    let on_gone = move || {
                        report(
                            &told,
                            &Report::VoiceMix {
                                on: false,
                                node: None,
                                devices: Vec::new(),
                                error: Some(crate::voice_mix::NODE_GONE.into()),
                                underruns: 0,
                                dropped: 0,
                            },
                        );
                    };
                    match voice_mix.start(
                        backend.as_mut(),
                        Arc::clone(&rec_config.mix_fader),
                        Arc::clone(&rec_config.mix_limiter),
                        on_gone,
                    ) {
                        Ok(sb_tx) => {
                            if let Some(tx) = sb_tx {
                                soundboard.set_voice_mix_tap(Some(tx));
                            }
                            let mut names: Vec<String> = sessions
                                .iter()
                                .filter(|(_, s)| !s.ended.load(Ordering::SeqCst))
                                .map(|(k, _)| k.clone())
                                .collect();
                            names.sort();
                            for name in names {
                                if let Some(session) = sessions.get_mut(&name) {
                                    attach_voice_mix(&mut voice_mix, &name, session);
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!(
                                "norse-voice-engine: the Norse Voice Mix could not start ({e})"
                            );
                        }
                    }
                } else if voice_mix.is_on() {
                    soundboard.set_voice_mix_tap(None);
                    voice_mix.stop();
                }
                report_voice_mix(&out, &voice_mix);
            }
            other => match DspUpdate::from_command(&other) {
                Ok(Some((device, update))) => {
                    if let Some(session) = sessions.get_mut(device) {
                        if let DspUpdate::SetChannelUse { channels } = update {
                            session.mix.set_channel_use(channels);
                        }
                        session.send_dsp(update);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("norse-voice-engine: invalid DSP command ({e})");
                }
            },
        }
    }
    if let Some(mut lb) = loopback.take() {
        lb.cancel_and_join();
    }
    playback.stop();
    if recorder.is_active() {
        let _ = recorder.stop(Caller::User);
    }
    voice_mix.stop();
    soundboard.shutdown();
    for (_, s) in sessions.drain() {
        s.finish();
    }
    0
}

fn reconcile_post_recording<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    recorder: &mut EngineRecorder,
    soundboard: &mut EngineSoundboard,
    was_recording: &mut bool,
    out: &Out<W>,
) {
    let rec_now = recorder.is_active();
    if *was_recording && !rec_now {
        let out_clone = Arc::clone(out);
        let _ = soundboard.resume_after_recording(backend, move |r| report(&out_clone, r));
    }
    *was_recording = rec_now;
}

#[allow(clippy::too_many_arguments)]
fn dispatch_soundboard_control<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    recorder: &mut EngineRecorder,
    soundboard: &mut EngineSoundboard,
    ctrl: SoundboardControl,
    marker_label: Option<String>,
    is_trigger: bool,
    pad_id: Option<String>,
    out: &Out<W>,
) {
    let res = if recorder.is_active() {
        recorder.send_soundboard(ctrl, marker_label)
    } else {
        let out_clone = Arc::clone(out);
        soundboard.send_playback_only(backend, ctrl, is_trigger, move |r| report(&out_clone, r))
    };
    if let Err(e) = res {
        report(
            out,
            &Report::SoundboardError {
                pad_id,
                message: e.0,
            },
        );
    }
}

fn emit_loopback_result<W: Write + Send + 'static>(
    out: &Mutex<W>,
    res: Result<LoopbackResult, AudioError>,
) {
    let rep = match res {
        Ok(r) => Report::LoopbackResult {
            result: Some(r),
            error: None,
        },
        Err(e) => Report::LoopbackResult {
            result: None,
            error: Some(e.0),
        },
    };
    let _ = report(out, &rep);
}

fn handle_measure_loopback<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    sessions: &mut HashMap<String, Session>,
    device: Option<&str>,
    config: &crate::loopback::LoopbackConfig,
    out: &Out<W>,
) -> Option<EngineLoopback> {
    if let Some(dev) = device
        && let Some(session) = sessions.get_mut(dev)
        && !session.ended.load(Ordering::SeqCst)
        && let Some(fmt) = session.wait_format()
    {
        let out_clone = Arc::clone(out);
        match EngineLoopback::start_with_tap(backend, config, fmt.rate, move |res| {
            emit_loopback_result(&out_clone, res);
        }) {
            Ok((mut lb, tap)) => {
                if session.loopback_tx.push(tap).is_err() {
                    lb.cancel_and_join();
                    report(
                        out,
                        &Report::LoopbackResult {
                            result: None,
                            error: Some("Loopback tap queue is full.".into()),
                        },
                    );
                    return None;
                }
                return Some(lb);
            }
            Err(e) => {
                report(
                    out,
                    &Report::LoopbackResult {
                        result: None,
                        error: Some(e.0),
                    },
                );
                return None;
            }
        }
    }

    let out_clone = Arc::clone(out);
    match EngineLoopback::start_with_callback(backend, config, move |res| {
        emit_loopback_result(&out_clone, res);
    }) {
        Ok(lb) => Some(lb),
        Err(e) => {
            report(
                out,
                &Report::LoopbackResult {
                    result: None,
                    error: Some(e.0),
                },
            );
            None
        }
    }
}

/// Hands the soundboard mixer to a recording. When that fails, the recording goes on without a
/// soundboard track, and the reason is written to the engine's log (the service shows it) rather
/// than dropped (F1).
fn take_soundboard_for_recording(
    soundboard: &mut EngineSoundboard,
    backend: &mut dyn AudioBackend,
) -> Option<RecordingSoundboard> {
    match soundboard.take_for_recording(backend) {
        Ok(sb) => Some(sb),
        Err(e) => {
            eprintln!(
                "norse-voice-engine: the soundboard cannot join this recording ({}); pads will \
                 only be heard in the mix",
                e.0
            );
            None
        }
    }
}

fn stop_active_playback(playback: &mut EnginePlayback, sessions: &mut HashMap<String, Session>) {
    playback.stop();
    for session in sessions.values_mut() {
        if session.monitor_config.enabled {
            let _ = session.monitor_tx.push(MonitorControl::StopPreroll);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_preroll_playback<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    sessions: &mut HashMap<String, Session>,
    playback: &mut EnginePlayback,
    out: &Out<W>,
    dir: &Path,
    tracks: &[RecordingTrackSpec],
    rate: u32,
    preroll: PreRoll,
) {
    if preroll.frames == 0 {
        return;
    }
    let source =
        match EditedAudioSource::open_raw_range(dir, tracks, preroll.from, preroll.frames, 10.0) {
            Ok(s) => s,
            Err(e) => {
                report(
                    out,
                    &Report::PlaybackState {
                        state: PlaybackStatus::Stopped,
                        dir: Some(dir.to_path_buf()),
                        frame: 0,
                        total_frames: preroll.frames,
                        rate,
                        range_from: None,
                        range_to: None,
                        raw: false,
                        error: Some(e.0),
                        warnings: Vec::new(),
                    },
                );
                return;
            }
        };

    // If a live monitor sink is already open on a session, mix pre-roll through its MonitorBridge
    // on the audio thread so both live mic and pre-roll share the single MonitorSink.
    if let Some(session) = sessions.values_mut().find(|s| {
        s.monitor_sink.as_ref().is_some_and(|sink| !sink.is_ended())
            && s.monitor_config.enabled
            && !s.feedback_tripped.load(Ordering::Acquire)
            && !s.ended.load(Ordering::SeqCst)
    }) {
        let (pr_tx, pr_rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
        if session
            .monitor_tx
            .push(MonitorControl::StartPreroll {
                ring_rx: pr_rx,
                gain: 1.0,
            })
            .is_err()
        {
            report(
                out,
                &Report::PlaybackState {
                    state: PlaybackStatus::Stopped,
                    dir: Some(dir.to_path_buf()),
                    frame: 0,
                    total_frames: preroll.frames,
                    rate,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: Some("Monitor control queue is full for pre-roll.".into()),
                    warnings: Vec::new(),
                },
            );
            return;
        }
        let out_clone = Arc::clone(out);
        if let Err(e) = playback.start_to_ring(
            source,
            pr_tx,
            PlaybackConfig {
                level_db: 0.0,
                warnings: Vec::new(),
                emit_state_reports: true,
                ..PlaybackConfig::default()
            },
            move |r| report(&out_clone, r),
        ) {
            report(
                out,
                &Report::PlaybackState {
                    state: PlaybackStatus::Stopped,
                    dir: Some(dir.to_path_buf()),
                    frame: 0,
                    total_frames: preroll.frames,
                    rate,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: Some(e.0),
                    warnings: Vec::new(),
                },
            );
        }
        return;
    }

    // Otherwise open a dedicated MonitorSink if output is safe (headphones or confirmed).
    let confirmed = sessions
        .values()
        .any(|s| s.monitor_config.headphones_confirmed);
    let sink_name = sessions
        .values()
        .find_map(|s| s.monitor_config.sink.clone());
    let output_info = match backend.inspect_output(sink_name.as_deref()) {
        Ok(Some(info)) => info,
        Ok(None) => OutputInfo::default(),
        Err(e) => {
            report(
                out,
                &Report::PlaybackState {
                    state: PlaybackStatus::Stopped,
                    dir: Some(dir.to_path_buf()),
                    frame: 0,
                    total_frames: preroll.frames,
                    rate,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: Some(e.0),
                    warnings: Vec::new(),
                },
            );
            return;
        }
    };
    if output_info.can_enable_monitoring(confirmed).is_err() {
        report(
            out,
            &Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                dir: Some(dir.to_path_buf()),
                frame: 0,
                total_frames: preroll.frames,
                rate,
                range_from: None,
                range_to: None,
                raw: false,
                error: Some("Pre-roll needs headphones, or the mic will record it.".into()),
                warnings: output_info.warnings,
            },
        );
        return;
    }

    let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
    let opened_sink = match backend.open_monitor(sink_name.as_deref(), ring_rx) {
        Ok(s) => s,
        Err(e) => {
            report(
                out,
                &Report::PlaybackState {
                    state: PlaybackStatus::Stopped,
                    dir: Some(dir.to_path_buf()),
                    frame: 0,
                    total_frames: preroll.frames,
                    rate,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: Some(e.0),
                    warnings: output_info.warnings,
                },
            );
            return;
        }
    };
    let warnings = opened_sink.output_info().warnings;
    let out_clone = Arc::clone(out);
    if let Err(e) = playback.start_sink(
        source,
        opened_sink,
        ring_tx,
        PlaybackConfig {
            level_db: 0.0,
            warnings,
            emit_state_reports: true,
            ..PlaybackConfig::default()
        },
        move |r| report(&out_clone, r),
    ) {
        report(
            out,
            &Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                dir: Some(dir.to_path_buf()),
                frame: 0,
                total_frames: preroll.frames,
                rate,
                range_from: None,
                range_to: None,
                raw: false,
                error: Some(e.0),
                warnings: Vec::new(),
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_playback_stopped_error<W: Write + Send + 'static>(
    out: &Out<W>,
    dir: std::path::PathBuf,
    frame: u64,
    total_frames: u64,
    rate: u32,
    raw: bool,
    error: String,
    warnings: Vec<String>,
) {
    report(
        out,
        &Report::PlaybackState {
            state: PlaybackStatus::Stopped,
            dir: Some(dir),
            frame,
            total_frames,
            rate,
            range_from: None,
            range_to: None,
            raw,
            error: Some(error),
            warnings,
        },
    );
}

/// Mutes any active software live-monitoring streams (optionally excluding `except_device`)
/// and emits `Report::MonitorStatus { enabled: false }` so at most one monitor path or
/// audition playback plays to headphones at a time.
fn stop_active_live_monitors<W: Write + Send + 'static>(
    sessions: &mut HashMap<String, Session>,
    out: &Out<W>,
    except_device: Option<&str>,
) {
    for (dev, session) in sessions.iter_mut() {
        if except_device == Some(dev.as_str()) {
            continue;
        }
        if !session.monitor_config.enabled && session.monitor_sink.is_none() {
            continue;
        }
        session.monitor_sink.take();
        let _ = session.monitor_tx.push(MonitorControl::Disable);
        session.monitor_config.enabled = false;
        let rt_available = session.realtime_active.load(Ordering::Relaxed);
        let actual_q = {
            let q = session.actual_quantum.load(Ordering::Relaxed);
            (q > 0).then_some(q)
        };
        let requested_q = if session.monitor_config.lower_delay && rt_available {
            LOWER_DELAY_QUANTUM
        } else {
            DEFAULT_MONITOR_QUANTUM
        };
        report(
            out,
            &Report::MonitorStatus {
                device: dev.clone(),
                enabled: false,
                mode: session.monitor_config.mode,
                level_db: session.monitor_config.level_db,
                headphones_confirmed: session.monitor_config.headphones_confirmed,
                feedback_tripped: session.feedback_tripped.load(Ordering::Acquire),
                latency_ms: None,
                output: None,
                warnings: Vec::new(),
                blocked_reason: None,
                requested_quantum: requested_q,
                actual_quantum: actual_q,
                realtime_priority: rt_available,
                lower_delay_available: rt_available,
                latency_breakdown: None,
            },
        );
    }
}

type CheckedPlaybackSink = (Box<dyn MonitorSink>, rtrb::Producer<f32>, Vec<String>);

fn open_checked_playback_sink<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    sessions: &mut HashMap<String, Session>,
    out: &Out<W>,
    sink: Option<&str>,
    headphones_confirmed: bool,
) -> Result<CheckedPlaybackSink, (String, Vec<String>)> {
    let output_info = match backend.inspect_output(sink) {
        Ok(Some(info)) => info,
        Ok(None) => OutputInfo::default(),
        Err(e) => return Err((e.0, Vec::new())),
    };
    if let Err(reason) = output_info.can_enable_monitoring(headphones_confirmed) {
        return Err((reason, output_info.warnings));
    }
    // Close any live mic monitoring sink before opening take playback so headphones never
    // receive live mic audio and recorded playback simultaneously.
    stop_active_live_monitors(sessions, out, None);
    let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
    match backend.open_monitor(sink, ring_rx) {
        Ok(opened) => {
            let warnings = opened.output_info().warnings;
            Ok((opened, ring_tx, warnings))
        }
        Err(e) => Err((e.0, output_info.warnings)),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_play_edited<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    sessions: &mut HashMap<String, Session>,
    recorder: &mut EngineRecorder,
    playback: &mut EnginePlayback,
    out: &Out<W>,
    dir: std::path::PathBuf,
    tracks: Vec<String>,
    from_edited: u64,
    to_edited: Option<u64>,
    level_db: f32,
    cut_fade_ms: f64,
    headphones_confirmed: bool,
    sink: Option<String>,
    speed: f32,
    muted: bool,
    raw: bool,
) {
    if recorder.is_active() && !recorder.is_paused() {
        emit_playback_stopped_error(
            out,
            dir,
            from_edited,
            0,
            0,
            raw,
            "Cannot play edited take while recording is active.".into(),
            Vec::new(),
        );
        return;
    }
    stop_active_playback(playback, sessions);

    let source = match EditedAudioSource::open_take_with_raw(
        &dir,
        &tracks,
        from_edited,
        to_edited,
        cut_fade_ms,
        raw,
    ) {
        Ok(s) => s,
        Err(e) => {
            emit_playback_stopped_error(out, dir, from_edited, 0, 0, raw, e.0, Vec::new());
            return;
        }
    };
    let rate = source.rate();
    let total_frames = source.to_edited();

    let (opened_sink, ring_tx, warnings) = match open_checked_playback_sink(
        backend,
        sessions,
        out,
        sink.as_deref(),
        headphones_confirmed,
    ) {
        Ok(v) => v,
        Err((err_msg, warn)) => {
            emit_playback_stopped_error(
                out,
                dir,
                from_edited,
                total_frames,
                rate,
                raw,
                err_msg,
                warn,
            );
            return;
        }
    };

    let out_clone = Arc::clone(out);
    if let Err(e) = playback.start_sink(
        source,
        opened_sink,
        ring_tx,
        PlaybackConfig {
            level_db,
            warnings,
            emit_state_reports: true,
            speed,
            muted,
            raw,
        },
        move |r| report(&out_clone, r),
    ) {
        emit_playback_stopped_error(
            out,
            dir,
            from_edited,
            total_frames,
            rate,
            raw,
            e.0,
            Vec::new(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_scrub_edited<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    sessions: &mut HashMap<String, Session>,
    recorder: &mut EngineRecorder,
    playback: &mut EnginePlayback,
    out: &Out<W>,
    dir: std::path::PathBuf,
    tracks: Vec<String>,
    frame_edited: u64,
    speed: f32,
    level_db: f32,
    cut_fade_ms: f64,
    headphones_confirmed: bool,
    sink: Option<String>,
    muted: bool,
) {
    if recorder.is_active() && !recorder.is_paused() {
        emit_playback_stopped_error(
            out,
            dir,
            frame_edited,
            0,
            0,
            false,
            "Cannot scrub edited take while recording is active.".into(),
            Vec::new(),
        );
        return;
    }

    if playback.try_update_scrub(&dir, &tracks, muted, &sink, frame_edited, speed, level_db) {
        stop_active_live_monitors(sessions, out, None);
        return;
    }
    stop_active_playback(playback, sessions);

    let source = match EditedAudioSource::open_take(&dir, &tracks, 0, None, cut_fade_ms) {
        Ok(s) => s,
        Err(e) => {
            emit_playback_stopped_error(out, dir, frame_edited, 0, 0, false, e.0, Vec::new());
            return;
        }
    };
    let rate = source.rate();
    let total_frames = source.to_edited();

    let (opened_sink, ring_tx, warnings) = match open_checked_playback_sink(
        backend,
        sessions,
        out,
        sink.as_deref(),
        headphones_confirmed,
    ) {
        Ok(v) => v,
        Err((err_msg, warn)) => {
            emit_playback_stopped_error(
                out,
                dir,
                frame_edited,
                total_frames,
                rate,
                false,
                err_msg,
                warn,
            );
            return;
        }
    };

    let out_clone = Arc::clone(out);
    if let Err(e) = playback.start_scrub(
        source,
        tracks,
        sink,
        opened_sink,
        ring_tx,
        frame_edited,
        PlaybackConfig {
            level_db,
            warnings,
            emit_state_reports: true,
            speed,
            muted,
            raw: false,
        },
        move |r| report(&out_clone, r),
    ) {
        emit_playback_stopped_error(
            out,
            dir,
            frame_edited,
            total_frames,
            rate,
            false,
            e.0,
            Vec::new(),
        );
    }
}

/// Handles `Command::SetMonitor`, enforcing headphone safety checks, real-time quantum gating,
/// and Bluetooth / graph quantum warnings.
#[allow(clippy::too_many_arguments)]
fn handle_set_monitor<W: Write + Send + 'static>(
    backend: &mut dyn AudioBackend,
    sessions: &mut HashMap<String, Session>,
    out: &Out<W>,
    device: String,
    enabled: bool,
    mode: MonitorMode,
    level_db: f32,
    headphones_confirmed: bool,
    sink: Option<String>,
    lower_delay: bool,
) -> Report {
    let clamped_level = if level_db.is_finite() {
        level_db.clamp(
            crate::monitor::MIN_MONITOR_LEVEL_DB,
            crate::monitor::MAX_MONITOR_LEVEL_DB,
        )
    } else {
        DEFAULT_MONITOR_LEVEL_DB
    };
    let backend_rt = backend.realtime_available();
    let Some(session) = sessions.get_mut(&device) else {
        return Report::MonitorStatus {
            device,
            enabled: false,
            mode,
            level_db: clamped_level,
            headphones_confirmed,
            feedback_tripped: false,
            latency_ms: None,
            output: None,
            warnings: Vec::new(),
            blocked_reason: Some("Cannot monitor: device capture is not open.".into()),
            requested_quantum: DEFAULT_MONITOR_QUANTUM,
            actual_quantum: None,
            realtime_priority: backend_rt,
            lower_delay_available: backend_rt,
            latency_breakdown: None,
        };
    };

    if session.monitor_sink.as_ref().is_some_and(|s| s.is_ended()) {
        session.monitor_sink.take();
        session.monitor_config.enabled = false;
    }

    let rt_available = backend_rt || session.realtime_active.load(Ordering::Relaxed);
    let session_actual_q = {
        let q = session.actual_quantum.load(Ordering::Relaxed);
        (q > 0).then_some(q)
    };
    let requested_quantum = if lower_delay && rt_available {
        LOWER_DELAY_QUANTUM
    } else {
        DEFAULT_MONITOR_QUANTUM
    };

    let output_info = match backend.inspect_output(sink.as_deref()) {
        Ok(Some(info)) => info,
        Ok(None) => OutputInfo::default(),
        Err(e) => {
            session.monitor_sink.take();
            let _ = session.monitor_tx.push(MonitorControl::Disable);
            session.monitor_config.enabled = false;
            return Report::MonitorStatus {
                device,
                enabled: false,
                mode,
                level_db: clamped_level,
                headphones_confirmed,
                feedback_tripped: session.feedback_tripped.load(Ordering::Acquire),
                latency_ms: None,
                output: None,
                warnings: Vec::new(),
                blocked_reason: Some(e.0),
                requested_quantum,
                actual_quantum: session_actual_q,
                realtime_priority: rt_available,
                lower_delay_available: rt_available,
                latency_breakdown: None,
            };
        }
    };

    if !enabled {
        session.monitor_sink.take();
        let _ = session.monitor_tx.push(MonitorControl::Disable);
        session.monitor_config = MonitorConfig {
            enabled: false,
            mode,
            level_db: clamped_level,
            headphones_confirmed,
            sink,
            lower_delay,
        };
        return Report::MonitorStatus {
            device,
            enabled: false,
            mode,
            level_db: clamped_level,
            headphones_confirmed,
            feedback_tripped: session.feedback_tripped.load(Ordering::Acquire),
            latency_ms: None,
            warnings: output_info.warnings.clone(),
            output: Some(output_info),
            blocked_reason: None,
            requested_quantum,
            actual_quantum: session_actual_q,
            realtime_priority: rt_available,
            lower_delay_available: rt_available,
            latency_breakdown: None,
        };
    }

    if session.feedback_tripped.load(Ordering::Acquire) {
        session.monitor_sink.take();
        session.monitor_config.enabled = false;
        return Report::MonitorStatus {
            device,
            enabled: false,
            mode,
            level_db: clamped_level,
            headphones_confirmed,
            feedback_tripped: true,
            latency_ms: None,
            warnings: output_info.warnings.clone(),
            output: Some(output_info),
            blocked_reason: Some(
                "Listening stopped because acoustic feedback was detected. Reset the feedback \
                 guard before enabling monitoring again."
                    .into(),
            ),
            requested_quantum,
            actual_quantum: session_actual_q,
            realtime_priority: rt_available,
            lower_delay_available: rt_available,
            latency_breakdown: None,
        };
    }

    if let Err(reason) = output_info.can_enable_monitoring(headphones_confirmed) {
        session.monitor_sink.take();
        let _ = session.monitor_tx.push(MonitorControl::Disable);
        session.monitor_config = MonitorConfig {
            enabled: false,
            mode,
            level_db: clamped_level,
            headphones_confirmed,
            sink,
            lower_delay,
        };
        return Report::MonitorStatus {
            device,
            enabled: false,
            mode,
            level_db: clamped_level,
            headphones_confirmed,
            feedback_tripped: false,
            latency_ms: None,
            warnings: output_info.warnings.clone(),
            output: Some(output_info),
            blocked_reason: Some(reason),
            requested_quantum,
            actual_quantum: session_actual_q,
            realtime_priority: rt_available,
            lower_delay_available: rt_available,
            latency_breakdown: None,
        };
    }

    // Ensure at most one capture session has live monitoring open at a time.
    stop_active_live_monitors(sessions, out, Some(&device));
    let Some(session) = sessions.get_mut(&device) else {
        unreachable!("session existence already verified above");
    };

    let need_reopen = session.monitor_sink.is_none()
        || !session.monitor_config.enabled
        || session.monitor_config.sink != sink
        || session
            .monitor_sink
            .as_ref()
            .is_some_and(|s| s.requested_quantum() != requested_quantum);

    if need_reopen {
        session.monitor_sink.take();
        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
        match backend.open_monitor_with_quantum(sink.as_deref(), ring_rx, requested_quantum) {
            Ok(opened_sink) => {
                if session
                    .monitor_tx
                    .push(MonitorControl::Enable {
                        mode,
                        level_db: clamped_level,
                        ring_tx,
                    })
                    .is_err()
                {
                    let _ = session.monitor_tx.push(MonitorControl::Disable);
                    session.monitor_config.enabled = false;
                    return Report::MonitorStatus {
                        device,
                        enabled: false,
                        mode,
                        level_db: clamped_level,
                        headphones_confirmed,
                        feedback_tripped: false,
                        latency_ms: None,
                        warnings: output_info.warnings.clone(),
                        output: Some(output_info),
                        blocked_reason: Some("Monitor control queue is full.".into()),
                        requested_quantum,
                        actual_quantum: session_actual_q,
                        realtime_priority: rt_available,
                        lower_delay_available: rt_available,
                        latency_breakdown: None,
                    };
                }
                session.monitor_sink = Some(opened_sink);
            }
            Err(e) => {
                let _ = session.monitor_tx.push(MonitorControl::Disable);
                session.monitor_config.enabled = false;
                return Report::MonitorStatus {
                    device,
                    enabled: false,
                    mode,
                    level_db: clamped_level,
                    headphones_confirmed,
                    feedback_tripped: false,
                    latency_ms: None,
                    warnings: output_info.warnings.clone(),
                    output: Some(output_info),
                    blocked_reason: Some(e.0),
                    requested_quantum,
                    actual_quantum: session_actual_q,
                    realtime_priority: rt_available,
                    lower_delay_available: rt_available,
                    latency_breakdown: None,
                };
            }
        }
    } else {
        let _ = session.monitor_tx.push(MonitorControl::Update {
            mode,
            level_db: clamped_level,
        });
    }

    session.monitor_config = MonitorConfig {
        enabled: true,
        mode,
        level_db: clamped_level,
        headphones_confirmed,
        sink,
        lower_delay: lower_delay && rt_available,
    };

    let sink_ref = session.monitor_sink.as_ref();
    let effective_requested = sink_ref
        .map(|s| s.requested_quantum())
        .unwrap_or(requested_quantum);
    let sink_rt = sink_ref.is_some_and(|s| s.realtime_active()) || rt_available;
    let actual_quantum = sink_ref
        .and_then(|s| s.actual_quantum())
        .or(session_actual_q);
    let resolved_output = sink_ref.map(|s| s.output_info()).unwrap_or(output_info);

    let sink_latency = sink_ref.and_then(|s| s.latency_ms()).unwrap_or(0.0);
    let bt_ms = resolved_output.latency_ms.map(|ms| ms as f32);
    let output_ms = (sink_latency - bt_ms.unwrap_or(0.0)).max(0.0);
    let dsp_latency = match mode {
        MonitorMode::Direct => 0.0,
        MonitorMode::ProcessedLowLatency => {
            session.monitor_dsp_latency_ms_x100.load(Ordering::Relaxed) as f32 / 100.0
        }
    };
    let total_latency = sink_latency + dsp_latency;
    let breakdown = LatencyBreakdown {
        requested_quantum: effective_requested,
        actual_quantum,
        sample_rate: crate::SAMPLE_RATE,
        output_ms,
        dsp_ms: dsp_latency,
        bluetooth_ms: bt_ms,
        total_ms: total_latency,
    };

    let mut warnings = resolved_output.warnings.clone();
    if lower_delay && !sink_rt {
        warnings.push(lower_delay_fallback_warning().to_owned());
    } else if !sink_rt {
        warnings.push(no_realtime_warning().to_owned());
    }
    if let Some(aq) = actual_quantum
        && let Some(qw) = quantum_warning(effective_requested, aq, crate::SAMPLE_RATE)
    {
        warnings.push(qw);
    }

    Report::MonitorStatus {
        device,
        enabled: true,
        mode,
        level_db: clamped_level,
        headphones_confirmed,
        feedback_tripped: false,
        latency_ms: Some(total_latency),
        warnings,
        output: Some(resolved_output),
        blocked_reason: None,
        requested_quantum: effective_requested,
        actual_quantum,
        realtime_priority: sink_rt,
        lower_delay_available: sink_rt,
        latency_breakdown: Some(breakdown),
    }
}

/// Starts the meter and DSP thread of one device.
fn start<W: Write + Send + 'static>(
    device: String,
    mut capture: Box<dyn Capture>,
    out: Out<W>,
    gone: Arc<AtomicBool>,
    follow_enabled: Arc<AtomicBool>,
) -> std::io::Result<Session> {
    let stop = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let feedback_tripped = Arc::new(AtomicBool::new(false));
    let realtime_active = Arc::new(AtomicBool::new(capture.realtime_active()));
    let actual_quantum = Arc::new(AtomicU32::new(capture.actual_quantum().unwrap_or(0)));
    let format = Arc::new(Mutex::new(capture.format()));
    let monitor_dsp_latency_ms_x100 = Arc::new(AtomicU32::new(0));
    let (dsp_tx, dsp_rx) = rtrb::RingBuffer::<DspUpdate>::new(DSP_RING_CAPACITY);
    let (tap_tx, tap_rx) = rtrb::RingBuffer::<RecorderTap>::new(TAP_RING_CAPACITY);
    let (monitor_tx, monitor_rx) = rtrb::RingBuffer::<MonitorControl>::new(MONITOR_CTRL_CAPACITY);
    let (loopback_tx, loopback_rx) = rtrb::RingBuffer::<LoopbackTap>::new(4);
    let (voice_mix_tx, voice_mix_rx) = rtrb::RingBuffer::<VoiceMixTap>::new(4);
    let (s, e, fb_shared, rt_shared, q_shared, fmt_shared, lat_shared) = (
        Arc::clone(&stop),
        Arc::clone(&ended),
        Arc::clone(&feedback_tripped),
        Arc::clone(&realtime_active),
        Arc::clone(&actual_quantum),
        Arc::clone(&format),
        Arc::clone(&monitor_dsp_latency_ms_x100),
    );
    let thread = std::thread::Builder::new()
        .name("nv-meter".into())
        .spawn(move || {
            nv_dsp::prepare_audio_thread();
            let mut pump = Pump::with_all(device, dsp_rx, tap_rx, monitor_rx)
                .with_loopback_rx(loopback_rx)
                .with_voice_mix_rx(voice_mix_rx)
                .with_follow_enabled(follow_enabled);
            pump.feedback_tripped = fb_shared;
            let mut next = Instant::now();
            while !s.load(Ordering::SeqCst) {
                next += TICK;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now; // fell behind (suspend, a slow machine): do not catch up
                }
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let (reports, alive) = pump.tick(capture.as_mut());
                rt_shared.store(capture.realtime_active(), Ordering::Relaxed);
                if let Some(q) = capture.actual_quantum() {
                    q_shared.store(q, Ordering::Relaxed);
                }
                if let Some(proc) = pump.processor() {
                    let ms_x100 = (proc.monitor_latency_ms() * 100.0).round() as u32;
                    lat_shared.store(ms_x100, Ordering::Relaxed);
                }
                for r in &reports {
                    if let Report::Format { rate, channels, .. } = r {
                        *fmt_shared.lock().unwrap_or_else(|p| p.into_inner()) = Some(Format {
                            rate: *rate,
                            channels: *channels,
                        });
                    }
                    if !report(&out, r) {
                        gone.store(true, Ordering::SeqCst);
                        e.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                if !alive {
                    e.store(true, Ordering::SeqCst);
                    return;
                }
            }
        })?;
    Ok(Session {
        stop,
        ended,
        feedback_tripped,
        realtime_active,
        actual_quantum,
        format,
        monitor_dsp_latency_ms_x100,
        mix: Arc::default(),
        dsp: DspOutbox::new(dsp_tx),
        tap_tx,
        monitor_tx,
        loopback_tx,
        voice_mix_tx,
        monitor_sink: None,
        monitor_config: MonitorConfig::default(),
        thread,
    })
}

/// One device's DSP processing and metering, one tick at a time (separate from the thread so
/// tests can drive it on the fake's fixed clock).
pub struct Pump {
    device: String,
    format: Option<Format>,
    processor: Option<AudioProcessor>,
    updates: Option<rtrb::Consumer<DspUpdate>>,
    taps: Option<rtrb::Consumer<RecorderTap>>,
    monitor_rx: Option<rtrb::Consumer<MonitorControl>>,
    loopback_rx: Option<rtrb::Consumer<LoopbackTap>>,
    loopback_tap: Option<LoopbackTap>,
    voice_mix_rx: Option<rtrb::Consumer<VoiceMixTap>>,
    voice_mix_tap: Option<VoiceMixTap>,
    monitor: Option<MonitorBridge>,
    monitor_mode: MonitorMode,
    monitor_level_db: f32,
    feedback_tripped: Arc<AtomicBool>,
    active_tap: Option<RecorderTap>,
    frames: u64,
    buf: Vec<f32>,
    follow_enabled: Option<Arc<AtomicBool>>,
    follow_buf: Vec<i16>,
    follow_phase: f64,
}

impl Pump {
    fn build(
        device: String,
        updates: Option<rtrb::Consumer<DspUpdate>>,
        taps: Option<rtrb::Consumer<RecorderTap>>,
        monitor_rx: Option<rtrb::Consumer<MonitorControl>>,
    ) -> Pump {
        nv_dsp::prepare_audio_thread();
        Pump {
            device,
            format: None,
            processor: None,
            updates,
            taps,
            monitor_rx,
            loopback_rx: None,
            loopback_tap: None,
            voice_mix_rx: None,
            voice_mix_tap: None,
            monitor: None,
            monitor_mode: MonitorMode::Direct,
            monitor_level_db: DEFAULT_MONITOR_LEVEL_DB,
            feedback_tripped: Arc::new(AtomicBool::new(false)),
            active_tap: None,
            frames: 0,
            buf: Vec::new(),
            follow_enabled: None,
            follow_buf: Vec::new(),
            follow_phase: 0.0,
        }
    }

    /// A pump for `device`.
    pub fn new(device: String) -> Pump {
        Self::build(device, None, None, None)
    }

    /// A pump for `device` receiving live [`DspUpdate`]s over a lock-free ring.
    pub fn with_updates(device: String, updates: rtrb::Consumer<DspUpdate>) -> Pump {
        Self::build(device, Some(updates), None, None)
    }

    /// A pump for `device` receiving live [`DspUpdate`]s and [`RecorderTap`]s over lock-free
    /// rings.
    pub fn with_channels(
        device: String,
        updates: rtrb::Consumer<DspUpdate>,
        taps: rtrb::Consumer<RecorderTap>,
    ) -> Pump {
        Self::build(device, Some(updates), Some(taps), None)
    }

    /// A pump for `device` receiving live [`DspUpdate`], [`RecorderTap`], and [`MonitorControl`]
    /// messages over lock-free rings.
    pub fn with_all(
        device: String,
        updates: rtrb::Consumer<DspUpdate>,
        taps: rtrb::Consumer<RecorderTap>,
        monitor_rx: rtrb::Consumer<MonitorControl>,
    ) -> Pump {
        Self::build(device, Some(updates), Some(taps), Some(monitor_rx))
    }

    /// Attaches a lock-free receiver for on-demand [`LoopbackTap`] measurements.
    pub fn with_loopback_rx(mut self, rx: rtrb::Consumer<LoopbackTap>) -> Self {
        self.loopback_rx = Some(rx);
        self
    }

    /// Attaches a lock-free receiver for taps into the live "Norse Voice Mix" (D17.54).
    pub fn with_voice_mix_rx(mut self, rx: rtrb::Consumer<VoiceMixTap>) -> Self {
        self.voice_mix_rx = Some(rx);
        self
    }

    /// Attaches a tap into the live mix directly (useful in deterministic tests).
    pub fn set_voice_mix_tap(&mut self, tap: Option<VoiceMixTap>) {
        self.voice_mix_tap = tap;
    }

    /// Attaches the shared flag that gates downsampled 16 kHz mono [`Report::FollowAudio`] emission.
    pub fn with_follow_enabled(mut self, enabled: Arc<AtomicBool>) -> Self {
        self.follow_enabled = Some(enabled);
        self
    }

    /// Attaches a loopback tap directly (useful in deterministic tests).
    pub fn set_loopback_tap(&mut self, tap: Option<LoopbackTap>) {
        self.loopback_tap = tap;
    }

    /// Attaches a recording tap directly (useful in deterministic tests).
    pub fn set_tap(&mut self, tap: Option<RecorderTap>) {
        self.active_tap = tap;
    }

    /// Access to the live monitor bridge, once the capture format is known.
    pub fn monitor(&self) -> Option<&MonitorBridge> {
        self.monitor.as_ref()
    }

    /// Mutable access to the live monitor bridge, once the capture format is known.
    pub fn monitor_mut(&mut self) -> Option<&mut MonitorBridge> {
        self.monitor.as_mut()
    }

    /// Access to the active per-channel DSP processor, once the capture format is known.
    pub fn processor(&self) -> Option<&AudioProcessor> {
        self.processor.as_ref()
    }

    /// Mutable access to the active per-channel DSP processor, once the capture format is known.
    pub fn processor_mut(&mut self) -> Option<&mut AudioProcessor> {
        self.processor.as_mut()
    }

    /// Reads what `capture` has, runs per-channel DSP, metering, recording, and live monitoring,
    /// and gives the reports of this tick. The flag is `false` when the capture ended (the last
    /// report says why).
    pub fn tick(&mut self, capture: &mut dyn Capture) -> (Vec<Report>, bool) {
        let mut reports = Vec::new();
        self.buf.clear();
        if let Err(e) = capture.read(&mut self.buf) {
            reports.push(Report::Closed {
                device: self.device.clone(),
                error: Some(e.0),
            });
            return (reports, false);
        }
        let format = capture.format();
        if format != self.format {
            self.format = format;
            self.processor = format.and_then(|f| match AudioProcessor::new(f.rate, f.channels) {
                Ok(p) => Some(p),
                Err(e) => {
                    eprintln!("norse-voice-engine: cannot initialize DSP/meter ({e})");
                    None
                }
            });
            self.monitor = format.map(|f| MonitorBridge::new(f.rate, f.channels));
            if let Some(f) = format {
                reports.push(Report::Format {
                    device: self.device.clone(),
                    rate: f.rate,
                    channels: f.channels,
                });
            }
        }
        if let (Some(f), Some(proc)) = (self.format, self.processor.as_mut()) {
            if let Some(rx) = self.updates.as_mut() {
                while let Ok(u) = rx.pop() {
                    proc.apply_update(u);
                }
            }
            if let Some(rx) = self.taps.as_mut() {
                while let Ok(tap) = rx.pop() {
                    self.active_tap = Some(tap);
                }
            }
            if let Some(rx) = self.loopback_rx.as_mut() {
                while let Ok(tap) = rx.pop() {
                    self.loopback_tap = Some(tap);
                }
            }
            if let Some(rx) = self.voice_mix_rx.as_mut() {
                while let Ok(tap) = rx.pop() {
                    self.voice_mix_tap = Some(tap);
                }
            }
            if self.voice_mix_tap.as_ref().is_some_and(|t| !t.is_active()) {
                self.voice_mix_tap = None; // the mix let go of this device
            }
            if let Some(tap) = self.loopback_tap.as_mut()
                && tap.on_tick(&self.buf, usize::from(f.channels))
            {
                self.loopback_tap = None;
            }
            if let Some(rx) = self.monitor_rx.as_mut()
                && let Some(mon) = self.monitor.as_mut()
            {
                while let Ok(ctrl) = rx.pop() {
                    match &ctrl {
                        MonitorControl::Enable { mode, level_db, .. }
                        | MonitorControl::Update { mode, level_db } => {
                            self.monitor_mode = *mode;
                            self.monitor_level_db = *level_db;
                        }
                        MonitorControl::Disable
                        | MonitorControl::ResetFeedback
                        | MonitorControl::StartPreroll { .. }
                        | MonitorControl::StopPreroll => {}
                    }
                    mon.apply_control(ctrl);
                }
            }

            let mut raw_offset = 0usize;
            let mut feedback_trip: Option<&'static str> = None;
            let buf = &self.buf;
            let tap = &mut self.active_tap;
            let voice_mix_tap = &mut self.voice_mix_tap;
            let monitor = &mut self.monitor;
            // As late as the processed audio, so raw tracks, peaks and the mix line up. Always run,
            // so a recording never starts with what was said before the last one ended.
            proc.raw_aligned(buf, |raw| {
                if let Some(tap) = tap.as_mut() {
                    tap.push_raw(raw);
                }
            });
            proc.process_and_meter_with_monitor(buf, |processed, mon_processed| {
                if let Some(tap) = tap.as_mut() {
                    tap.push_processed(processed);
                }
                if let Some(vm) = voice_mix_tap.as_mut() {
                    vm.push(processed, f.channels);
                }
                if let Some(mon) = monitor.as_mut() {
                    let raw_chunk = &buf[raw_offset..raw_offset + processed.len()];
                    if let Some(reason) = mon.process(raw_chunk, mon_processed) {
                        feedback_trip = Some(reason);
                    }
                }
                raw_offset += processed.len();
            });
            let lost = capture.take_lost_frames();
            if let Some(tap) = tap.as_mut() {
                tap.push_lost(lost);
            }
            if let Some(reason) = feedback_trip {
                reports.push(Report::MonitorStatus {
                    device: self.device.clone(),
                    enabled: false,
                    mode: self.monitor_mode,
                    level_db: self.monitor_level_db,
                    headphones_confirmed: false,
                    feedback_tripped: true,
                    latency_ms: None,
                    output: None,
                    warnings: vec![reason.to_owned()],
                    blocked_reason: None,
                    requested_quantum: DEFAULT_MONITOR_QUANTUM,
                    actual_quantum: None,
                    realtime_priority: false,
                    lower_delay_available: false,
                    latency_breakdown: None,
                });
            }
            if let Some(mon) = self.monitor.as_mut() {
                self.feedback_tripped
                    .store(mon.is_feedback_tripped(), Ordering::Release);
                if mon.take_sink_disconnected() {
                    let msg = "Listening stopped: the monitoring output disconnected.";
                    reports.push(Report::MonitorStatus {
                        device: self.device.clone(),
                        enabled: false,
                        mode: self.monitor_mode,
                        level_db: self.monitor_level_db,
                        headphones_confirmed: false,
                        feedback_tripped: false,
                        latency_ms: None,
                        output: None,
                        warnings: vec![msg.to_owned()],
                        blocked_reason: Some(msg.to_owned()),
                        requested_quantum: DEFAULT_MONITOR_QUANTUM,
                        actual_quantum: None,
                        realtime_priority: false,
                        lower_delay_available: false,
                        latency_breakdown: None,
                    });
                }
            }
            for c in 0..proc.channel_count() {
                if let Some(ch) = proc.channel_mut(c)
                    && let Some((stage, fault)) = ch.first_fault()
                {
                    eprintln!(
                        "norse-voice-engine: disabling stage {} on {} ch {}: {fault:?}",
                        stage.name(),
                        self.device,
                        c + 1
                    );
                    let mut settings = *ch.settings();
                    settings.set_enabled(stage, false);
                    ch.apply_settings(None, &settings);
                    ch.clear_fault(stage);
                    reports.push(Report::StageFault {
                        device: self.device.clone(),
                        channel: u16::try_from(c).unwrap_or(u16::MAX),
                        stage,
                        reason: fault_reason(fault).to_owned(),
                    });
                }
                // The voice effect (D17.56): a fault is handled at once in the processor (off,
                // and muted unless the person chose the plain voice); the latency it adds is
                // reported when it changes, so the service shows it honestly.
                if let Some(ch) = proc.channel_mut(c) {
                    let channel = u16::try_from(c).unwrap_or(u16::MAX);
                    if let Some((fault, muted)) = ch.take_fx_fault() {
                        eprintln!(
                            "norse-voice-engine: voice effect failed on {} ch {}: {fault:?}",
                            self.device,
                            c + 1
                        );
                        reports.push(Report::VoiceFxFault {
                            device: self.device.clone(),
                            channel,
                            reason: fault_reason(fault).to_owned(),
                            muted,
                        });
                    }
                    if let Some((rec, mon)) = ch.take_fx_latency_change() {
                        reports.push(Report::VoiceFxState {
                            device: self.device.clone(),
                            channel,
                            latency_frames: u32::try_from(rec).unwrap_or(u32::MAX),
                            monitor_latency_frames: u32::try_from(mon).unwrap_or(u32::MAX),
                            rate: f.rate,
                        });
                    }
                }
            }
            let follow_on = self
                .follow_enabled
                .as_ref()
                .is_some_and(|b| b.load(Ordering::Relaxed));
            if follow_on {
                push_follow_samples(
                    &self.buf,
                    usize::from(f.channels.max(1)),
                    f.rate,
                    &mut self.follow_phase,
                    &mut self.follow_buf,
                );
                if self.follow_buf.len() >= 1_600 {
                    reports.push(Report::FollowAudio {
                        device: self.device.clone(),
                        samples_i16: std::mem::take(&mut self.follow_buf),
                    });
                }
            } else if !self.follow_buf.is_empty() {
                self.follow_buf.clear();
                self.follow_phase = 0.0;
            }
            if let Some(points) = proc.read_meter_points() {
                self.frames += (self.buf.len() / usize::from(f.channels.max(1))) as u64;
                let reduction = (0..proc.channel_count())
                    .filter_map(|c| proc.channel_reduction(c))
                    .collect();
                let mix_limiter_db = proc.mix_limiter_reduction_db();
                let cpu_pct = Some(proc.cpu_pct());
                reports.push(Report::Meter {
                    device: self.device.clone(),
                    t: self.frames as f64 / f64::from(f.rate.max(1)),
                    points,
                    reduction,
                    mix_limiter_db,
                    cpu_pct,
                });
            }
        }
        (reports, true)
    }
}

/// Mixes interleaved `buf` frames down to mono and linearly resamples from `rate` Hz to 16 kHz
/// `i16` chunks into `out`, tracking fractional frame offset in `phase`.
fn push_follow_samples(
    buf: &[f32],
    channels: usize,
    rate: u32,
    phase: &mut f64,
    out: &mut Vec<i16>,
) {
    if buf.is_empty() || channels == 0 || rate == 0 {
        return;
    }
    let frames = buf.len() / channels;
    if frames == 0 {
        return;
    }
    let mono = |idx: usize| -> f32 {
        let base = idx * channels;
        let sum: f32 = buf[base..base + channels].iter().copied().sum();
        sum / channels as f32
    };
    let step = f64::from(rate) / 16_000.0;
    let mut pos = *phase;
    while pos < frames as f64 {
        let idx0 = pos as usize;
        let frac = (pos - idx0 as f64) as f32;
        let s0 = mono(idx0);
        let s1 = if idx0 + 1 < frames {
            mono(idx0 + 1)
        } else {
            s0
        };
        let sample = (s0 + (s1 - s0) * frac).clamp(-1.0, 1.0);
        out.push((sample * 32_767.0).round() as i16);
        pos += step;
    }
    *phase = pos - frames as f64;
}

/// Plain-English text for a stage fault, for [`Report::StageFault`].
fn fault_reason(fault: nv_dsp::Fault) -> &'static str {
    match fault {
        nv_dsp::Fault::NonFiniteInput => {
            "the audio going into it was not a number (NaN or infinity)"
        }
        nv_dsp::Fault::NonFiniteOutput => "its output was not a number (NaN or infinity)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeBackend, FakeSpec};
    use crate::proto::Target;
    use std::io::BufReader;
    use std::sync::mpsc;

    /// A mono capture that delivers one block with a NaN in it, then clean blocks.
    struct NanCapture {
        blocks: u32,
    }

    impl Capture for NanCapture {
        fn format(&self) -> Option<crate::backend::Format> {
            Some(crate::backend::Format {
                rate: 48_000,
                channels: 1,
            })
        }
        fn read(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError> {
            self.blocks += 1;
            out.extend(std::iter::repeat_n(0.1f32, 480));
            if self.blocks == 2 {
                out[7] = f32::NAN;
            }
            Ok(())
        }
    }

    #[test]
    fn a_failing_stage_is_turned_off_and_reported_once() {
        let mut cap = NanCapture { blocks: 0 };
        let mut pump = Pump::new("dev".into());
        let (first, alive) = pump.tick(&mut cap);
        assert!(alive);
        assert!(!first.iter().any(|r| matches!(r, Report::StageFault { .. })));
        let on = nv_dsp::Preset::PodcastHost.settings();
        assert!(on.is_enabled(nv_dsp::StageId::Trim));
        pump.processor_mut()
            .unwrap()
            .channel_mut(0)
            .unwrap()
            .apply_settings(None, &on);

        let (reports, alive) = pump.tick(&mut cap);
        assert!(alive);
        let faults: Vec<_> = reports
            .iter()
            .filter(|r| matches!(r, Report::StageFault { .. }))
            .collect();
        assert_eq!(faults.len(), 1, "{reports:?}");
        match faults[0] {
            Report::StageFault {
                device,
                channel,
                stage,
                reason,
            } => {
                assert_eq!(device, "dev");
                assert_eq!(*channel, 0);
                assert_eq!(*stage, nv_dsp::StageId::Trim);
                assert!(reason.contains("NaN"), "{reason}");
            }
            _ => unreachable!(),
        }
        // NaN going in trips the first stage (Trim, which cannot be switched off: the service
        // only warns for it). The fault is cleared so it is reported once, not every block.
        let ch = pump.processor().unwrap().channel(0).unwrap();
        assert!(ch.first_fault().is_none(), "fault cleared");

        // Clean audio afterwards: no more reports.
        for _ in 0..3 {
            let (reports, _) = pump.tick(&mut cap);
            assert!(
                !reports
                    .iter()
                    .any(|r| matches!(r, Report::StageFault { .. }))
            );
        }
    }

    /// A mono capture whose stream loses a tenth of a second after its fifth block.
    struct LossyCapture {
        blocks: u32,
    }

    impl Capture for LossyCapture {
        fn format(&self) -> Option<crate::backend::Format> {
            Some(crate::backend::Format {
                rate: 48_000,
                channels: 1,
            })
        }
        fn read(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError> {
            self.blocks += 1;
            out.extend(std::iter::repeat_n(0.1f32, 480));
            Ok(())
        }
        fn take_lost_frames(&mut self) -> u64 {
            if self.blocks == 5 { 4_800 } else { 0 }
        }
    }

    #[test]
    fn frames_the_capture_lost_are_silence_in_the_take() {
        let dir = std::env::temp_dir().join(format!("nv-lossy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut recorder = EngineRecorder::new();
        let mut taps = recorder
            .start(
                Caller::User,
                dir.join("take"),
                "Lossy".into(),
                48_000,
                vec![DeviceAudioInput {
                    device: "mic".into(),
                    rate: 48_000,
                    channels: 1,
                    mix: Arc::default(),
                }],
                vec![RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "mic", 0)],
                0.0,
                None,
                RecorderConfig {
                    free_space: Arc::new(|_| Ok(100_000_000_000)),
                    ..RecorderConfig::default()
                },
                |_| true,
            )
            .unwrap();
        let mut pump = Pump::new("mic".into());
        pump.set_tap(taps.pop().map(|(_, tap)| tap));
        let mut cap = LossyCapture { blocks: 0 };
        for _ in 0..10 {
            pump.tick(&mut cap);
        }
        let stopped = recorder.stop(Caller::User).unwrap();
        assert_eq!(stopped.frames, 10 * 480 + 4_800);
        let markers = nv_record::Journal::read(&dir.join("take")).unwrap().markers;
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert_eq!(markers[0].frame, 5 * 480);
        assert_eq!(markers[0].label, "Sound lost (0.1 s)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs `ticks` ticks of the fake backend's sine through a pump with a recording tap and a
    /// "Norse Voice Mix" tap, after `updates`. Gives (raw, processed, voice mix, reports).
    fn fx_pump_run(
        updates: &[DspUpdate],
        ticks: usize,
    ) -> (Vec<f32>, Vec<f32>, Vec<f32>, Vec<Report>) {
        let mut b = FakeBackend::new(FakeSpec::parse("signal=sine,hz=150,level=-12").unwrap());
        let mut cap = b.open(&Target::Synthetic).unwrap();
        let (mut tx, rx) = rtrb::RingBuffer::<DspUpdate>::new(16);
        let mut pump = Pump::with_updates("mic".into(), rx);
        let (tap, mut raw_rx, mut proc_rx, _paused, _active) =
            RecorderTap::new_ring(1, 48_000 * 4, std::thread::current());
        pump.set_tap(Some(tap));
        let (vm_tap, mut vm_rx) = crate::voice_mix::test_tap();
        pump.set_voice_mix_tap(Some(vm_tap));
        for u in updates {
            tx.push(*u).unwrap();
        }
        let mut reports = Vec::new();
        let (mut raw, mut processed, mut mix) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..ticks {
            let (r, alive) = pump.tick(cap.as_mut());
            assert!(alive);
            reports.extend(r);
            while let Ok(x) = raw_rx.pop() {
                raw.push(x);
            }
            while let Ok(x) = proc_rx.pop() {
                processed.push(x);
            }
            while let Ok(x) = vm_rx.pop() {
                mix.push(x);
            }
        }
        (raw, processed, mix, reports)
    }

    fn checksum(samples: &[f32]) -> u64 {
        samples.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, s| {
            (h ^ u64::from(s.to_bits())).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// D17.56 / VX3: the voice effect changes the processed track and "Norse Voice Mix", never
    /// the raw track (checksum), and the engine reports the latency it adds.
    #[test]
    fn a_voice_effect_on_the_fake_backend_leaves_raw_alone_and_reaches_processed_and_the_mix() {
        let fx = DspUpdate::SetVoiceFx {
            channel: 0,
            settings: nv_dsp::VoiceFxSettings::effect(nv_dsp::VoiceEffect::Robot),
            on_fault: nv_ipc::VoiceFxOnFault::Mute,
            mute: false,
        };
        let (raw_a, proc_a, mix_a, rep_a) = fx_pump_run(&[], 30);
        let (raw_b, proc_b, mix_b, rep_b) = fx_pump_run(&[fx], 30);
        assert!(raw_a.len() >= 30 * 1600 && raw_a.len() == raw_b.len());
        assert_eq!(checksum(&raw_a), checksum(&raw_b), "Raw is never touched");
        assert_ne!(
            checksum(&proc_a),
            checksum(&proc_b),
            "Processed has the effect"
        );
        assert!(!mix_a.is_empty() && mix_a.len() == mix_b.len());
        assert_ne!(checksum(&mix_a), checksum(&mix_b), "Norse Voice Mix has it");
        assert_eq!(
            checksum(&proc_b),
            checksum(&mix_b),
            "the mix tap gets the processed sound"
        );
        let state = |reps: &[Report]| {
            reps.iter()
                .filter_map(|r| match r {
                    Report::VoiceFxState {
                        latency_frames,
                        monitor_latency_frames,
                        rate,
                        ..
                    } => Some((*latency_frames, *monitor_latency_frames, *rate)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(state(&rep_a).is_empty(), "nothing to report while off");
        assert_eq!(
            state(&rep_b),
            vec![(1200, 1200, 48_000)],
            "25 ms, reported once"
        );
    }

    #[test]
    fn a_voice_effect_fault_is_reported_once_and_mutes_the_channel() {
        let mut b = FakeBackend::new(FakeSpec::parse("signal=sine,hz=150,level=-12").unwrap());
        let mut cap = b.open(&Target::Synthetic).unwrap();
        let mut pump = Pump::new("mic".into());
        pump.tick(cap.as_mut());
        pump.processor_mut()
            .unwrap()
            .apply_update(DspUpdate::SetVoiceFx {
                channel: 0,
                settings: nv_dsp::VoiceFxSettings::effect(nv_dsp::VoiceEffect::Giant),
                on_fault: nv_ipc::VoiceFxOnFault::Mute,
                mute: false,
            });
        pump.tick(cap.as_mut());
        let mut bad = [f32::NAN];
        nv_dsp::Stage::process(
            pump.processor_mut()
                .unwrap()
                .channel_mut(0)
                .unwrap()
                .fx_mut(),
            &mut bad,
        );
        let (reports, _) = pump.tick(cap.as_mut());
        let faults: Vec<_> = reports
            .iter()
            .filter(|r| matches!(r, Report::VoiceFxFault { .. }))
            .collect();
        assert_eq!(faults.len(), 1, "{reports:?}");
        let Report::VoiceFxFault {
            device,
            channel,
            reason,
            muted,
        } = faults[0]
        else {
            unreachable!()
        };
        assert_eq!((device.as_str(), *channel, *muted), ("mic", 0, true));
        assert!(reason.contains("NaN"), "{reason}");
        for _ in 0..3 {
            let (reports, _) = pump.tick(cap.as_mut());
            assert!(
                !reports
                    .iter()
                    .any(|r| matches!(r, Report::VoiceFxFault { .. }))
            );
        }
        assert!(
            pump.processor()
                .unwrap()
                .channel(0)
                .unwrap()
                .voice_fx_muted()
        );
    }

    #[test]
    fn pump_emits_16khz_follow_audio_only_when_enabled() {
        let mut b = FakeBackend::new(FakeSpec::parse("layout=left").unwrap());
        let mut cap = b.open(&Target::Synthetic).unwrap();
        let enabled = Arc::new(AtomicBool::new(false));
        let mut pump = Pump::new("d".into()).with_follow_enabled(Arc::clone(&enabled));
        for _ in 0..5 {
            let (reports, alive) = pump.tick(cap.as_mut());
            assert!(alive);
            assert!(
                !reports
                    .iter()
                    .any(|r| matches!(r, Report::FollowAudio { .. })),
                "FollowAudio must not emit when disabled"
            );
        }
        enabled.store(true, Ordering::Relaxed);
        let mut total = 0usize;
        for _ in 0..8 {
            let (reports, alive) = pump.tick(cap.as_mut());
            assert!(alive);
            for r in reports {
                if let Report::FollowAudio { samples_i16, .. } = r {
                    total += samples_i16.len();
                }
            }
        }
        assert!(total >= 1600, "expected >=1600 16kHz samples, got {total}");
    }

    #[test]
    fn the_pump_gives_the_format_once_then_one_meter_per_tick() {
        let mut b = FakeBackend::new(FakeSpec::parse("layout=left").unwrap());
        let mut cap = b.open(&Target::Synthetic).unwrap();
        let mut pump = Pump::new("d".into());
        let (first, alive) = pump.tick(cap.as_mut());
        assert!(alive);
        assert!(matches!(
            &first[..],
            [
                Report::Format {
                    rate: 48_000,
                    channels: 2,
                    ..
                },
                Report::Meter { .. }
            ]
        ));
        let mut last = None;
        for _ in 0..29 {
            let (r, _) = pump.tick(cap.as_mut());
            assert_eq!(r.len(), 1);
            last = r.into_iter().next();
        }
        let Some(Report::Meter { t, points, .. }) = last else {
            panic!("no meter")
        };
        assert!(
            (t - 1.0).abs() < 1e-9,
            "30 ticks are one second of audio: {t}"
        );
        assert!((points[0].peak_db + 20.0).abs() < 0.05, "{points:?}");
        assert_eq!(points[1].peak_db, nv_ipc::METER_FLOOR_DB, "only left");
    }

    /// Writes each line to a channel.
    struct Lines(mpsc::Sender<String>, Vec<u8>);
    impl Write for Lines {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.1.extend_from_slice(b);
            while let Some(i) = self.1.iter().position(|c| *c == b'\n') {
                let line: Vec<u8> = self.1.drain(..=i).collect();
                let _ = self.0.send(String::from_utf8_lossy(&line).into_owned());
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_engine_opens_meters_closes_and_stops_at_the_end_of_its_input() {
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(FakeBackend::default()),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(
            matches!(next(), Report::Ready { protocol: PROTOCOL, ref backend, .. } if backend == "fake")
        );
        let open = Command::Open {
            device: "d".into(),
            target: Target::Synthetic,
        };
        nv_ipc::send(&mut tx_in, &open).unwrap();
        nv_ipc::send(&mut tx_in, &open).unwrap(); // twice: still one session
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));
        for _ in 0..3 {
            assert!(matches!(next(), Report::Meter { .. }));
        }
        nv_ipc::send(&mut tx_in, &Command::Close { device: "d".into() }).unwrap();
        loop {
            match next() {
                Report::Meter { .. } => {}
                Report::Closed { error: None, .. } => break,
                other => panic!("{other:?}"),
            }
        }
        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "nothing after the end"
        );
    }

    #[test]
    fn the_engine_opens_and_meters_generic_pipewire_node_targets() {
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(FakeBackend::new(FakeSpec::parse("channels=1").unwrap())),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "pw:fake-mic".into(),
                target: Target::Node {
                    name: "fake-mic".into(),
                    serial: Some(1),
                },
            },
        )
        .unwrap();
        assert_eq!(
            next(),
            Report::Opened {
                device: "pw:fake-mic".into(),
                node: Some("fake-mic".into()),
            }
        );
        assert_eq!(
            next(),
            Report::Format {
                device: "pw:fake-mic".into(),
                rate: 48_000,
                channels: 1,
            }
        );
        assert!(matches!(
            next(),
            Report::Meter { ref device, ref points, .. } if device == "pw:fake-mic" && points.len() == 1
        ));

        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "pw:missing".into(),
                target: Target::Node {
                    name: "missing".into(),
                    serial: None,
                },
            },
        )
        .unwrap();
        loop {
            match next() {
                Report::Meter { .. } => {}
                Report::Closed {
                    device,
                    error: Some(e),
                } if device == "pw:missing" => {
                    assert!(e.contains("missing"), "{e}");
                    break;
                }
                other => panic!("{other:?}"),
            }
        }

        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }

    #[test]
    fn live_dsp_commands_update_chain_presets_bypass_and_ab_slots() {
        use crate::proto::{AbSlot, PresetTarget};
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(FakeBackend::new(
                    FakeSpec::parse("signal=sine,level=-20,channels=2,layout=merged").unwrap(),
                )),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(
            next(),
            Report::Format {
                rate: 48_000,
                channels: 2,
                ..
            }
        ));

        // Baseline: both channels at -20 dBFS peak.
        let Report::Meter { points, .. } = next() else {
            panic!("expected baseline meter");
        };
        assert!((points[0].peak_db + 20.0).abs() < 0.1, "{points:?}");
        assert!((points[1].peak_db + 20.0).abs() < 0.1, "{points:?}");

        // Live SetParam on channel 0 (+6 dB trim) leaves channel 1 untouched.
        nv_ipc::send(
            &mut tx_in,
            &Command::SetParam {
                device: "d".into(),
                channel: 0,
                param: "trim.gain".into(),
                value: 6.0,
                slot: None,
            },
        )
        .unwrap();
        let mut saw_boost = false;
        for _ in 0..15 {
            if let Report::Meter { points, .. } = next()
                && (points[0].peak_db + 14.0).abs() < 0.2
                && (points[1].peak_db + 20.0).abs() < 0.1
            {
                saw_boost = true;
                break;
            }
        }
        assert!(saw_boost, "channel 0 trim boost did not reach meter");

        // Configure slot B with -6 dB trim via VoicePreset and switch A -> B click-free.
        let mut vp = nv_dsp::Preset::Off.to_voice_preset();
        vp.chain.trim_db = -6.0;
        nv_ipc::send(
            &mut tx_in,
            &Command::ApplyPreset {
                device: "d".into(),
                channel: 0,
                preset: PresetTarget::Voice {
                    preset: Box::new(vp),
                },
                slot: Some(AbSlot::B),
            },
        )
        .unwrap();
        nv_ipc::send(
            &mut tx_in,
            &Command::SelectSlot {
                device: "d".into(),
                channel: 0,
                slot: AbSlot::B,
            },
        )
        .unwrap();
        let mut saw_slot_b = false;
        for _ in 0..20 {
            if let Report::Meter { points, .. } = next()
                && (points[0].peak_db + 26.0).abs() < 0.3
            {
                saw_slot_b = true;
                break;
            }
        }
        assert!(
            saw_slot_b,
            "A/B switch to slot B did not settle to -26 dBFS"
        );

        // Bypass restores raw -20 dBFS, then un-bypass restores -26 dBFS.
        nv_ipc::send(
            &mut tx_in,
            &Command::SetBypass {
                device: "d".into(),
                channel: 0,
                bypass: true,
            },
        )
        .unwrap();
        let mut saw_bypass = false;
        for _ in 0..15 {
            if let Report::Meter { points, .. } = next()
                && (points[0].peak_db + 20.0).abs() < 0.1
            {
                saw_bypass = true;
                break;
            }
        }
        assert!(saw_bypass, "bypass did not restore raw -20 dBFS");

        nv_ipc::send(
            &mut tx_in,
            &Command::SetBypass {
                device: "d".into(),
                channel: 0,
                bypass: false,
            },
        )
        .unwrap();
        let mut saw_unbypass = false;
        for _ in 0..15 {
            if let Report::Meter { points, .. } = next()
                && (points[0].peak_db + 26.0).abs() < 0.3
            {
                saw_unbypass = true;
                break;
            }
        }
        assert!(saw_unbypass, "un-bypass did not restore slot B -26 dBFS");

        // Copy slot B -> A and switch back to A.
        nv_ipc::send(
            &mut tx_in,
            &Command::CopySlot {
                device: "d".into(),
                channel: 0,
                from: AbSlot::B,
                to: AbSlot::A,
            },
        )
        .unwrap();
        nv_ipc::send(
            &mut tx_in,
            &Command::SelectSlot {
                device: "d".into(),
                channel: 0,
                slot: AbSlot::A,
            },
        )
        .unwrap();

        nv_ipc::send(&mut tx_in, &Command::Close { device: "d".into() }).unwrap();
        loop {
            if matches!(next(), Report::Closed { error: None, .. }) {
                break;
            }
        }
        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }

    #[test]
    fn engine_enforces_headphone_check_bluetooth_warning_and_feedback_guard() {
        // 1. Speakers without headphone confirmation must be blocked.
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let spk_backend = FakeBackend::with_outputs(
            FakeSpec::parse("signal=sine,level=-2,channels=1").unwrap(),
            vec![FakeBackend::default_node(1)],
            vec![FakeBackend::speaker_output()],
        );
        let engine = std::thread::spawn(move || {
            run(
                Box::new(spk_backend),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: false,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        let blocked = loop {
            if let Report::MonitorStatus {
                enabled,
                blocked_reason,
                warnings,
                ..
            } = next()
            {
                break (enabled, blocked_reason, warnings);
            }
        };
        assert!(!blocked.0, "speakers without confirmation must stay off");
        assert!(
            blocked.1.as_deref().is_some_and(|r| r.contains("speakers")),
            "{blocked:?}"
        );

        // 2. Confirming headphones enables monitoring, then -2 dBFS signal triggers feedback guard!
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        loop {
            if let Report::MonitorStatus { enabled, .. } = next() {
                assert!(enabled);
                break;
            }
        }

        let tripped = loop {
            match next() {
                Report::MonitorStatus {
                    enabled,
                    feedback_tripped,
                    warnings,
                    ..
                } if feedback_tripped => break (enabled, warnings),
                Report::Meter { .. } => {}
                other => panic!("unexpected report waiting for feedback trip: {other:?}"),
            }
        };
        assert!(!tripped.0);
        assert!(tripped.1.iter().any(|w| w.contains("feedback")));

        nv_ipc::send(
            &mut tx_in,
            &Command::ResetMonitorFeedback { device: "d".into() },
        )
        .unwrap();
        nv_ipc::send(&mut tx_in, &Command::Close { device: "d".into() }).unwrap();
        loop {
            if matches!(next(), Report::Closed { error: None, .. }) {
                break;
            }
        }
        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);

        // 3. Bluetooth A2DP sink warns clearly about latency/echo.
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let bt_backend = FakeBackend::with_outputs(
            FakeSpec::parse("signal=sine,level=-20,channels=2").unwrap(),
            vec![FakeBackend::default_node(2)],
            vec![FakeBackend::bluetooth_a2dp_output()],
        );
        let engine = std::thread::spawn(move || {
            run(
                Box::new(bt_backend),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));
        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -20.0,
                headphones_confirmed: false,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        let bt_status = loop {
            if let Report::MonitorStatus {
                enabled,
                mode,
                latency_ms,
                warnings,
                output,
                ..
            } = next()
            {
                break (enabled, mode, latency_ms, warnings, output);
            }
        };
        assert!(bt_status.0);
        assert_eq!(bt_status.1, MonitorMode::ProcessedLowLatency);
        assert!(bt_status.2.is_some_and(|ms| ms > 100.0));
        assert!(bt_status.3.iter().any(|w| w.contains("A2DP")));
        assert!(bt_status.4.is_some_and(|o| o.is_bluetooth));

        nv_ipc::send(&mut tx_in, &Command::Close { device: "d".into() }).unwrap();
        loop {
            if matches!(next(), Report::Closed { error: None, .. }) {
                break;
            }
        }
        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }

    #[test]
    fn feedback_trip_blocks_reenable_until_reset_then_reopens_cleanly() {
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(FakeBackend::new(
                    FakeSpec::parse("signal=sine,level=-2,channels=1").unwrap(),
                )),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));

        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        loop {
            if let Report::MonitorStatus { enabled, .. } = next() {
                assert!(enabled);
                break;
            }
        }

        // Wait for feedback guard to trip on -2 dBFS sine.
        loop {
            match next() {
                Report::MonitorStatus {
                    enabled,
                    feedback_tripped: true,
                    ..
                } => {
                    assert!(!enabled);
                    break;
                }
                Report::Meter { .. } => {}
                other => panic!("unexpected report: {other:?}"),
            }
        }

        // Attempting to re-enable without ResetMonitorFeedback must be blocked!
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        loop {
            match next() {
                Report::MonitorStatus {
                    enabled,
                    feedback_tripped,
                    blocked_reason,
                    ..
                } => {
                    assert!(!enabled);
                    assert!(feedback_tripped);
                    assert!(
                        blocked_reason
                            .as_deref()
                            .is_some_and(|r| r.contains("feedback")),
                        "{blocked_reason:?}"
                    );
                    break;
                }
                Report::Meter { .. } => {}
                other => panic!("unexpected report: {other:?}"),
            }
        }

        // Resetting feedback allows monitoring to be re-enabled cleanly.
        nv_ipc::send(
            &mut tx_in,
            &Command::ResetMonitorFeedback { device: "d".into() },
        )
        .unwrap();
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        loop {
            match next() {
                Report::MonitorStatus {
                    enabled,
                    feedback_tripped,
                    blocked_reason,
                    ..
                } => {
                    assert!(enabled);
                    assert!(!feedback_tripped);
                    assert!(blocked_reason.is_none());
                    break;
                }
                Report::Meter { .. } => {}
                other => panic!("unexpected report: {other:?}"),
            }
        }

        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }

    #[test]
    fn lower_delay_128_gated_by_realtime_and_actual_quantum_1024_warns() {
        // 1. Non-RT backend with actual_quantum = 1024: requesting lower_delay=true falls back
        //    to 256, sets lower_delay_available=false, reports actual_quantum=1024, and warns.
        let mut backend_1024 = FakeBackend::new(FakeSpec::parse("channels=1").unwrap());
        backend_1024.realtime_scheduling = false;
        backend_1024.actual_quantum = Some(1024);
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(backend_1024),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));
        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));

        // Enable full Radio + NoiseReduction on channel 0; ProcessedLowLatency must still report 0 ms DSP!
        let mut full = nv_dsp::Preset::Radio.settings();
        full.noise_reduction.enabled = true;
        nv_ipc::send(
            &mut tx_in,
            &Command::SetChain {
                device: "d".into(),
                channel: 0,
                settings: full,
                slot: None,
            },
        )
        .unwrap();
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -20.0,
                headphones_confirmed: false,
                sink: None,
                lower_delay: true,
            },
        )
        .unwrap();
        let status = loop {
            if let Report::MonitorStatus {
                enabled,
                requested_quantum,
                actual_quantum,
                realtime_priority,
                lower_delay_available,
                warnings,
                latency_breakdown,
                ..
            } = next()
            {
                break (
                    enabled,
                    requested_quantum,
                    actual_quantum,
                    realtime_priority,
                    lower_delay_available,
                    warnings,
                    latency_breakdown,
                );
            }
        };
        assert!(status.0);
        assert_eq!(
            status.1, 256,
            "lower_delay without RT must fall back to 256"
        );
        assert_eq!(status.2, Some(1024));
        assert!(!status.3);
        assert!(!status.4);
        assert!(
            status
                .5
                .iter()
                .any(|w| w.contains("1024 samples") && w.contains("Another program")),
            "missing 1024 quantum warning: {:?}",
            status.5
        );
        assert!(
            status
                .5
                .iter()
                .any(|w| w.contains("128 samples") && w.contains("real-time")),
            "missing RT fallback warning: {:?}",
            status.5
        );
        let bd = status.6.expect("latency breakdown");
        assert_eq!(bd.requested_quantum, 256);
        assert_eq!(bd.actual_quantum, Some(1024));
        assert_eq!(
            bd.dsp_ms, 0.0,
            "ProcessedLowLatency must have 0 ms DSP latency"
        );
        assert!((bd.output_ms - 1024.0 * 1000.0 / 48_000.0).abs() < 0.05);

        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);

        // 2. RT-capable backend honors lower_delay=true -> quantum 128 (~2.67 ms).
        let mut backend_rt = FakeBackend::new(FakeSpec::parse("channels=1").unwrap());
        backend_rt.realtime_scheduling = true;
        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(backend_rt),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));
        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -20.0,
                headphones_confirmed: false,
                sink: None,
                lower_delay: true,
            },
        )
        .unwrap();
        let status = loop {
            if let Report::MonitorStatus {
                enabled,
                requested_quantum,
                actual_quantum,
                realtime_priority,
                lower_delay_available,
                warnings,
                latency_breakdown,
                ..
            } = next()
            {
                break (
                    enabled,
                    requested_quantum,
                    actual_quantum,
                    realtime_priority,
                    lower_delay_available,
                    warnings,
                    latency_breakdown,
                );
            }
        };
        assert!(status.0);
        assert_eq!(status.1, 128);
        assert_eq!(status.2, Some(128));
        assert!(status.3);
        assert!(status.4);
        assert!(status.5.is_empty(), "{:?}", status.5);
        let bd = status.6.unwrap();
        assert!((bd.total_ms - 128.0 * 1000.0 / 48_000.0).abs() < 0.05);

        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }

    #[test]
    fn failed_monitor_reopen_disables_bridge_without_spurious_disconnect() {
        struct FailSecondMonitorBackend {
            inner: FakeBackend,
            fail_next_open: bool,
        }
        impl AudioBackend for FailSecondMonitorBackend {
            fn info(&self) -> crate::backend::BackendInfo {
                self.inner.info()
            }
            fn nodes(&mut self) -> Result<Vec<crate::backend::Node>, crate::backend::AudioError> {
                self.inner.nodes()
            }
            fn open(
                &mut self,
                target: &Target,
            ) -> Result<Box<dyn crate::backend::Capture>, crate::backend::AudioError> {
                self.inner.open(target)
            }
            fn outputs(&mut self) -> Result<Vec<OutputInfo>, crate::backend::AudioError> {
                self.inner.outputs()
            }
            fn open_monitor(
                &mut self,
                sink_name: Option<&str>,
                ring: rtrb::Consumer<f32>,
            ) -> Result<Box<dyn crate::backend::MonitorSink>, crate::backend::AudioError>
            {
                self.open_monitor_with_quantum(sink_name, ring, DEFAULT_MONITOR_QUANTUM)
            }
            fn open_monitor_with_quantum(
                &mut self,
                sink_name: Option<&str>,
                ring: rtrb::Consumer<f32>,
                quantum: u32,
            ) -> Result<Box<dyn crate::backend::MonitorSink>, crate::backend::AudioError>
            {
                if self.fail_next_open {
                    return Err(crate::backend::AudioError(
                        "Simulated monitor open failure.".into(),
                    ));
                }
                self.fail_next_open = true;
                self.inner
                    .open_monitor_with_quantum(sink_name, ring, quantum)
            }
            fn realtime_available(&self) -> bool {
                self.inner.realtime_available()
            }
        }

        let mut inner = FakeBackend::new(FakeSpec::parse("channels=1").unwrap());
        inner.realtime_scheduling = true;
        let backend = FailSecondMonitorBackend {
            inner,
            fail_next_open: false,
        };

        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(backend),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next = || -> Report {
            let line = rx.recv_timeout(Duration::from_secs(5)).expect("a report");
            serde_json::from_str(&line).unwrap()
        };
        assert!(matches!(next(), Report::Ready { .. }));
        nv_ipc::send(
            &mut tx_in,
            &Command::Open {
                device: "d".into(),
                target: Target::Synthetic,
            },
        )
        .unwrap();
        assert!(matches!(next(), Report::Opened { .. }));
        assert!(matches!(next(), Report::Format { .. }));

        // 1. Enable monitoring cleanly.
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        loop {
            match next() {
                Report::MonitorStatus {
                    enabled,
                    blocked_reason,
                    ..
                } => {
                    assert!(enabled);
                    assert!(blocked_reason.is_none());
                    break;
                }
                Report::Meter { .. } => {}
                other => panic!("unexpected report: {other:?}"),
            }
        }

        // 2. Request lower_delay=true so `need_reopen` runs and `open_monitor_with_quantum` fails.
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: true,
            },
        )
        .unwrap();
        let mut saw_failure_status = false;
        let mut meters_after_failure = 0usize;
        while meters_after_failure < 3 {
            match next() {
                Report::MonitorStatus {
                    enabled,
                    blocked_reason,
                    ..
                } => {
                    assert!(!enabled);
                    assert!(
                        !saw_failure_status,
                        "unexpected extra MonitorStatus after reopen failure: {blocked_reason:?}"
                    );
                    assert_eq!(
                        blocked_reason.as_deref(),
                        Some("Simulated monitor open failure.")
                    );
                    saw_failure_status = true;
                }
                Report::Meter { .. } => {
                    if saw_failure_status {
                        meters_after_failure += 1;
                    }
                }
                other => panic!("unexpected report: {other:?}"),
            }
        }
        assert!(saw_failure_status);

        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }

    #[test]
    fn live_monitoring_is_mutually_exclusive_across_sessions_and_mutes_during_playback_and_scrub() {
        use std::sync::atomic::AtomicUsize;

        struct CountedSink {
            inner: Box<dyn crate::backend::MonitorSink>,
            active: Arc<AtomicUsize>,
        }
        impl Drop for CountedSink {
            fn drop(&mut self) {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
        impl crate::backend::MonitorSink for CountedSink {
            fn output_info(&self) -> OutputInfo {
                self.inner.output_info()
            }
            fn format(&self) -> Format {
                self.inner.format()
            }
            fn latency_ms(&self) -> Option<f32> {
                self.inner.latency_ms()
            }
            fn requested_quantum(&self) -> u32 {
                self.inner.requested_quantum()
            }
            fn actual_quantum(&self) -> Option<u32> {
                self.inner.actual_quantum()
            }
            fn realtime_active(&self) -> bool {
                self.inner.realtime_active()
            }
            fn is_ended(&self) -> bool {
                self.inner.is_ended()
            }
        }

        struct SingleSinkBackend {
            inner: FakeBackend,
            active: Arc<AtomicUsize>,
            max_active: Arc<AtomicUsize>,
        }
        impl AudioBackend for SingleSinkBackend {
            fn info(&self) -> crate::backend::BackendInfo {
                self.inner.info()
            }
            fn nodes(&mut self) -> Result<Vec<crate::backend::Node>, crate::backend::AudioError> {
                self.inner.nodes()
            }
            fn open(
                &mut self,
                target: &Target,
            ) -> Result<Box<dyn crate::backend::Capture>, crate::backend::AudioError> {
                self.inner.open(target)
            }
            fn outputs(&mut self) -> Result<Vec<OutputInfo>, crate::backend::AudioError> {
                self.inner.outputs()
            }
            fn open_monitor(
                &mut self,
                sink_name: Option<&str>,
                ring: rtrb::Consumer<f32>,
            ) -> Result<Box<dyn crate::backend::MonitorSink>, crate::backend::AudioError>
            {
                self.open_monitor_with_quantum(sink_name, ring, DEFAULT_MONITOR_QUANTUM)
            }
            fn open_monitor_with_quantum(
                &mut self,
                sink_name: Option<&str>,
                ring: rtrb::Consumer<f32>,
                quantum: u32,
            ) -> Result<Box<dyn crate::backend::MonitorSink>, crate::backend::AudioError>
            {
                let inner = self
                    .inner
                    .open_monitor_with_quantum(sink_name, ring, quantum)?;
                let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(now, Ordering::SeqCst);
                Ok(Box::new(CountedSink {
                    inner,
                    active: Arc::clone(&self.active),
                }))
            }
            fn realtime_available(&self) -> bool {
                self.inner.realtime_available()
            }
        }

        struct TestDir(std::path::PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::temp_dir().join(format!("nv-audio-a15-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let tmp = TestDir(root);
        let take_dir = tmp.0.join("take");
        {
            use nv_record::Clock as _;
            let now = nv_record::ManualClock::new(nv_record::CivilTime {
                year: 2026,
                month: 12,
                day: 14,
                hour: 10,
                minute: 0,
                second: 0,
            });
            let start_time = now.now();
            let mut tr = nv_record::Transport::new(now, nv_record::AutoPauseConfig::default());
            let opts = nv_record::TakeOptions::new(
                take_dir.clone(),
                "Silent Take",
                48_000,
                start_time,
                vec![nv_record::TrackSpec {
                    name: "Mic".into(),
                    file_name: "01 Mic.wav".into(),
                    sample_format: nv_record::SampleFormat::Float32,
                    channels: 1,
                }],
            );
            tr.start(nv_record::Caller::User, opts, 0.0).unwrap();
            tr.write(0, &vec![0.0f32; 48_000]).unwrap();
            tr.stop(nv_record::Caller::User).unwrap();
        }

        let mut fake =
            FakeBackend::new(FakeSpec::parse("signal=sine,level=-20,channels=1").unwrap());
        let mon_cap = fake.enable_monitor_capture();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let backend = SingleSinkBackend {
            inner: fake,
            active: Arc::clone(&active),
            max_active: Arc::clone(&max_active),
        };

        let (rx_in, mut tx_in) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = std::thread::spawn(move || {
            run(
                Box::new(backend),
                BufReader::new(rx_in),
                Lines(tx, Vec::new()),
            )
        });
        let next_until = |deadline: Instant| -> Report {
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting for expected report");
            let line = rx
                .recv_timeout(deadline - now)
                .expect("timed out waiting for a report");
            serde_json::from_str(&line).unwrap()
        };
        let next = || -> Report { next_until(Instant::now() + Duration::from_secs(5)) };
        assert!(matches!(next(), Report::Ready { .. }));

        for dev in ["d1", "d2"] {
            nv_ipc::send(
                &mut tx_in,
                &Command::Open {
                    device: dev.into(),
                    target: Target::Synthetic,
                },
            )
            .unwrap();
        }
        let mut formats = 0usize;
        let d = Instant::now() + Duration::from_secs(5);
        while formats < 2 {
            if matches!(next_until(d), Report::Format { .. }) {
                formats += 1;
            }
        }

        // 1. Enable live monitoring on d1, then on d2: d1 must automatically turn off.
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d1".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -12.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        let d = Instant::now() + Duration::from_secs(5);
        loop {
            if matches!(next_until(d), Report::MonitorStatus { ref device, enabled: true, .. } if device == "d1")
            {
                break;
            }
        }

        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d2".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -12.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        let mut saw_d1_off = false;
        let mut saw_d2_on = false;
        let d = Instant::now() + Duration::from_secs(5);
        while !saw_d1_off || !saw_d2_on {
            match next_until(d) {
                Report::MonitorStatus {
                    device, enabled, ..
                } if device == "d1" && !enabled => saw_d1_off = true,
                Report::MonitorStatus {
                    device, enabled, ..
                } if device == "d2" && enabled => saw_d2_on = true,
                _ => {}
            }
        }
        assert_eq!(active.load(Ordering::SeqCst), 1);

        // 2. Starting PlayEdited on a valid take auto-mutes live monitoring on d2.
        let _ = mon_cap.drain();
        nv_ipc::send(
            &mut tx_in,
            &Command::PlayEdited {
                dir: take_dir.clone(),
                tracks: vec!["Mic".into()],
                from_edited: 0,
                to_edited: Some(24_000),
                level_db: 0.0,
                cut_fade_ms: 10.0,
                headphones_confirmed: true,
                sink: None,
                speed: 1.0,
                muted: false,
                raw: false,
            },
        )
        .unwrap();
        let mut saw_d2_off = false;
        let mut saw_playing = false;
        let d = Instant::now() + Duration::from_secs(5);
        while !saw_d2_off || !saw_playing {
            match next_until(d) {
                Report::MonitorStatus {
                    device, enabled, ..
                } if device == "d2" && !enabled => saw_d2_off = true,
                Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    ..
                } => saw_playing = true,
                _ => {}
            }
        }
        assert_eq!(active.load(Ordering::SeqCst), 1);

        // Wait a moment while playback runs and confirm no live -20 dBFS sine leaks into output.
        std::thread::sleep(Duration::from_millis(80));
        let _ = mon_cap.drain();
        std::thread::sleep(Duration::from_millis(80));
        let peak_during_silent_playback = mon_cap
            .drain()
            .into_iter()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            peak_during_silent_playback < 1e-5,
            "live mic audio leaked during take playback: peak={peak_during_silent_playback}"
        );

        // 3. Re-enabling monitoring stops playback, then ScrubEdited auto-mutes monitoring.
        nv_ipc::send(
            &mut tx_in,
            &Command::SetMonitor {
                device: "d2".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -12.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: false,
            },
        )
        .unwrap();
        let mut saw_pb_stopped = false;
        let mut saw_d2_re_on = false;
        let d = Instant::now() + Duration::from_secs(5);
        while !saw_pb_stopped || !saw_d2_re_on {
            match next_until(d) {
                Report::PlaybackState {
                    state: PlaybackStatus::Stopped,
                    ..
                } => saw_pb_stopped = true,
                Report::MonitorStatus {
                    device, enabled, ..
                } if device == "d2" && enabled => saw_d2_re_on = true,
                _ => {}
            }
        }

        nv_ipc::send(
            &mut tx_in,
            &Command::ScrubEdited {
                dir: take_dir,
                tracks: vec!["Mic".into()],
                frame_edited: 1_000,
                speed: 1.0,
                level_db: 0.0,
                cut_fade_ms: 10.0,
                headphones_confirmed: true,
                sink: None,
                muted: false,
            },
        )
        .unwrap();
        let mut saw_scrub_muted_d2 = false;
        let mut saw_scrub_playing = false;
        let d = Instant::now() + Duration::from_secs(5);
        while !saw_scrub_muted_d2 || !saw_scrub_playing {
            match next_until(d) {
                Report::MonitorStatus {
                    device, enabled, ..
                } if device == "d2" && !enabled => saw_scrub_muted_d2 = true,
                Report::PlaybackState {
                    state: PlaybackStatus::Playing,
                    ..
                } => saw_scrub_playing = true,
                _ => {}
            }
        }
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "never more than one MonitorSink open at a time"
        );

        drop(tx_in);
        assert_eq!(engine.join().unwrap(), 0);
    }
}
