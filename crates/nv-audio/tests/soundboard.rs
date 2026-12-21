//! Soundboard (SB3) & Loopback (L3) integration tests using `FakeBackend` and `nv-record`.
//!
//! Verifies:
//! * Playback-only mode (`SoundboardOpen`) opens zero mic captures and exits cleanly on close.
//! * `Cue only` triggers play to `Monitor` while leaving `Mix.wav` and `Soundboard.wav` 100%
//!   bit-for-bit identical (verified via SHA-256).
//! * Non-`cue_only` triggers mix into `Mix.wav` (before the -1 dBTP limiter), write `Soundboard.wav`
//!   (32-bit float stereo), and record `MarkerKind::Soundboard` in `take.toml`.
//! * Long clips (`> 30 s`) stream over `rtrb` and exit `"nv-sb-stream"` cleanly on stop.
//! * Broken audio files emit `Report::SoundboardError` without stopping the engine or recording.
//! * `Command::MeasureLoopback` / `Command::CancelLoopback` wire to `EngineLoopback` cleanly.

use nv_audio::engine::run_with_recorder_config;
use nv_audio::fake::{FakeBackend, FakeMonitorSink, FakeSpec, LoopbackSimConfig};
use nv_audio::proto::{
    Command, PadAudioSpec, RecordingTrackSpec, RecordingTransportState, Report, SoundboardPlayMode,
    Target,
};
use nv_audio::{
    DeviceAudioInput, InlinePadId, LoopbackConfig, Recorder, RecorderConfig, SAMPLE_RATE,
    SoundboardControl, SoundboardMixer, VoiceSource,
};
use nv_record::{
    BextInfo, Caller, CivilTime, Format as WavFormat, Journal, ManualClock, MarkerKind,
    SOUNDBOARD_TRACK_FILE, SampleFormat, WavWriter,
};
use sha2::{Digest, Sha256};
use std::f64::consts::TAU;
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("nv-audio-it-sb-{}-{n}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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

fn count_threads_named(target_name: &str) -> usize {
    let Ok(entries) = fs::read_dir("/proc/self/task") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == target_name)
        })
        .count()
}

fn wait_threads_named(target_name: &str, expected: usize) {
    for _ in 0..100 {
        if count_threads_named(target_name) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        count_threads_named(target_name),
        expected,
        "thread {target_name} did not reach count {expected}"
    );
}

fn recv_report(rx: &mpsc::Receiver<String>, timeout: Duration) -> Report {
    let line = rx.recv_timeout(timeout).expect("expected engine report");
    serde_json::from_str(&line).unwrap()
}

fn wait_until<P: FnMut(&Report) -> bool>(
    rx: &mpsc::Receiver<String>,
    timeout: Duration,
    mut pred: P,
) -> Report {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for expected report");
        let rep = recv_report(rx, rem);
        if pred(&rep) {
            return rep;
        }
    }
}

fn civil() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 21,
        minute: 0,
        second: 0,
    }
}

fn write_wav(path: &Path, channels: u16, sample_format: SampleFormat, samples: &[f32]) {
    let fmt = WavFormat {
        sample_format,
        channels,
        rate: SAMPLE_RATE,
    };
    let bext = BextInfo {
        description: "SB Integration Test".into(),
        start: civil(),
        time_reference: 0,
    };
    let mut w = WavWriter::create(path, fmt, bext, nv_record::DEFAULT_RF64_LIMIT).unwrap();
    w.write_f32(samples).unwrap();
    w.finish(&[]).unwrap();
}

fn sha256_file(path: &Path) -> [u8; 32] {
    let bytes = fs::read(path).unwrap();
    Sha256::digest(&bytes).into()
}

#[test]
fn cue_only_leaves_mix_and_soundboard_wav_sha256_bit_for_bit_identical() {
    let tmp = TmpDir::new("cue-sha256");

    let run_take = |dir_name: &str, trigger_cue_only: bool| -> ([u8; 32], [u8; 32], Vec<f32>) {
        let take_dir = tmp.path().join(dir_name);
        let cfg = RecorderConfig {
            free_space: Arc::new(|_| Ok(100_000_000_000)),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(ManualClock::new(civil()), cfg);
        let devices = vec![DeviceAudioInput {
            device: "d".into(),
            rate: SAMPLE_RATE,
            channels: 1,
            mix: Arc::default(),
        }];
        let tracks = vec![
            RecordingTrackSpec::raw_mono("PodMic", "01 PodMic.wav", "d", 0),
            RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
            RecordingTrackSpec::soundboard("Soundboard", SOUNDBOARD_TRACK_FILE),
        ];
        rec.start(
            Caller::User,
            take_dir.clone(),
            "Cue Checksum".into(),
            SAMPLE_RATE,
            devices,
            tracks,
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();

        let mut mixer = SoundboardMixer::new(SAMPLE_RATE);
        let (mon_tx, mon_rx) = rtrb::RingBuffer::<f32>::new(48_000 * 4);
        let mut mon_sink =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, mon_rx);
        let mut mon_ring = Some(mon_tx);

        let jingle: Arc<[f32]> = Arc::from(
            (0..2400)
                .flat_map(|n| {
                    let s = (0.3 * (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
                    [s, s]
                })
                .collect::<Vec<_>>(),
        );
        let cue_clip: Arc<[f32]> = Arc::from(
            (0..2400)
                .flat_map(|n| {
                    let s = (0.4 * (TAU * 880.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
                    [s, -s]
                })
                .collect::<Vec<_>>(),
        );

        let block_frames = 1600;
        let mut sb_mix = vec![0.0f32; block_frames * 2];
        let mut sb_mon = vec![0.0f32; block_frames * 2];
        let mut monitor_audio = Vec::new();

        for b in 0..10usize {
            let mic_block: Vec<f32> = (0..block_frames)
                .map(|i| {
                    let n = b * block_frames + i;
                    (0.1 * (TAU * 1000.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32
                })
                .collect();

            if b == 1 {
                let started = mixer.apply_control(SoundboardControl::Trigger {
                    pad_id: InlinePadId::new("jingle"),
                    mode: SoundboardPlayMode::OneShot,
                    cue_only: false,
                    to_voice_mix: true,
                    gain_lin: 1.0,
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    duration_ms: Some(50),
                    source: VoiceSource::Ram {
                        samples: Arc::clone(&jingle),
                    },
                });
                assert!(started);
                rec.add_soundboard_marker("Default: Jingle").unwrap();
            }

            if trigger_cue_only && b == 4 {
                let started = mixer.apply_control(SoundboardControl::Trigger {
                    pad_id: InlinePadId::new("cue-only"),
                    mode: SoundboardPlayMode::OneShot,
                    cue_only: true,
                    to_voice_mix: true,
                    gain_lin: 1.0,
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    duration_ms: Some(50),
                    source: VoiceSource::Ram {
                        samples: Arc::clone(&cue_clip),
                    },
                });
                assert!(started);
                // Cue-only never writes a marker into `take.toml`.
            }

            let act = mixer.process(&mut sb_mix, &mut sb_mon);
            let sb_slice = act.mix_has_audio.then_some(sb_mix.as_slice());
            rec.write_device_frames_with_soundboard(
                block_frames,
                &[&mic_block],
                &[&mic_block],
                sb_slice,
            )
            .unwrap();

            if let Some(tx) = mon_ring.as_mut()
                && let Ok(mut wc) = tx.write_chunk(sb_mon.len())
            {
                let (x, y) = wc.as_mut_slices();
                x.copy_from_slice(&sb_mon[..x.len()]);
                if !y.is_empty() {
                    y.copy_from_slice(&sb_mon[x.len()..]);
                }
                wc.commit_all();
            }
            mon_sink.drain_available(&mut monitor_audio);
        }

        rec.stop(Caller::User).unwrap();
        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.markers.len(), 1);
        assert_eq!(j.markers[0].kind, MarkerKind::Soundboard);
        assert_eq!(j.markers[0].label, "Default: Jingle");

        (
            sha256_file(&take_dir.join("Mix.wav")),
            sha256_file(&take_dir.join(SOUNDBOARD_TRACK_FILE)),
            monitor_audio,
        )
    };

    let (mix_a, sb_a, mon_a) = run_take("take-no-cue", false);
    let (mix_b, sb_b, mon_b) = run_take("take-with-cue", true);

    // Mix.wav and Soundboard.wav must be 100% bit-for-bit identical!
    assert_eq!(mix_a, mix_b, "Mix.wav SHA-256 changed on cue_only trigger!");
    assert_eq!(
        sb_a, sb_b,
        "Soundboard.wav SHA-256 changed on cue_only trigger!"
    );
    assert_eq!(
        fs::read(tmp.path().join("take-no-cue/Mix.wav")).unwrap(),
        fs::read(tmp.path().join("take-with-cue/Mix.wav")).unwrap()
    );
    assert_eq!(
        fs::read(tmp.path().join("take-no-cue").join(SOUNDBOARD_TRACK_FILE)).unwrap(),
        fs::read(tmp.path().join("take-with-cue").join(SOUNDBOARD_TRACK_FILE)).unwrap()
    );

    // Monitor output DID receive the cue_only audio in take B!
    assert_eq!(mon_a.len(), mon_b.len());
    let late_start = 4 * 1600 * 2;
    assert!(mon_a[late_start..].iter().all(|&s| s == 0.0));
    assert!(mon_b[late_start..].iter().any(|&s| s.abs() > 0.1));
}

#[test]
fn playback_only_mode_opens_zero_captures_isolates_bad_file_and_exits_cleanly() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    wait_threads_named("nv-soundboard", 0);
    wait_threads_named("nv-sb-stream", 0);

    let tmp = TmpDir::new("playback-only");
    let clip_path = tmp.path().join("chime.wav");
    let sine: Vec<f32> = (0..4_800)
        .map(|n| (0.3 * (TAU * 523.25 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
        .collect();
    write_wav(&clip_path, 1, SampleFormat::Float32, &sine);

    let mut backend = FakeBackend::default();
    let mon_cap = backend.enable_monitor_capture();
    let cap_opens = backend.capture_opens_counter();

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            RecorderConfig::default(),
        )
    });
    assert!(matches!(
        recv_report(&rx_out, Duration::from_secs(5)),
        Report::Ready { .. }
    ));

    nv_ipc::send(&mut tx_in, &Command::SoundboardOpen { sink: None }).unwrap();
    wait_threads_named("nv-soundboard", 1);

    nv_ipc::send(
        &mut tx_in,
        &Command::SoundboardLoadBank {
            bank_id: "default".into(),
            pads: vec![
                PadAudioSpec {
                    pad_id: "chime".into(),
                    label: "Default: Chime".into(),
                    path: clip_path,
                    mode: SoundboardPlayMode::OneShot,
                    trim_start_ms: 0,
                    trim_end_ms: None,
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    gain_db: 0.0,
                    cue_only: false,
                    voice_mix: true,
                },
                PadAudioSpec {
                    pad_id: "broken".into(),
                    label: "Default: Broken".into(),
                    path: tmp.path().join("does-not-exist.mp3"),
                    mode: SoundboardPlayMode::OneShot,
                    trim_start_ms: 0,
                    trim_end_ms: None,
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    gain_db: 0.0,
                    cue_only: false,
                    voice_mix: true,
                },
            ],
        },
    )
    .unwrap();

    // Broken pad emits SoundboardError without crashing or stopping playback of valid pads.
    let err_rep = wait_until(
        &rx_out,
        Duration::from_secs(3),
        |r| matches!(r, Report::SoundboardError { pad_id: Some(id), .. } if id == "broken"),
    );
    assert!(matches!(err_rep, Report::SoundboardError { .. }));

    nv_ipc::send(
        &mut tx_in,
        &Command::SoundboardPlay {
            pad_id: "chime".into(),
            cue_only: None,
            gain_db: 0.0,
            mode: None,
        },
    )
    .unwrap();

    wait_until(
        &rx_out,
        Duration::from_secs(3),
        |r| matches!(r, Report::SoundboardState { active, .. } if active.iter().any(|a| a.pad_id == "chime")),
    );
    wait_until(
        &rx_out,
        Duration::from_secs(3),
        |r| matches!(r, Report::SoundboardState { active, .. } if active.is_empty()),
    );

    assert_eq!(
        cap_opens.load(Ordering::Relaxed),
        0,
        "playback-only mode must NEVER open a mic capture stream"
    );
    let mon_samples = mon_cap.drain();
    assert!(
        mon_samples.iter().any(|&s| s.abs() > 0.1),
        "monitor sink should have received soundboard audio"
    );

    nv_ipc::send(&mut tx_in, &Command::SoundboardClose).unwrap();
    wait_threads_named("nv-soundboard", 0);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-soundboard", 0);
    wait_threads_named("nv-sb-stream", 0);
}

#[test]
fn engine_records_soundboard_track_markers_and_streams_long_clip_cleanly() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    wait_threads_named("nv-soundboard", 0);
    wait_threads_named("nv-sb-stream", 0);

    let tmp = TmpDir::new("engine-rec");
    let take_dir = tmp.path().join("take");
    let hit_path = tmp.path().join("hit.wav");
    let long_path = tmp.path().join("long32s.wav");

    let hit_audio: Vec<f32> = (0..4_800)
        .map(|n| (0.35 * (TAU * 660.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
        .collect();
    write_wav(&hit_path, 1, SampleFormat::Float32, &hit_audio);

    let long_audio = vec![0.1f32; SAMPLE_RATE as usize * 31];
    write_wav(&long_path, 1, SampleFormat::Float32, &long_audio);

    let mut backend =
        FakeBackend::new(FakeSpec::parse("signal=sine,level=-20,channels=1").unwrap());
    let mon_cap = backend.enable_monitor_capture();

    let cfg = RecorderConfig {
        free_space: Arc::new(|_| Ok(100_000_000_000)),
        ..RecorderConfig::default()
    };
    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            cfg,
        )
    });
    assert!(matches!(
        recv_report(&rx_out, Duration::from_secs(5)),
        Report::Ready { .. }
    ));

    nv_ipc::send(
        &mut tx_in,
        &Command::Open {
            device: "d".into(),
            target: Target::Synthetic,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(3), |r| {
        matches!(r, Report::Format { .. })
    });

    nv_ipc::send(
        &mut tx_in,
        &Command::SoundboardLoadBank {
            bank_id: "show".into(),
            pads: vec![
                PadAudioSpec {
                    pad_id: "hit".into(),
                    label: "Show: Hit".into(),
                    path: hit_path,
                    mode: SoundboardPlayMode::OneShot,
                    trim_start_ms: 0,
                    trim_end_ms: None,
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    gain_db: 0.0,
                    cue_only: false,
                    voice_mix: true,
                },
                PadAudioSpec {
                    pad_id: "bed".into(),
                    label: "Show: Long Bed".into(),
                    path: long_path,
                    mode: SoundboardPlayMode::Loop,
                    trim_start_ms: 0,
                    trim_end_ms: None,
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    gain_db: 0.0,
                    cue_only: true,
                    voice_mix: true,
                },
            ],
        },
    )
    .unwrap();

    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "SB Engine Recording".into(),
            tracks: vec![
                RecordingTrackSpec::raw_mono("PodMic", "01 PodMic.wav", "d", 0),
                RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
                RecordingTrackSpec::soundboard("Soundboard", SOUNDBOARD_TRACK_FILE),
            ],
            count_in_secs: None,
            auto_pause: Default::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(3), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });

    // Trigger non-cue hit -> writes Soundboard.wav, Mix.wav, and MarkerKind::Soundboard.
    nv_ipc::send(
        &mut tx_in,
        &Command::SoundboardPlay {
            pad_id: "hit".into(),
            cue_only: None,
            gain_db: 0.0,
            mode: None,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(3), |r| {
        matches!(
            r,
            Report::RecordingMarker {
                kind: MarkerKind::Soundboard,
                label,
                ..
            } if label == "Show: Hit"
        )
    });

    // Trigger > 30 s streaming pad (`cue_only = true`) -> spawns `"nv-sb-stream"`, then stop it.
    nv_ipc::send(
        &mut tx_in,
        &Command::SoundboardPlay {
            pad_id: "bed".into(),
            cue_only: None,
            gain_db: 0.0,
            mode: None,
        },
    )
    .unwrap();
    wait_until(
        &rx_out,
        Duration::from_secs(3),
        |r| matches!(r, Report::SoundboardState { active, .. } if active.iter().any(|a| a.pad_id == "bed")),
    );
    assert_eq!(count_threads_named("nv-sb-stream"), 1);

    std::thread::sleep(Duration::from_millis(200));

    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Stopped,
                ..
            }
        )
    });

    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.tracks.len(), 3);
    assert!(
        j.markers
            .iter()
            .any(|m| m.kind == MarkerKind::Soundboard && m.label == "Show: Hit")
    );
    assert!(
        !j.markers.iter().any(|m| m.label == "Show: Long Bed"),
        "cue_only trigger must not create a marker"
    );

    let sb_reader = hound::WavReader::open(take_dir.join(SOUNDBOARD_TRACK_FILE)).unwrap();
    assert_eq!(sb_reader.spec().channels, 2);
    assert_eq!(sb_reader.spec().sample_format, hound::SampleFormat::Float);
    let sb_samples: Vec<f32> = sb_reader
        .into_samples::<f32>()
        .map(|s| s.unwrap())
        .collect();
    assert!(sb_samples.iter().any(|&s| s.abs() > 0.1));

    let mon_samples = mon_cap.drain();
    assert!(mon_samples.iter().any(|&s| s.abs() > 0.05));

    nv_ipc::send(&mut tx_in, &Command::SoundboardStopAll { fade_ms: Some(0) }).unwrap();
    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-soundboard", 0);
    wait_threads_named("nv-sb-stream", 0);
}

#[test]
fn l3_measure_loopback_and_cancel_work_standalone_and_tapped_through_engine_proto() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    wait_threads_named("nv-loopback", 0);

    // 1. Standalone MeasureLoopback (937-sample delay at -10 dB SNR -> 19.5 ± 0.1 ms).
    let mut backend = FakeBackend::new(FakeSpec::parse("signal=silence,channels=1").unwrap());
    backend.loopback_sim = Some(LoopbackSimConfig::new(937).with_snr_db(-10.0));

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            RecorderConfig::default(),
        )
    });
    assert!(matches!(
        recv_report(&rx_out, Duration::from_secs(5)),
        Report::Ready { .. }
    ));

    nv_ipc::send(
        &mut tx_in,
        &Command::MeasureLoopback {
            device: None,
            config: LoopbackConfig {
                target: Target::Synthetic,
                headphones_confirmed: false,
                ..LoopbackConfig::default()
            },
        },
    )
    .unwrap();

    let rep = wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::LoopbackResult { .. })
    });
    let Report::LoopbackResult {
        result: Some(res),
        error: None,
    } = rep
    else {
        panic!("expected loopback result, got {rep:?}");
    };
    assert!((res.latency_ms - 19.5).abs() <= 0.1, "{res:?}");
    wait_threads_named("nv-loopback", 0);

    // 2. Tapped MeasureLoopback on an open meter session + CancelLoopback.
    nv_ipc::send(
        &mut tx_in,
        &Command::Open {
            device: "d".into(),
            target: Target::Synthetic,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(3), |r| {
        matches!(r, Report::Format { .. })
    });

    nv_ipc::send(
        &mut tx_in,
        &Command::MeasureLoopback {
            device: Some("d".into()),
            config: LoopbackConfig {
                target: Target::Synthetic,
                headphones_confirmed: false,
                ..LoopbackConfig::default()
            },
        },
    )
    .unwrap();

    let tapped_rep = wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::LoopbackResult { .. })
    });
    let Report::LoopbackResult {
        result: Some(res2),
        error: None,
    } = tapped_rep
    else {
        panic!("expected tapped loopback result, got {tapped_rep:?}");
    };
    assert!((res2.latency_ms - 19.5).abs() <= 0.1, "{res2:?}");

    // Start & immediately cancel another measurement -> exits cleanly with zero threads.
    nv_ipc::send(
        &mut tx_in,
        &Command::MeasureLoopback {
            device: Some("d".into()),
            config: LoopbackConfig::default(),
        },
    )
    .unwrap();
    nv_ipc::send(&mut tx_in, &Command::CancelLoopback).unwrap();
    wait_threads_named("nv-loopback", 0);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-loopback", 0);
}
