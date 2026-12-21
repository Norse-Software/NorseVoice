//! End-to-end Recording Studio MCP integration tests exercising the real compiled binaries:
//! `norse-voice-mcp` (over stdin/stdout JSON-RPC pipe) -> `norse-voiced` ->
//! `norse-voice-engine --audio-fake` (`FakeBackend`), plus in-app confirmation via IPC.
//!
//! No real audio hardware, PipeWire session, or system logind D-Bus is touched.

mod common;

use common::{Temp, binary};
use hound::{SampleFormat as HoundSampleFormat, WavReader};
use nv_ipc::{
    AudioStatus, Client, PendingAction, PendingConfirmation, PendingState, Request, Response,
    ResumeMode, StudioStatus, StudioTransportState,
};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value as J, json};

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

/// Isolated temp environment with `XDG_DATA_HOME`, `XDG_MUSIC_DIR`, and `NV_LOGIND_BUS=off`.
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
        let _ = binary("norse-voice-mcp")?;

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
    fn start(bin: &Path, env: &StudioEnv) -> Self {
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

    /// Spaces out write calls so the 5 writes/sec rate limit in `nv-mcp` is never tripped by
    /// fast test execution.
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

fn confirm_pending_ipc(socket: &Path, id: &str) -> (PendingConfirmation, StudioStatus) {
    let mut client = Client::connect_to(socket, "nv-it-mcp-app").unwrap();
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
    let mut client = Client::connect_to(socket, "nv-it-mcp-audio-status").unwrap();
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
        !threads(pid).iter().any(|t| {
            matches!(t.as_str(), "nv-engine" | "nv-record" | "nv-sleep")
                || t.starts_with("nv-export")
                || t.starts_with("nv-clean")
                || t.starts_with("nv-playback")
                || t.starts_with("nv-peaks-rebuil")
        }),
        "studio worker thread still present at idle: {:?}",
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

fn mixer_param<'a>(state: &'a J, channel: &str, param_id: &str) -> &'a J {
    let ch = state["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == channel)
        .unwrap_or_else(|| panic!("channel {channel:?} missing from mixer_get: {state}"));
    ch["params"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == param_id)
        .unwrap_or_else(|| panic!("param {param_id:?} missing on {channel}: {ch}"))
}

#[test]
fn studio_mcp_end_to_end_transport_mixer_edits_script_cleanup_and_export() {
    let env = StudioEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let mcp_bin = binary("norse-voice-mcp").expect("norse-voice-mcp");
    let pid = daemon.pid();

    // Baseline idle state before MCP connects.
    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    // Start real `norse-voice-mcp` process over stdin/stdout JSON-RPC pipe.
    let mut mcp = Mcp::start(&mcp_bin, &env);
    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "nv-it-studio", "version": "0" }
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "norse-voice-mcp");
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let tools = mcp.request("tools/list", json!({}));
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for required in [
        "list_audio_sources",
        "studio_status",
        "record_request_start",
        "record_pause",
        "record_request_resume",
        "record_stop",
        "mixer_get",
        "mixer_set",
        "mixer_undo",
        "list_takes",
        "get_take",
        "cut",
        "undo_assistant_edit",
        "load_script",
        "get_script",
        "prompter_status",
        "find_silences",
        "measure_loudness",
        "export_take",
        "export_status",
    ] {
        assert!(
            tool_names.contains(&required),
            "expected MCP tool {required} in {tool_names:?}"
        );
    }

    // Discover `pw:fake-mic` via MCP and confirm probing leaves zero idle processes.
    let sources = mcp.tool_json("list_audio_sources", json!({}));
    assert!(
        sources["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["pw_id"] == "pw:fake-mic" && s["name"] == "fake-mic"),
        "expected pw:fake-mic in list_audio_sources: {sources}"
    );
    assert_idle(pid, &daemon.socket, &at_rest);

    // 1. `record_request_start` returns `pending` and does NOT start recording until confirmed.
    let start_pending = mcp.write_json(
        "record_request_start",
        json!({
            "name": "MCP E2E Take",
            "sources": ["pw:fake-mic"],
        }),
    );
    assert_eq!(start_pending["status"], "pending", "{start_pending}");
    let start_pending_id = start_pending["pending_id"]
        .as_str()
        .expect("pending_id")
        .to_owned();
    assert_eq!(start_pending["pending"]["state"], "pending");

    let pre_confirm = mcp.tool_json("studio_status", json!({}));
    assert_eq!(pre_confirm["state"], "idle");
    assert!(pre_confirm["take_id"].is_null());
    assert_eq!(pre_confirm["position_frames"], 0);
    assert!(
        pre_confirm["pending"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == start_pending_id && p["state"] == "pending")
    );
    assert!(
        children(pid).is_empty(),
        "engine must not spawn before confirmation"
    );
    assert_eq!(
        fs::read_dir(env.music_dir.join("Norse Voice"))
            .unwrap()
            .count(),
        0,
        "no take directory may exist before confirmation"
    );

    // Confirm start in-app via IPC `StudioConfirmPending`.
    let (resolved_start, started_status) = confirm_pending_ipc(&daemon.socket, &start_pending_id);
    assert_eq!(resolved_start.state, PendingState::Confirmed);
    assert!(matches!(
        resolved_start.action,
        PendingAction::StartRecording { .. }
    ));
    assert_eq!(started_status.state, StudioTransportState::Recording);
    let take_id = started_status.take_id.expect("take_id");
    let take_dir = started_status.take_dir.expect("take_dir");

    assert!(eventually(Duration::from_secs(3), || {
        children(pid)
            .iter()
            .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
    }));
    assert!(
        eventually(Duration::from_secs(4), || {
            let st = mcp.tool_json("studio_status", json!({}));
            st["state"] == "recording" && st["position_frames"].as_u64().unwrap_or(0) >= 24_000
        }),
        "fake audio frames did not advance after confirmed start"
    );

    // 3a. During active recording, `mixer_set` is blocked by default recording lock (D17.29)
    //     and PodMic USB refuses software strip processing (D17.6).
    let live_mixer = mcp.tool_json("mixer_get", json!({}));
    assert_eq!(live_mixer["allow_agent_during_recording"], false);
    let pw_ch = live_mixer["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == "pw:fake-mic")
        .expect("pw:fake-mic channel in mixer_get");
    assert_eq!(pw_ch["software_processing_allowed"], true);
    let podmic_ch = live_mixer["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == "sim-podmic-usb")
        .expect("sim-podmic-usb channel in mixer_get");
    assert_eq!(podmic_ch["software_processing_allowed"], false);

    let (ok, lock_err) = mcp.write_tool(
        "mixer_set",
        json!({ "channel": "pw:fake-mic", "param": "trim.gain", "value": 2.0 }),
    );
    assert!(
        !ok,
        "mixer_set on pw:fake-mic must be blocked during active recording: {lock_err}"
    );
    assert!(
        lock_err.contains("active recording"),
        "expected active recording lock message, got: {lock_err}"
    );

    let (ok, podmic_err) = mcp.write_tool(
        "mixer_set",
        json!({ "channel": "sim-podmic-usb", "param": "trim.gain", "value": 2.0 }),
    );
    assert!(
        !ok,
        "mixer_set on PodMic USB must be refused per D17.6: {podmic_err}"
    );
    assert!(
        podmic_err.contains("PodMic USB"),
        "expected PodMic USB D17.6 message, got: {podmic_err}"
    );

    // Ensure >= 1.0 s (48,000 frames) recorded before pausing.
    assert!(
        eventually(Duration::from_secs(4), || {
            let st = mcp.tool_json("studio_status", json!({}));
            st["position_frames"].as_u64().unwrap_or(0) >= 48_000
        }),
        "recording did not reach 48,000 frames before pause"
    );

    // 2. `record_pause` works immediately without confirmation.
    let paused = mcp.write_json("record_pause", json!({ "reason": "checking levels" }));
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["paused_by"], "assistant");
    assert_eq!(paused["pause_count"], 1);
    let paused_frames = paused["position_frames"].as_u64().unwrap();
    assert!(paused_frames >= 48_000, "{paused}");

    std::thread::sleep(Duration::from_millis(250));
    let still_paused = mcp.tool_json("studio_status", json!({}));
    assert_eq!(still_paused["state"], "paused");
    assert_eq!(
        still_paused["position_frames"].as_u64().unwrap(),
        paused_frames,
        "frames must not accumulate while paused"
    );

    // `record_request_resume` returns `pending` and does NOT resume until confirmed via IPC.
    let resume_pending = mcp.write_json("record_request_resume", json!({ "mode": "here" }));
    assert_eq!(resume_pending["status"], "pending", "{resume_pending}");
    let resume_pending_id = resume_pending["pending_id"]
        .as_str()
        .expect("resume pending_id")
        .to_owned();

    let unresumed = mcp.tool_json("studio_status", json!({}));
    assert_eq!(unresumed["state"], "paused");
    assert_eq!(
        unresumed["position_frames"].as_u64().unwrap(),
        paused_frames
    );

    let (resolved_resume, resumed_status) = confirm_pending_ipc(&daemon.socket, &resume_pending_id);
    assert_eq!(resolved_resume.state, PendingState::Confirmed);
    assert!(matches!(
        resolved_resume.action,
        PendingAction::ResumeRecording {
            mode: ResumeMode::Here,
            ..
        }
    ));
    assert_eq!(resumed_status.state, StudioTransportState::Recording);

    // Record at least 1.0 s more after resume so total >= 2.0 s (96,000+ frames).
    assert!(
        eventually(Duration::from_secs(4), || {
            let st = mcp.tool_json("studio_status", json!({}));
            st["state"] == "recording"
                && st["position_frames"].as_u64().unwrap_or(0) >= paused_frames + 48_000
        }),
        "frames did not resume advancing after confirmed resume"
    );

    // `record_stop` works immediately without confirmation and returns to zero idle engine
    // processes/threads.
    let stopped = mcp.write_json("record_stop", json!({}));
    assert_eq!(stopped["state"], "stopped");
    assert_idle(pid, &daemon.socket, &at_rest);

    // 3b. Small-step mixer changes & `mixer_undo` on `pw:fake-mic` (when stopped).
    let before_mix = mcp.tool_json("mixer_get", json!({}));
    assert_eq!(before_mix["can_undo"], false);
    assert_eq!(
        mixer_param(&before_mix, "pw:fake-mic", "trim.gain")["value"],
        0.0
    );
    assert_eq!(
        mixer_param(&before_mix, "pw:fake-mic", "body.amount")["value"],
        20.0
    );

    // Large dB step (> 6 dB) is refused.
    let (ok, err_db) = mcp.write_tool(
        "mixer_set",
        json!({ "channel": "pw:fake-mic", "param": "trim.gain", "value": 8.0 }),
    );
    assert!(!ok, "large > 6 dB step must be refused: {err_db}");
    assert!(err_db.contains("at most 6 dB"), "{err_db}");

    // Large percentage step (> 10%) is refused.
    let (ok, err_pct) = mcp.write_tool(
        "mixer_set",
        json!({ "channel": "pw:fake-mic", "param": "body.amount", "value": 50.0 }),
    );
    assert!(!ok, "large > 10% step must be refused: {err_pct}");
    assert!(err_pct.contains("at most 10 %"), "{err_pct}");

    // Small dB step (<= 6 dB) succeeds.
    let set_db = mcp.write_json(
        "mixer_set",
        json!({ "channel": "pw:fake-mic", "param": "trim.gain", "value": 3.5 }),
    );
    assert_eq!(set_db["value"], 3.5);
    assert_eq!(set_db["was"], 0.0);
    assert_eq!(set_db["undoable"], true);

    // Small percentage step (<= 10%) succeeds.
    let set_pct = mcp.write_json(
        "mixer_set",
        json!({ "channel": "pw:fake-mic", "param": "body.amount", "value": 25.0 }),
    );
    assert_eq!(set_pct["value"], 25.0);
    assert_eq!(set_pct["was"], 20.0);
    assert_eq!(set_pct["undoable"], true);

    let after_mix = mcp.tool_json("mixer_get", json!({}));
    assert_eq!(after_mix["can_undo"], true);
    assert_eq!(
        mixer_param(&after_mix, "pw:fake-mic", "trim.gain")["value"],
        3.5
    );
    assert_eq!(
        mixer_param(&after_mix, "pw:fake-mic", "body.amount")["value"],
        25.0
    );

    // `mixer_undo` reverts both assistant changes cleanly.
    let undone_1 = mcp.write_json("mixer_undo", json!({}));
    assert_eq!(
        mixer_param(&undone_1, "pw:fake-mic", "body.amount")["value"],
        20.0
    );
    assert_eq!(undone_1["can_undo"], true);

    let undone_2 = mcp.write_json("mixer_undo", json!({}));
    assert_eq!(
        mixer_param(&undone_2, "pw:fake-mic", "trim.gain")["value"],
        0.0
    );
    assert_eq!(
        mixer_param(&undone_2, "pw:fake-mic", "body.amount")["value"],
        20.0
    );
    assert_eq!(undone_2["can_undo"], false);

    // 4. Editing & undo via MCP (`list_takes`, `get_take`, `cut`, `undo_assistant_edit`).
    let takes = mcp.tool_json("list_takes", json!({}));
    assert!(
        takes["takes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == take_id && t["name"] == "MCP E2E Take" && t["state"] == "complete"),
        "take {take_id} missing in list_takes: {takes}"
    );

    let take_before = mcp.tool_json("get_take", json!({ "take": take_id }));
    let raw_frames = take_before["summary"]["frames"].as_u64().unwrap();
    assert!(
        raw_frames >= 96_000,
        "expected >= 96,000 frames: {take_before}"
    );
    assert_eq!(take_before["summary"]["edited_frames"], raw_frames);
    assert!(take_before["edits"]["cuts"].as_array().unwrap().is_empty());

    let cut_from = 12_000u64;
    let cut_to = 36_000u64;
    let cut_len = cut_to - cut_from;
    let cut_res = mcp.write_json(
        "cut",
        json!({
            "take": take_id,
            "from_frame": cut_from,
            "to_frame": cut_to,
            "why": "retake",
        }),
    );
    assert_eq!(cut_res["version"], 1);
    assert_eq!(cut_res["by"], "assistant");
    assert_eq!(cut_res["edited_frames"], raw_frames - cut_len);

    let take_after_cut = mcp.tool_json("get_take", json!({ "take": take_id }));
    assert_eq!(take_after_cut["summary"]["frames"], raw_frames);
    assert_eq!(
        take_after_cut["summary"]["edited_frames"],
        raw_frames - cut_len
    );
    assert_eq!(
        take_after_cut["edits"]["edited_frames"],
        raw_frames - cut_len
    );
    assert_eq!(take_after_cut["edits"]["cuts"].as_array().unwrap().len(), 1);

    let history = mcp.tool_json("edit_history", json!({ "take": take_id }));
    assert_eq!(history["version"], 1);
    assert_eq!(history["cursor"], 1);
    assert_eq!(history["can_undo"], true);
    assert_eq!(history["steps"][0]["by"], "assistant");

    let undo_res = mcp.write_json("undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(undo_res["edited_frames"], raw_frames);

    let take_after_undo = mcp.tool_json("get_take", json!({ "take": take_id }));
    assert_eq!(take_after_undo["summary"]["edited_frames"], raw_frames);
    assert!(
        take_after_undo["edits"]["cuts"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 5. Clean up & script round-trip via MCP (`load_script` -> `get_script` -> `prompter_status`,
    //    `find_silences`, `measure_loudness`).
    let loaded_script = mcp.write_json(
        "load_script",
        json!({
            "text": "# Intro\nWelcome to Norse Voice.\n[pause]\nLet us test the studio.\n"
        }),
    );
    assert_eq!(loaded_script["loaded"], true, "{loaded_script}");
    assert_eq!(loaded_script["line_count"], 2, "{loaded_script}");
    assert!(loaded_script["section_count"].as_u64().unwrap() >= 1);
    assert!(loaded_script["total_words"].as_u64().unwrap() >= 8);
    let line1_id = loaded_script["lines"][0]["id"]
        .as_str()
        .expect("line 1 id")
        .to_owned();
    let line2_id = loaded_script["lines"][1]["id"]
        .as_str()
        .expect("line 2 id")
        .to_owned();
    assert!(line1_id.starts_with("L-") && line2_id.starts_with("L-"));
    assert_ne!(line1_id, line2_id);

    let fetched_script = mcp.tool_json("get_script", json!({}));
    assert_eq!(fetched_script["loaded"], true);
    assert_eq!(fetched_script["line_count"], 2);
    assert_eq!(fetched_script["lines"][0]["id"], line1_id);
    assert_eq!(fetched_script["lines"][1]["id"], line2_id);
    assert_eq!(
        fetched_script["lines"][0]["text"],
        "Welcome to Norse Voice."
    );
    assert_eq!(
        fetched_script["lines"][1]["text"],
        "Let us test the studio."
    );

    let prompter = mcp.tool_json("prompter_status", json!({}));
    assert_eq!(prompter["loaded"], true);
    assert_eq!(prompter["mode"], "manual");
    assert_eq!(prompter["line_index"], 0);
    assert_eq!(prompter["line_id"], line1_id);

    let silences = mcp.tool_json(
        "find_silences",
        json!({ "take": take_id, "threshold_db": -40.0 }),
    );
    assert_eq!(silences["take"], take_id);
    assert_eq!(
        silences["finding_count"], 0,
        "continuous -20 dBFS sine must have zero silences below -40 dBFS: {silences}"
    );
    let below_minus10 = mcp.tool_json(
        "find_silences",
        json!({ "take": take_id, "threshold_db": -10.0, "min_s": 0.5 }),
    );
    assert_eq!(below_minus10["finding_count"], 1, "{below_minus10}");
    let strength = below_minus10["findings"][0]["strength_db"]
        .as_f64()
        .expect("strength_db");
    // The merged voice is in the mix once: -23 dB RMS, and -3 dB a side in the middle.
    assert!(
        (-27.5..=-24.5).contains(&strength),
        "expected ~ -26 dBFS mean level in {below_minus10}"
    );

    let loudness = mcp.tool_json("measure_loudness", json!({ "take": take_id }));
    assert_eq!(loudness["take"], take_id);
    let lufs_i = loudness["loudness"]["lufs_i"]
        .as_f64()
        .expect("finite lufs_i");
    assert!(
        (-25.0..=-15.0).contains(&lufs_i),
        "unexpected -20 dBFS sine LUFS: {loudness}"
    );
    assert!(loudness["loudness"]["true_peak_dbtp"].as_f64().is_some());
    assert_idle(pid, &daemon.socket, &at_rest);

    // 6. Bounded export via MCP:
    //    - arbitrary / unapproved folder outside Export/ is rejected
    //    - default Export/ succeeds and writes a valid WAV verified via `export_status` + `hound`.
    let outside_dir = env.temp.0.join("arbitrary-outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let (ok, export_err) = mcp.write_tool(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "folder": outside_dir,
        }),
    );
    assert!(
        !ok,
        "export to unapproved folder outside Export/ must be rejected: {export_err}"
    );
    assert!(
        export_err.contains("D17.29") && export_err.contains("Export/"),
        "expected D17.29 Export/ bound message, got: {export_err}"
    );
    assert_eq!(
        fs::read_dir(&outside_dir).unwrap().count(),
        0,
        "rejected export must not write any files"
    );

    let default_export_dir = take_dir.join("Export");
    let traversal = format!("{}/../arbitrary-outside", default_export_dir.display());
    let (ok, trav_err) = mcp.write_tool(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "folder": traversal,
        }),
    );
    assert!(
        !ok,
        "export with '..' traversal must be rejected: {trav_err}"
    );
    assert!(trav_err.contains(".."), "{trav_err}");

    let started_export = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
        }),
    );
    let job_id = started_export["job"]
        .as_str()
        .expect("export job id")
        .to_owned();
    assert_eq!(
        PathBuf::from(started_export["target_dir"].as_str().unwrap()),
        default_export_dir
    );

    let mut final_export = J::Null;
    assert!(
        eventually(Duration::from_secs(15), || {
            final_export = mcp.tool_json("export_status", json!({ "job": job_id }));
            let st = final_export["state"].as_str().unwrap_or("");
            assert_ne!(st, "failed", "export job failed: {final_export}");
            st == "done"
        }),
        "timed out waiting for export_status == done: {final_export}"
    );

    let exported_files = final_export["files"].as_array().unwrap();
    assert_eq!(exported_files.len(), 1, "{final_export}");
    let wav_path = PathBuf::from(exported_files[0]["path"].as_str().unwrap());
    assert!(
        wav_path.starts_with(&default_export_dir),
        "exported file {} outside default Export/ dir {}",
        wav_path.display(),
        default_export_dir.display()
    );
    assert!(
        wav_path.is_file(),
        "missing exported WAV {}",
        wav_path.display()
    );
    assert_eq!(exported_files[0]["frames"], raw_frames);

    // Validate exported WAV via `hound`.
    let mut reader = WavReader::open(&wav_path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, 48_000);
    assert_eq!(spec.channels, 1);
    assert_eq!(spec.sample_format, HoundSampleFormat::Int);
    assert_eq!(spec.bits_per_sample, 24);
    assert_eq!(u64::from(reader.duration()), raw_frames);
    let max_sample = reader
        .samples::<i32>()
        .map(|s| (s.unwrap() as f32 / 8_388_607.0).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_sample > 0.05,
        "exported WAV has unexpectedly quiet audio: peak={max_sample}"
    );

    // 7. Zero idle `norse-voice-engine` child processes and zero studio worker threads after
    //    export and after cleanly closing `norse-voice-mcp`.
    assert_idle(pid, &daemon.socket, &at_rest);
    mcp.close();
    assert_idle(pid, &daemon.socket, &at_rest);
}
