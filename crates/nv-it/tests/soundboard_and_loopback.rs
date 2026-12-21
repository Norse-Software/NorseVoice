//! End-to-end integration tests for the Soundboard playback lease, corrupt-clip isolation
//! during active recording, and L3 acoustic loopback latency measurement exercising the real
//! compiled binaries (`norse-voiced` -> `norse-voice-engine --audio-fake`).
//!
//! No real audio hardware, PipeWire session, or system logind D-Bus is touched.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_ipc::{
    AudioStatus, Client, Event, Events, LoopbackResult, LoopbackState, Request, Response,
    SoundboardBank, SoundboardStatus, StudioCaller, StudioMarkerKind, StudioStatus,
    StudioTransportState,
};
use nv_record::{Journal, MarkerKind, SOUNDBOARD_TRACK_FILE, SampleFormat, TakeState};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const FAKE_SINE_SPEC: &str = "signal=sine,level=-20,channels=2,layout=merged";

const WORKER_THREAD_NAMES: &[&str] = &[
    "nv-engine",
    "nv-record",
    "nv-sleep",
    "nv-sb-idle",
    "nv-loopback",
    "nv-loopback-wait",
];

/// Child processes of `pid` (including zombies, so unreaped processes are still caught).
fn children(pid: u32) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let comm = head.split_once('(').map(|x| x.1).unwrap_or("").to_owned();
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(pid) {
            found.push((child, comm));
        }
    }
    found
}

/// Thread names of `pid`, sorted for stable comparison.
fn threads(pid: u32) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .collect();
    names.sort();
    names
}

/// Polls `ok` until it returns `true` or `limit` elapses.
fn eventually(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    ok()
}

/// Isolated temp environment with `XDG_DATA_HOME`, `XDG_MUSIC_DIR`, `NV_LOGIND_BUS=off`,
/// and a `clips_src` directory inside `HOME`.
struct IsolatedEnv {
    temp: Temp,
    data_dir: PathBuf,
    music_dir: PathBuf,
    clips_src: PathBuf,
}

impl IsolatedEnv {
    fn new() -> Self {
        let temp = Temp::new();
        let data_dir = temp.0.join("data");
        let music_dir = temp.0.join("music");
        let clips_src = temp.0.join("Audio");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(music_dir.join("Norse Voice")).unwrap();
        fs::create_dir_all(&clips_src).unwrap();
        Self {
            temp,
            data_dir,
            music_dir,
            clips_src,
        }
    }

    fn socket(&self) -> PathBuf {
        self.temp.socket()
    }

    fn apply_env(&self, cmd: &mut Command) {
        self.temp.apply_env(cmd);
        cmd.env("XDG_DATA_HOME", &self.data_dir)
            .env("XDG_MUSIC_DIR", &self.music_dir)
            .env("NV_LOGIND_BUS", "off");
    }
}

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
    fn start(env: &IsolatedEnv, sim: &str) -> Option<Self> {
        let daemon_bin = binary("norse-voiced")?;
        let engine_bin = binary("norse-voice-engine")?;

        let mut cmd = Command::new(&daemon_bin);
        cmd.args(["--sim", sim, "--no-hardware", "--socket"])
            .arg(env.socket())
            .arg("--usb-root")
            .arg(env.temp.0.join("usb"))
            .arg("--engine")
            .arg(&engine_bin)
            .arg("--audio-fake")
            .arg(FAKE_SINE_SPEC)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        env.apply_env(cmd.env_remove("RUSTGUARD"));

        let child = cmd.spawn().expect("start norse-voiced");
        let mut daemon = Self {
            child,
            socket: env.socket(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if UnixStream::connect(&daemon.socket).is_ok() {
                return Some(daemon);
            }
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("norse-voiced exited early: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "norse-voiced did not start listening"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn client(&self, name: &str) -> Client {
        Client::connect_to(&self.socket, name).unwrap()
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn audio_status(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "gui").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn soundboard_status(socket: &Path) -> SoundboardStatus {
    let mut client = Client::connect_to(socket, "gui").unwrap();
    match client.call(&Request::SoundboardStatus).unwrap() {
        Response::SoundboardStatus { status } => status,
        other => panic!("expected SoundboardStatus, got {other:?}"),
    }
}

fn soundboard_list(socket: &Path) -> (Vec<SoundboardBank>, SoundboardStatus) {
    let mut client = Client::connect_to(socket, "gui").unwrap();
    match client
        .call(&Request::SoundboardList { bank_id: None })
        .unwrap()
    {
        Response::SoundboardList { banks, status } => (banks, status),
        other => panic!("expected SoundboardList, got {other:?}"),
    }
}

fn studio_status(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "gui").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn has_worker_thread(pid: u32) -> bool {
    threads(pid)
        .iter()
        .any(|t| WORKER_THREAD_NAMES.contains(&t.as_str()))
}

fn assert_no_engine_or_workers(pid: u32, socket: &Path, wait_limit: Duration) {
    assert!(
        eventually(wait_limit, || children(pid).is_empty()),
        "expected zero child processes at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(Duration::from_secs(5), || !has_worker_thread(pid)),
        "studio/soundboard/engine/loopback thread still present at idle: {:?}",
        threads(pid)
    );
    let ast = audio_status(socket);
    assert!(!ast.running, "engine still marked running: {ast:?}");
    assert!(ast.nodes.is_empty(), "active nodes remain at idle: {ast:?}");
}

fn assert_zero_at_idle(pid: u32, socket: &Path, at_rest: &[String], wait_limit: Duration) {
    assert_no_engine_or_workers(pid, socket, wait_limit);
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
}

fn write_tone_wav(path: &Path, duration_ms: u64, amplitude: i16) {
    let rate: u32 = 48_000;
    let channels: u16 = 2;
    let bits: u16 = 16;
    let frames = ((u128::from(rate) * u128::from(duration_ms)) / 1_000).max(1) as u32;
    let data_bytes = frames * u32::from(channels) * u32::from(bits / 8);
    let byte_rate = rate * u32::from(channels) * u32::from(bits / 8);
    let block_align = channels * (bits / 8);

    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let sample = if amplitude == 0 {
            0i16
        } else {
            let phase = 2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / f64::from(rate);
            (phase.sin() * f64::from(amplitude)) as i16
        };
        buf.extend_from_slice(&sample.to_le_bytes());
        buf.extend_from_slice(&sample.to_le_bytes());
    }
    fs::write(path, buf).unwrap();
}

/// Reads a WAV file into per-frame peak amplitudes `[0..frames]` (max abs across channels).
fn read_wav_frame_peaks(
    path: &Path,
    expected_channels: u16,
    expected_fmt: SampleFormat,
) -> Vec<f32> {
    let bytes = fs::read(path).unwrap();
    assert!(bytes.len() >= 44, "WAV file {} too small", path.display());
    assert_eq!(&bytes[0..4], b"RIFF", "expected RIFF in {}", path.display());
    assert_eq!(
        &bytes[8..12],
        b"WAVE",
        "expected WAVE in {}",
        path.display()
    );

    let mut reader = WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(
        spec.sample_rate,
        48_000,
        "rate mismatch in {}",
        path.display()
    );
    assert_eq!(
        spec.channels,
        expected_channels,
        "channels mismatch in {}",
        path.display()
    );
    match expected_fmt {
        SampleFormat::Pcm24 => {
            assert_eq!(spec.sample_format, HoundSampleFormat::Int);
            assert_eq!(spec.bits_per_sample, 24);
        }
        SampleFormat::Float32 => {
            assert_eq!(spec.sample_format, HoundSampleFormat::Float);
            assert_eq!(spec.bits_per_sample, 32);
        }
    }

    let ch = usize::from(expected_channels);
    let samples: Vec<f32> = match spec.sample_format {
        HoundSampleFormat::Int => reader
            .samples::<i32>()
            .map(|s| s.unwrap() as f32 / 8_388_607.0)
            .collect(),
        HoundSampleFormat::Float => reader.samples::<f32>().map(|s| s.unwrap()).collect(),
    };
    assert_eq!(
        samples.len(),
        reader.duration() as usize * ch,
        "sample count mismatch in {}",
        path.display()
    );

    samples
        .chunks_exact(ch)
        .map(|frame| frame.iter().fold(0.0f32, |acc, &x| acc.max(x.abs())))
        .collect()
}

fn next_matching_event<T>(
    events: &mut Events,
    timeout: Duration,
    mut pred: impl FnMut(Event) -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(ev)) = events.next_event()
            && let Some(found) = pred(ev)
        {
            return Some(found);
        }
    }
    None
}

#[test]
fn soundboard_tab_open_spawns_engine_without_mic_capture_and_closes_to_zero_at_idle() {
    let env = IsolatedEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let mut gui = daemon.client("gui");

    // 1. Open Soundboard tab -> spawns norse-voice-engine with playback-only lease and 0 mic nodes.
    let Response::SoundboardStatus { status: open_st } = gui
        .call(&Request::SoundboardOpenSurface {
            open: true,
            surface: Some("tab".into()),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardOpenSurface(true)");
    };
    assert!(open_st.surface_open, "{open_st:?}");
    assert!(open_st.lease_active, "{open_st:?}");
    assert!(open_st.available, "{open_st:?}");

    assert!(
        eventually(Duration::from_secs(3), || {
            children(pid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "expected norse-voice-engine child process after opening Soundboard tab, found {:?}",
        children(pid)
    );

    let ast = audio_status(&daemon.socket);
    assert!(ast.running, "engine should be running: {ast:?}");
    assert!(
        ast.nodes.is_empty(),
        "opening Soundboard tab must open zero microphone capture nodes: {:?}",
        ast.nodes
    );

    // 2. Default board has "bank-1" / "test-tone", and SoundboardPlay works cleanly.
    let (banks, _) = soundboard_list(&daemon.socket);
    assert!(
        banks
            .iter()
            .any(|b| b.id == "bank-1" && b.pads.iter().any(|p| p.id == "test-tone")),
        "missing default bank-1/test-tone in {banks:?}"
    );

    let Response::SoundboardStatus { status: play_st } = gui
        .call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "test-tone".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardPlay");
    };
    assert!(
        play_st.active_pads.iter().any(|p| p.pad_id == "test-tone"),
        "expected test-tone in active_pads: {play_st:?}"
    );
    let ast_playing = audio_status(&daemon.socket);
    assert!(ast_playing.running, "{ast_playing:?}");
    assert!(
        ast_playing.nodes.is_empty(),
        "playing soundboard pad must still open zero mic capture nodes: {:?}",
        ast_playing.nodes
    );

    // 3. Close Soundboard tab -> after SOUNDBOARD_IDLE_SHUTDOWN (5 s), 0 engine processes and 0 idle threads remain.
    let Response::SoundboardStatus { status: closing_st } = gui
        .call(&Request::SoundboardOpenSurface {
            open: false,
            surface: Some("tab".into()),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardOpenSurface(false)");
    };
    assert!(!closing_st.surface_open, "{closing_st:?}");

    // Wait up to ~7.5 s (5 s SOUNDBOARD_IDLE_SHUTDOWN + 250 ms test-tone + margin).
    assert_no_engine_or_workers(pid, &daemon.socket, Duration::from_millis(7_500));

    let idle_sb = soundboard_status(&daemon.socket);
    assert!(!idle_sb.surface_open, "{idle_sb:?}");
    assert!(!idle_sb.lease_active, "{idle_sb:?}");
    assert!(idle_sb.active_pads.is_empty(), "{idle_sb:?}");

    drop(gui);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(2));
}

#[test]
fn corrupt_soundboard_clip_is_isolated_during_active_recording() {
    let env = IsolatedEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let mut gui = daemon.client("gui");
    let mut sub = daemon.client("gui").into_events().unwrap();

    // Prepare a corrupt WAV file, a valid linked WAV that we will corrupt on disk, and a valid WAV.
    let corrupt_import = env.clips_src.join("corrupt.wav");
    fs::write(&corrupt_import, b"not a valid wav file").unwrap();
    let bad_wav = env.clips_src.join("bad.wav");
    write_tone_wav(&bad_wav, 300, 6_000);
    let good_wav = env.clips_src.join("good.wav");
    write_tone_wav(&good_wav, 400, 8_000);

    // 1. Importing a corrupt file before recording is rejected cleanly without adding a broken pad.
    assert!(matches!(
        gui.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: corrupt_import.clone(),
            pad_id: Some("corrupt".into()),
            slot: Some(3),
            label: Some("Corrupt".into()),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::Error { .. }
    ));

    // Import valid "good" (copied) and valid "bad" (linked), then corrupt "bad.wav" on disk.
    assert!(matches!(
        gui.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: good_wav,
            pad_id: Some("good".into()),
            slot: Some(1),
            label: Some("Good".into()),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardPad { .. }
    ));
    assert!(matches!(
        gui.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: bad_wav.clone(),
            pad_id: Some("bad".into()),
            slot: Some(2),
            label: Some("Bad".into()),
            link_only: true,
            normalize: Some(true),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardPad { .. }
    ));
    fs::write(&bad_wav, b"corrupted after import").unwrap();

    // 2. Open Soundboard tab -> engine loads bank-1, reports SoundboardError for "bad" without crashing.
    assert!(matches!(
        gui.call(&Request::SoundboardOpenSurface {
            open: true,
            surface: Some("tab".into()),
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));

    assert!(
        eventually(Duration::from_secs(4), || {
            let (banks, _) = soundboard_list(&daemon.socket);
            banks.iter().any(|b| {
                b.id == "bank-1"
                    && b.pads
                        .iter()
                        .any(|p| p.id == "bad" && p.unavailable_reason.is_some())
                    && b.pads
                        .iter()
                        .any(|p| p.id == "test-tone" && p.unavailable_reason.is_none())
                    && b.pads
                        .iter()
                        .any(|p| p.id == "good" && p.unavailable_reason.is_none())
            })
        }),
        "expected 'bad' pad to report unavailable_reason while 'test-tone' and 'good' stay healthy: {:?}",
        soundboard_list(&daemon.socket)
    );

    let engine_pids: Vec<u32> = children(pid)
        .into_iter()
        .filter(|(_, comm)| comm.starts_with("norse-voice-eng"))
        .map(|(cpid, _)| cpid)
        .collect();
    assert_eq!(engine_pids.len(), 1, "expected 1 running engine process");
    let engine_pid = engine_pids[0];

    // 3. Start recording via StudioStart.
    let Response::StudioTransport { status: rec_st } = gui
        .call(&Request::StudioStart {
            name: Some("Corrupt Isolation Take".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioStart");
    };
    assert_eq!(rec_st.state, StudioTransportState::Recording);
    let take_id = rec_st.take_id.expect("take_id");
    let take_dir = rec_st.take_dir.expect("take_dir");

    assert!(eventually(Duration::from_secs(3), || {
        studio_status(&daemon.socket).position_frames >= 2_400
    }));

    // 4. During active recording: valid "test-tone" plays cleanly, corrupt import & corrupt pad
    //    errors are isolated (only soundboard breaker trips after 3 errors, never engine or recording),
    //    and SoundboardRetry restores playback so "good" writes to Soundboard.wav + Mix.wav.
    assert!(matches!(
        gui.call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "test-tone".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));

    assert!(matches!(
        gui.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: corrupt_import,
            pad_id: Some("corrupt-live".into()),
            slot: Some(4),
            label: Some("Corrupt Live".into()),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(matches!(
        gui.call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "bad".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::Error { .. }
    ));

    let mid_rec = studio_status(&daemon.socket);
    assert_eq!(mid_rec.state, StudioTransportState::Recording);
    let ast_mid = audio_status(&daemon.socket);
    assert!(ast_mid.running && ast_mid.crashes == 0, "{ast_mid:?}");
    let current_engine_pids: Vec<u32> = children(pid)
        .into_iter()
        .filter(|(_, comm)| comm.starts_with("norse-voice-eng"))
        .map(|(cpid, _)| cpid)
        .collect();
    assert_eq!(
        current_engine_pids,
        vec![engine_pid],
        "engine must not crash or restart on corrupt clip errors"
    );

    // If the 3rd soundboard error tripped audio.soundboard, manual retry restores soundboard while recording continues.
    if !soundboard_status(&daemon.socket).available {
        let Response::SoundboardStatus { status: retried } =
            gui.call(&Request::SoundboardRetry).unwrap()
        else {
            panic!("expected SoundboardStatus on SoundboardRetry");
        };
        assert!(retried.available, "{retried:?}");
    }

    assert!(matches!(
        gui.call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "good".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));

    let marker_seen = next_matching_event(&mut sub, Duration::from_secs(4), |ev| match ev {
        Event::StudioMarkerAdded { take, marker }
            if take == take_id && marker.kind == StudioMarkerKind::Soundboard =>
        {
            Some(marker)
        }
        _ => None,
    });
    assert!(
        marker_seen.is_some(),
        "expected StudioMarkerAdded(Soundboard) during active recording"
    );

    // Let soundboard audio frames flush into Soundboard.wav and Mix.wav.
    std::thread::sleep(Duration::from_millis(350));

    // Close Soundboard tab and stop recording cleanly.
    let _ = gui
        .call(&Request::SoundboardOpenSurface {
            open: false,
            surface: Some("tab".into()),
        })
        .unwrap();
    let Response::StudioTransport { status: stopped } = gui
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioStop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);

    // Verify take.toml, Mix.wav, and Soundboard.wav on disk.
    let journal = Journal::read(&take_dir).unwrap();
    assert_eq!(journal.state, TakeState::Complete);
    assert_eq!(journal.rate, 48_000);
    assert!(
        journal
            .markers
            .iter()
            .any(|m| m.kind == MarkerKind::Soundboard),
        "missing Soundboard marker in take.toml: {:?}",
        journal.markers
    );

    let mix_track = journal
        .tracks
        .iter()
        .find(|t| t.file == "Mix.wav")
        .expect("Mix.wav track in journal");
    let sb_track = journal
        .tracks
        .iter()
        .find(|t| t.file == SOUNDBOARD_TRACK_FILE)
        .expect("Soundboard.wav track in journal");

    let mix_peaks = read_wav_frame_peaks(
        &take_dir.join(&mix_track.file),
        mix_track.channels,
        mix_track.sample_format,
    );
    assert_eq!(mix_peaks.len(), mix_track.frames_written as usize);
    assert!(
        mix_peaks.iter().copied().fold(0.0f32, f32::max) > 0.04,
        "Mix.wav should carry non-zero recorded audio"
    );

    let sb_peaks = read_wav_frame_peaks(
        &take_dir.join(&sb_track.file),
        sb_track.channels,
        sb_track.sample_format,
    );
    assert_eq!(sb_peaks.len(), sb_track.frames_written as usize);
    assert!(
        sb_peaks.iter().copied().fold(0.0f32, f32::max) > 0.01,
        "Soundboard.wav should carry non-zero soundboard audio"
    );

    drop(gui);
    drop(sub);
    // Return to zero at idle after Soundboard idle shutdown elapses.
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_millis(7_500));
}

#[test]
fn l3_loopback_measurement_through_daemon_enforces_headphones_and_returns_to_idle() {
    let env = IsolatedEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let mut gui = daemon.client("gui");
    let mut sub = daemon.client("gui").into_events().unwrap();

    // 1. Speaker/unconfirmed output without headphones_confirmed must be refused cleanly.
    let refused = gui
        .call(&Request::StudioMeasureLoopback {
            device: "sim-podmic-usb".into(),
            headphones_confirmed: false,
            sink: Some("speaker".into()),
        })
        .unwrap();
    assert!(
        matches!(refused, Response::Error { .. }),
        "expected Response::Error when headphones are unconfirmed on speaker sink, got {refused:?}"
    );
    let failed_ev = next_matching_event(&mut sub, Duration::from_secs(3), |ev| match ev {
        Event::LoopbackResult {
            state: LoopbackState::Failed,
            error,
            ..
        } => Some(error),
        _ => None,
    });
    assert!(
        failed_ev.is_some(),
        "expected LoopbackResult::Failed event when refused"
    );
    assert_no_engine_or_workers(pid, &daemon.socket, Duration::from_secs(5));

    // 2. Confirmed loopback measurement returns ~19.5 ms (937 samples) and cleans up to 0 at idle.
    let Response::StudioLoopback {
        device: lb_dev,
        state: lb_state,
        ..
    } = gui
        .call(&Request::StudioMeasureLoopback {
            device: "sim-podmic-usb".into(),
            headphones_confirmed: true,
            sink: None,
        })
        .unwrap()
    else {
        panic!("expected Response::StudioLoopback on StudioMeasureLoopback");
    };
    assert_eq!(lb_dev.as_deref(), Some("sim-podmic-usb"));
    assert_eq!(lb_state, LoopbackState::Measuring);

    let res: LoopbackResult =
        next_matching_event(&mut sub, Duration::from_secs(5), |ev| match ev {
            Event::LoopbackResult {
                device,
                state: LoopbackState::Completed,
                result: Some(res),
                error: None,
            } if device == "sim-podmic-usb" => Some(*res),
            _ => None,
        })
        .expect("expected Event::LoopbackResult::Completed");

    eprintln!(
        "L3 measured loopback: latency_ms={:.6}, latency_samples={:.3}, sample_rate={}, confidence={:.4}",
        res.latency_ms, res.latency_samples, res.sample_rate, res.confidence
    );

    assert!(
        (res.latency_ms - 19.5).abs() <= 0.1,
        "expected latency_ms within 19.5 ± 0.1 ms, got {:?}",
        res
    );
    assert!(
        (res.latency_samples - 937.0).abs() <= 1.0,
        "expected ~937 samples, got {:?}",
        res
    );
    assert_eq!(res.sample_rate, 48_000, "{res:?}");

    assert_no_engine_or_workers(pid, &daemon.socket, Duration::from_secs(5));
    drop(gui);
    drop(sub);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));
}
