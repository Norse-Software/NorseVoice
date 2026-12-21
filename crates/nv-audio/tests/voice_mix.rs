//! "Norse Voice Mix" (D17.54) end to end through the engine with `FakeBackend`: no PipeWire, no
//! audio device.
//!
//! * Switching it on publishes `norse_voice.mix` ("Norse Voice Mix") and gives silence with no
//!   device; the node stays until it is switched off.
//! * Two devices join (each placed by its strip) and leave the mix; soundboard pads go in, but
//!   not `cue_only` pads and not pads whose voice-mix switch is off.
//! * The engine never captures its own node.
//! * Switching it off takes the node and the mix thread away.

use nv_audio::engine::run_with_recorder_config;
use nv_audio::fake::{FakeBackend, FakeSpec, FakeVirtualSources};
use nv_audio::proto::{Command, PadAudioSpec, Report, SoundboardPlayMode, Target};
use nv_audio::{RecorderConfig, SAMPLE_RATE, VOICE_MIX_DESCRIPTION, VOICE_MIX_NODE};
use nv_record::{BextInfo, CivilTime, Format as WavFormat, SampleFormat, WavWriter};
use std::f64::consts::TAU;
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("nv-audio-it-vm-{}-{n}-{tag}", std::process::id()));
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

fn count_threads_named(name: &str) -> usize {
    let Ok(entries) = fs::read_dir("/proc/self/task") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == name))
        .count()
}

fn wait_threads_named(name: &str, expected: usize) {
    for _ in 0..200 {
        if count_threads_named(name) == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(count_threads_named(name), expected, "thread {name}");
}

fn wait_until<P: FnMut(&Report) -> bool>(rx: &mpsc::Receiver<String>, mut pred: P) -> Report {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for a report");
        let line = rx.recv_timeout(rem).expect("an engine report");
        let rep: Report = serde_json::from_str(&line).unwrap();
        if pred(&rep) {
            return rep;
        }
    }
}

fn voice_mix_devices(rx: &mpsc::Receiver<String>, want: &[&str]) -> Report {
    wait_until(rx, |r| {
        matches!(r, Report::VoiceMix { on: true, devices, .. }
            if devices.iter().map(String::as_str).eq(want.iter().copied()))
    })
}

/// Reads the source like a program would, at the real-time pace, for `dur`.
fn listen(vs: &FakeVirtualSources, dur: Duration) -> Vec<f32> {
    let start = Instant::now();
    let mut pulled = 0usize;
    let mut out = Vec::new();
    while start.elapsed() < dur {
        std::thread::sleep(Duration::from_millis(5));
        let due = (start.elapsed().as_secs_f64() * f64::from(SAMPLE_RATE)) as usize;
        if due > pulled {
            out.extend(vs.pull(due - pulled));
            pulled = due;
        }
    }
    out
}

/// Peak of the left and right channels over the second half of `samples` (after the prefill).
fn peaks(samples: &[f32]) -> (f32, f32) {
    let half = samples.len() / 4 * 2;
    samples[half..]
        .as_chunks::<2>()
        .0
        .iter()
        .fold((0.0f32, 0.0f32), |(l, r), [a, b]| {
            (l.max(a.abs()), r.max(b.abs()))
        })
}

fn send(tx: &mut impl Write, cmd: &Command) {
    nv_ipc::send(tx, cmd).unwrap();
}

fn write_clip(path: &Path, hz: f64, level: f64, secs: f64) {
    let frames = (secs * f64::from(SAMPLE_RATE)) as usize;
    let samples: Vec<f32> = (0..frames)
        .map(|n| (level * (TAU * hz * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
        .collect();
    let fmt = WavFormat {
        sample_format: SampleFormat::Float32,
        channels: 1,
        rate: SAMPLE_RATE,
    };
    let bext = BextInfo {
        description: "Voice mix test".into(),
        start: CivilTime {
            year: 2026,
            month: 12,
            day: 20,
            hour: 12,
            minute: 0,
            second: 0,
        },
        time_reference: 0,
    };
    let mut w = WavWriter::create(path, fmt, bext, nv_record::DEFAULT_RF64_LIMIT).unwrap();
    w.write_f32(&samples).unwrap();
    w.finish(&[]).unwrap();
}

fn pad(id: &str, path: &Path, cue_only: bool, voice_mix: bool) -> PadAudioSpec {
    PadAudioSpec {
        pad_id: id.into(),
        label: format!("Test: {id}"),
        path: path.to_path_buf(),
        mode: SoundboardPlayMode::OneShot,
        trim_start_ms: 0,
        trim_end_ms: None,
        fade_in_ms: 5,
        fade_out_ms: 150,
        gain_db: 0.0,
        cue_only,
        voice_mix,
    }
}

fn play(tx: &mut impl Write, id: &str) {
    send(
        tx,
        &Command::SoundboardPlay {
            pad_id: id.into(),
            cue_only: None,
            gain_db: 0.0,
            mode: None,
        },
    );
}

#[test]
fn the_mix_source_carries_two_devices_and_the_soundboard_and_goes_away_when_off() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    wait_threads_named("nv-voice-mix", 0);
    let tmp = TmpDir::new("two-devices");
    let clip = tmp.path().join("chime.wav");
    write_clip(&clip, 523.25, 0.3, 2.0);

    let backend = FakeBackend::new(FakeSpec::parse("signal=sine,level=-20,channels=1").unwrap());
    let vs = backend.virtual_sources();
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
    wait_until(&rx_out, |r| matches!(r, Report::Ready { .. }));
    assert!(!vs.is_open(), "nothing is published before the switch");

    // On with no device: the node exists and gives silence.
    send(&mut tx_in, &Command::SetVoiceMix { on: true });
    let rep = voice_mix_devices(&rx_out, &[]);
    assert!(matches!(rep, Report::VoiceMix { node: Some(n), .. } if n == VOICE_MIX_NODE));
    assert!(vs.is_open());
    assert_eq!(
        vs.name(),
        Some((VOICE_MIX_NODE.into(), VOICE_MIX_DESCRIPTION.into()))
    );
    wait_threads_named("nv-voice-mix", 1);
    let silent = listen(&vs, Duration::from_millis(300));
    assert!(!silent.is_empty());
    assert!(silent.iter().all(|s| *s == 0.0), "no device: silence");

    // Two devices, one panned hard left and one hard right.
    for (device, pan) in [("a", -1.0f32), ("b", 1.0f32)] {
        send(
            &mut tx_in,
            &Command::Open {
                device: device.into(),
                target: Target::Synthetic,
            },
        );
        send(
            &mut tx_in,
            &Command::SetStripMix {
                device: device.into(),
                channel: 0,
                gain_db: 0.0,
                pan,
                mute: false,
            },
        );
    }
    voice_mix_devices(&rx_out, &["a", "b"]);
    let both = listen(&vs, Duration::from_millis(900));
    let (l, r) = peaks(&both);
    assert!(l > 0.03 && r > 0.03, "both devices are heard: {l} {r}");

    // Close a: only the right side is left.
    send(&mut tx_in, &Command::Close { device: "a".into() });
    voice_mix_devices(&rx_out, &["b"]);
    let one = listen(&vs, Duration::from_millis(600));
    let (l, r) = peaks(&one);
    assert!(l < 1e-3 && r > 0.03, "a left the mix: {l} {r}");

    // Mute b, then the soundboard: a routed pad is heard, a cue-only pad and a pad with its
    // voice-mix switch off are not.
    send(
        &mut tx_in,
        &Command::SetStripMix {
            device: "b".into(),
            channel: 0,
            gain_db: 0.0,
            pan: 1.0,
            mute: true,
        },
    );
    send(
        &mut tx_in,
        &Command::SoundboardLoadBank {
            bank_id: "default".into(),
            pads: vec![
                pad("routed", &clip, false, true),
                pad("cue", &clip, true, true),
                pad("kept-out", &clip, false, false),
            ],
        },
    );
    let quiet = listen(&vs, Duration::from_millis(300));
    let (l, r) = peaks(&quiet);
    assert!(l < 1e-3 && r < 1e-3, "b is muted: {l} {r}");
    for id in ["cue", "kept-out"] {
        play(&mut tx_in, id);
        let heard = listen(&vs, Duration::from_millis(400));
        let (l, r) = peaks(&heard);
        assert!(l < 1e-3 && r < 1e-3, "{id} must not reach the mix: {l} {r}");
        send(&mut tx_in, &Command::SoundboardStopAll { fade_ms: Some(0) });
        std::thread::sleep(Duration::from_millis(100));
    }
    play(&mut tx_in, "routed");
    let heard = listen(&vs, Duration::from_millis(700));
    let peak = heard.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.1, "the routed pad is in the mix: {peak}");
    send(&mut tx_in, &Command::SoundboardStopAll { fade_ms: Some(0) });

    // Off: the node and the thread go away.
    send(&mut tx_in, &Command::SetVoiceMix { on: false });
    wait_until(&rx_out, |r| {
        matches!(
            r,
            Report::VoiceMix {
                on: false,
                node: None,
                ..
            }
        )
    });
    assert!(!vs.is_open());
    wait_threads_named("nv-voice-mix", 0);
    assert_eq!(vs.opens(), 1);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
}

#[test]
fn the_engine_never_captures_its_own_mix_node() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let backend = FakeBackend::default();
    let vs = backend.virtual_sources();
    let opens = backend.capture_opens_counter();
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
    wait_until(&rx_out, |r| matches!(r, Report::Ready { .. }));
    send(&mut tx_in, &Command::SetVoiceMix { on: true });
    voice_mix_devices(&rx_out, &[]);
    assert!(vs.is_open());

    send(
        &mut tx_in,
        &Command::Open {
            device: "loop".into(),
            target: Target::Node {
                name: VOICE_MIX_NODE.into(),
                serial: None,
            },
        },
    );
    let rep = wait_until(
        &rx_out,
        |r| matches!(r, Report::Closed { device, .. } if device == "loop"),
    );
    assert!(
        matches!(&rep, Report::Closed { error: Some(e), .. } if e.contains("no audio source")),
        "{rep:?}"
    );
    assert_eq!(opens.load(Ordering::Relaxed), 0);

    // A switch-on twice keeps one node.
    send(&mut tx_in, &Command::SetVoiceMix { on: true });
    voice_mix_devices(&rx_out, &[]);
    assert_eq!(vs.opens(), 1);

    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
    assert!(!vs.is_open(), "the node goes with the engine");
    wait_threads_named("nv-voice-mix", 0);
}

/// PipeWire takes the node away (it restarted): the service hears it at once, with no command in
/// between, and switching on again brings a new node.
#[test]
fn a_source_that_goes_away_is_told_at_once_and_can_come_back() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let backend = FakeBackend::default();
    let vs = backend.virtual_sources();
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
    send(&mut tx_in, &Command::SetVoiceMix { on: true });
    voice_mix_devices(&rx_out, &[]);
    vs.take_away();
    let rep = wait_until(&rx_out, |r| matches!(r, Report::VoiceMix { on: false, .. }));
    assert!(
        matches!(&rep, Report::VoiceMix { node: None, error: Some(e), .. } if e.contains("PipeWire")),
        "{rep:?}"
    );
    send(&mut tx_in, &Command::SetVoiceMix { on: true });
    voice_mix_devices(&rx_out, &[]);
    assert!(vs.is_open());
    assert_eq!(vs.opens(), 2);
    drop(tx_in);
    assert_eq!(engine.join().unwrap(), 0);
}
