//! Integration tests for Pick-up + Pre-roll, Continue this take (with tail pre-roll and peak
//! preservation/extension), and edited-time playback (`PlayEdited` / auditioning around a cut).
//!
//! Uses `FakeBackend` + a draining `MonitorSink` wrapper (zero real hardware), self-cleaning temp
//! directories, and verifies zero idle `"nv-record"` / `"nv-playback"` threads after stop/end.

use nv_audio::backend::{
    AudioBackend, AudioError, BackendInfo, Capture, Format, MonitorSink, Node,
};
use nv_audio::engine::run_with_recorder_config;
use nv_audio::fake::{FakeBackend, FakeSpec};
use nv_audio::monitor::OutputInfo;
use nv_audio::proto::{
    Command, PROTOCOL, PlaybackStatus, RecordingAutoPause, RecordingTrackSpec,
    RecordingTransportState, Report, Target,
};
use nv_audio::{DEFAULT_CUT_FADE_MS, ROOM_TONE_FILE, RecorderConfig, SAMPLE_RATE};
use nv_record::peaks::{Pyramid, peaks_path, rebuild_from_wav};
use nv_record::{
    BextInfo, Caller, CivilTime, EditList, Format as WavFormat, Journal, JournalTrack, MarkerKind,
    Op, SampleFormat, SilenceFill, TakeState, WavWriter,
};
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("nv-audio-it-pb-{}-{n}-{tag}", std::process::id()));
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
    for _ in 0..200 {
        if count_threads_named(target_name) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        count_threads_named(target_name),
        expected,
        "thread {target_name} did not reach expected count {expected}"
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

/// Test sink wrapper that actively pulls `MonitorSink::pull_into` at ~48 kHz into a shared buffer
/// (simulating PipeWire's playback callback) so integration tests can inspect the exact audio sent
/// to the monitor output.
struct DrainingSink {
    output: OutputInfo,
    format: Format,
    latency_ms: Option<f32>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MonitorSink for DrainingSink {
    fn output_info(&self) -> OutputInfo {
        self.output.clone()
    }
    fn format(&self) -> Format {
        self.format
    }
    fn latency_ms(&self) -> Option<f32> {
        self.latency_ms
    }
}

impl Drop for DrainingSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

struct CapturingBackend {
    inner: FakeBackend,
    captured: Arc<Mutex<Vec<f32>>>,
}

impl CapturingBackend {
    fn new(inner: FakeBackend) -> (Self, Arc<Mutex<Vec<f32>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                inner,
                captured: Arc::clone(&captured),
            },
            captured,
        )
    }
}

impl AudioBackend for CapturingBackend {
    fn info(&self) -> BackendInfo {
        self.inner.info()
    }
    fn nodes(&mut self) -> Result<Vec<Node>, AudioError> {
        self.inner.nodes()
    }
    fn open(&mut self, target: &Target) -> Result<Box<dyn Capture>, AudioError> {
        self.inner.open(target)
    }
    fn outputs(&mut self) -> Result<Vec<OutputInfo>, AudioError> {
        self.inner.outputs()
    }
    fn open_monitor(
        &mut self,
        sink_name: Option<&str>,
        ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn MonitorSink>, AudioError> {
        let mut inner_sink = self.inner.open_monitor(sink_name, ring)?;
        let output = inner_sink.output_info();
        let format = inner_sink.format();
        let latency_ms = inner_sink.latency_ms();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let cap = Arc::clone(&self.captured);
        let thread = std::thread::Builder::new()
            .name("test-sink".into())
            .spawn(move || {
                let mut buf = vec![0.0f32; 256 * 2];
                while !stop_w.load(Ordering::Acquire) {
                    let got = inner_sink.pull_into(&mut buf);
                    if got > 0 {
                        cap.lock().unwrap().extend_from_slice(&buf[..got]);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                // Final drain on drop.
                loop {
                    let got = inner_sink.pull_into(&mut buf);
                    if got == 0 {
                        break;
                    }
                    cap.lock().unwrap().extend_from_slice(&buf[..got]);
                }
            })
            .unwrap();
        Ok(Box::new(DrainingSink {
            output,
            format,
            latency_ms,
            stop,
            thread: Some(thread),
        }))
    }
}

fn free_cfg() -> RecorderConfig {
    RecorderConfig {
        free_space: Arc::new(|_| Ok(100_000_000_000)),
        ..RecorderConfig::default()
    }
}

#[test]
fn engine_resume_pick_up_plays_preroll_marks_splice_and_creates_retake_handle_cuts() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TmpDir::new("pickup-preroll");
    let take_dir = tmp.path().join("take");

    let (backend, captured) = CapturingBackend::new(FakeBackend::new(
        FakeSpec::parse("signal=sine,hz=1000,level=-12,channels=1").unwrap(),
    ));

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            free_cfg(),
        )
    });

    assert!(matches!(
        recv_report(&rx_out, Duration::from_secs(5)),
        Report::Ready {
            protocol: PROTOCOL,
            ..
        }
    ));
    nv_ipc::send(
        &mut tx_in,
        &Command::Open {
            device: "d".into(),
            target: Target::Synthetic,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::Format { .. })
    });

    let tracks = vec![
        RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "d", 0),
        RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
    ];
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Pick Up Session".into(),
            tracks,
            count_in_secs: None,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });

    // Record ~500 ms (~24,000 frames).
    std::thread::sleep(Duration::from_millis(500));
    nv_ipc::send(&mut tx_in, &Command::PauseRecording { by: Caller::User }).unwrap();
    let pause_at = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Paused,
                ..
            }
        )
    }) {
        Report::RecordingState { frames, .. } => frames,
        _ => unreachable!(),
    };
    assert!(pause_at >= 14_400, "recorded {pause_at} frames");

    // Pick up from half of the recorded audio with 0.2 s (9,600 frames) of pre-roll.
    let pick_up_from = pause_at / 2;
    nv_ipc::send(
        &mut tx_in,
        &Command::ResumeRecording {
            by: Caller::User,
            pick_up_from: Some(pick_up_from),
            preroll_secs: 0.2,
        },
    )
    .unwrap();

    // Expect RecordingState(Recording), RecordingMarker("Pick up"), and PlaybackState(Playing -> Stopped).
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingMarker { frame, kind: MarkerKind::User, label }
                if *frame == pause_at && label == "Pick up"
        )
    });
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                error: None,
                ..
            }
        )
    });
    wait_threads_named("nv-playback", 0);

    // Record ~350 ms more (> 200 ms handle duration) so the handle cut settles automatically.
    std::thread::sleep(Duration::from_millis(350));
    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    let total_frames = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Stopped,
                ..
            }
        )
    }) {
        Report::RecordingState { frames, .. } => frames,
        _ => unreachable!(),
    };
    wait_threads_named("nv-record", 0);
    wait_threads_named("nv-playback", 0);

    // Verify pre-roll audio actually reached the monitor output!
    let played = captured.lock().unwrap().clone();
    assert!(
        played.len() >= 9_000 * 2,
        "expected ~9,600 stereo frames of pre-roll audio, got {} samples",
        played.len()
    );
    assert!(
        played.iter().any(|&s| s.abs() > 0.05),
        "pre-roll audio was silent"
    );

    // Verify journal & edits.toml!
    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert!(
        j.markers
            .iter()
            .any(|m| m.frame == pause_at && m.label == "Pick up")
    );
    let edits = EditList::open(&take_dir, SAMPLE_RATE).unwrap();
    assert!(
        edits
            .cuts()
            .iter()
            .any(|c| c.why == "retake" && c.from == pick_up_from && c.to == pause_at)
    );
    assert!(
        edits
            .cuts()
            .iter()
            .any(|c| c.why == "handle" && c.from == pause_at)
    );
    assert!(total_frames > pause_at + 9_600);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-record", 0);
    wait_threads_named("nv-playback", 0);
}

#[test]
fn engine_continue_take_with_preroll_appends_and_preserves_peaks_and_journal() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TmpDir::new("continue-preroll");
    let take_dir = tmp.path().join("take");

    let (backend, captured) = CapturingBackend::new(FakeBackend::new(
        FakeSpec::parse("signal=sine,hz=880,level=-15,channels=2,layout=merged").unwrap(),
    ));

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            free_cfg(),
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
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::Format { .. })
    });

    let tracks = vec![
        RecordingTrackSpec::raw_mono("TX1", "01 TX1.wav", "d", 0),
        RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
    ];
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Continue Test".into(),
            tracks: tracks.clone(),
            count_in_secs: None,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });
    std::thread::sleep(Duration::from_millis(300));
    nv_ipc::send(
        &mut tx_in,
        &Command::RecordMarker {
            label: "Part 1".into(),
        },
    )
    .unwrap();
    wait_until(
        &rx_out,
        Duration::from_secs(5),
        |r| matches!(r, Report::RecordingMarker { label, .. } if label == "Part 1"),
    );
    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    let first_frames = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Stopped,
                ..
            }
        )
    }) {
        Report::RecordingState { frames, .. } => frames,
        _ => unreachable!(),
    };
    wait_threads_named("nv-record", 0);

    // Continue the stopped take with a 0.15 s tail pre-roll!
    nv_ipc::send(
        &mut tx_in,
        &Command::ContinueRecordingWithPreroll {
            dir: take_dir.clone(),
            tracks,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            allow_edited: false,
            preroll_secs: 0.15,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                error: None,
                ..
            }
        )
    });
    wait_threads_named("nv-playback", 0);

    std::thread::sleep(Duration::from_millis(250));
    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    let total_frames = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Stopped,
                ..
            }
        )
    }) {
        Report::RecordingState { frames, .. } => frames,
        _ => unreachable!(),
    };
    wait_threads_named("nv-record", 0);
    assert!(total_frames > first_frames);

    // Tail pre-roll was played to MonitorSink.
    let played = captured.lock().unwrap().clone();
    assert!(played.len() >= 7_000 * 2);
    assert!(played.iter().any(|&s| s.abs() > 0.05));

    // Journal kept Part 1 marker + continued pause.
    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert!(j.markers.iter().any(|m| m.label == "Part 1"));
    assert!(
        j.pauses
            .iter()
            .any(|p| p.reason == "continued" && p.at == first_frames)
    );

    // Peak pyramids cover ALL frames and match rebuild_from_wav!
    let mix_live = Pyramid::read(&peaks_path(&take_dir, "Mix.wav")).unwrap();
    let mix_rebuilt = rebuild_from_wav(&take_dir.join("Mix.wav"), None, &mut |_, _| true)
        .unwrap()
        .unwrap();
    assert_eq!(mix_live.frames, total_frames);
    assert_eq!(mix_live, mix_rebuilt);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
}

#[test]
fn engine_play_edited_auditions_around_cut_pauses_stops_and_exits_cleanly() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TmpDir::new("play-edited-engine");
    let take_dir = tmp.path().join("take");
    fs::create_dir_all(&take_dir).unwrap();

    // Build a 1.5 s take (72_000 frames):
    // [0..24_000): +0.4
    // [24_000..48_000): CUT OUT (0.95 alternating square)
    // [48_000..72_000): -0.4, with [60_000..66_000) silenced as RoomTone (0.05)
    let total = 72_000u64;
    let mut samples = Vec::with_capacity(total as usize);
    for i in 0..total as usize {
        samples.push(if i < 24_000 {
            0.4
        } else if i < 48_000 {
            if (i / 8) % 2 == 0 { 0.95 } else { -0.95 }
        } else {
            -0.4
        });
    }
    let civil = CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 20,
        minute: 0,
        second: 0,
    };
    let bext = BextInfo {
        description: "Audition".into(),
        start: civil,
        time_reference: 0,
    };
    let mut w = WavWriter::create(
        &take_dir.join("01 Mic.wav"),
        WavFormat {
            sample_format: SampleFormat::Float32,
            channels: 1,
            rate: SAMPLE_RATE,
        },
        bext.clone(),
        nv_record::DEFAULT_RF64_LIMIT,
    )
    .unwrap();
    w.write_f32(&samples).unwrap();
    w.finish(&[]).unwrap();

    let mut rt_w = WavWriter::create(
        &take_dir.join(ROOM_TONE_FILE),
        WavFormat {
            sample_format: SampleFormat::Float32,
            channels: 1,
            rate: SAMPLE_RATE,
        },
        bext,
        nv_record::DEFAULT_RF64_LIMIT,
    )
    .unwrap();
    rt_w.write_f32(&vec![0.05f32; 4_800]).unwrap();
    rt_w.finish(&[]).unwrap();

    let j = Journal {
        version: 1,
        name: "Audition".into(),
        state: TakeState::Complete,
        rate: SAMPLE_RATE,
        started: civil.to_iso(),
        time_reference: 0,
        recovery: None,
        stopped: Some(civil.to_iso()),
        edits_version: None,
        tracks: vec![JournalTrack {
            name: "Mic".into(),
            file: "01 Mic.wav".into(),
            channels: 1,
            sample_format: SampleFormat::Float32,
            frames_written: total,
            frames_flushed: total,
            frames_synced: total,
            final_frames: Some(total),
        }],
        markers: Vec::new(),
        pauses: Vec::new(),
    };
    j.write(&take_dir).unwrap();

    let mut edits = EditList::new(&take_dir, SAMPLE_RATE);
    edits
        .apply(
            Caller::User,
            "Cut + room tone",
            &[
                Op::Cut {
                    from: 24_000,
                    to: 48_000,
                    why: "you".into(),
                },
                Op::Silence {
                    track: "Mic".into(),
                    from: 60_000,
                    to: 66_000,
                    fill: SilenceFill::RoomTone,
                },
            ],
            None,
            civil,
        )
        .unwrap();

    // Edited length is 48_000 frames (1.0 s), cut sits at edited frame 24_000.
    let (backend, captured) = CapturingBackend::new(FakeBackend::default());
    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            free_cfg(),
        )
    });
    assert!(matches!(
        recv_report(&rx_out, Duration::from_secs(5)),
        Report::Ready { .. }
    ));

    // 1. Audition around cut [14_400 .. 44_000) (~0.62 s, covering cut at 24_000 and room tone).
    nv_ipc::send(
        &mut tx_in,
        &Command::PlayEdited {
            dir: take_dir.clone(),
            tracks: vec![],
            from_edited: 14_400,
            to_edited: Some(44_000),
            level_db: 0.0,
            cut_fade_ms: DEFAULT_CUT_FADE_MS,
            headphones_confirmed: false,
            sink: None,
            speed: 1.0,
            muted: false,
            raw: false,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Playing,
                ..
            }
        )
    });
    wait_threads_named("nv-playback", 1);

    // Pause, then resume, then let it finish naturally.
    std::thread::sleep(Duration::from_millis(80));
    nv_ipc::send(&mut tx_in, &Command::PausePlayback).unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Paused,
                ..
            }
        )
    });
    nv_ipc::send(&mut tx_in, &Command::ResumePlayback).unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Playing,
                ..
            }
        )
    });
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                error: None,
                ..
            }
        )
    });
    wait_threads_named("nv-playback", 0);

    let out = captured.lock().unwrap().clone();
    assert!(!out.is_empty());
    // Cut audio (0.95) never played.
    assert!(out.iter().all(|&s| s.abs() <= 0.45));
    // Positive before cut, negative after cut, and room tone (~0.05) present!
    assert!(out.iter().any(|&s| s > 0.2));
    assert!(out.iter().any(|&s| s < -0.2));
    assert!(out.iter().any(|&s| (s - 0.05).abs() < 0.01));

    // 2. Start another PlayEdited and StopPlayback early -> worker thread exits cleanly.
    nv_ipc::send(
        &mut tx_in,
        &Command::PlayEdited {
            dir: take_dir.clone(),
            tracks: vec![],
            from_edited: 0,
            to_edited: None,
            level_db: 0.0,
            cut_fade_ms: DEFAULT_CUT_FADE_MS,
            headphones_confirmed: false,
            sink: None,
            speed: 1.0,
            muted: false,
            raw: false,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Playing,
                ..
            }
        )
    });
    nv_ipc::send(&mut tx_in, &Command::StopPlayback).unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                ..
            }
        )
    });
    wait_threads_named("nv-playback", 0);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-playback", 0);
}

#[test]
fn engine_blocks_preroll_and_play_edited_on_unconfirmed_speakers() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TmpDir::new("speaker-block");
    let take_dir = tmp.path().join("take");

    let spk_backend = FakeBackend::with_outputs(
        FakeSpec::parse("signal=sine,level=-20,channels=1").unwrap(),
        vec![FakeBackend::default_node(1)],
        vec![FakeBackend::speaker_output()],
    );

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(spk_backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            free_cfg(),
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
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::Format { .. })
    });

    let tracks = vec![RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "d", 0)];
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Speaker Safety".into(),
            tracks,
            count_in_secs: None,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });
    std::thread::sleep(Duration::from_millis(200));
    nv_ipc::send(&mut tx_in, &Command::PauseRecording { by: Caller::User }).unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Paused,
                ..
            }
        )
    });

    // Resume with pre-roll on speakers: pre-roll is safely blocked with a clear message, while
    // recording still resumes cleanly.
    nv_ipc::send(
        &mut tx_in,
        &Command::ResumeRecording {
            by: Caller::User,
            pick_up_from: Some(2400),
            preroll_secs: 0.1,
        },
    )
    .unwrap();
    let pb_rep = wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                error: Some(_),
                ..
            }
        )
    });
    if let Report::PlaybackState { error: Some(e), .. } = pb_rep {
        assert!(e.contains("headphones"), "{e}");
    }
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

    // PlayEdited without headphones_confirmed on speakers is also blocked.
    nv_ipc::send(
        &mut tx_in,
        &Command::PlayEdited {
            dir: take_dir.clone(),
            tracks: vec![],
            from_edited: 0,
            to_edited: None,
            level_db: 0.0,
            cut_fade_ms: DEFAULT_CUT_FADE_MS,
            headphones_confirmed: false,
            sink: None,
            speed: 1.0,
            muted: false,
            raw: false,
        },
    )
    .unwrap();
    let play_blocked = wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                error: Some(_),
                ..
            }
        )
    });
    if let Report::PlaybackState { error: Some(e), .. } = play_blocked {
        assert!(e.contains("headphones"), "{e}");
    }

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-playback", 0);
    wait_threads_named("nv-record", 0);
}

#[test]
fn engine_resume_pick_up_routes_preroll_through_active_monitor_bridge() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TmpDir::new("pickup-live-mon");
    let take_dir = tmp.path().join("take");

    let (backend, captured) = CapturingBackend::new(FakeBackend::new(
        FakeSpec::parse("signal=sine,hz=600,level=-15,channels=1").unwrap(),
    ));

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(backend),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            free_cfg(),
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
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::Format { .. })
    });

    // Enable live monitoring BEFORE recording & resuming with pre-roll.
    nv_ipc::send(
        &mut tx_in,
        &Command::SetMonitor {
            device: "d".into(),
            enabled: true,
            mode: nv_audio::MonitorMode::Direct,
            level_db: 0.0,
            headphones_confirmed: false,
            sink: None,
            lower_delay: false,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::MonitorStatus { enabled: true, .. })
    });

    let tracks = vec![RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "d", 0)];
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Live Mon Pick Up".into(),
            tracks,
            count_in_secs: None,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });

    std::thread::sleep(Duration::from_millis(350));
    nv_ipc::send(&mut tx_in, &Command::PauseRecording { by: Caller::User }).unwrap();
    let pause_at = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Paused,
                ..
            }
        )
    }) {
        Report::RecordingState { frames, .. } => frames,
        _ => unreachable!(),
    };

    let len_before_resume = captured.lock().unwrap().len();
    nv_ipc::send(
        &mut tx_in,
        &Command::ResumeRecording {
            by: Caller::User,
            pick_up_from: Some(pause_at / 2),
            preroll_secs: 0.15,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::PlaybackState {
                state: PlaybackStatus::Stopped,
                error: None,
                ..
            }
        )
    });
    wait_threads_named("nv-playback", 0);
    let len_after_preroll = captured.lock().unwrap().len();
    assert!(len_after_preroll > len_before_resume);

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

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    wait_threads_named("nv-playback", 0);
    wait_threads_named("nv-record", 0);
}
