//! Integration tests for engine recording with `FakeBackend` and `nv-record` (D16, D17.13,
//! D17.20): zero real hardware, self-cleaning temp directories, zero idle threads after stop.

use nv_audio::engine::run_with_recorder_config;
use nv_audio::fake::{FakeBackend, FakeSpec};
use nv_audio::proto::{
    Command, PROTOCOL, RecordingAutoPause, RecordingDiskStatus, RecordingTrackSpec,
    RecordingTransportState, Report, Target,
};
use nv_audio::{RecorderConfig, SYNC_INTERVAL};
use nv_record::disk::STOP_BELOW_BYTES;
use nv_record::peaks::{Pyramid, peaks_path, rebuild_from_wav};
use nv_record::{Caller, Journal, MarkerKind, TakeState};
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

static TEST_SERIAL: Mutex<()> = Mutex::new(());

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("nv-audio-it-rec-{}-{n}-{tag}", std::process::id()));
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

/// Counts live OS threads in this process named `target_name` (via `/proc/self/task/*/comm`).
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
    assert_eq!(count_threads_named(target_name), expected);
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
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for expected report");
        let rep = recv_report(rx, rem);
        if pred(&rep) {
            return rep;
        }
    }
}

#[test]
fn engine_records_pauses_resumes_stops_writes_peaks_and_exits_writer_thread() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(count_threads_named("nv-record"), 0);

    let tmp = TmpDir::new("lifecycle");
    let take_dir = tmp.path().join("take");
    let cfg = RecorderConfig {
        free_space: Arc::new(|_| Ok(100_000_000_000)),
        ..RecorderConfig::default()
    };

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(FakeBackend::new(
                FakeSpec::parse("signal=sine,level=-20,channels=2,layout=merged").unwrap(),
            )),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            cfg,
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
    wait_until(
        &rx_out,
        Duration::from_secs(5),
        |r| matches!(r, Report::Format { device, .. } if device == "d"),
    );
    assert_eq!(count_threads_named("nv-record"), 0);

    let tracks = vec![
        RecordingTrackSpec::raw_mono("TX1", "01 TX1.wav", "d", 0),
        RecordingTrackSpec::raw_mono("TX2", "02 TX2.wav", "d", 1),
        RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
    ];
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Engine Lifecycle".into(),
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
    wait_threads_named("nv-record", 1);

    // Record ~350 ms of live audio.
    std::thread::sleep(Duration::from_millis(350));

    nv_ipc::send(
        &mut tx_in,
        &Command::RecordMarker {
            label: "Chapter 1".into(),
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingMarker { label, .. } if label == "Chapter 1"
        )
    });

    nv_ipc::send(&mut tx_in, &Command::PauseRecording { by: Caller::User }).unwrap();
    let paused_frames = match wait_until(&rx_out, Duration::from_secs(5), |r| {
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
    assert!(paused_frames > 0, "expected audio written before pause");

    let wav_sizes_paused: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
        .iter()
        .map(|f| fs::metadata(take_dir.join(f)).unwrap().len())
        .collect();
    let peak_sizes_paused: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
        .iter()
        .map(|f| fs::metadata(peaks_path(&take_dir, f)).unwrap().len())
        .collect();

    // Live meters keep ticking while paused, yet WAV and peak files do not grow at all.
    let mut meter_ticks_while_paused = 0;
    let pause_until = std::time::Instant::now() + Duration::from_millis(250);
    while std::time::Instant::now() < pause_until {
        if let Ok(line) = rx_out.recv_timeout(Duration::from_millis(80))
            && let Ok(Report::Meter { .. }) = serde_json::from_str(&line)
        {
            meter_ticks_while_paused += 1;
        }
    }
    assert!(
        meter_ticks_while_paused >= 3,
        "expected meters to keep running while paused, got {meter_ticks_while_paused}"
    );
    let wav_sizes_after_pause: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
        .iter()
        .map(|f| fs::metadata(take_dir.join(f)).unwrap().len())
        .collect();
    let peak_sizes_after_pause: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
        .iter()
        .map(|f| fs::metadata(peaks_path(&take_dir, f)).unwrap().len())
        .collect();
    assert_eq!(wav_sizes_paused, wav_sizes_after_pause);
    assert_eq!(peak_sizes_paused, peak_sizes_after_pause);

    // Agent resume is rejected with NeedsConfirmation; user resume succeeds.
    nv_ipc::send(
        &mut tx_in,
        &Command::ResumeRecording {
            by: Caller::Agent,
            pick_up_from: None,
            preroll_secs: 0.0,
        },
    )
    .unwrap();
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingError { message } if message.contains("confirmation")
        )
    });

    nv_ipc::send(
        &mut tx_in,
        &Command::ResumeRecording {
            by: Caller::User,
            pick_up_from: None,
            preroll_secs: 0.0,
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

    std::thread::sleep(Duration::from_millis(250));

    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    let stopped_frames = match wait_until(&rx_out, Duration::from_secs(5), |r| {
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
    assert!(stopped_frames > paused_frames);

    // Writer thread exited cleanly on stop: zero idle nv-record threads.
    wait_threads_named("nv-record", 0);

    // Verify WAV files & live peak pyramids match.
    for f in ["01 TX1.wav", "02 TX2.wav", "Mix.wav"] {
        let wav_path = take_dir.join(f);
        let reader = hound::WavReader::open(&wav_path).unwrap();
        assert_eq!(u64::from(reader.duration()), stopped_frames, "{f}");
        let live_pyr = Pyramid::read(&peaks_path(&take_dir, f)).unwrap();
        assert!(live_pyr.complete);
        assert_eq!(live_pyr.frames, stopped_frames, "{f}");
        if f == "Mix.wav" {
            let rebuilt = rebuild_from_wav(&wav_path, None, &mut |_, _| true)
                .unwrap()
                .unwrap();
            assert_eq!(live_pyr, rebuilt);
        }
    }

    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert_eq!(j.pauses.len(), 1);
    assert!(
        j.markers
            .iter()
            .any(|m| m.kind == MarkerKind::User && m.label == "Chapter 1")
    );
    assert!(
        j.markers
            .iter()
            .any(|m| m.kind == MarkerKind::Pause && m.frame == paused_frames)
    );

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    assert_eq!(count_threads_named("nv-record"), 0);
}

#[test]
fn engine_syncs_every_two_seconds_warns_on_low_disk_and_auto_stops_when_full() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(SYNC_INTERVAL, Duration::from_secs(2));

    let tmp = TmpDir::new("sync-disk");
    let take_dir = tmp.path().join("take");
    // Raw mono 24-bit (144 KB/s) + stereo float32 Mix (384 KB/s) = 528_000 bytes/s.
    // 600_000_000 bytes is above STOP_BELOW_BYTES (500 MB) and ~1136 s (< 1800 s => Low).
    let free = Arc::new(AtomicU64::new(600_000_000));
    let free_cl = Arc::clone(&free);
    let cfg = RecorderConfig {
        free_space: Arc::new(move |_| Ok(free_cl.load(Ordering::SeqCst))),
        ..RecorderConfig::default()
    };

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(FakeBackend::new(
                FakeSpec::parse("signal=sine,level=-20,channels=1").unwrap(),
            )),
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
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::Format { .. })
    });

    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Sync & Disk".into(),
            tracks: vec![
                RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "d", 0),
                RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
            ],
            count_in_secs: None,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();

    // Immediate low-disk warning on start.
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingProgress {
                disk_status: RecordingDiskStatus::Low,
                ..
            }
        )
    });

    // Wait for the real 2-second sync & disk check tick.
    let synced_frames = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingProgress {
                disk_free_bytes: Some(_),
                disk_status: RecordingDiskStatus::Low,
                ..
            }
        )
    }) {
        Report::RecordingProgress { frames, .. } => frames,
        _ => unreachable!(),
    };
    assert!(synced_frames > 0);
    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.tracks[0].frames_synced, synced_frames);

    // Drop free space below 500 MB and wait for the next 2-second sync to trigger clean stop.
    free.store(STOP_BELOW_BYTES - 1024, Ordering::SeqCst);
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingProgress {
                disk_status: RecordingDiskStatus::Stop,
                ..
            }
        )
    });
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Stopped,
                ..
            }
        )
    });

    // Give the writer thread a brief moment to finish returning after emitting Stopped.
    for _ in 0..50 {
        if count_threads_named("nv-record") == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(count_threads_named("nv-record"), 0);

    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    let wav = hound::WavReader::open(take_dir.join("01 Mic.wav")).unwrap();
    assert!(wav.duration() > 0);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
}

#[test]
fn engine_records_transmitter_dropout_and_reconnect_markers() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TmpDir::new("tx-dropout");
    let take_dir = tmp.path().join("take");
    let cfg = RecorderConfig {
        free_space: Arc::new(|_| Ok(100_000_000_000)),
        ..RecorderConfig::default()
    };

    let (rx_in, mut tx_in) = std::io::pipe().unwrap();
    let (tx_out, rx_out) = mpsc::channel();
    let engine = std::thread::spawn(move || {
        run_with_recorder_config(
            Box::new(FakeBackend::new(
                FakeSpec::parse("signal=sine,level=-15,channels=2,layout=merged").unwrap(),
            )),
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
    wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(r, Report::Format { .. })
    });

    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "TX Markers".into(),
            tracks: vec![
                RecordingTrackSpec::raw_mono("TX1", "01 TX1.wav", "d", 0),
                RecordingTrackSpec::raw_mono("TX2", "02 TX2.wav", "d", 1),
            ],
            count_in_secs: None,
            auto_pause: RecordingAutoPause {
                tx_dropout: false,
                silence_secs: None,
                script_end: false,
            },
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

    std::thread::sleep(Duration::from_millis(180));
    nv_ipc::send(
        &mut tx_in,
        &Command::TransmitterDropout {
            device: "d".into(),
            tx: "TX2".into(),
            dropped: true,
            track: Some(1),
        },
    )
    .unwrap();
    let drop_frame = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingMarker {
                kind: MarkerKind::TxDropped,
                ..
            }
        )
    }) {
        Report::RecordingMarker { frame, .. } => frame,
        _ => unreachable!(),
    };

    std::thread::sleep(Duration::from_millis(180));
    nv_ipc::send(
        &mut tx_in,
        &Command::TransmitterDropout {
            device: "d".into(),
            tx: "TX2".into(),
            dropped: false,
            track: Some(1),
        },
    )
    .unwrap();
    let back_frame = match wait_until(&rx_out, Duration::from_secs(5), |r| {
        matches!(
            r,
            Report::RecordingMarker {
                kind: MarkerKind::TxBack,
                ..
            }
        )
    }) {
        Report::RecordingMarker { frame, .. } => frame,
        _ => unreachable!(),
    };
    assert!(back_frame > drop_frame);

    std::thread::sleep(Duration::from_millis(180));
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
    assert!(
        j.markers
            .iter()
            .any(|m| m.kind == MarkerKind::TxDropped && m.label == "TX2 dropped")
    );
    assert!(
        j.markers
            .iter()
            .any(|m| m.kind == MarkerKind::TxBack && m.label == "TX2 back")
    );

    let tx2_samples: Vec<i32> = hound::WavReader::open(take_dir.join("02 TX2.wav"))
        .unwrap()
        .samples::<i32>()
        .map(|s| s.unwrap())
        .collect();
    let d = drop_frame as usize;
    let b = back_frame as usize;
    assert!(tx2_samples[..d].iter().any(|&s| s != 0));
    assert!(tx2_samples[d..b].iter().all(|&s| s == 0));
    assert!(tx2_samples[b..].iter().any(|&s| s != 0));

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
}
