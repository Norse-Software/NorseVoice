//! End-to-end Wave A15 DSP & dual-monitoring integration tests exercising the real compiled
//! binaries (`norse-voiced` -> `norse-voice-engine --audio-fake`) with zero real audio hardware,
//! PipeWire session, or system logind D-Bus.
//!
//! 1. Voice presets (`Off`, `Podcast host`, `YouTube narration`) applied through `norse-voiced`
//!    match `nv_dsp::Chain` alone sample-for-sample in the recorded `Mix.wav` and reconstruct the
//!    exact same `ChainSettings`, latency, and unit-impulse response.
//! 2. Dual-monitoring prevention & read-only `monitor.direct` warning on `sim-podmic-usb`:
//!    software listening warns without mutating hardware `monitor.direct`, clears when either side
//!    turns off, and `StudioPlay` / `StudioScrub` automatically mute live monitoring.
//! 3. Zero idle engine/worker processes or threads remain at rest and `SIGTERM` exits cleanly.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_dsp::{Chain, ChainSettings, GainPan, Limiter, LimiterParams, Preset, Stage, StageId};
use nv_ipc::{
    AudioStatus, Client, Event, Events, MixerChannelState, MonitorMode, PlaybackStatus, Request,
    Response, StudioCaller, StudioStatus, StudioTransportState,
};
use serde_json::json;
use std::f64::consts::TAU;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SAMPLE_RATE: u32 = 48_000;
const FAKE_TICK_FRAMES: usize = 1600;
const FAKE_SINE_LEFT_SPEC: &str = "signal=sine,hz=1000,level=-20,channels=2,layout=left";
const FAKE_SINE_MERGED_SPEC: &str = "signal=sine,hz=1000,level=-20,channels=2,layout=merged";

const WORKER_THREAD_NAMES: &[&str] = &[
    "nv-engine",
    "nv-record",
    "nv-sleep",
    "nv-sb-idle",
    "nv-loopback",
    "nv-loopback-wait",
];

/// Child processes of `pid` (including zombies, so unreaped processes are caught).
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

fn signal_pid(pid: u32, sig: &str) {
    let status = Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .expect("invoke kill");
    assert!(status.success(), "kill {sig} {pid} failed: {status}");
}

struct IsolatedEnv {
    temp: Temp,
    data_dir: PathBuf,
    music_dir: PathBuf,
}

impl IsolatedEnv {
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
    fn start(env: &IsolatedEnv, sim: &str, fake_spec: &str) -> Option<Self> {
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
            .arg(fake_spec)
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

    fn client(&self, name: &str) -> Client {
        Client::connect_to(&self.socket, name).unwrap()
    }

    fn stop_cleanly(mut self) {
        let pid = self.child.id();
        signal_pid(pid, "-TERM");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "norse-voiced did not exit cleanly on SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            status.success(),
            "norse-voiced exited with non-zero status on SIGTERM: {status}"
        );
        assert!(
            !self.socket.exists(),
            "daemon socket file left behind after SIGTERM: {}",
            self.socket.display()
        );
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a15-studio").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn audio_status_ipc(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a15-audio").unwrap();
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
            .any(|t| WORKER_THREAD_NAMES.contains(&t.as_str())),
        "engine/worker thread still present at idle: {:?}",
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

fn read_pcm24_mono_wav(path: &Path) -> Vec<f32> {
    let mut reader = WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, SAMPLE_RATE, "rate in {}", path.display());
    assert_eq!(spec.channels, 1, "channels in {}", path.display());
    assert_eq!(
        spec.sample_format,
        HoundSampleFormat::Int,
        "format in {}",
        path.display()
    );
    assert_eq!(spec.bits_per_sample, 24, "bits in {}", path.display());
    reader
        .samples::<i32>()
        .map(|s| s.unwrap() as f32 / 8_388_607.0)
        .collect()
}

fn read_float32_stereo_wav(path: &Path) -> Vec<f32> {
    let mut reader = WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, SAMPLE_RATE, "rate in {}", path.display());
    assert_eq!(spec.channels, 2, "channels in {}", path.display());
    assert_eq!(
        spec.sample_format,
        HoundSampleFormat::Float,
        "format in {}",
        path.display()
    );
    assert_eq!(spec.bits_per_sample, 32, "bits in {}", path.display());
    reader.samples::<f32>().map(|s| s.unwrap()).collect()
}

fn fake_sine_sample(n: usize) -> f32 {
    let t = n as f64 / f64::from(SAMPLE_RATE);
    (10f64.powf(-20.0 / 20.0) * (TAU * 1000.0 * t).sin()) as f32
}

/// Reconstructs `ChainSettings` from the `MixerParam` list returned by `StudioMixerGet`.
fn chain_settings_from_mixer_channel(ch: &MixerChannelState) -> ChainSettings {
    let mut settings = ChainSettings::bypass_all();
    for p in &ch.params {
        if let Some(stage_name) = p.id.strip_suffix(".enabled") {
            let stage = StageId::from_name(stage_name)
                .unwrap_or_else(|| panic!("unknown stage in mixer params: {stage_name}"));
            settings.set_enabled(stage, p.value >= 0.5);
        } else {
            settings
                .set(&p.id, p.value)
                .unwrap_or_else(|e| panic!("failed setting {}={}: {e}", p.id, p.value));
        }
    }
    settings
}

/// Verifies unit-impulse response matches `nv_dsp::Chain` alone bit-for-bit and has a single
/// clean peak at `chain.latency()` with no secondary echo peaks.
fn assert_impulse_matches_nv_dsp(preset: Preset, daemon_settings: &ChainSettings) {
    nv_dsp::prepare_audio_thread();
    let mut direct_chain = Chain::new(SAMPLE_RATE, &preset.settings());
    let mut daemon_chain = Chain::new(SAMPLE_RATE, daemon_settings);
    let lat = direct_chain.latency();
    assert_eq!(
        daemon_chain.latency(),
        lat,
        "{}: daemon reconstructed latency mismatch",
        preset.name()
    );

    let mut x = vec![0.0f32; 16_384];
    let imp_pos = 4_800;
    x[imp_pos] = 0.25;

    let mut y_direct = x.clone();
    let mut y_daemon = x;
    for blk in y_direct.chunks_mut(256) {
        direct_chain.process(blk);
    }
    for blk in y_daemon.chunks_mut(256) {
        daemon_chain.process(blk);
    }

    for (i, (&a, &b)) in y_direct.iter().zip(&y_daemon).enumerate() {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "{}: impulse response sample {i} differs ({a} vs {b})",
            preset.name()
        );
    }

    let (peak_idx, &peak_val) = y_daemon
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap();
    assert_eq!(
        peak_idx - imp_pos,
        lat,
        "{}: impulse peak delay {} != latency {lat}",
        preset.name(),
        peak_idx - imp_pos
    );
    let max_far_before = y_daemon[..peak_idx.saturating_sub(16)]
        .iter()
        .map(|v| v.abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_far_before <= peak_val.abs() * 0.005,
        "{}: unexpected pre-echo {max_far_before} vs {peak_val}",
        preset.name()
    );
    let max_far_after = y_daemon[(peak_idx + 960).min(y_daemon.len())..]
        .iter()
        .map(|v| v.abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_far_after <= peak_val.abs() * 0.005,
        "{}: unexpected secondary echo {max_far_after} vs {peak_val}",
        preset.name()
    );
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
fn preset_through_real_daemon_matches_nv_dsp_chain_and_impulse_response() {
    let env = IsolatedEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "wireless-micro", FAKE_SINE_LEFT_SPEC) else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    for preset in [Preset::Off, Preset::PodcastHost, Preset::YoutubeNarration] {
        let mut gui = daemon.client("nv-it-a15-dsp");
        // 1. Apply preset via real norse-voiced IPC and check mixer state + impulse response.
        let Response::StudioMixerState { state } = gui
            .call(&Request::StudioApplyVoicePreset {
                channel: "sim-wireless-micro".into(),
                preset: preset.id().into(),
                by: StudioCaller::User,
            })
            .unwrap()
        else {
            panic!("expected StudioMixerState for {}", preset.name());
        };
        let ch = state
            .channels
            .iter()
            .find(|c| c.channel == "sim-wireless-micro")
            .expect("sim-wireless-micro mixer strip");
        assert_eq!(ch.preset.as_deref(), Some(preset.id()));
        assert!(ch.software_processing_allowed);

        let expected_chain = Chain::new(SAMPLE_RATE, &preset.settings());
        assert!(
            (ch.latency_ms - expected_chain.latency_ms()).abs() < 1e-4,
            "{}: mixer latency {} != expected {}",
            preset.name(),
            ch.latency_ms,
            expected_chain.latency_ms()
        );

        let daemon_settings = chain_settings_from_mixer_channel(ch);
        assert_impulse_matches_nv_dsp(preset, &daemon_settings);

        // 2. Record >= 0.7 s through real norse-voiced -> norse-voice-engine --audio-fake.
        let Response::StudioTransport { status: started } = gui
            .call(&Request::StudioStart {
                name: Some(format!("A15 {}", preset.name())),
                sources: vec!["sim-wireless-micro".into()],
                count_in_secs: None,
                by: StudioCaller::User,
                confirm_token: None,
            })
            .unwrap()
        else {
            panic!("expected StudioTransport from StudioStart");
        };
        assert_eq!(started.state, StudioTransportState::Recording);
        let take_dir = started.take_dir.expect("take_dir");

        assert!(
            eventually(Duration::from_secs(6), || {
                let st = studio_status_ipc(&daemon.socket);
                st.state == StudioTransportState::Recording && st.position_frames >= 33_600
            }),
            "{}: recording did not advance to 33,600 frames",
            preset.name()
        );

        let Response::StudioTransport { status: stopped } = gui
            .call(&Request::StudioStop {
                by: StudioCaller::User,
            })
            .unwrap()
        else {
            panic!("expected StudioTransport from StudioStop");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        drop(gui);
        assert_idle(pid, &daemon.socket, &at_rest);

        // 3. Compare Mix.wav produced by norse-voice-engine against nv_dsp::Chain alone
        //    (plus GainPan + Limiter matching EngineRecorder's mix bus).
        let journal = nv_record::Journal::read(&take_dir).unwrap();
        let tx1_file = journal
            .tracks
            .iter()
            .find(|t| t.name == "TX1")
            .map(|t| t.file.as_str())
            .expect("TX1 track in take.toml");
        let mix_file = journal
            .tracks
            .iter()
            .find(|t| t.name == "Mix")
            .map(|t| t.file.as_str())
            .expect("Mix track in take.toml");
        let raw_tx1 = read_pcm24_mono_wav(&take_dir.join(tx1_file));
        let mix_stereo = read_float32_stereo_wav(&take_dir.join(mix_file));
        let mix_frames = mix_stereo.len() / 2;
        assert_eq!(raw_tx1.len(), mix_frames);
        assert!(mix_frames >= 33_600, "unexpected short take: {mix_frames}");

        // Every recorded track is equally late, whatever is switched on: as late as the longest
        // chain can be. So the raw track is the source `lag` late, and the chain is padded to it.
        let mut chain = Chain::new(SAMPLE_RATE, &preset.settings());
        let lag = chain.max_latency();
        let pad = lag - chain.latency();

        // Find exact tick offset where RecorderTap attached in FakeCapture (usually tick 1 = 1600).
        let late = |at: usize| at.checked_sub(lag).map_or(0.0, fake_sine_sample);
        let n_start = (0..=8)
            .map(|k| k * FAKE_TICK_FRAMES)
            .find(|&offset| (0..2 * lag).all(|i| (raw_tx1[i] - late(offset + i)).abs() < 2e-6))
            .unwrap_or_else(|| {
                let first = raw_tx1.iter().position(|s| *s != 0.0);
                panic!(
                    "{}: TX1.wav is not the source {lag} late (sound from {first:?})",
                    preset.name()
                )
            });

        nv_dsp::prepare_audio_thread();
        let mut full_input: Vec<f32> = (0..n_start + mix_frames).map(fake_sine_sample).collect();
        for chunk in full_input.chunks_mut(1024) {
            chain.process(chunk);
        }

        let mut padded = vec![0.0; pad];
        padded.append(&mut full_input);
        let mut expected_mix = vec![0.0f32; mix_frames * 2];
        let mut panner = GainPan::new(SAMPLE_RATE, 0.0, 0.0);
        panner.mix_into(&padded[n_start..n_start + mix_frames], &mut expected_mix);
        let mut limiter = Limiter::new(SAMPLE_RATE, 2, LimiterParams::default());
        limiter.process(&mut expected_mix);

        let max_diff = mix_stereo
            .iter()
            .zip(&expected_mix)
            .map(|(&a, &b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_diff < 1e-6,
            "{}: daemon Mix.wav diverged from nv_dsp::Chain alone (max_diff={max_diff:.3e})",
            preset.name()
        );
    }

    assert_idle(pid, &daemon.socket, &at_rest);
    daemon.stop_cleanly();
}

fn device_direct_monitor(client: &mut Client, device: &str) -> bool {
    let Response::State { params, .. } = client
        .call(&Request::State {
            device: device.to_owned(),
        })
        .unwrap()
    else {
        panic!("expected Response::State for {device}");
    };
    let p = params
        .iter()
        .find(|p| p.id == "monitor.direct")
        .unwrap_or_else(|| panic!("missing monitor.direct on {device}"));
    serde_json::to_value(p.value)
        .unwrap()
        .as_bool()
        .expect("monitor.direct value must be a bool")
}

fn set_direct_monitor(client: &mut Client, device: &str, on: bool) -> bool {
    let value = serde_json::from_value(json!(on)).unwrap();
    let Response::Set { value } = client
        .call(&Request::Set {
            device: device.to_owned(),
            param: "monitor.direct".into(),
            value,
        })
        .unwrap()
    else {
        panic!("expected Response::Set for {device}");
    };
    serde_json::to_value(value)
        .unwrap()
        .as_bool()
        .expect("Set(monitor.direct) must return a bool")
}

#[test]
fn dual_monitor_warning_and_playback_auto_mute_end_to_end() {
    let env = IsolatedEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb", FAKE_SINE_MERGED_SPEC) else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    let mut gui = daemon.client("nv-it-a15-monitor");

    // 1. Simulated PodMic USB defaults to hardware monitor.direct = true.
    assert!(
        device_direct_monitor(&mut gui, "sim-podmic-usb"),
        "expected sim-podmic-usb monitor.direct to default to true"
    );

    // Record a short take so StudioPlay and StudioScrub can be exercised later.
    let Response::StudioTransport { status: started } = gui
        .call(&Request::StudioStart {
            name: Some("A15 Monitor E2E".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioStart");
    };
    let take_id = started.take_id.expect("take_id");
    assert!(
        eventually(Duration::from_secs(5), || {
            let st = studio_status_ipc(&daemon.socket);
            st.state == StudioTransportState::Recording && st.position_frames >= 24_000
        }),
        "take did not reach 24,000 frames"
    );
    let Response::StudioTransport { status: stopped } = gui
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioStop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);
    drop(gui);
    assert_idle(pid, &daemon.socket, &at_rest);

    let mut gui = daemon.client("nv-it-a15-monitor");

    // 2. Open event subscriber and meter stream (spawns norse-voice-engine --audio-fake).
    let mut events = daemon.client("nv-it-a15-events").into_events().unwrap();
    let meters = daemon
        .client("nv-it-a15-meters")
        .into_meters("sim-podmic-usb", vec![])
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || {
            children(pid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "expected norse-voice-engine while meter stream is open"
    );

    // 3. Turn on software listening while monitor.direct is true -> dual-monitor warning emitted,
    //    and hardware monitor.direct remains untouched (true).
    let Response::MonitorStatus { status: mon_on } = gui
        .call(&Request::MonitorSet {
            device: "sim-podmic-usb".into(),
            enabled: true,
            mode: MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: true,
            sink: None,
            lower_delay: false,
        })
        .unwrap()
    else {
        panic!("expected MonitorStatus");
    };
    assert!(mon_on.enabled, "{mon_on:?}");
    assert!(
        mon_on
            .warnings
            .iter()
            .any(|w| w.contains("Direct monitoring")),
        "expected dual-monitor warning in {mon_on:?}"
    );
    assert!(
        device_direct_monitor(&mut gui, "sim-podmic-usb"),
        "software listening must never mutate hardware monitor.direct"
    );

    // 4. Turning off monitor.direct clears the warning and emits Event::MonitorStatus.
    assert!(!set_direct_monitor(&mut gui, "sim-podmic-usb", false));
    let cleared_ev = next_matching_event(&mut events, Duration::from_secs(3), |ev| match ev {
        Event::MonitorStatus { status }
            if status.device == "sim-podmic-usb"
                && status.enabled
                && !status
                    .warnings
                    .iter()
                    .any(|w| w.contains("Direct monitoring")) =>
        {
            Some(*status)
        }
        _ => None,
    });
    assert!(
        cleared_ev.is_some(),
        "expected Event::MonitorStatus clearing dual-monitor warning"
    );

    // 5. Restoring monitor.direct brings back the warning; turning software listening off clears it.
    assert!(set_direct_monitor(&mut gui, "sim-podmic-usb", true));
    let restored_ev = next_matching_event(&mut events, Duration::from_secs(3), |ev| match ev {
        Event::MonitorStatus { status }
            if status.device == "sim-podmic-usb"
                && status.enabled
                && status
                    .warnings
                    .iter()
                    .any(|w| w.contains("Direct monitoring")) =>
        {
            Some(*status)
        }
        _ => None,
    });
    assert!(
        restored_ev.is_some(),
        "expected Event::MonitorStatus restoring dual-monitor warning"
    );

    let Response::MonitorStatus { status: mon_off } = gui
        .call(&Request::MonitorSet {
            device: "sim-podmic-usb".into(),
            enabled: false,
            mode: MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: true,
            sink: None,
            lower_delay: false,
        })
        .unwrap()
    else {
        panic!("expected MonitorStatus on disable");
    };
    assert!(!mon_off.enabled);
    assert!(
        !mon_off
            .warnings
            .iter()
            .any(|w| w.contains("Direct monitoring")),
        "warning must clear when software listening turns off: {mon_off:?}"
    );

    // 6. Starting take playback (StudioPlay) automatically stops live monitoring.
    let Response::MonitorStatus { status: mon_re_on } = gui
        .call(&Request::MonitorSet {
            device: "sim-podmic-usb".into(),
            enabled: true,
            mode: MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: true,
            sink: None,
            lower_delay: false,
        })
        .unwrap()
    else {
        panic!("expected MonitorStatus");
    };
    assert!(mon_re_on.enabled);

    let Response::PlaybackState { state: pb_play } = gui
        .call(&Request::StudioPlay {
            take: take_id.clone(),
            from_frame: None,
            to_frame: None,
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState from StudioPlay");
    };
    assert_eq!(pb_play.state, PlaybackStatus::Playing);

    let muted_on_play = next_matching_event(&mut events, Duration::from_secs(3), |ev| match ev {
        Event::MonitorStatus { status } if status.device == "sim-podmic-usb" && !status.enabled => {
            Some(*status)
        }
        _ => None,
    });
    assert!(
        muted_on_play.is_some(),
        "StudioPlay must automatically stop live monitoring (MonitorStatus.enabled == false)"
    );
    let ast_after_play = audio_status_ipc(&daemon.socket);
    assert!(
        ast_after_play
            .monitors
            .iter()
            .any(|m| m.device == "sim-podmic-usb" && !m.enabled),
        "AudioStatus still shows live monitoring enabled after StudioPlay: {ast_after_play:?}"
    );
    let _ = gui.call(&Request::StudioPlayStop).unwrap();

    // 7. Starting timeline scrubbing (StudioScrub) also automatically stops live monitoring.
    let Response::MonitorStatus {
        status: mon_before_scrub,
    } = gui
        .call(&Request::MonitorSet {
            device: "sim-podmic-usb".into(),
            enabled: true,
            mode: MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: true,
            sink: None,
            lower_delay: false,
        })
        .unwrap()
    else {
        panic!("expected MonitorStatus");
    };
    assert!(mon_before_scrub.enabled);

    let Response::PlaybackState { state: pb_scrub } = gui
        .call(&Request::StudioScrub {
            take: take_id,
            frame: 4_800,
            speed: 1.0,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState from StudioScrub");
    };
    assert_eq!(pb_scrub.state, PlaybackStatus::Playing);

    let muted_on_scrub = next_matching_event(&mut events, Duration::from_secs(3), |ev| match ev {
        Event::MonitorStatus { status } if status.device == "sim-podmic-usb" && !status.enabled => {
            Some(*status)
        }
        _ => None,
    });
    assert!(
        muted_on_scrub.is_some(),
        "StudioScrub must automatically stop live monitoring (MonitorStatus.enabled == false)"
    );
    let _ = gui.call(&Request::StudioPlayStop).unwrap();

    // 8. Close meter stream, subscriber, and client -> zero processes/threads at idle, clean SIGTERM exit.
    drop(meters);
    drop(events);
    drop(gui);
    assert_idle(pid, &daemon.socket, &at_rest);
    daemon.stop_cleanly();
}
