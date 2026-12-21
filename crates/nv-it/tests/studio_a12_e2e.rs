//! End-to-end Wave A12 integration tests exercising the real compiled binaries:
//! `norse-voice-mcp` (stdio JSON-RPC) -> `norse-voiced` -> `norse-voice-engine --audio-fake` +
//! `norse-voice-enhance` (`NV_PROCESSING_FAKE=1`, `NV_PROCESSING_IDLE_SECS=1`).
//!
//! Covers:
//! 1. Chapters lifecycle (`add_chapter`, `rename_chapter`, `move_chapter`, `list_chapters`,
//!    `remove_chapter`, `undo_assistant_edit`, edit guards), per-chapter export in WAV/MP3,
//!    YouTube-ready `<name> - chapters.txt`, and embedded ID3v2 (`CTOC` + `CHAP`) / M4A chapter
//!    metadata.
//! 2. Play/Pause/Stop & Playback Sync via daemon + `--audio-fake`: edited-time playback from
//!    playhead & selection, monotonic frame advance (`rate` & frame accuracy, no backwards jitter),
//!    and clean idle teardown.
//! 3. `"Listen enhanced"` live lookahead (`FakeModel`) in `.nv-processing/listen/` only, live
//!    strength update (`0.7` -> `0.3`), lag fallback (`LISTEN_LAG_WARNING`) without silence on
//!    worker stall, immediate cleanup on stop, `"Keep enhanced version"` (`enhanced/` +
//!    `versions.toml`), and zero idle child processes/threads + clean `SIGTERM` shutdown.

mod common;

use common::{Temp, binary};
use nv_export::{Capabilities, parse_id3v2_chapters};
use nv_ipc::worker::{
    LISTEN_CHUNK_SECS, LISTEN_DIR, LISTEN_LAG_WARNING, LISTEN_MANIFEST_FILE, ListenManifest,
    SCRATCH_DIR,
};
use nv_ipc::{
    AudioStatus, Client, Event, PlaybackStatus, ProcessingJobSpec, ProcessingStartRequest,
    ProcessingState, ProcessingStatus, Request, Response, StudioCaller, StudioEditOp, StudioStatus,
    StudioTransportState,
};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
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
const WORKER_COMM: &str = "norse-voice-enh";

const WORKER_THREAD_NAMES: &[&str] = &[
    "nv-engine",
    "nv-record",
    "nv-sleep",
    "nv-sb-idle",
    "nv-loopback",
    "nv-loopback-wait",
    "nv-count-in",
];

/// Child processes of `pid` (including zombies, so unreaped children are still caught).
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
    let ok = Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .expect("run kill")
        .success();
    assert!(ok, "kill {sig} {pid} failed");
}

/// Ensures a `SIGSTOP`ed worker process is always resumed on drop.
struct SigContGuard(Option<u32>);

impl SigContGuard {
    fn stop(pid: u32) -> Self {
        signal_pid(pid, "-STOP");
        Self(Some(pid))
    }

    fn resume_now(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = Command::new("kill")
                .args(["-CONT", &pid.to_string()])
                .status();
        }
    }
}

impl Drop for SigContGuard {
    fn drop(&mut self) {
        self.resume_now();
    }
}

struct IsolatedEnv {
    temp: Temp,
    data_dir: PathBuf,
    music_dir: PathBuf,
    models_dir: PathBuf,
    worker_bin: PathBuf,
}

impl IsolatedEnv {
    fn new(worker_bin: PathBuf) -> Self {
        let temp = Temp::new();
        let data_dir = temp.0.join("data");
        let music_dir = temp.0.join("music");
        let models_dir = temp.0.join("models");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(music_dir.join("Norse Voice")).unwrap();
        fs::create_dir_all(&models_dir).unwrap();
        Self {
            temp,
            data_dir,
            music_dir,
            models_dir,
            worker_bin,
        }
    }

    fn socket(&self) -> PathBuf {
        self.temp.socket()
    }

    fn recordings_dir(&self) -> PathBuf {
        self.music_dir.join("Norse Voice")
    }

    fn apply_env(&self, cmd: &mut Command) {
        self.temp.apply_env(cmd);
        cmd.env("XDG_DATA_HOME", &self.data_dir)
            .env("XDG_MUSIC_DIR", &self.music_dir)
            .env("NV_LOGIND_BUS", "off")
            .env("NV_PROCESSING_FAKE", "1")
            .env("NV_PROCESSING_IDLE_SECS", "1")
            .env("NV_MODELS_DIR", &self.models_dir)
            .env("NV_ENHANCE_BIN", &self.worker_bin);
    }
}

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
    fn start(sim: &str) -> Option<(IsolatedEnv, Self, PathBuf)> {
        let daemon_bin = binary("norse-voiced")?;
        let engine_bin = binary("norse-voice-engine")?;
        let worker_bin = binary("norse-voice-enhance")?;
        let mcp_bin = binary("norse-voice-mcp")?;
        let env = IsolatedEnv::new(worker_bin);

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
            .stderr(Stdio::null());
        env.apply_env(&mut cmd);

        let child = cmd.spawn().expect("start norse-voiced");
        let mut daemon = Self {
            child,
            socket: env.socket(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if UnixStream::connect(&daemon.socket).is_ok() {
                return Some((env, daemon, mcp_bin));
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
                "clientInfo": { "name": "nv-it-a12-e2e", "version": "0" }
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
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

struct EventCollector {
    rx: Receiver<Event>,
    stopper: nv_ipc::EventsStop,
    thread: Option<JoinHandle<()>>,
}

impl EventCollector {
    fn connect(socket: &Path) -> Self {
        let client = Client::connect_to(socket, "nv-it-a12-events").unwrap();
        let mut events = client.into_events().unwrap();
        let stopper = events.stopper().unwrap();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            while let Ok(Some(ev)) = events.next_event() {
                if tx.send(ev).is_err() {
                    break;
                }
            }
        });
        Self {
            rx,
            stopper,
            thread: Some(thread),
        }
    }

    fn drain(&self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for EventCollector {
    fn drop(&mut self) {
        self.stopper.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn audio_status_ipc(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a12-audio").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a12-studio").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn processing_status_ipc(socket: &Path) -> ProcessingStatus {
    let mut client = Client::connect_to(socket, "nv-it-a12-proc").unwrap();
    match client
        .call(&Request::ProcessingStatus(Default::default()))
        .unwrap()
    {
        Response::Processing(r) => r.status,
        other => panic!("expected ProcessingStatus, got {other:?}"),
    }
}

fn has_worker_thread(pid: u32) -> bool {
    threads(pid).iter().any(|t| {
        WORKER_THREAD_NAMES.contains(&t.as_str())
            || t.starts_with("nv-processing")
            || t.starts_with("nv-export")
            || t.starts_with("nv-clean")
            || t.starts_with("nv-playback")
            || t.starts_with("nv-prompter")
            || t.starts_with("nv-analysis")
            || t.starts_with("nv-peaks-rebuil")
    })
}

fn assert_zero_at_idle(
    pid: u32,
    socket: &Path,
    recordings_dir: &Path,
    at_rest: &[String],
    wait_limit: Duration,
) {
    assert!(
        eventually(wait_limit, || children(pid).is_empty()),
        "expected zero child processes at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(wait_limit, || !has_worker_thread(pid)),
        "worker/processing thread still present at idle: {:?}",
        threads(pid)
    );
    let ast = audio_status_ipc(socket);
    assert!(!ast.running, "engine still marked running: {ast:?}");
    assert!(ast.nodes.is_empty(), "active nodes remain at idle: {ast:?}");
    let pst = processing_status_ipc(socket);
    assert!(!pst.worker.running, "worker still marked running: {pst:?}");
    let scratch = recordings_dir.join(SCRATCH_DIR);
    assert!(
        fs::read_dir(&scratch).map_or(true, |mut d| d.next().is_none()),
        "stray processing scratch files left behind in {}",
        scratch.display()
    );
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
}

fn record_take_frames(
    daemon: &RunningDaemon,
    name: &str,
    min_frames: u64,
) -> (String, PathBuf, u64) {
    let mut gui = daemon.client("nv-it-a12-rec");
    let Response::StudioTransport { status: started } = gui
        .call(&Request::StudioStart {
            name: Some(name.into()),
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
    let take_dir = started.take_dir.expect("take_dir");

    assert!(
        eventually(Duration::from_secs(12), || {
            let st = studio_status_ipc(&daemon.socket);
            st.state == StudioTransportState::Recording && st.position_frames >= min_frames
        }),
        "take {take_id} did not reach {min_frames} frames"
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
    (take_id, take_dir, stopped.position_frames)
}

/// Seeds a stopped stereo `Mix.wav` take at 48 kHz with a steady -20 dBFS sine wave plus
/// clear 0.9-amplitude click impulses at `click_frames`.
fn seed_click_take(rec_dir: &Path, id: &str, secs: u32, click_frames: &[u64]) -> PathBuf {
    let dir = rec_dir.join(id);
    let mut take = Take::create(TakeOptions::new(
        dir.clone(),
        id,
        SAMPLE_RATE,
        CivilTime {
            year: 2026,
            month: 12,
            day: 14,
            hour: 10,
            minute: 0,
            second: 0,
        },
        vec![TrackSpec {
            name: "Mix".into(),
            file_name: "Mix.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 2,
        }],
    ))
    .unwrap();

    let total_frames = u64::from(secs) * u64::from(SAMPLE_RATE);
    let mut buf = Vec::with_capacity(SAMPLE_RATE as usize * 2);
    for sec in 0..u64::from(secs) {
        buf.clear();
        let base = sec * u64::from(SAMPLE_RATE);
        let end = (base + u64::from(SAMPLE_RATE)).min(total_frames);
        for f in base..end {
            let is_click = click_frames.iter().any(|&c| f >= c && f < c + 16);
            let s = if is_click {
                0.9_f32
            } else {
                0.15_f32
                    * (2.0 * std::f32::consts::PI * 440.0 * f as f32 / SAMPLE_RATE as f32).sin()
            };
            buf.push(s);
            buf.push(s);
        }
        take.write(0, &buf).unwrap();
    }
    take.set_stopped("2026-12-14T10:01:00", None);
    take.finish().unwrap();
    dir
}

fn wait_export_job(mcp: &mut Mcp, job_id: &str) -> J {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let st = mcp.tool_json("export_status", json!({ "job": job_id }));
        let state = st["state"].as_str().unwrap_or("");
        if matches!(state, "done" | "failed" | "cancelled") {
            return st;
        }
        assert!(
            Instant::now() < deadline,
            "export job {job_id} did not finish in time: {st}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn wait_processing_job_ipc(socket: &Path, job_id: &str) -> nv_ipc::ProcessingJobStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let pst = processing_status_ipc(socket);
        if let Some(j) = pst.jobs.into_iter().find(|j| j.id == job_id)
            && j.state.is_final()
        {
            return j;
        }
        assert!(
            Instant::now() < deadline,
            "processing job {job_id} did not finish in time"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn a12_e2e_chapters_lifecycle_mcp_export_and_metadata() {
    let Some((env, daemon, mcp_bin)) = RunningDaemon::start("podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );

    // 1. Record a >= 4.5 s (216,000 frames) take using the real fake audio engine.
    let (take_id, take_dir, raw_frames) = record_take_frames(&daemon, "A12 Chapters E2E", 216_000);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );
    let orig_mix_bytes = fs::read(take_dir.join("Mix.wav")).unwrap();
    let orig_toml_bytes = fs::read(take_dir.join("take.toml")).unwrap();

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // 2. Chapters lifecycle over MCP: add, rename, move, list, remove, and undo_assistant_edit.
    let add1 = mcp.write_json(
        "add_chapter",
        json!({ "take": take_id, "at_frame": 0, "name": "Introduction" }),
    );
    assert_eq!(add1["by"], "assistant");
    assert_eq!(add1["label"], "Add chapter \"Introduction\"");

    let add2 = mcp.write_json(
        "add_chapter",
        json!({ "take": take_id, "at": 2.0, "name": "Middle" }),
    );
    assert_eq!(add2["by"], "assistant");

    let add3 = mcp.write_json(
        "add_chapter",
        json!({ "take": take_id, "at_frame": 192_000, "name": "Temp End" }),
    );
    assert_eq!(add3["by"], "assistant");

    let renamed = mcp.write_json(
        "rename_chapter",
        json!({ "take": take_id, "id": "Introduction", "name": "Intro" }),
    );
    assert_eq!(renamed["by"], "assistant");

    // Move "Middle" from 2.0 s (96,000) to 3.0 s (144,000) so timestamps are exact whole seconds.
    let moved = mcp.write_json(
        "move_chapter",
        json!({ "take": take_id, "id": "Middle", "to_frame": 144_000 }),
    );
    assert_eq!(moved["by"], "assistant");

    let listed = mcp.tool_json("list_chapters", json!({ "take": take_id }));
    let chs = listed["chapters"].as_array().unwrap();
    assert_eq!(chs.len(), 3, "{listed}");
    assert_eq!(chs[0]["name"], "Intro");
    assert_eq!(chs[0]["at_frame"], 0);
    assert_eq!(chs[0]["timestamp"], "00:00");
    assert_eq!(chs[1]["name"], "Middle");
    assert_eq!(chs[1]["at_frame"], 144_000);
    assert_eq!(chs[1]["timestamp"], "00:03");
    assert_eq!(chs[2]["name"], "Temp End");
    assert_eq!(chs[2]["at_frame"], 192_000);
    assert_eq!(chs[2]["timestamp"], "00:04");
    assert_eq!(
        listed["youtube_timestamps"],
        "00:00 Intro\n00:03 Middle\n00:04 Temp End\n"
    );

    // Remove "Temp End", verify, then undo via undo_assistant_edit ("Assistant" undo step).
    let removed = mcp.write_json(
        "remove_chapter",
        json!({ "take": take_id, "id": "Temp End" }),
    );
    assert_eq!(removed["by"], "assistant");
    let after_rm = mcp.tool_json("list_chapters", json!({ "take": take_id }));
    assert_eq!(after_rm["chapters"].as_array().unwrap().len(), 2);

    let undone = mcp.write_json("undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(undone["edited_frames"], raw_frames);
    let after_undo = mcp.tool_json("list_chapters", json!({ "take": take_id }));
    assert_eq!(after_undo["chapters"].as_array().unwrap().len(), 3);

    // Edit guards:
    // (a) Cannot move chapter 0 at frame 0.
    let (ok_move0, err_move0) = mcp.write_tool(
        "move_chapter",
        json!({ "take": take_id, "from_frame": 0, "to_frame": 48_000 }),
    );
    assert!(
        !ok_move0,
        "moving frame 0 chapter must be refused: {err_move0}"
    );

    // (b) Cannot add duplicate chapter at an already-occupied frame.
    let (ok_dup, err_dup) = mcp.write_tool(
        "add_chapter",
        json!({ "take": take_id, "at_frame": 144_000, "name": "Dup" }),
    );
    assert!(
        !ok_dup,
        "duplicate chapter frame must be refused: {err_dup}"
    );

    // (c) undo_assistant_edit refuses when the top edit step belongs to the person.
    let mut gui = daemon.client("nv-it-a12-user-guard");
    let Response::StudioEditApplied { .. } = gui
        .call(&Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::RenamePart {
                at: 144_000,
                name: "User Edit".into(),
            }],
            by: StudioCaller::User,
            label: "Rename chapter".into(),
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied");
    };
    let (ok_undo_user, err_undo_user) =
        mcp.write_tool("undo_assistant_edit", json!({ "take": take_id }));
    assert!(
        !ok_undo_user,
        "undo_assistant_edit must refuse when top step belongs to user: {err_undo_user}"
    );
    let Response::StudioEditApplied { .. } = gui
        .call(&Request::StudioEditUndo {
            take: take_id.clone(),
            by: None,
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioEditUndo");
    };
    drop(gui);

    // Remove "Temp End" cleanly so export produces two clean chapters: 01 Intro, 02 Middle.
    mcp.write_json(
        "remove_chapter",
        json!({ "take": take_id, "id": "Temp End" }),
    );
    let final_chapters = mcp.tool_json("list_chapters", json!({ "take": take_id }));
    assert_eq!(
        final_chapters["youtube_timestamps"],
        "00:00 Intro\n00:03 Middle\n"
    );

    // 3. Export per-chapter WAV + YouTube timestamps (.txt).
    let wav_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "chapters",
            "base_name": "ChapterWave",
            "chapter_timestamps": true,
        }),
    );
    let wav_done = wait_export_job(&mut mcp, wav_job["job_id"].as_str().unwrap());
    assert_eq!(wav_done["state"], "done", "{wav_done}");
    let wav_files: Vec<String> = wav_done["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let p = Path::new(f["path"].as_str().unwrap());
            assert!(p.is_file(), "missing exported WAV {}", p.display());
            p.file_name().unwrap().to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(
        wav_files,
        ["ChapterWave - 01 Intro.wav", "ChapterWave - 02 Middle.wav"]
    );
    let txt_path = PathBuf::from(wav_done["chapter_timestamps_file"].as_str().unwrap());
    assert!(txt_path.is_file(), "missing chapters.txt");
    assert_eq!(txt_path.file_name().unwrap(), "ChapterWave - chapters.txt");
    assert_eq!(
        fs::read_to_string(&txt_path).unwrap(),
        "00:00 Intro\n00:03 Middle\n"
    );

    // 4. Export per-chapter MP3 ("One file per chapter" / MCP "chapters").
    let mp3_parts_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "podcast-mp3-128-mono",
            "what": "chapters",
            "base_name": "ChapterMp3Parts",
        }),
    );
    let mp3_parts_done = wait_export_job(&mut mcp, mp3_parts_job["job_id"].as_str().unwrap());
    assert_eq!(mp3_parts_done["state"], "done", "{mp3_parts_done}");
    let mp3_part_names: Vec<String> = mp3_parts_done["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let p = Path::new(f["path"].as_str().unwrap());
            assert!(p.is_file(), "missing exported MP3 {}", p.display());
            p.file_name().unwrap().to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(
        mp3_part_names,
        [
            "ChapterMp3Parts - 01 Intro.mp3",
            "ChapterMp3Parts - 02 Middle.mp3"
        ]
    );

    // 5. Whole-take MP3 export -> verify valid ID3v2 CTOC + CHAP chapter frames.
    let mp3_meta_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "podcast-mp3-128-mono",
            "what": "mix",
            "base_name": "ChapterMp3Meta",
        }),
    );
    let mp3_meta_done = wait_export_job(&mut mcp, mp3_meta_job["job_id"].as_str().unwrap());
    assert_eq!(mp3_meta_done["state"], "done", "{mp3_meta_done}");
    let mp3_path = PathBuf::from(mp3_meta_done["files"][0]["path"].as_str().unwrap());
    assert!(mp3_path.is_file());
    let mp3_bytes = fs::read(&mp3_path).unwrap();
    let parsed_id3 = parse_id3v2_chapters(&mp3_bytes).expect("valid ID3v2 chapter tag in MP3");
    assert_eq!(parsed_id3.toc_entries, ["chp1", "chp2"]);
    assert_eq!(parsed_id3.chapters.len(), 2);
    assert_eq!(parsed_id3.chapters[0].0, "chp1");
    assert_eq!(parsed_id3.chapters[0].1, 0);
    assert_eq!(parsed_id3.chapters[0].2, 3000);
    assert_eq!(parsed_id3.chapters[0].3, "Intro");
    assert_eq!(parsed_id3.chapters[1].0, "chp2");
    assert_eq!(parsed_id3.chapters[1].1, 3000);
    assert!(parsed_id3.chapters[1].2 > 3000);
    assert_eq!(parsed_id3.chapters[1].3, "Middle");

    // 6. If ffmpeg with AAC is present, verify whole-take M4A embeds chapter metadata too.
    if let Some(ff) = Capabilities::detect().ffmpeg {
        let m4a_job = mcp.write_json(
            "export_take",
            json!({
                "take": take_id,
                "preset": "apple-aac-128",
                "what": "mix",
                "base_name": "ChapterM4aMeta",
            }),
        );
        let m4a_done = wait_export_job(&mut mcp, m4a_job["job_id"].as_str().unwrap());
        assert_eq!(m4a_done["state"], "done", "{m4a_done}");
        let m4a_path = PathBuf::from(m4a_done["files"][0]["path"].as_str().unwrap());
        assert!(m4a_path.is_file());

        if let Some(ffprobe) = ff
            .path
            .parent()
            .map(|d| d.join("ffprobe"))
            .filter(|p| p.is_file())
        {
            let out = Command::new(ffprobe)
                .args(["-v", "quiet", "-print_format", "json", "-show_chapters"])
                .arg(&m4a_path)
                .output()
                .expect("run ffprobe");
            assert!(out.status.success(), "ffprobe failed on M4A");
            let meta: J = serde_json::from_slice(&out.stdout).expect("ffprobe JSON");
            let m4a_chs = meta["chapters"].as_array().unwrap();
            assert_eq!(m4a_chs.len(), 2, "M4A chapters: {meta}");
            assert_eq!(m4a_chs[0]["tags"]["title"], "Intro");
            assert_eq!(m4a_chs[1]["tags"]["title"], "Middle");
        }
    }

    // Raw take files stay completely untouched.
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
    assert_eq!(
        fs::read(take_dir.join("take.toml")).unwrap(),
        orig_toml_bytes
    );

    mcp.close();
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(10),
    );
    daemon.stop_cleanly();
}

#[test]
fn a12_e2e_play_pause_stop_and_playback_sync() {
    let Some((env, daemon, _mcp_bin)) = RunningDaemon::start("podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );

    // 1. Seed a 4.0 s (192,000 frames) take with clear click impulses, then cut [48_000, 72_000)
    //    so edited duration is 168,000 frames (3.5 s) and edited time differs from raw time.
    let take_id = "2026-12-14-a12-sync";
    seed_click_take(
        &env.recordings_dir(),
        take_id,
        4,
        &[24_000, 72_000, 120_000, 168_000],
    );
    let mut gui = daemon.client("nv-it-a12-sync-gui");
    let Response::StudioEditApplied { applied, .. } = gui
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 48_000,
                to: 72_000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Cut 0.5 s for sync test".into(),
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied");
    };
    let edited_frames = applied.edited_frames;
    assert_eq!(edited_frames, 168_000);

    let events = EventCollector::connect(&daemon.socket);

    // 2. Start playback from playhead (edited frame 24,000 = 0.5 s) and verify Event::PlaybackState
    //    advances cleanly in edited time without backwards jitter.
    let _ = events.drain();
    let started_wall = Instant::now();
    let Response::PlaybackState { state: pb_start } = gui
        .call(&Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(24_000),
            to_frame: None,
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState on StudioPlay");
    };
    assert_eq!(pb_start.state, PlaybackStatus::Playing);
    assert_eq!(pb_start.rate, SAMPLE_RATE);
    assert_eq!(pb_start.total_frames, edited_frames);
    assert_eq!(pb_start.range_from, Some(24_000));
    assert_eq!(pb_start.range_to, Some(edited_frames));
    assert!(!pb_start.raw);

    let mut seen_frames = vec![pb_start.frame];
    let collect_deadline = Instant::now() + Duration::from_millis(950);
    while Instant::now() < collect_deadline {
        for ev in events.drain() {
            if let Event::PlaybackState { state } = ev
                && state.state == PlaybackStatus::Playing
            {
                assert_eq!(state.rate, SAMPLE_RATE);
                assert_eq!(state.total_frames, edited_frames);
                seen_frames.push(state.frame);
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let elapsed_s = started_wall.elapsed().as_secs_f64();
    assert!(
        seen_frames.len() >= 3,
        "expected multiple PlaybackState updates during playback, got {seen_frames:?}"
    );
    for w in seen_frames.windows(2) {
        assert!(
            w[1] >= w[0],
            "playback frame jumped backwards: {} -> {} ({seen_frames:?})",
            w[0],
            w[1]
        );
    }
    let last_frame = *seen_frames.last().unwrap();
    assert!(
        last_frame > 24_000 + 12_000,
        "playback did not advance enough from 24,000: {seen_frames:?}"
    );
    let max_expected = 24_000 + ((elapsed_s + 0.5) * f64::from(SAMPLE_RATE)) as u64;
    assert!(
        last_frame <= max_expected.min(edited_frames),
        "playback advanced unrealistically fast ({last_frame} > {max_expected}) in {elapsed_s:.2} s"
    );

    // 3. Pause playback (StudioPlayStop) -> verify Stopped, then resume a bounded selection.
    let Response::PlaybackState { state: paused_st } = gui.call(&Request::StudioPlayStop).unwrap()
    else {
        panic!("expected PlaybackState on StudioPlayStop");
    };
    assert_eq!(paused_st.state, PlaybackStatus::Stopped);
    let resume_from = paused_st.frame.clamp(24_000, edited_frames - 48_000);
    let sel_to = (resume_from + 24_000).min(edited_frames);

    // The event of this stop can come a moment after the answer. Read it here, or it looks like
    // the end of the next playback.
    let stop_deadline = Instant::now() + Duration::from_secs(4);
    while !events.drain().iter().any(
        |ev| matches!(ev, Event::PlaybackState { state } if state.state == PlaybackStatus::Stopped),
    ) {
        assert!(
            Instant::now() < stop_deadline,
            "no event for the stopped playback"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let Response::PlaybackState { state: pb_sel } = gui
        .call(&Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(resume_from),
            to_frame: Some(sel_to),
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState on selection resume");
    };
    assert_eq!(pb_sel.state, PlaybackStatus::Playing);
    assert_eq!(pb_sel.range_from, Some(resume_from));
    assert_eq!(pb_sel.range_to, Some(sel_to));

    // Selection (0.5 s) completes cleanly with PlaybackStatus::Stopped at `sel_to`.
    let mut prev = pb_sel.frame;
    let mut saw_sel_stop = false;
    let sel_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < sel_deadline && !saw_sel_stop {
        for ev in events.drain() {
            if let Event::PlaybackState { state } = ev {
                match state.state {
                    PlaybackStatus::Playing => {
                        assert!(
                            state.frame >= prev,
                            "selection playback moved backwards: {prev} -> {}",
                            state.frame
                        );
                        prev = state.frame;
                    }
                    PlaybackStatus::Stopped => {
                        assert!(
                            state.frame >= resume_from && state.frame <= sel_to,
                            "unexpected stopped frame {} vs [{resume_from}, {sel_to}]",
                            state.frame
                        );
                        saw_sel_stop = true;
                    }
                    PlaybackStatus::Paused => {}
                }
            }
        }
        if !saw_sel_stop {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    assert!(
        saw_sel_stop,
        "expected selection playback to finish cleanly"
    );

    drop(events);
    drop(gui);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );
    daemon.stop_cleanly();
}

#[test]
fn a12_e2e_listen_enhanced_live_lookahead_lag_and_keep_version() {
    let Some((env, daemon, mcp_bin)) = RunningDaemon::start("podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );

    // 1. Seed a 14.0 s (672,000 frames) take so chunks c0..c6 exist and c5..c6 are ungenerated on seek.
    let take_id = "2026-12-14-a12-listen";
    let take_dir = seed_click_take(
        &env.recordings_dir(),
        take_id,
        14,
        &[24_000, 120_000, 216_000, 312_000, 408_000, 504_000, 600_000],
    );
    let orig_mix_bytes = fs::read(take_dir.join("Mix.wav")).unwrap();
    let orig_toml_bytes = fs::read(take_dir.join("take.toml")).unwrap();

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();
    let events = EventCollector::connect(&daemon.socket);
    let mut gui = daemon.client("nv-it-a12-listen-gui");

    // 2. Enable ListenEnhanced (FakeModel, strength 0.7) and start playback.
    let Response::ProcessingJob(listen_on) = gui
        .call(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::ListenEnhanced {
                take: take_id.into(),
                enabled: true,
                strength: Some(0.7),
            },
            by: StudioCaller::User,
        }))
        .unwrap()
    else {
        panic!("expected ProcessingJob on ListenEnhanced(true)");
    };
    assert_eq!(listen_on.job.version.as_deref(), Some("enhanced"));

    let pst_on = mcp.tool_json("processing_status", json!({}));
    assert_eq!(pst_on["listen_enhanced"], true, "{pst_on}");
    assert_eq!(pst_on["listen_enhanced_take"], take_id);
    assert!((pst_on["listen_enhanced_strength"].as_f64().unwrap() - 0.7).abs() < 1e-4);

    let Response::PlaybackState { state: pb_started } = gui
        .call(&Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(0),
            to_frame: Some(672_000),
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState on StudioPlay");
    };
    assert_eq!(pb_started.state, PlaybackStatus::Playing);

    let listen_take_dir = env
        .recordings_dir()
        .join(SCRATCH_DIR)
        .join(LISTEN_DIR)
        .join(take_id);
    let chunk0 = listen_take_dir.join("chunks/c0_t0.wav");
    let manifest_path = listen_take_dir.join(LISTEN_MANIFEST_FILE);
    assert!(
        eventually(Duration::from_secs(10), || {
            chunk0.is_file() && manifest_path.is_file()
        }),
        "expected lookahead chunk {} and manifest {}",
        chunk0.display(),
        manifest_path.display()
    );
    let manifest: ListenManifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    assert!(manifest.enabled);
    assert!((manifest.strength - 0.7).abs() < 1e-4);
    assert_eq!(
        manifest.chunk_frames,
        u64::from(SAMPLE_RATE) * LISTEN_CHUNK_SECS
    );

    // Original take files & enhanced/ must remain completely untouched!
    assert!(!take_dir.join("enhanced").exists());
    assert!(!take_dir.join("versions.toml").exists());
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
    assert_eq!(
        fs::read(take_dir.join("take.toml")).unwrap(),
        orig_toml_bytes
    );

    // 3. Change live strength (0.7 -> 0.3) while playing.
    let Response::ProcessingJob(_) = gui
        .call(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::ListenEnhanced {
                take: take_id.into(),
                enabled: true,
                strength: Some(0.3),
            },
            by: StudioCaller::User,
        }))
        .unwrap()
    else {
        panic!("expected ProcessingJob on ListenEnhanced strength update");
    };
    assert!(
        eventually(Duration::from_secs(3), || {
            fs::read(&manifest_path)
                .ok()
                .and_then(|b| serde_json::from_slice::<ListenManifest>(&b).ok())
                .is_some_and(|m| (m.strength - 0.3).abs() < 1e-4)
        }),
        "expected manifest strength to update to 0.3"
    );
    let pst_live = mcp.tool_json("processing_status", json!({}));
    assert_eq!(pst_live["listen_enhanced"], true);
    assert!((pst_live["listen_enhanced_strength"].as_f64().unwrap() - 0.3).abs() < 1e-4);

    // 4. Stall worker with SIGSTOP (with RAII SIGCONT guard) and seek to ungenerated chunk c5
    //    (frame 480,000..672,000 = 10.0..14.0 s) -> triggers LISTEN_LAG_WARNING while Playing
    //    continues cleanly on original audio without silence.
    let worker_pid = children(pid)
        .into_iter()
        .find(|(_, comm)| comm == WORKER_COMM)
        .map(|(p, _)| p)
        .expect("running norse-voice-enhance child during Listen enhanced");
    let mut stop_guard = SigContGuard::stop(worker_pid);

    let Response::PlaybackState {
        state: pb_lag_start,
    } = gui
        .call(&Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(480_000),
            to_frame: Some(672_000),
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState on lag-seek StudioPlay");
    };
    assert_eq!(pb_lag_start.state, PlaybackStatus::Playing);
    let _ = events.drain();

    let mut saw_lag_warning = false;
    let mut max_lag_frame = pb_lag_start.frame;
    let lag_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < lag_deadline && (!saw_lag_warning || max_lag_frame == pb_lag_start.frame)
    {
        for ev in events.drain() {
            if let Event::PlaybackState { state } = ev {
                assert_ne!(
                    state.state,
                    PlaybackStatus::Stopped,
                    "playback must fall back to original audio rather than stopping on lag"
                );
                assert!(
                    state.error.is_none(),
                    "unexpected playback error: {state:?}"
                );
                max_lag_frame = max_lag_frame.max(state.frame);
                if state.warnings.iter().any(|w| w == LISTEN_LAG_WARNING) {
                    saw_lag_warning = true;
                }
            }
        }
        if !saw_lag_warning || max_lag_frame == pb_lag_start.frame {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    assert!(
        saw_lag_warning,
        "expected LISTEN_LAG_WARNING in PlaybackState warnings when worker stalled"
    );
    assert!(
        max_lag_frame > pb_lag_start.frame,
        "expected playback to keep advancing smoothly on original audio ({max_lag_frame} vs {})",
        pb_lag_start.frame
    );
    assert!(
        eventually(Duration::from_secs(3), || {
            let st = mcp.tool_json("processing_status", json!({}));
            st["listen_enhanced_warning"] == LISTEN_LAG_WARNING
        }),
        "expected processing_status to expose LISTEN_LAG_WARNING"
    );

    stop_guard.resume_now();

    // 5. Stop playback -> .nv-processing/listen/ cleaned immediately, and turning ListenEnhanced
    //    off sets listen_enhanced: false in processing_status.
    let Response::PlaybackState { state: stopped } = gui.call(&Request::StudioPlayStop).unwrap()
    else {
        panic!("expected PlaybackState on StudioPlayStop");
    };
    assert_eq!(stopped.state, PlaybackStatus::Stopped);

    let listen_root = env.recordings_dir().join(SCRATCH_DIR).join(LISTEN_DIR);
    assert!(
        eventually(Duration::from_secs(5), || {
            !listen_take_dir.exists()
                && fs::read_dir(&listen_root).map_or(true, |mut d| d.next().is_none())
        }),
        "expected .nv-processing/listen/ to be cleaned immediately after stop"
    );

    let Response::ProcessingJob(_) = gui
        .call(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::ListenEnhanced {
                take: take_id.into(),
                enabled: false,
                strength: None,
            },
            by: StudioCaller::User,
        }))
        .unwrap()
    else {
        panic!("expected ProcessingJob on ListenEnhanced(false)");
    };
    let pst_off = mcp.tool_json("processing_status", json!({}));
    assert_eq!(pst_off["listen_enhanced"], false, "{pst_off}");

    // 6. Standard "Keep enhanced version" (Enhance) -> writes enhanced/Mix.enhanced.wav and
    //    versions.toml without touching raw originals.
    let Response::ProcessingJob(keep_started) = gui
        .call(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::Enhance {
                take: take_id.into(),
                track: None,
                strength: Some(0.7),
                preview: None,
                model: None,
            },
            by: StudioCaller::User,
        }))
        .unwrap()
    else {
        panic!("expected ProcessingJob on Keep enhanced version");
    };
    let keep_done = wait_processing_job_ipc(&daemon.socket, &keep_started.job.id);
    assert_eq!(keep_done.state, ProcessingState::Completed, "{keep_done:?}");
    assert_eq!(keep_done.version.as_deref(), Some("enhanced"));
    assert!(take_dir.join("enhanced/Mix.enhanced.wav").is_file());
    assert!(take_dir.join("versions.toml").is_file());
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
    assert_eq!(
        fs::read(take_dir.join("take.toml")).unwrap(),
        orig_toml_bytes
    );

    // 7. Wait past NV_PROCESSING_IDLE_SECS=1 and verify zero idle children/threads/scratch + clean SIGTERM.
    drop(events);
    drop(gui);
    mcp.close();
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(10),
    );
    daemon.stop_cleanly();
}
