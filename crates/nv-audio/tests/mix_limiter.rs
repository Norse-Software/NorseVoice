//! The switch and ceiling of the mix limiter reach `Mix.wav` (D17.6; night decision 2: on at
//! −1 dBTP by default, and the "Limit at …" switch and a voice preset's ceiling apply to the
//! recorded mix too). Fake audio only, no hardware.

use nv_audio::RecorderConfig;
use nv_audio::engine::run_with_recorder_config;
use nv_audio::fake::{FakeBackend, FakeSpec};
use nv_audio::proto::{
    Command, RecordingAutoPause, RecordingTrackSpec, RecordingTransportState, Report, Target,
};
use nv_dsp::LimiterParams;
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
            "nv-audio-it-mixlim-{}-{n}-{tag}",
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

/// Records about 300 ms of a hot full-scale sine (the mix fader at +6 dB) after `setup`, and
/// gives the highest sample in `Mix.wav`, in dBFS.
fn record_mix_peak_db(tag: &str, setup: &[Command]) -> f32 {
    let tmp = TmpDir::new(tag);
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
    wait_until(
        &rx_out,
        |r| matches!(r, Report::Format { device, .. } if device == "d"),
    );
    nv_ipc::send(&mut tx_in, &Command::SetMixFader { gain_db: 6.0 }).unwrap();
    for cmd in setup {
        nv_ipc::send(&mut tx_in, cmd).unwrap();
    }
    nv_ipc::send(
        &mut tx_in,
        &Command::StartRecording {
            dir: take_dir.clone(),
            name: "Mix limiter".into(),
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
        matches!(
            r,
            Report::RecordingState {
                state: RecordingTransportState::Recording,
                ..
            }
        )
    });
    std::thread::sleep(Duration::from_millis(300));
    nv_ipc::send(&mut tx_in, &Command::StopRecording { by: Caller::User }).unwrap();
    wait_until(&rx_out, |r| {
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

    let peak = hound::WavReader::open(take_dir.join("Mix.wav"))
        .unwrap()
        .samples::<f32>()
        .map(Result::unwrap)
        .fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.0, "Mix.wav is silent");
    20.0 * peak.log10()
}

#[test]
fn the_mix_limiter_switch_and_ceiling_reach_mix_wav() {
    // Default: on at -1 dB, also without any command from the service.
    let default = record_mix_peak_db("default", &[]);
    assert!(default <= -1.0 + 1e-3, "default ceiling: {default} dBFS");
    assert!(
        default > -1.5,
        "the default limiter holds at -1: {default} dBFS"
    );

    // A voice preset's ceiling (Audiobook, -3.5) reaches the recorded mix.
    let audiobook = record_mix_peak_db(
        "ceiling",
        &[Command::SetMixLimiter {
            params: LimiterParams {
                ceiling_db: -3.5,
                ..LimiterParams::default()
            },
            enabled: true,
        }],
    );
    assert!(audiobook <= -3.5 + 1e-3, "ceiling -3.5: {audiobook} dBFS");

    // "Limit at …" switched off: the hot mix goes through untouched (float WAV, over 0 dBFS).
    let off = record_mix_peak_db(
        "off",
        &[Command::SetMixLimiter {
            params: LimiterParams::default(),
            enabled: false,
        }],
    );
    assert!(off > 0.0, "limiter off: {off} dBFS");
}
