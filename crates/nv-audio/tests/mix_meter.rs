//! F6: the engine measures the recorded mix where it is made (the writer thread) and reports it
//! as `Report::MixMeter`, only while a take records: nothing while only listening, nothing after
//! the take stops. A hot mix shows the mix limiter's gain reduction. Fake audio only.

use nv_audio::RecorderConfig;
use nv_audio::engine::run_with_recorder_config;
use nv_audio::fake::{FakeBackend, FakeSpec};
use nv_audio::proto::{
    Command, RecordingAutoPause, RecordingTrackSpec, RecordingTransportState, Report, Target,
};
use nv_record::Caller;
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "nv-audio-it-mixmeter-{}-{n}-{tag}",
            std::process::id()
        ));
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

fn wait_until<P: FnMut(&Report) -> bool>(rx: &mpsc::Receiver<String>, mut pred: P) -> Report {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for a report");
        let line = rx.recv_timeout(rem).expect("a report");
        let rep: Report = serde_json::from_str(&line).unwrap();
        if pred(&rep) {
            return rep;
        }
    }
}

fn is_recording(r: &Report, want: RecordingTransportState) -> bool {
    matches!(r, Report::RecordingState { state, .. } if *state == want)
}

#[test]
fn the_engine_measures_the_recorded_mix_only_while_recording() {
    let tmp = TmpDir::new("rec");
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
                FakeSpec::parse("signal=sine,level=0,hz=440,channels=2,layout=merged").unwrap(),
            )),
            BufReader::new(rx_in),
            Lines(tx_out, Vec::new()),
            cfg,
        )
    });
    wait_until(&rx_out, |r| matches!(r, Report::Ready { .. }));
    nv_ipc::send(
        &mut tx_in,
        &Command::Open {
            device: "d".into(),
            target: Target::Synthetic,
        },
    )
    .unwrap();
    // Listening only: channel meters, never a mix reading (the mix is not made).
    let mut meters = 0;
    while meters < 5 {
        match wait_until(&rx_out, |_| true) {
            Report::Meter { .. } => meters += 1,
            Report::MixMeter { .. } => panic!("a mix reading without a take"),
            _ => {}
        }
    }
    // Hot: the mix fader at +6 dB over a full-scale sine.
    nv_ipc::send(&mut tx_in, &Command::SetMixFader { gain_db: 6.0 }).unwrap();
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Mix meter".into(),
            tracks: vec![
                RecordingTrackSpec::raw_mono("TX1", "01 TX1.wav", "d", 0),
                RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
            ],
            count_in_secs: None,
            auto_pause: RecordingAutoPause::default(),
            rf64_limit: None,
            by: Caller::User,
        },
    )
    .unwrap();
    wait_until(&rx_out, |r| {
        is_recording(r, RecordingTransportState::Recording)
    });
    let mut readings = Vec::new();
    // 0.8 s of mix: integrated loudness needs one 400 ms block.
    while readings.len() < 8 {
        if let Report::MixMeter {
            peak_db,
            lufs_m,
            lufs_i,
            limiter_db,
            ..
        } = wait_until(&rx_out, |r| matches!(r, Report::MixMeter { .. }))
        {
            readings.push((peak_db, lufs_m, lufs_i, limiter_db));
        }
    }
    let (peak, lufs_m, lufs_i, gr) = *readings.last().unwrap();
    assert!(gr < -1.0, "the limiter works on a hot mix: {readings:?}");
    assert!(peak <= -0.9 && peak > -2.0, "held at -1 dB: {readings:?}");
    assert!(lufs_m > -10.0 && lufs_i > -40.0, "{readings:?}");
    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    wait_until(&rx_out, |r| {
        is_recording(r, RecordingTransportState::Stopped)
    });
    // After the take: channel meters go on, mix readings do not.
    let mut meters = 0;
    while meters < 5 {
        match wait_until(&rx_out, |_| true) {
            Report::Meter { .. } => meters += 1,
            Report::MixMeter { .. } => panic!("a mix reading after the take stopped"),
            _ => {}
        }
    }
    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
}
