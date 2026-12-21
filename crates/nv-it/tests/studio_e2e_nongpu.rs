//! Non-GPU end-to-end integration tests for Wave A5 (Soundboard lifecycle, extended export
//! options + `files_planned`, and MCP non-destructive editing / `undo_assistant_edit` /
//! `StudioEditRevertAgentSince`).
//!
//! Exercises the real compiled binaries (`norse-voiced` -> `norse-voice-engine --audio-fake`,
//! `norse-voice-mcp` over stdio JSON-RPC, and GUI IPC clients) with zero real audio hardware,
//! PipeWire session, or system logind D-Bus, and verifies zero child processes and return to
//! baseline idle threads after every scenario.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_ipc::{
    AudioStatus, Client, Event, ExportConflictPolicy, ExportFrameRange, ExportJobState,
    ExportJobStatus, ExportTrackSelection, ExportWhat, Request, Response, ResumeMode,
    SoundboardStatus, StudioCaller, StudioEditOp, StudioLoudnessTarget, StudioStatus,
    StudioTransportState,
};
use serde_json::{Value as J, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const FAKE_SINE_SPEC: &str = "signal=sine,level=-20,channels=2,layout=merged";
const SAMPLE_RATE: u32 = 48_000;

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
    fn start(env: &IsolatedEnv, sim: &str) -> Option<(Self, PathBuf)> {
        let daemon_bin = binary("norse-voiced")?;
        let engine_bin = binary("norse-voice-engine")?;
        let mcp_bin = binary("norse-voice-mcp")?;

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
                return Some((daemon, mcp_bin));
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

/// Real `norse-voice-mcp` process speaking JSON-RPC over stdio pipes.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    reader: Option<JoinHandle<()>>,
    next_id: u64,
    last_write: Option<Instant>,
}

impl Mcp {
    fn start(bin: &Path, env: &IsolatedEnv) -> Self {
        let mut c = Command::new(bin);
        c.arg("--socket")
            .arg(env.socket())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        env.apply_env(&mut c);
        let mut child = c.spawn().expect("start norse-voice-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            lines,
            reader: Some(reader),
            next_id: 1,
            last_write: None,
        }
    }

    fn init(&mut self) {
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "nv-it-e2e-nongpu", "version": "0" }
            }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "norse-voice-mcp");
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    }

    fn send(&mut self, msg: &J) {
        let stdin = self.stdin.as_mut().expect("mcp stdin open");
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: J) -> J {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("no answer to {method}"));
            let msg: J = serde_json::from_str(&line).expect("stdout carries JSON only");
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: J) -> (bool, String) {
        let r = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = &r["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (result["isError"] != json!(true), text)
    }

    fn tool_json(&mut self, name: &str, arguments: J) -> J {
        let (ok, text) = self.tool(name, arguments);
        assert!(ok, "MCP tool {name} failed: {text}");
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("MCP tool {name} did not return JSON ({e}): {text}"))
    }

    /// Spaces out write calls so the 5 writes/sec general rate limit in `nv-mcp` is not tripped
    /// unintentionally.
    fn pace_write(&mut self) {
        const WRITE_SPACING: Duration = Duration::from_millis(230);
        if let Some(prev) = self.last_write {
            let elapsed = prev.elapsed();
            if elapsed < WRITE_SPACING {
                std::thread::sleep(WRITE_SPACING - elapsed);
            }
        }
        self.last_write = Some(Instant::now());
    }

    fn write_tool(&mut self, name: &str, arguments: J) -> (bool, String) {
        self.pace_write();
        self.tool(name, arguments)
    }

    fn write_json(&mut self, name: &str, arguments: J) -> J {
        self.pace_write();
        self.tool_json(name, arguments)
    }

    fn close(mut self) {
        drop(self.stdin.take());
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        let status = self.child.wait().expect("wait for norse-voice-mcp");
        assert!(
            status.success(),
            "norse-voice-mcp exited with non-zero status: {status}"
        );
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

fn audio_status_ipc(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-e2e-audio").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-e2e-studio").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn soundboard_status_ipc(socket: &Path) -> SoundboardStatus {
    let mut client = Client::connect_to(socket, "nv-it-e2e-sb").unwrap();
    match client.call(&Request::SoundboardStatus).unwrap() {
        Response::SoundboardStatus { status } => status,
        other => panic!("expected SoundboardStatus, got {other:?}"),
    }
}

fn has_worker_thread(pid: u32) -> bool {
    threads(pid).iter().any(|t| {
        WORKER_THREAD_NAMES.contains(&t.as_str())
            || t.starts_with("nv-export")
            || t.starts_with("nv-clean")
            || t.starts_with("nv-playback")
            || t.starts_with("nv-peaks-rebuil")
    })
}

fn assert_zero_at_idle(pid: u32, socket: &Path, at_rest: &[String], wait_limit: Duration) {
    assert!(
        eventually(wait_limit, || children(pid).is_empty()),
        "expected zero child processes at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(Duration::from_secs(5), || !has_worker_thread(pid)),
        "worker thread still present at idle: {:?}",
        threads(pid)
    );
    let ast = audio_status_ipc(socket);
    assert!(!ast.running, "engine still marked running: {ast:?}");
    assert!(ast.nodes.is_empty(), "active nodes remain at idle: {ast:?}");
    let sb = soundboard_status_ipc(socket);
    assert!(!sb.lease_active, "soundboard lease still active: {sb:?}");
    assert!(!sb.surface_open, "soundboard surface still open: {sb:?}");
    assert!(sb.active_pads.is_empty(), "active pads remain: {sb:?}");
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
}

fn write_tone_wav(path: &Path, duration_ms: u64, amplitude: i16) {
    let channels: u16 = 2;
    let bits: u16 = 16;
    let frames = ((u128::from(SAMPLE_RATE) * u128::from(duration_ms)) / 1_000).max(1) as u32;
    let data_bytes = frames * u32::from(channels) * u32::from(bits / 8);
    let byte_rate = SAMPLE_RATE * u32::from(channels) * u32::from(bits / 8);
    let block_align = channels * (bits / 8);

    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let sample = if amplitude == 0 {
            0i16
        } else {
            let phase = 2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / f64::from(SAMPLE_RATE);
            (phase.sin() * f64::from(amplitude)) as i16
        };
        buf.extend_from_slice(&sample.to_le_bytes());
        buf.extend_from_slice(&sample.to_le_bytes());
    }
    fs::write(path, buf).unwrap();
}

fn run_export_and_wait(
    socket: &Path,
    client: &mut Client,
    req: &Request,
) -> (ExportJobStatus, ExportJobStatus) {
    let mut events = Client::connect_to(socket, "nv-it-e2e-export-events")
        .unwrap()
        .into_events()
        .unwrap();
    let stopper = events.stopper().unwrap();
    let (tx, rx) = mpsc::channel::<Result<ExportJobStatus, String>>();
    let listener = std::thread::spawn(move || {
        loop {
            match events.next_event() {
                Ok(Some(Event::StudioExportDone { job })) => {
                    let _ = tx.send(Ok(*job));
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    let _ = tx.send(Err("event stream hit EOF before StudioExportDone".into()));
                    break;
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("event stream error: {e}")));
                    break;
                }
            }
        }
    });

    let Response::StudioExportJob { job: started } = client.call(req).unwrap() else {
        stopper.stop();
        let _ = listener.join();
        panic!("expected StudioExportJob for {req:?}");
    };

    let done = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("timed out waiting for Event::StudioExportDone")
        .unwrap_or_else(|e| panic!("StudioExportDone wait failed: {e}"));
    stopper.stop();
    let _ = listener.join();

    assert_eq!(done.job_id, started.job_id);
    assert_eq!(done.state, ExportJobState::Done, "export failed: {done:?}");

    let Response::StudioExportJob { job: polled } = client
        .call(&Request::StudioExportStatus {
            job_id: started.job_id.clone(),
        })
        .unwrap()
    else {
        panic!("expected StudioExportJob on StudioExportStatus");
    };
    assert_eq!(polled, done);
    (started, done)
}

fn verify_pcm24_wav(path: &Path) -> (u16, u64) {
    let mut reader = WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, SAMPLE_RATE, "{}", path.display());
    assert_eq!(spec.sample_format, HoundSampleFormat::Int);
    assert_eq!(spec.bits_per_sample, 24);
    let frames = u64::from(reader.duration());
    assert!(frames > 0, "empty WAV at {}", path.display());
    let peak = reader
        .samples::<i32>()
        .map(|s| (s.unwrap() as f32 / 8_388_607.0).abs())
        .fold(0.0f32, f32::max);
    assert!(
        peak > 0.01,
        "unexpectedly quiet WAV {} (peak={peak})",
        path.display()
    );
    (spec.channels, frames)
}

#[test]
fn e2e_nongpu_soundboard_full_lifecycle_and_idle() {
    let env = IsolatedEnv::new();
    let Some((daemon, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let mut gui = daemon.client("gui");
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // 1. Open soundboard surface as GUI user -> spawns playback-only engine with 0 capture nodes.
    let Response::SoundboardStatus { status: open_st } = gui
        .call(&Request::SoundboardOpenSurface {
            open: true,
            surface: Some("tab".into()),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardOpenSurface(true)");
    };
    assert!(open_st.surface_open && open_st.lease_active, "{open_st:?}");
    assert!(
        eventually(Duration::from_secs(3), || {
            children(pid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "expected norse-voice-engine child process when soundboard surface opened"
    );
    let ast_open = audio_status_ipc(&daemon.socket);
    assert!(ast_open.running, "{ast_open:?}");
    assert!(
        ast_open.nodes.is_empty(),
        "soundboard surface must open zero capture nodes: {ast_open:?}"
    );

    // 2. MCP creates a bank, configures pads, and undoes an assistant pad step.
    let bank = mcp.write_json(
        "soundboard_create_bank",
        json!({ "name": "E2E Bank", "id": "e2e-bank" }),
    );
    assert_eq!(bank["bank"]["id"], "e2e-bank");
    assert_eq!(bank["by"], "assistant");
    assert_eq!(bank["undoable"], true);

    let wav_main = env.clips_src.join("intro-loop.wav");
    write_tone_wav(&wav_main, 1_500, 8_000);
    let pad1 = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "e2e-bank",
            "pad_id": "intro-loop",
            "slot": 0,
            "label": "Intro Loop",
            "tint": "accent",
            "mode": "loop",
            "fade_in_ms": 10,
            "fade_out_ms": 20,
            "normalize": true,
            "gain_db": -2.0,
            "audio_path": wav_main,
        }),
    );
    assert_eq!(pad1["pad"]["id"], "intro-loop");
    assert_eq!(pad1["pad"]["mode"], "loop");

    // Configure a second pad and immediately undo it via `soundboard_undo`.
    let wav_temp = env.clips_src.join("temp-pad.wav");
    write_tone_wav(&wav_temp, 1_200, 6_000);
    let pad2 = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "e2e-bank",
            "pad_id": "temp-pad",
            "slot": 1,
            "label": "Temp Pad",
            "mode": "loop",
            "audio_path": wav_temp,
        }),
    );
    assert_eq!(pad2["pad"]["id"], "temp-pad");

    let undone = mcp.write_json("soundboard_undo", json!({}));
    assert_eq!(undone["by"], "assistant");
    let e2e_bank_after_undo = undone["banks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == "e2e-bank")
        .expect("e2e-bank still present");
    assert_eq!(e2e_bank_after_undo["pads"].as_array().unwrap().len(), 1);
    assert_eq!(e2e_bank_after_undo["pads"][0]["id"], "intro-loop");

    // 3. Play with `cue_only: true` via MCP, verify active pad reflects Cue only, then stop.
    let played_cue = mcp.write_json(
        "soundboard_play",
        json!({
            "bank_id": "e2e-bank",
            "pad_id": "intro-loop",
            "cue_only": true,
        }),
    );
    let cue_pads = played_cue["active_pads"].as_array().unwrap();
    assert_eq!(cue_pads.len(), 1, "{played_cue}");
    assert_eq!(cue_pads[0]["pad_id"], "intro-loop");
    assert_eq!(cue_pads[0]["cue_only"], true);
    assert_eq!(cue_pads[0]["by"], "assistant");

    let stopped_one = mcp.write_json(
        "soundboard_stop",
        json!({ "pad_id": "intro-loop", "fade_ms": 15 }),
    );
    assert!(stopped_one["active_pads"].as_array().unwrap().is_empty());

    // 4. Play two pads (with >550ms spacing for 2/s limiter), enable global Cue only via GUI,
    //    then `soundboard_stop_all` via MCP.
    std::thread::sleep(Duration::from_millis(600));
    let _ = mcp.write_json(
        "soundboard_play",
        json!({ "bank_id": "e2e-bank", "pad_id": "intro-loop", "cue_only": false }),
    );
    std::thread::sleep(Duration::from_millis(600));
    let played_two = mcp.write_json(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "test-tone" }),
    );
    assert!(
        !played_two["active_pads"].as_array().unwrap().is_empty(),
        "{played_two}"
    );

    let Response::SoundboardStatus { status: cue_global } = gui
        .call(&Request::SoundboardSetLevel {
            gain_db: None,
            mute: None,
            duck: None,
            cue_only: Some(true),
            send_to_virtual_source: None,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardSetLevel");
    };
    assert!(cue_global.cue_only);

    // Since GUI pushed a user step on the soundboard undo stack, MCP `soundboard_undo` must refuse.
    let (ok, undo_err) = mcp.write_tool("soundboard_undo", json!({}));
    assert!(
        !ok,
        "soundboard_undo must refuse when top step belongs to user: {undo_err}"
    );

    let stopped_all = mcp.write_json("soundboard_stop_all", json!({ "fade_ms": 10 }));
    assert!(stopped_all["active_pads"].as_array().unwrap().is_empty());

    // 5. Close soundboard surface -> 5 s idle teardown shuts down norse-voice-engine cleanly.
    let Response::SoundboardStatus { status: closed } = gui
        .call(&Request::SoundboardOpenSurface {
            open: false,
            surface: Some("tab".into()),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardOpenSurface(false)");
    };
    assert!(!closed.surface_open);

    drop(gui);
    mcp.close();
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_millis(7_500));
}

#[test]
fn e2e_nongpu_export_with_extended_options_and_files_planned() {
    let env = IsolatedEnv::new();
    let Some((daemon, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    // 1. Record a short real take with a pause seam in the middle so `split_at_pauses` has 2 parts.
    let mut gui = daemon.client("gui");
    let Response::StudioTransport { status: started } = gui
        .call(&Request::StudioStart {
            name: Some("Extended Export E2E".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioStart");
    };
    assert_eq!(started.state, StudioTransportState::Recording);
    let take_id = started.take_id.expect("take_id");

    assert!(
        eventually(Duration::from_secs(6), || {
            let st = studio_status_ipc(&daemon.socket);
            st.state == StudioTransportState::Recording && st.position_frames >= 36_000
        }),
        "first segment did not reach 36,000 frames"
    );

    let Response::StudioTransport { status: paused } = gui
        .call(&Request::StudioPause {
            by: StudioCaller::User,
            reason: Some("chapter-seam".into()),
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioPause");
    };
    assert_eq!(paused.state, StudioTransportState::Paused);
    let pause_frame = paused.position_frames;

    let Response::StudioTransport { status: resumed } = gui
        .call(&Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioResume");
    };
    assert_eq!(resumed.state, StudioTransportState::Recording);

    assert!(
        eventually(Duration::from_secs(6), || {
            let st = studio_status_ipc(&daemon.socket);
            st.state == StudioTransportState::Recording
                && st.position_frames >= pause_frame + 48_000
        }),
        "second segment did not advance 48,000 frames after resume"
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
    let total_frames = stopped.position_frames;
    assert!(total_frames >= pause_frame + 48_000);

    // 2. Verify `Replace` is refused for both MCP tool `export_take` and IPC `StudioCaller::Agent`.
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();
    let (ok_mcp_replace, mcp_replace_err) = mcp.write_tool(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "conflict": "replace",
        }),
    );
    assert!(
        !ok_mcp_replace,
        "MCP export_take with conflict=replace must be refused: {mcp_replace_err}"
    );
    mcp.close();

    let agent_replace = gui
        .call(&Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: None,
            edited: true,
            by: StudioCaller::Agent,
            base_name: Some("AgentShouldFail".into()),
            conflict: Some(ExportConflictPolicy::Replace),
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        })
        .unwrap();
    assert!(
        matches!(agent_replace, Response::Error { .. }),
        "IPC StudioCaller::Agent with conflict=Replace must fail: {agent_replace:?}"
    );

    let out_dir = env.temp.0.join("exports-a5");
    fs::create_dir_all(&out_dir).unwrap();

    // 3. Export with `base_name`, `conflict: KeepBoth`, `tracks: Sum`, `range`, and
    //    `loudness_override` (-14 LUFS). Verify `files_planned` matches produced file.
    let (sum_started, sum_done) = run_export_and_wait(
        &daemon.socket,
        &mut gui,
        &Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(out_dir.clone()),
            edited: true,
            by: StudioCaller::User,
            base_name: Some("Custom Sum".into()),
            conflict: Some(ExportConflictPolicy::KeepBoth),
            tracks: Some(ExportTrackSelection::Sum(Vec::new())),
            range: Some(ExportFrameRange {
                from_frame: 0,
                to_frame: 48_000,
            }),
            split_at_pauses: false,
            loudness_override: Some(StudioLoudnessTarget::Lufs {
                integrated_lufs: -14.0,
                mono_lufs: Some(-14.0),
                tolerance_lu: 0.5,
                true_peak_max_db: -1.0,
            }),
            chapter_timestamps: false,
            enhanced: false,
        },
    );
    assert_eq!(sum_started.files_planned.len(), 1);
    assert_eq!(
        sum_started.files_planned[0].file_name().unwrap().to_str(),
        Some("Custom Sum.wav")
    );
    assert_eq!(sum_done.files.len(), 1);
    assert_eq!(sum_done.files[0].path, sum_started.files_planned[0]);
    assert_eq!(sum_done.files[0].frames, 48_000);
    let loudness = sum_done.files[0].loudness.expect("loudness report");
    assert!((loudness.target_lufs + 14.0).abs() < 1e-6, "{loudness:?}");
    let (_, sum_wav_frames) = verify_pcm24_wav(&sum_done.files[0].path);
    assert_eq!(sum_wav_frames, 48_000);

    // 4. `conflict: KeepBoth` on the same `base_name` plans & writes `"Custom Sum (2).wav"`.
    let (keep_started, keep_done) = run_export_and_wait(
        &daemon.socket,
        &mut gui,
        &Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(out_dir.clone()),
            edited: true,
            by: StudioCaller::User,
            base_name: Some("Custom Sum".into()),
            conflict: Some(ExportConflictPolicy::KeepBoth),
            tracks: Some(ExportTrackSelection::Sum(Vec::new())),
            range: Some(ExportFrameRange {
                from_frame: 0,
                to_frame: 24_000,
            }),
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        },
    );
    assert_eq!(keep_started.files_planned.len(), 1);
    assert_eq!(
        keep_started.files_planned[0].file_name().unwrap().to_str(),
        Some("Custom Sum (2).wav")
    );
    assert_eq!(keep_done.files.len(), 1);
    assert_eq!(keep_done.files[0].path, keep_started.files_planned[0]);
    assert_eq!(keep_done.files[0].frames, 24_000);
    assert!(sum_done.files[0].path.is_file());
    assert!(keep_done.files[0].path.is_file());

    // 5. `conflict: Replace` as User overwrites `"Custom Sum.wav"` cleanly.
    let (rep_started, rep_done) = run_export_and_wait(
        &daemon.socket,
        &mut gui,
        &Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(out_dir.clone()),
            edited: true,
            by: StudioCaller::User,
            base_name: Some("Custom Sum".into()),
            conflict: Some(ExportConflictPolicy::Replace),
            tracks: Some(ExportTrackSelection::Sum(Vec::new())),
            range: Some(ExportFrameRange {
                from_frame: 0,
                to_frame: 36_000,
            }),
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        },
    );
    assert_eq!(rep_started.files_planned, sum_started.files_planned);
    assert_eq!(rep_done.files.len(), 1);
    assert_eq!(rep_done.files[0].path, rep_started.files_planned[0]);
    assert_eq!(rep_done.files[0].frames, 36_000);
    let (_, rep_wav_frames) = verify_pcm24_wav(&rep_done.files[0].path);
    assert_eq!(rep_wav_frames, 36_000);

    // 6. `tracks: PerTrack` + `split_at_pauses: true` exports 2 tracks x 2 pause segments = 4 files,
    //    matching `files_planned` 1-for-1.
    let (split_started, split_done) = run_export_and_wait(
        &daemon.socket,
        &mut gui,
        &Request::StudioExportStart {
            take: take_id,
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(out_dir),
            edited: true,
            by: StudioCaller::User,
            base_name: Some("Split Take".into()),
            conflict: Some(ExportConflictPolicy::KeepBoth),
            tracks: Some(ExportTrackSelection::PerTrack(Vec::new())),
            range: None,
            split_at_pauses: true,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        },
    );
    assert_eq!(
        split_started.files_planned.len(),
        4,
        "expected 2 tracks x 2 pause segments: {split_started:?}"
    );
    assert_eq!(split_done.files.len(), 4);
    for (planned_path, produced) in split_started
        .files_planned
        .iter()
        .zip(split_done.files.iter())
    {
        assert_eq!(&produced.path, planned_path);
        assert!(produced.path.is_file());
        verify_pcm24_wav(&produced.path);
    }

    drop(gui);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));
}

#[test]
fn e2e_nongpu_mcp_editing_cut_undo_and_revert_agent_since() {
    let env = IsolatedEnv::new();
    let Some((daemon, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    // 1. Record a >= 3.0 s (144,000 frame) take and stop cleanly.
    let mut gui = daemon.client("gui");
    let Response::StudioTransport { status: started } = gui
        .call(&Request::StudioStart {
            name: Some("Edit Revert E2E".into()),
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
        eventually(Duration::from_secs(8), || {
            let st = studio_status_ipc(&daemon.socket);
            st.state == StudioTransportState::Recording && st.position_frames >= 144_000
        }),
        "take did not reach 144,000 frames"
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
    let raw_frames = stopped.position_frames;
    drop(gui);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let mut gui = daemon.client("gui");
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // 2. Apply User cut #1 [0, 12_000) -> MCP `undo_assistant_edit` MUST refuse the user step.
    let Response::StudioEditApplied {
        applied: user_1, ..
    } = gui
        .call(&Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: 0,
                to: 12_000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "User cut 1".into(),
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied for user cut 1");
    };
    assert_eq!(user_1.version, 1);
    assert_eq!(user_1.by, StudioCaller::User);
    assert_eq!(user_1.edited_frames, raw_frames - 12_000);

    let (ok_undo_user, undo_user_err) =
        mcp.write_tool("undo_assistant_edit", json!({ "take": take_id }));
    assert!(
        !ok_undo_user,
        "undo_assistant_edit must refuse when top step is user's: {undo_user_err}"
    );
    assert!(undo_user_err.contains("person"), "{undo_user_err}");

    // 3. Apply two MCP `cut` edits, then verify `undo_assistant_edit` reverts only the top
    //    assistant step at a time and stops at the user boundary.
    let cut_a = mcp.write_json(
        "cut",
        json!({
            "take": take_id,
            "from_frame": 24_000,
            "to_frame": 36_000,
            "why": "retake",
            "expect_version": 1,
        }),
    );
    assert_eq!(cut_a["version"], 2);
    assert_eq!(cut_a["by"], "assistant");
    assert_eq!(cut_a["edited_frames"], raw_frames - 24_000);

    let cut_b = mcp.write_json(
        "cut",
        json!({
            "take": take_id,
            "from_frame": 48_000,
            "to_frame": 60_000,
            "why": "pace",
            "expect_version": 2,
        }),
    );
    assert_eq!(cut_b["version"], 3);
    assert_eq!(cut_b["edited_frames"], raw_frames - 36_000);

    let undone_top = mcp.write_json(
        "undo_assistant_edit",
        json!({ "take": take_id, "expect_version": 3 }),
    );
    assert_eq!(undone_top["version"], 4);
    assert_eq!(undone_top["edited_frames"], raw_frames - 24_000);

    let undone_second = mcp.write_json(
        "undo_assistant_edit",
        json!({ "take": take_id, "expect_version": 4 }),
    );
    assert_eq!(undone_second["version"], 5);
    assert_eq!(undone_second["edited_frames"], raw_frames - 12_000);

    let (ok_at_boundary, boundary_err) =
        mcp.write_tool("undo_assistant_edit", json!({ "take": take_id }));
    assert!(
        !ok_at_boundary,
        "undo_assistant_edit must stop at user step: {boundary_err}"
    );
    assert!(boundary_err.contains("person"), "{boundary_err}");

    // 4. Interleave MCP edit -> User edit #2 -> MCP `edit_batch`, then trigger GUI
    //    `Request::StudioEditRevertAgentSince` and confirm both user edits survive while all
    //    assistant steps from `since_step` onwards revert cleanly.
    let agent_anchor = mcp.write_json(
        "cut",
        json!({
            "take": take_id,
            "from_frame": 60_000,
            "to_frame": 72_000,
            "why": "silence-agent",
            "expect_version": 5,
        }),
    );
    assert_eq!(agent_anchor["version"], 6);
    let since_step = agent_anchor["step"].as_u64().expect("anchor step id");

    let Response::StudioEditApplied {
        applied: user_2, ..
    } = gui
        .call(&Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: 84_000,
                to: 96_000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "User cut 2".into(),
            expect_version: Some(6),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied for user cut 2");
    };
    assert_eq!(user_2.version, 7);
    assert_eq!(user_2.edited_frames, raw_frames - 36_000);

    let batch = mcp.write_json(
        "edit_batch",
        json!({
            "take": take_id,
            "label": "Agent batch cleanup",
            "expect_version": 7,
            "ops": [
                { "op": "cut", "from_frame": 108_000, "to_frame": 114_000, "why": "pace" },
                { "op": "cut", "from_frame": 120_000, "to_frame": 126_000, "why": "pace" },
                { "op": "split_part", "at_frame": 96_000, "name": "AgentPart" }
            ]
        }),
    );
    assert_eq!(batch["version"], 8);
    assert_eq!(batch["by"], "assistant");
    assert_eq!(batch["edited_frames"], raw_frames - 48_000);

    let Response::StudioEditApplied {
        applied: reverted, ..
    } = gui
        .call(&Request::StudioEditRevertAgentSince {
            take: take_id.clone(),
            since_step,
            expect_version: Some(8),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied on StudioEditRevertAgentSince");
    };
    assert_eq!(reverted.by, StudioCaller::User);
    assert_eq!(reverted.version, 9);
    // Only the two 12,000-frame user cuts ([0, 12_000) and [84_000, 96_000)) remain.
    assert_eq!(reverted.edited_frames, raw_frames - 24_000);

    let take_after = mcp.tool_json("get_take", json!({ "take": take_id }));
    assert_eq!(take_after["summary"]["edited_frames"], raw_frames - 24_000);
    let cuts = take_after["edits"]["cuts"].as_array().unwrap();
    assert_eq!(
        cuts.len(),
        2,
        "expected only 2 user cuts left: {take_after}"
    );
    assert_eq!(cuts[0]["from"], 0);
    assert_eq!(cuts[0]["to"], 12_000);
    assert_eq!(cuts[0]["by"], "you");
    assert_eq!(cuts[1]["from"], 84_000);
    assert_eq!(cuts[1]["to"], 96_000);
    assert_eq!(cuts[1]["by"], "you");
    assert!(take_after["edits"]["parts"].as_array().unwrap().is_empty());

    drop(gui);
    mcp.close();
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));
}
