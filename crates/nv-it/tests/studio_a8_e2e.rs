//! End-to-end Wave A8 integration tests exercising the real compiled binaries:
//! `norse-voice-mcp` (stdio JSON-RPC) -> `norse-voiced` -> `norse-voice-engine --audio-fake` +
//! `norse-voice-enhance` (`NV_PROCESSING_FAKE=1`).
//!
//! Covers:
//! 1. Live Follow voice with fake speech recognition through the daemon: `FollowState`
//!    (`Following` and `Lagging`), word progression (`WordCorrected`), `studio_status` /
//!    `prompter_status` output, and clean stop.
//! 2. Transcription (`transcribe_take` -> `transcript.json`) -> `cut_words` -> edit list &
//!    playback/timeline verification -> `undo_assistant_edit` -> restored timeline.
//! 3. Enhance (`FakeModel`) -> `"enhanced"` version registration -> `choose_version` ->
//!    export bytes & audio reflect chosen version and blend strength.
//! 4. Zero idle child processes (`norse-voice-enhance` / `norse-voice-engine`), zero leaked
//!    worker/processing threads, empty `.nv-processing` scratch, and clean `SIGTERM` shutdown.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_ipc::{
    AudioStatus, Client, Event, FollowState, PendingConfirmation, PlaybackStatus, ProcessingStatus,
    Request, Response, StudioCaller, StudioStatus, StudioTransportState,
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
                "clientInfo": { "name": "nv-it-a8-e2e", "version": "0" }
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
        let client = Client::connect_to(socket, "nv-it-a8-events").unwrap();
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

fn confirm_pending_ipc(socket: &Path, id: &str) -> (PendingConfirmation, StudioStatus) {
    let mut client = Client::connect_to(socket, "nv-it-a8-app").unwrap();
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
    let mut client = Client::connect_to(socket, "nv-it-a8-audio").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a8-studio").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn processing_status_ipc(socket: &Path) -> ProcessingStatus {
    let mut client = Client::connect_to(socket, "nv-it-a8-proc").unwrap();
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
    let scratch = recordings_dir.join(".nv-processing");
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
    let mut gui = daemon.client("nv-it-a8-rec");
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

fn wait_processing_job(mcp: &mut Mcp, job_id: &str) -> J {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st = mcp.tool_json("processing_status", json!({ "job": job_id }));
        let job = st["jobs"]
            .as_array()
            .and_then(|jobs| jobs.iter().find(|j| j["id"] == job_id))
            .cloned();
        if let Some(j) = job {
            let state = j["state"].as_str().unwrap_or("");
            if matches!(state, "completed" | "failed" | "cancelled") {
                return j;
            }
        }
        assert!(
            Instant::now() < deadline,
            "processing job {job_id} did not finish in time"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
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
            "export job {job_id} did not finish in time"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// RMS of the last quarter (the fake enhancer's noise floor has settled by then) and all frames.
fn wav_rms_and_frames(path: &Path) -> (f64, u64) {
    let mut reader = WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, SAMPLE_RATE, "{}", path.display());
    assert_eq!(spec.sample_format, HoundSampleFormat::Int);
    assert_eq!(spec.bits_per_sample, 24);
    let scale = 8_388_607.0_f64;
    let samples: Vec<f64> = reader
        .samples::<i32>()
        .map(|s| f64::from(s.unwrap()) / scale)
        .collect();
    let frames = samples.len() as u64 / u64::from(spec.channels.max(1));
    let tail = &samples[samples.len() * 3 / 4..];
    let rms = (tail.iter().map(|v| v * v).sum::<f64>() / tail.len().max(1) as f64).sqrt();
    (rms, frames)
}

#[test]
fn a8_e2e_follow_voice_progression_lagging_and_clean_stop() {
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

    let events = EventCollector::connect(&daemon.socket);
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // 1. Load a multi-line script and switch teleprompter to Follow voice.
    let loaded = mcp.write_json(
        "load_script",
        json!({
            "text": "alpha bravo charlie delta echo foxtrot golf hotel\n\
                     india juliet kilo lima mike november oscar papa\n",
            "one_line_per_row": true,
        }),
    );
    assert_eq!(loaded["loaded"], true);
    assert_eq!(loaded["line_count"], 2);

    let set_st = mcp.write_json(
        "prompter_set",
        json!({ "mode": "follow-voice", "wpm": 150, "visible": true }),
    );
    assert_eq!(set_st["mode"], "follow-voice");
    assert_eq!(set_st["follow_state"], "voice-only");
    assert_eq!(set_st["follow_on_cpu"], true);
    assert_eq!(set_st["follow_note"], "Runs on CPU, may lag");

    // Idle before recording: zero worker or engine child processes.
    assert!(children(pid).is_empty(), "unexpected idle children");

    // 2. Start recording with fake speech audio -> real Follow worker starts & follows words.
    let pending = mcp.write_json(
        "record_request_start",
        json!({
            "name": "A8 Follow Voice E2E",
            "sources": ["pw:fake-mic"],
        }),
    );
    let pending_id = pending["pending_id"].as_str().unwrap().to_owned();
    let (_, started) = confirm_pending_ipc(&daemon.socket, &pending_id);
    assert_eq!(started.state, StudioTransportState::Recording);

    assert!(
        eventually(Duration::from_secs(10), || {
            children(pid).iter().any(|(_, c)| c == WORKER_COMM)
        }),
        "expected norse-voice-enhance child process during Follow voice recording: {:?}",
        children(pid)
    );

    let _ = events.drain();
    let mut saw_following = false;
    let mut max_word_index = 0usize;
    let mut max_line_index = 0usize;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline && (!saw_following || max_word_index == 0) {
        for ev in events.drain() {
            if let Event::StudioPrompterChanged { state } = ev {
                if state.follow_state == FollowState::Following {
                    saw_following = true;
                }
                max_word_index = max_word_index.max(state.word_index);
                max_line_index = max_line_index.max(state.line_index);
            }
        }
        if !saw_following || max_word_index == 0 {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    assert!(
        saw_following,
        "expected FollowState::Following from live fake Follow worker"
    );
    assert!(
        max_word_index > 0 || max_line_index > 0,
        "expected WordCorrected word progression (word={max_word_index}, line={max_line_index})"
    );

    let status_following = mcp.tool_json("studio_status", json!({}));
    assert_eq!(status_following["state"], "recording");
    assert_eq!(status_following["follow_state"], "following");
    assert_eq!(status_following["following_state"], "following");
    assert_eq!(status_following["lagging"], false);
    assert_eq!(status_following["follow_on_cpu"], true);
    assert_eq!(status_following["follow_note"], "Runs on CPU, may lag");

    let prompter_following = mcp.tool_json("prompter_status", json!({}));
    assert_eq!(prompter_following["follow_state"], "following");
    assert_eq!(prompter_following["lagging"], false);
    assert!(
        prompter_following["word_index"].as_u64().unwrap_or(0) > 0
            || prompter_following["line_index"].as_u64().unwrap_or(0) > 0,
        "expected progressed cursor in prompter_status: {prompter_following}"
    );

    // 3. Simulate worker falling behind (> 3 s stale voiced time) -> FollowState::Lagging.
    let worker_pid = children(pid)
        .into_iter()
        .find(|(_, comm)| comm == WORKER_COMM)
        .map(|(p, _)| p)
        .expect("running norse-voice-enhance pid");
    let _ = events.drain();
    let mut stop_guard = SigContGuard::stop(worker_pid);

    let mut saw_lagging = false;
    let lag_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < lag_deadline && !saw_lagging {
        for ev in events.drain() {
            if let Event::StudioPrompterChanged { state } = ev
                && state.follow_state == FollowState::Lagging
            {
                saw_lagging = true;
            }
        }
        if !saw_lagging {
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    assert!(
        saw_lagging,
        "expected FollowState::Lagging when Follow worker stalled"
    );

    let status_lagging = mcp.tool_json("studio_status", json!({}));
    assert_eq!(status_lagging["follow_state"], "lagging");
    assert_eq!(status_lagging["lagging"], true);
    assert_eq!(status_lagging["follow_on_cpu"], true);

    stop_guard.resume_now();

    // 4. Stop recording cleanly -> worker and engine exit immediately with zero leftovers.
    let stopped = mcp.write_json("record_stop", json!({}));
    assert_eq!(stopped["state"], "stopped");

    drop(events);
    mcp.close();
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
fn a8_e2e_transcribe_cut_words_playback_and_undo() {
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

    // 1. Record a >= 3.5 s take (fake speech generates >= 5 words: 0.2 s + i * 0.6 s).
    let (take_id, take_dir, raw_frames) =
        record_take_frames(&daemon, "A8 Transcribe Cut E2E", 168_000);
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

    // 2. Transcribe with fake speech -> transcript.json written.
    let started = mcp.write_json(
        "transcribe_take",
        json!({ "take": take_id, "language": "en" }),
    );
    let job_id = started["job"]["id"].as_str().unwrap().to_owned();
    let done = wait_processing_job(&mut mcp, &job_id);
    assert_eq!(done["state"], "completed", "{done}");
    assert!(
        take_dir.join("transcript.json").is_file(),
        "transcript.json missing in {}",
        take_dir.display()
    );

    let transcript = mcp.tool_json("get_transcript", json!({ "take": take_id }));
    let word_count = transcript["word_count"].as_u64().unwrap();
    assert!(
        word_count >= 5,
        "expected >= 5 fake words in transcript: {transcript}"
    );
    let words = transcript["words"].as_array().unwrap();
    assert!(words.iter().all(|w| w["cut"] == false));

    // Baseline playback timeline before cutting == raw_frames.
    let mut gui = daemon.client("nv-it-a8-gui");
    let Response::PlaybackState { state: pb_before } = gui
        .call(&Request::StudioPlay {
            take: take_id.clone(),
            from_frame: None,
            to_frame: None,
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState before cut");
    };
    assert_eq!(pb_before.state, PlaybackStatus::Playing);
    assert_eq!(pb_before.total_frames, raw_frames);
    let Response::PlaybackState { state: pb_stopped } = gui.call(&Request::StudioPlayStop).unwrap()
    else {
        panic!("expected PlaybackState on stop");
    };
    assert_eq!(pb_stopped.state, PlaybackStatus::Stopped);

    // 3. Invoke cut_words on word ids [1, 2] -> verify cut step in edit list & playback/timeline.
    let cut_res = mcp.write_json("cut_words", json!({ "take": take_id, "word_ids": [1, 2] }));
    assert_eq!(cut_res["by"], "assistant");
    assert_eq!(cut_res["label"], "Assistant");
    assert_eq!(cut_res["ranges_cut"], 1);
    let cut_step = cut_res["step"].as_u64().unwrap();
    let edited_frames = cut_res["edited_frames"].as_u64().unwrap();
    assert!(
        edited_frames < raw_frames,
        "expected edited_frames ({edited_frames}) < raw_frames ({raw_frames})"
    );

    let history = mcp.tool_json("edit_history", json!({ "take": take_id }));
    assert_eq!(history["state"]["edited_frames"], edited_frames);
    let cuts = history["state"]["cuts"].as_array().unwrap();
    assert_eq!(cuts.len(), 1, "expected 1 cut in edit list: {history}");
    let steps = history["steps"].as_array().unwrap();
    assert!(
        steps
            .iter()
            .any(|s| s["id"] == cut_step && s["by"] == "assistant" && s["reverted"] == false),
        "expected active cut step {cut_step} in edit_history: {history}"
    );

    let transcript_after_cut = mcp.tool_json("get_transcript", json!({ "take": take_id }));
    let cut_words_list = transcript_after_cut["words"].as_array().unwrap();
    assert_eq!(cut_words_list[0]["cut"], false);
    assert_eq!(cut_words_list[1]["cut"], true);
    assert_eq!(cut_words_list[1]["cut_state"], "cut");
    assert_eq!(cut_words_list[2]["cut"], true);
    assert_eq!(cut_words_list[2]["cut_state"], "cut");
    assert_eq!(cut_words_list[3]["cut"], false);

    // Playback timeline respects cut!
    let Response::PlaybackState { state: pb_cut } = gui
        .call(&Request::StudioPlay {
            take: take_id.clone(),
            from_frame: None,
            to_frame: None,
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState after cut");
    };
    assert_eq!(pb_cut.state, PlaybackStatus::Playing);
    assert_eq!(pb_cut.total_frames, edited_frames);
    let _ = gui.call(&Request::StudioPlayStop).unwrap();

    // Edited export timeline also matches edited_frames.
    let exp_started = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "edited": true,
            "base_name": "cut-timeline-check",
        }),
    );
    let exp_done = wait_export_job(&mut mcp, exp_started["job_id"].as_str().unwrap());
    assert_eq!(exp_done["state"], "done", "{exp_done}");
    assert_eq!(exp_done["files"][0]["frames"], edited_frames);

    // 4. Undo cut -> cut removed, transcript restored, playback & timeline restored to raw_frames.
    let undone = mcp.write_json("undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(undone["edited_frames"], raw_frames);

    let history_after_undo = mcp.tool_json("edit_history", json!({ "take": take_id }));
    assert!(
        history_after_undo["state"]["cuts"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected cuts cleared after undo: {history_after_undo}"
    );
    assert_eq!(history_after_undo["state"]["edited_frames"], raw_frames);
    assert_eq!(history_after_undo["cursor"], 0);
    assert_eq!(history_after_undo["can_undo"], false);
    assert_eq!(history_after_undo["can_redo"], true);

    let transcript_restored = mcp.tool_json("get_transcript", json!({ "take": take_id }));
    assert!(
        transcript_restored["words"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["cut"] == false),
        "expected all words restored after undo: {transcript_restored}"
    );

    let Response::PlaybackState { state: pb_restored } = gui
        .call(&Request::StudioPlay {
            take: take_id.clone(),
            from_frame: None,
            to_frame: None,
            speed: None,
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState after undo");
    };
    assert_eq!(pb_restored.state, PlaybackStatus::Playing);
    assert_eq!(pb_restored.total_frames, raw_frames);
    let _ = gui.call(&Request::StudioPlayStop).unwrap();
    drop(gui);

    // Raw take files were never modified.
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
fn a8_e2e_enhance_choose_version_and_export() {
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

    let (take_id, take_dir, _) = record_take_frames(&daemon, "A8 Enhance Version E2E", 96_000);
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

    // 1. Export baseline "original" (un-normalized WAV preset so amplitude reflects version).
    let exp_orig_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "edited": false,
            "base_name": "version-original",
        }),
    );
    let exp_orig_done = wait_export_job(&mut mcp, exp_orig_job["job_id"].as_str().unwrap());
    assert_eq!(exp_orig_done["state"], "done", "{exp_orig_done}");
    let orig_export_path = PathBuf::from(exp_orig_done["files"][0]["path"].as_str().unwrap());
    let orig_export_bytes = fs::read(&orig_export_path).unwrap();
    let (orig_rms, orig_frames) = wav_rms_and_frames(&orig_export_path);
    assert!(orig_rms > 0.01, "expected audible original export");

    // 2. Run Enhance job (FakeModel) -> "enhanced" version registered, "original" stays selected.
    let enh_started = mcp.write_json("enhance_take", json!({ "take": take_id }));
    let enh_job_id = enh_started["job"]["id"].as_str().unwrap().to_owned();
    let enh_done = wait_processing_job(&mut mcp, &enh_job_id);
    assert_eq!(enh_done["state"], "completed", "{enh_done}");
    assert!(take_dir.join("enhanced/Mix.enhanced.wav").is_file());
    assert!(take_dir.join("versions.toml").is_file());

    let pstatus_before = mcp.tool_json("processing_status", json!({}));
    let tv_before = pstatus_before["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["take"] == take_id)
        .expect("versions for take");
    let mix_before = tv_before["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["file"] == "Mix.wav")
        .expect("Mix.wav track versions");
    assert_eq!(mix_before["selected"], "original");
    assert!(
        mix_before["versions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["id"] == "enhanced"),
        "expected 'enhanced' registered in versions: {mix_before}"
    );

    // 3. Switch version to "enhanced" (strength 1.0) via choose_version and export.
    let chosen_enh = mcp.write_json(
        "choose_version",
        json!({
            "take": take_id,
            "track": "Mix.wav",
            "version": "enhanced",
            "strength": 1.0,
        }),
    );
    assert_eq!(chosen_enh["version"], "enhanced");
    assert_eq!(chosen_enh["strength"], 1.0);

    let exp_enh_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "enhanced": true,
            "base_name": "version-enhanced",
        }),
    );
    let exp_enh_done = wait_export_job(&mut mcp, exp_enh_job["job_id"].as_str().unwrap());
    assert_eq!(exp_enh_done["state"], "done", "{exp_enh_done}");
    let enh_export_path = PathBuf::from(exp_enh_done["files"][0]["path"].as_str().unwrap());
    let enh_export_bytes = fs::read(&enh_export_path).unwrap();
    let (enh_rms, enh_frames) = wav_rms_and_frames(&enh_export_path);
    assert_eq!(exp_enh_done["files"][0]["frames"], enh_frames);
    assert!(
        enh_frames > 0 && enh_frames <= orig_frames && orig_frames - enh_frames <= 128,
        "unexpected enhanced export frame count {enh_frames} vs original {orig_frames}"
    );
    assert_ne!(
        enh_export_bytes, orig_export_bytes,
        "enhanced export WAV bytes must differ from original export"
    );
    // Fake spectral gate attenuates steady sine by ~20 dB.
    assert!(
        enh_rms < orig_rms * 0.5,
        "expected FakeModel enhanced RMS ({enh_rms}) < half original RMS ({orig_rms})"
    );

    // Original stays raw even with the Enhanced version selected (decision 7, F35).
    let exp_raw_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "edited": false,
            "base_name": "version-original-while-enhanced",
        }),
    );
    let exp_raw_done = wait_export_job(&mut mcp, exp_raw_job["job_id"].as_str().unwrap());
    assert_eq!(exp_raw_done["state"], "done", "{exp_raw_done}");
    let (raw_rms, raw_frames) = wav_rms_and_frames(Path::new(
        exp_raw_done["files"][0]["path"].as_str().unwrap(),
    ));
    assert_eq!(raw_frames, orig_frames);
    assert!(
        (raw_rms - orig_rms).abs() < 1e-4,
        "an Original export is raw: RMS {raw_rms} should match the original {orig_rms}"
    );

    // 4. Blend at strength 0.5 and verify exported WAV reflects the 50% blend.
    let chosen_blend = mcp.write_json(
        "choose_version",
        json!({
            "take": take_id,
            "track": "Mix.wav",
            "version": "enhanced",
            "strength": 0.5,
        }),
    );
    assert_eq!(chosen_blend["version"], "enhanced");
    assert_eq!(chosen_blend["strength"], 0.5);

    let exp_blend_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "enhanced": true,
            "base_name": "version-blended",
        }),
    );
    let exp_blend_done = wait_export_job(&mut mcp, exp_blend_job["job_id"].as_str().unwrap());
    assert_eq!(exp_blend_done["state"], "done", "{exp_blend_done}");
    let blend_export_path = PathBuf::from(exp_blend_done["files"][0]["path"].as_str().unwrap());
    let blend_export_bytes = fs::read(&blend_export_path).unwrap();
    let (blend_rms, blend_frames) = wav_rms_and_frames(&blend_export_path);
    assert_eq!(blend_frames, orig_frames);
    assert_ne!(blend_export_bytes, orig_export_bytes);
    assert_ne!(blend_export_bytes, enh_export_bytes);
    assert!(
        blend_rms > enh_rms * 1.5 && blend_rms < orig_rms * 0.85,
        "expected 50% blend RMS ({blend_rms}) strictly between enhanced ({enh_rms}) and original ({orig_rms})"
    );

    // 5. Switch back to "original" -> exported RMS matches original again, raw files untouched.
    let chosen_orig = mcp.write_json(
        "choose_version",
        json!({ "take": take_id, "track": "Mix.wav", "version": "original" }),
    );
    assert_eq!(chosen_orig["version"], "original");
    let exp_reverted_job = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "edited": false,
            "base_name": "version-reverted",
        }),
    );
    let exp_reverted_done = wait_export_job(&mut mcp, exp_reverted_job["job_id"].as_str().unwrap());
    assert_eq!(exp_reverted_done["state"], "done", "{exp_reverted_done}");
    let (reverted_rms, _) = wav_rms_and_frames(Path::new(
        exp_reverted_done["files"][0]["path"].as_str().unwrap(),
    ));
    assert!(
        (reverted_rms - orig_rms).abs() < 1e-4,
        "expected reverted RMS ({reverted_rms}) to match original ({orig_rms})"
    );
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
fn a8_e2e_worker_cancel_idle_and_clean_shutdown() {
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

    let (take_id, take_dir, _) = record_take_frames(&daemon, "A8 Cancel Idle E2E", 96_000);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // 1. Queue a transcription while another recording is active (WaitingForRecording), then cancel.
    let mut gui = daemon.client("nv-it-a8-blocker");
    let Response::StudioTransport { status: rec } = gui
        .call(&Request::StudioStart {
            name: Some("A8 Blocker Recording".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioStart");
    };
    assert_eq!(rec.state, StudioTransportState::Recording);

    let queued = mcp.write_json(
        "transcribe_take",
        json!({ "take": take_id, "language": "en" }),
    );
    let q_id = queued["job"]["id"].as_str().unwrap().to_owned();
    assert!(
        eventually(Duration::from_secs(5), || {
            let st = mcp.tool_json("processing_status", json!({ "job": q_id }));
            st["jobs"]
                .as_array()
                .and_then(|jobs| jobs.first())
                .is_some_and(|j| j["state"] == "waiting-for-recording")
        }),
        "expected transcribe job {q_id} to enter waiting-for-recording while recording is active"
    );

    let _ = mcp.write_json("cancel_processing", json!({ "job": q_id }));
    let cancelled = wait_processing_job(&mut mcp, &q_id);
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    assert!(
        !take_dir.join("transcript.json").exists(),
        "cancelled transcription must not leave transcript.json"
    );

    let _ = gui
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();
    drop(gui);
    assert_zero_at_idle(
        pid,
        &daemon.socket,
        &env.recordings_dir(),
        &at_rest,
        Duration::from_secs(5),
    );

    // 2. Run a fake Enhance job to completion, verify worker exits after NV_PROCESSING_IDLE_SECS=1,
    //    no processing/worker threads or scratch files remain, and SIGTERM shuts down cleanly.
    let enh = mcp.write_json("enhance_take", json!({ "take": take_id }));
    let enh_id = enh["job"]["id"].as_str().unwrap().to_owned();
    let enh_done = wait_processing_job(&mut mcp, &enh_id);
    assert_eq!(enh_done["state"], "completed", "{enh_done}");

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
