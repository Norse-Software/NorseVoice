//! End-to-end Recording Studio lifecycle tests exercising the real compiled binaries:
//! `norse-voice-ctl` (CLI) -> `norse-voiced` (daemon) -> `norse-voice-engine --audio-fake`
//! (with `FakeBackend`), plus in-app pending confirmation via IPC.
//!
//! No real audio hardware, PipeWire session, or system logind D-Bus is touched.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_ipc::{
    AudioStatus, Client, PauseOrigin, PendingAction, PendingConfirmation, PendingState, Request,
    Response, ResumeMode, StudioMarker, StudioMarkerKind, StudioStatus, StudioTakeState,
    StudioTransportState,
};
use nv_record::peaks::{Pyramid, peaks_path};
use nv_record::{Journal, MarkerKind, PauseBy, SampleFormat, TakeState};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const FAKE_SINE_SPEC: &str = "signal=sine,level=-20,channels=2,layout=merged";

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

/// Isolated temp environment with `XDG_DATA_HOME` and `XDG_MUSIC_DIR` set alongside `common::Temp`.
struct StudioEnv {
    temp: Temp,
    data_dir: PathBuf,
    music_dir: PathBuf,
}

impl StudioEnv {
    fn new() -> Self {
        let temp = Temp::new();
        let data_dir = temp.0.join("data");
        let music_dir = temp.0.join("music");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(music_dir.join("Norse Voice")).unwrap();
        Self {
            temp,
            data_dir,
            music_dir,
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
    fn start(env: &StudioEnv, sim: &str) -> Option<Self> {
        let daemon_bin = binary("norse-voiced")?;
        let engine_bin = binary("norse-voice-engine")?;
        let _ = binary("norse-voice-ctl")?;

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
        env.apply_env(&mut cmd);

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
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ctl_stdout(env: &StudioEnv, args: &[&str]) -> String {
    let bin = binary("norse-voice-ctl").expect("norse-voice-ctl");
    let mut cmd = Command::new(&bin);
    cmd.arg("--json")
        .arg("--socket")
        .arg(env.socket())
        .args(args);
    env.apply_env(&mut cmd);
    let out = cmd.output().expect("run norse-voice-ctl");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "norse-voice-ctl {args:?} failed ({}):\nstdout: {stdout}\nstderr: {stderr}",
        out.status
    );
    stdout
}

macro_rules! ctl_json {
    ($env:expr, $args:expr) => {{
        let raw = ctl_stdout($env, $args);
        serde_json::from_str(raw.trim()).unwrap_or_else(|e| {
            panic!(
                "invalid JSON from norse-voice-ctl {:?}: {e}\nstdout: {raw}",
                $args
            )
        })
    }};
}

fn confirm_pending_ipc(socket: &Path, id: &str) -> (PendingConfirmation, StudioStatus) {
    let mut client = Client::connect_to(socket, "nv-it-app").unwrap();
    match client
        .call(&Request::StudioConfirmPending {
            id: id.to_owned(),
            confirm_token: None,
        })
        .unwrap()
    {
        Response::StudioPendingResolved {
            pending,
            status: Some(status),
        } => (pending, status),
        other => panic!("expected StudioPendingResolved with status, got {other:?}"),
    }
}

fn audio_status_ipc(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-status").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn assert_idle(pid: u32, socket: &Path, at_rest: &[String]) {
    assert!(
        eventually(Duration::from_secs(5), || children(pid).is_empty()),
        "expected zero child processes at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
    assert!(
        !threads(pid)
            .iter()
            .any(|t| matches!(t.as_str(), "nv-engine" | "nv-record" | "nv-sleep")),
        "recording/engine thread still present at idle: {:?}",
        threads(pid)
    );
    let st = audio_status_ipc(socket);
    assert!(!st.running, "engine still marked running: {st:?}");
    assert!(st.nodes.is_empty(), "active nodes remain at idle: {st:?}");
    assert!(
        eventually(Duration::from_secs(2), || threads(pid) == at_rest),
        "status connection thread did not exit: {:?}",
        threads(pid)
    );
}

/// Reads a WAV file into per-frame peak amplitudes `[0..frames]` (max abs across channels).
fn read_wav_frame_peaks(
    path: &Path,
    expected_channels: u16,
    expected_fmt: SampleFormat,
) -> Vec<f32> {
    let bytes = fs::read(path).unwrap();
    assert!(bytes.len() >= 44, "WAV file {} too small", path.display());
    assert_eq!(
        &bytes[0..4],
        b"RIFF",
        "expected RIFF header in {}",
        path.display()
    );
    assert_eq!(
        &bytes[8..12],
        b"WAVE",
        "expected WAVE header in {}",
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

fn rms(values: &[f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = values.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum_sq / values.len() as f64).sqrt() as f32
}

struct ExpectedTake<'a> {
    id: &'a str,
    dir: &'a Path,
    name: &'a str,
    tracks: usize,
    paused_frames: u64,
    final_frames: u64,
    marker_frame: u64,
    marker_label: &'a str,
}

/// Verifies valid WAV/NVPK/journal artifacts across a pause/resume splice for every track.
fn verify_recorded_take(env: &StudioEnv, expected: &ExpectedTake<'_>) {
    let take_id = expected.id;
    let take_dir = expected.dir;
    let expected_name = expected.name;
    let expected_tracks = expected.tracks;
    let paused_frames = expected.paused_frames;
    let final_frames = expected.final_frames;
    let marker_frame = expected.marker_frame;
    let marker_label = expected.marker_label;
    assert!(take_dir.is_dir(), "missing take dir {}", take_dir.display());
    assert!(
        take_dir.starts_with(env.music_dir.join("Norse Voice")),
        "take dir {} outside isolated XDG_MUSIC_DIR",
        take_dir.display()
    );

    // 1. Inspect take.toml via nv_record::Journal.
    let journal = Journal::read(take_dir).unwrap();
    assert_eq!(journal.name, expected_name);
    assert_eq!(journal.state, TakeState::Complete);
    assert_eq!(journal.rate, 48_000);
    assert!(journal.stopped.is_some());
    assert_eq!(
        journal.tracks.len(),
        expected_tracks,
        "{:?}",
        journal.tracks
    );
    for t in &journal.tracks {
        assert_eq!(t.frames_written, final_frames, "{t:?}");
        assert_eq!(t.frames_flushed, final_frames, "{t:?}");
        assert_eq!(t.frames_synced, final_frames, "{t:?}");
        assert_eq!(t.final_frames, Some(final_frames), "{t:?}");
    }

    assert_eq!(journal.pauses.len(), 1, "{:?}", journal.pauses);
    assert_eq!(journal.pauses[0].at, paused_frames);
    assert_eq!(journal.pauses[0].by, PauseBy::You);
    assert_eq!(journal.pauses[0].reason, "user");
    assert!(journal.pauses[0].wall_end.is_some());

    assert!(
        journal.markers.iter().any(|m| {
            m.kind == MarkerKind::User && m.frame == marker_frame && m.label == marker_label
        }),
        "missing user marker '{marker_label}' at {marker_frame} in {:?}",
        journal.markers
    );
    assert!(
        journal
            .markers
            .iter()
            .any(|m| m.kind == MarkerKind::Pause && m.frame == paused_frames),
        "missing pause seam marker at {paused_frames} in {:?}",
        journal.markers
    );

    // Also verify IPC StudioGetTake reports Complete.
    let mut client = Client::connect_to(&env.socket(), "nv-it-take").unwrap();
    let Response::StudioTake { take } = client
        .call(&Request::StudioGetTake {
            take: take_id.to_owned(),
        })
        .unwrap()
    else {
        panic!("expected StudioTake");
    };
    assert_eq!(take.summary.state, StudioTakeState::Complete);
    assert_eq!(take.summary.frames, final_frames);

    // 2. Inspect every WAV track and .nvpk peak pyramid on disk.
    let split = paused_frames as usize;
    for track in &journal.tracks {
        let wav_path = take_dir.join(&track.file);
        assert!(wav_path.is_file(), "missing WAV {}", wav_path.display());
        let peaks = read_wav_frame_peaks(&wav_path, track.channels, track.sample_format);
        assert_eq!(
            peaks.len(),
            final_frames as usize,
            "track {} frame count mismatch",
            track.file
        );

        let before = &peaks[..split];
        let after = &peaks[split..];
        assert!(
            before.len() >= 1600,
            "too few frames before pause in {}",
            track.file
        );
        assert!(
            after.len() >= 1600,
            "too few frames after pause in {}",
            track.file
        );

        // -20 dBFS sine has peak 0.1 and RMS ~0.0707. (Mix may scale mono->stereo slightly.)
        let before_peak = before.iter().copied().fold(0.0f32, f32::max);
        let after_peak = after.iter().copied().fold(0.0f32, f32::max);
        assert!(
            before_peak > 0.04 && rms(before) > 0.02,
            "silent audio before pause in {}: peak={before_peak}, rms={}",
            track.file,
            rms(before)
        );
        assert!(
            after_peak > 0.04 && rms(after) > 0.02,
            "silent audio after pause in {}: peak={after_peak}, rms={}",
            track.file,
            rms(after)
        );

        // Continuous splice check across pause -> resume:
        // 1 kHz sine at 48 kHz has period 48 frames (1 ms). Every 24-frame (0.5 ms) window
        // spanning 240 frames before and 240 frames after the seam must carry non-zero sine energy,
        // proving zero silent glitch or gap was inserted at the splice boundary.
        let win_start = split.saturating_sub(240);
        let win_end = (split + 240).min(peaks.len());
        let (windows, _) = peaks[win_start..win_end].as_chunks::<24>();
        for (idx, sub) in windows.iter().enumerate() {
            let sub_peak = sub.iter().copied().fold(0.0f32, f32::max);
            assert!(
                sub_peak > 0.025,
                "silent glitch/gap at splice window {idx} (frames {}..{}) in {}: peak={sub_peak}",
                win_start + idx * 24,
                win_start + (idx + 1) * 24,
                track.file
            );
        }

        // Peak pyramid (.nvpk).
        let pk_path = peaks_path(take_dir, &track.file);
        assert!(pk_path.is_file(), "missing peak file {}", pk_path.display());
        let pyramid = Pyramid::read(&pk_path).unwrap();
        assert!(
            pyramid.complete,
            "peak file {} not finalized",
            pk_path.display()
        );
        assert_eq!(pyramid.rate, 48_000);
        assert_eq!(pyramid.channels, track.channels);
        assert_eq!(pyramid.frames, final_frames);
        assert!(
            pyramid.bucket_count(0) > 0
                && pyramid.levels[0].iter().any(|p| p.max > 500 && p.rms > 500),
            "empty or silent level-0 peaks in {}",
            pk_path.display()
        );
    }
}

fn run_recording_lifecycle(sim: &str, source_id: &str, title: &str, expected_tracks: usize) {
    let env = StudioEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, sim) else {
        return;
    };
    let pid = daemon.pid();

    // Baseline idle state.
    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    // 1. CLI `studio record` queues PendingConfirmation and does NOT start recording yet.
    let start_pending: PendingConfirmation = ctl_json!(
        &env,
        &["studio", "record", "--source", source_id, "--title", title]
    );
    assert_eq!(start_pending.state, PendingState::Pending);
    assert!(
        matches!(
            &start_pending.action,
            PendingAction::StartRecording {
                name: Some(n),
                sources,
                ..
            } if n == title && sources == &[source_id]
        ),
        "unexpected pending action: {:?}",
        start_pending.action
    );

    let pre_confirm_status: StudioStatus = ctl_json!(&env, &["studio", "status"]);
    assert_eq!(pre_confirm_status.state, StudioTransportState::Idle);
    assert!(pre_confirm_status.take_id.is_none());
    assert_eq!(pre_confirm_status.position_frames, 0);
    assert!(
        pre_confirm_status
            .pending
            .iter()
            .any(|p| p.id == start_pending.id && p.state == PendingState::Pending)
    );
    assert!(
        children(pid).is_empty(),
        "engine must not start before confirmation"
    );
    assert_eq!(
        fs::read_dir(env.music_dir.join("Norse Voice"))
            .unwrap()
            .count(),
        0,
        "no take directory may exist before confirmation"
    );

    // 2. Confirm start via IPC -> engine spawns and live frames accumulate.
    let (resolved_start, started_status) = confirm_pending_ipc(&daemon.socket, &start_pending.id);
    assert_eq!(resolved_start.state, PendingState::Confirmed);
    assert_eq!(started_status.state, StudioTransportState::Recording);
    assert_eq!(started_status.take_name.as_deref(), Some(title));
    let take_id = started_status.take_id.clone().expect("take_id");
    let take_dir = started_status.take_dir.clone().expect("take_dir");

    assert!(eventually(Duration::from_secs(2), || {
        children(pid)
            .iter()
            .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
    }));
    assert!(
        eventually(Duration::from_secs(3), || {
            let st: StudioStatus = ctl_json!(&env, &["studio", "status"]);
            st.state == StudioTransportState::Recording && st.position_frames >= 4800
        }),
        "live frames did not advance after confirmed start"
    );

    // 3. Add a marker via CLI `studio marker`.
    let marker: StudioMarker = ctl_json!(&env, &["studio", "marker", "--label", "Intro"]);
    assert_eq!(marker.label, "Intro");
    assert_eq!(marker.kind, StudioMarkerKind::User);
    assert!(marker.frame > 0, "marker frame must be > 0");

    // Let additional frames record after the marker before pausing.
    assert!(eventually(Duration::from_secs(3), || {
        let st: StudioStatus = ctl_json!(&env, &["studio", "status"]);
        st.position_frames >= marker.frame + 4800
    }));

    // 4. Pause via CLI `studio pause` -> verify frames stop accumulating during pause.
    let paused_status: StudioStatus = ctl_json!(&env, &["studio", "pause"]);
    assert_eq!(paused_status.state, StudioTransportState::Paused);
    assert_eq!(paused_status.paused_by, Some(PauseOrigin::You));
    assert_eq!(paused_status.pause_count, 1);
    let paused_frames = paused_status.position_frames;
    assert!(
        paused_frames > marker.frame,
        "paused_frames ({paused_frames}) must exceed marker.frame ({})",
        marker.frame
    );

    std::thread::sleep(Duration::from_millis(300));
    let paused_check: StudioStatus = ctl_json!(&env, &["studio", "status"]);
    assert_eq!(paused_check.state, StudioTransportState::Paused);
    assert_eq!(
        paused_check.position_frames, paused_frames,
        "frames must not accumulate while paused"
    );
    assert!(
        !children(pid).is_empty(),
        "engine stays open while paused so meters remain live"
    );

    // 5. CLI `studio resume` returns PendingConfirmation; confirm via IPC -> frames advance again.
    let resume_pending: PendingConfirmation = ctl_json!(&env, &["studio", "resume"]);
    assert_eq!(resume_pending.state, PendingState::Pending);
    assert!(
        matches!(
            resume_pending.action,
            PendingAction::ResumeRecording {
                mode: ResumeMode::Here,
                ..
            }
        ),
        "unexpected resume pending action: {:?}",
        resume_pending.action
    );
    let still_paused: StudioStatus = ctl_json!(&env, &["studio", "status"]);
    assert_eq!(still_paused.state, StudioTransportState::Paused);
    assert_eq!(still_paused.position_frames, paused_frames);

    let (resolved_resume, resumed_status) = confirm_pending_ipc(&daemon.socket, &resume_pending.id);
    assert_eq!(resolved_resume.state, PendingState::Confirmed);
    assert_eq!(resumed_status.state, StudioTransportState::Recording);

    assert!(
        eventually(Duration::from_secs(3), || {
            let st: StudioStatus = ctl_json!(&env, &["studio", "status"]);
            st.state == StudioTransportState::Recording
                && st.position_frames >= paused_frames + 4800
        }),
        "frames did not resume advancing after confirmed resume"
    );

    // 6. CLI `studio stop` -> Stopped state, zero engine processes or recording threads at idle.
    let pre_stop_status: StudioStatus = ctl_json!(&env, &["studio", "status"]);
    let stopped_status: StudioStatus = ctl_json!(&env, &["studio", "stop"]);
    assert_eq!(stopped_status.state, StudioTransportState::Stopped);
    let final_status: StudioStatus = ctl_json!(&env, &["studio", "status"]);
    assert_eq!(final_status.state, StudioTransportState::Stopped);
    assert!(final_status.pending.is_empty());

    assert_idle(pid, &daemon.socket, &at_rest);

    let journal_after_stop = Journal::read(&take_dir).unwrap();
    let final_frames = journal_after_stop.tracks[0].frames_written;
    assert!(
        final_frames >= pre_stop_status.position_frames,
        "final_frames ({final_frames}) < pre_stop_status ({})",
        pre_stop_status.position_frames
    );
    assert!(
        final_frames > paused_frames,
        "final_frames ({final_frames}) must exceed paused_frames ({paused_frames})"
    );

    // 7. Verify recorded artifacts on disk.
    verify_recorded_take(
        &env,
        &ExpectedTake {
            id: &take_id,
            dir: &take_dir,
            name: title,
            tracks: expected_tracks,
            paused_frames,
            final_frames,
            marker_frame: marker.frame,
            marker_label: "Intro",
        },
    );
}

#[test]
fn cli_daemon_fake_engine_recording_lifecycle_podmic() {
    run_recording_lifecycle("podmic-usb", "sim-podmic-usb", "E2E Take", 2);
}

#[test]
fn cli_daemon_fake_engine_recording_lifecycle_wireless_micro() {
    run_recording_lifecycle(
        "wireless-micro",
        "sim-wireless-micro",
        "E2E Wireless Take",
        3,
    );
}
