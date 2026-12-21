//! End-to-end Wave A5 MCP integration tests exercising the real compiled binaries:
//! `norse-voice-mcp` (over stdin/stdout JSON-RPC pipe) -> `norse-voiced` ->
//! `norse-voice-engine --audio-fake` (`FakeBackend`).
//!
//! Covers Wave A5 Pulje 1 & 2 features:
//! - `analyse_start` + `analyse_cancel` (plus `fill_room_tone` `capture_only`, `get_take.room_tone`)
//! - `mixer_set_many` (single `"Assistant"` undo step, ±6 dB step rejection, PodMic D17.6, recording lock)
//! - `mixer_copy_ab` (single `"Assistant"` undo step, PodMic D17.6, recording lock)
//! - `save_voice_preset` with explicit `values` (`create_only: true`)
//! - `prompter_prev_line` and `prompter_set` (`wpm` while recording, `line`/`mode`/`wpm` while paused)
//! - Zero idle child processes and zero studio worker threads after tests finish.

mod common;

use common::{Temp, binary};
use nv_ipc::{
    AudioStatus, Client, Event, PendingConfirmation, Request, Response, StudioCaller, StudioStatus,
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

struct EventCollector {
    rx: Receiver<Event>,
    stopper: nv_ipc::EventsStop,
    thread: Option<JoinHandle<()>>,
}

impl EventCollector {
    fn connect(socket: &Path) -> Self {
        let client = Client::connect_to(socket, "nv-it-a5-events").unwrap();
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

    fn wait_for(&self, timeout: Duration, mut pred: impl FnMut(&Event) -> bool) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(ev) if pred(&ev) => return Some(ev),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        None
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
    let mut client = Client::connect_to(socket, "nv-it-a5-app").unwrap();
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
    let mut client = Client::connect_to(socket, "nv-it-a5-audio-status").unwrap();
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
                || t.starts_with("nv-analysis")
                || t.starts_with("nv-clean")
                || t.starts_with("nv-playback")
                || t.starts_with("nv-prompter")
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
fn studio_a5_mcp_end_to_end_analysis_mixer_presets_and_prompter() {
    let env = StudioEnv::new();
    let Some(daemon) = RunningDaemon::start(&env, "podmic-usb,wireless-micro") else {
        return;
    };
    let mcp_bin = binary("norse-voice-mcp").expect("norse-voice-mcp");
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    let mut mcp = Mcp::start(&mcp_bin, &env);
    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "nv-it-a5", "version": "0" }
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "norse-voice-mcp");
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // Verify new Wave A5 tools exist, and Compare / Listen are NOT exposed to agents.
    let tools = mcp.request("tools/list", json!({}));
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in [
        "analyse_start",
        "analyse_cancel",
        "mixer_set_many",
        "mixer_copy_ab",
        "prompter_prev_line",
    ] {
        assert!(
            tool_names.contains(&expected),
            "expected MCP tool {expected} in {tool_names:?}"
        );
    }
    assert!(
        !tool_names
            .iter()
            .any(|n| n.contains("compare") || n.contains("listen")),
        "Compare/Listen must never be exposed to agents: {tool_names:?}"
    );

    // -------------------------------------------------------------------------
    // 1. Teleprompter script, segments, prompter_prev_line & prompter_set
    //    across Idle -> Recording -> Paused -> Stopped
    // -------------------------------------------------------------------------
    let script_res = mcp.write_json(
        "load_script",
        json!({
            "text": "> Warm smile\nFirst *line* // intro.\nSecond line.\n[pause]\nThird line.\n"
        }),
    );
    assert_eq!(script_res["loaded"], true);
    assert_eq!(script_res["line_count"], 3);
    assert!(
        script_res["lines"][0]["segments"]
            .as_array()
            .is_some_and(|segs| !segs.is_empty()),
        "expected StudioScriptLine.segments in load_script: {script_res}"
    );

    let jumped_idle = mcp.write_json(
        "prompter_set",
        json!({ "mode": "fixed-speed", "wpm": 160, "line": 2 }),
    );
    assert_eq!(jumped_idle["mode"], "fixed-speed");
    assert_eq!(jumped_idle["wpm"], 160);
    assert_eq!(jumped_idle["line_index"], 2);

    let prev_idle = mcp.write_json("prompter_prev_line", json!({}));
    assert_eq!(prev_idle["line_index"], 1);

    let status_idle = mcp.tool_json("prompter_status", json!({}));
    assert!(status_idle.get("voice_active").is_some());
    assert!(status_idle.get("waiting_for_manual_pause").is_some());

    // Start recording a take (~2 s) on pw:fake-mic so we can test locks, prompter, and analysis.
    let pending_start = mcp.write_json(
        "record_request_start",
        json!({
            "name": "A5 MCP E2E Take",
            "sources": ["pw:fake-mic"],
        }),
    );
    let pending_id = pending_start["pending_id"].as_str().unwrap().to_owned();
    let (_, started) = confirm_pending_ipc(&daemon.socket, &pending_id);
    assert_eq!(started.state, StudioTransportState::Recording);
    let take_id = started.take_id.expect("take_id");

    assert!(
        eventually(Duration::from_secs(4), || {
            let st = mcp.tool_json("studio_status", json!({}));
            st["state"] == "recording" && st["position_frames"].as_u64().unwrap_or(0) >= 48_000
        }),
        "recording did not advance to 48,000 frames"
    );

    // While Recording:
    // - mixer_set_many and mixer_copy_ab are blocked by recording lock
    // - prompter_set allows `wpm`, refuses `line`/`mode`; prompter_prev_line works, load_script refused
    let (ok, err_batch_rec) = mcp.write_tool(
        "mixer_set_many",
        json!({
            "channel": "sim-wireless-micro",
            "params": [{ "param": "trim.gain", "value": 1.0 }]
        }),
    );
    assert!(
        !ok && err_batch_rec.contains("active recording"),
        "{err_batch_rec}"
    );

    let (ok, err_copy_rec) = mcp.write_tool(
        "mixer_copy_ab",
        json!({ "channel": "sim-wireless-micro", "from": "a" }),
    );
    assert!(
        !ok && err_copy_rec.contains("active recording"),
        "{err_copy_rec}"
    );

    let (ok, err_mode_rec) = mcp.write_tool("prompter_set", json!({ "mode": "manual" }));
    assert!(
        !ok && err_mode_rec.contains("Stop or pause"),
        "{err_mode_rec}"
    );

    let (ok, err_line_rec) = mcp.write_tool("prompter_set", json!({ "line": 0 }));
    assert!(
        !ok && err_line_rec.contains("Stop or pause"),
        "{err_line_rec}"
    );

    let (ok, prev_rec) = mcp.write_tool("prompter_prev_line", json!({}));
    assert!(ok, "{prev_rec}");

    let (ok, err_load_rec) = mcp.write_tool("load_script", json!({ "text": "Blocked." }));
    assert!(
        !ok && err_load_rec.contains("active or paused"),
        "{err_load_rec}"
    );

    let wpm_rec = mcp.write_json("prompter_set", json!({ "wpm": 185 }));
    assert_eq!(wpm_rec["wpm"], 185);

    // Pause -> prompter_set allows line/mode/wpm and prompter_prev_line works; load_script still blocked.
    let paused = mcp.write_json("record_pause", json!({ "reason": "a5 check" }));
    assert_eq!(paused["state"], "paused");

    let (ok, err_load_paused) = mcp.write_tool("load_script", json!({ "text": "Blocked." }));
    assert!(
        !ok && err_load_paused.contains("active or paused"),
        "{err_load_paused}"
    );

    let paused_set = mcp.write_json(
        "prompter_set",
        json!({ "mode": "manual", "wpm": 150, "line": 2 }),
    );
    assert_eq!(paused_set["mode"], "manual");
    assert_eq!(paused_set["wpm"], 150);
    assert_eq!(paused_set["line_index"], 2);

    let paused_prev = mcp.write_json("prompter_prev_line", json!({}));
    assert_eq!(paused_prev["line_index"], 1);

    // Stop recording and verify idle before mixer & analysis tests.
    let stopped = mcp.write_json("record_stop", json!({}));
    assert_eq!(stopped["state"], "stopped");
    assert_idle(pid, &daemon.socket, &at_rest);

    // -------------------------------------------------------------------------
    // 2. mixer_set_many, mixer_copy_ab, save_voice_preset (explicit values)
    // -------------------------------------------------------------------------
    let wm = "sim-wireless-micro";
    let pm = "sim-podmic-usb";

    // PodMic USB D17.6 rejects mixer_set_many and mixer_copy_ab.
    let (ok, pm_many_err) = mcp.write_tool(
        "mixer_set_many",
        json!({
            "channel": pm,
            "params": [{ "param": "voice-eq.presence", "value": 1.0 }]
        }),
    );
    assert!(!ok && pm_many_err.contains("PodMic USB"), "{pm_many_err}");

    let (ok, pm_copy_err) = mcp.write_tool("mixer_copy_ab", json!({ "channel": pm, "from": "a" }));
    assert!(!ok && pm_copy_err.contains("PodMic USB"), "{pm_copy_err}");

    // Atomic ±6 dB step rejection leaves first valid param untouched.
    let before_mix = mcp.tool_json("mixer_get", json!({}));
    let orig_pres = mixer_param(&before_mix, wm, "voice-eq.presence")["value"]
        .as_f64()
        .unwrap();
    let orig_trim = mixer_param(&before_mix, wm, "trim.gain")["value"]
        .as_f64()
        .unwrap();
    let (ok, step_err) = mcp.write_tool(
        "mixer_set_many",
        json!({
            "channel": wm,
            "params": [
                { "block": "voice-eq", "param": "presence", "value": 2.0 },
                { "param": "trim.gain", "value": 8.5 }
            ]
        }),
    );
    assert!(!ok && step_err.contains("at most 6 dB"), "{step_err}");
    let after_rejected = mcp.tool_json("mixer_get", json!({}));
    assert_eq!(
        mixer_param(&after_rejected, wm, "voice-eq.presence")["value"],
        orig_pres
    );
    assert_eq!(
        mixer_param(&after_rejected, wm, "trim.gain")["value"],
        orig_trim
    );

    // Subscribe to events briefly to verify single "Assistant" undo step + StudioMixerChanged.
    {
        let events = EventCollector::connect(&daemon.socket);

        let applied_many = mcp.write_json(
            "mixer_set_many",
            json!({
                "channel": wm,
                "params": [
                    { "block": "voice-eq", "param": "presence", "value": 2.5 },
                    { "param": "trim.gain", "value": 3.0 },
                    { "block": "body", "param": "amount", "value": 25.0 }
                ]
            }),
        );
        assert_eq!(applied_many["applied_count"], 3);
        assert_eq!(applied_many["can_undo"], true);
        assert_eq!(
            mixer_param(&applied_many, wm, "voice-eq.presence")["value"],
            2.5
        );
        assert_eq!(mixer_param(&applied_many, wm, "trim.gain")["value"], 3.0);
        assert_eq!(mixer_param(&applied_many, wm, "body.amount")["value"], 25.0);

        let ev = events.wait_for(Duration::from_secs(3), |e| {
            matches!(
                e,
                Event::StudioMixerChanged {
                    by: Some(StudioCaller::Agent),
                    step_id: Some(_),
                    ..
                }
            )
        });
        assert!(ev.is_some(), "expected StudioMixerChanged from Agent");

        // Single mixer_undo reverts all 3 params in ONE step.
        let undone = mcp.write_json("mixer_undo", json!({}));
        assert_eq!(undone["can_undo"], false);
        assert_eq!(
            mixer_param(&undone, wm, "voice-eq.presence")["value"],
            orig_pres
        );
        assert_eq!(mixer_param(&undone, wm, "trim.gain")["value"], orig_trim);

        // Apply on A, copy A -> B via mixer_copy_ab, switch to B to verify, then undo both.
        mcp.write_json(
            "mixer_set_many",
            json!({
                "channel": wm,
                "params": [{ "param": "voice-eq.presence", "value": 3.0 }]
            }),
        );
        let copied = mcp.write_json("mixer_copy_ab", json!({ "channel": wm, "from": "a" }));
        assert_eq!(copied["from"], "a");
        assert_eq!(copied["to"], "b");
        assert_eq!(copied["undoable"], true);

        mcp.write_json("mixer_ab", json!({ "channel": wm, "slot": "b" }));
        let slot_b = mcp.tool_json("mixer_get", json!({}));
        assert_eq!(mixer_param(&slot_b, wm, "voice-eq.presence")["value"], 3.0);

        // Undo slot switch and copy A -> B (single step) and set_many.
        mcp.write_json("mixer_undo", json!({}));
        mcp.write_json("mixer_undo", json!({}));
        let back = mcp.write_json("mixer_undo", json!({}));
        assert_eq!(back["can_undo"], false);
    }

    // save_voice_preset with explicit values (without channel) + create_only refusal.
    let saved_preset = mcp.write_json(
        "save_voice_preset",
        json!({
            "name": "A5 E2E Voice",
            "values": [
                { "block": "voice-eq", "param": "enabled", "value": true },
                { "param": "voice-eq.presence", "value": 3.5 },
                { "param": "high-pass.enabled", "value": true },
                { "param": "high-pass.freq", "value": 95 }
            ]
        }),
    );
    assert_eq!(saved_preset["name"], "A5 E2E Voice");
    assert_eq!(saved_preset["built_in"], false);
    assert!(saved_preset["channel"].is_null());

    let (ok, dup_err) = mcp.write_tool(
        "save_voice_preset",
        json!({
            "name": "a5 e2e voice",
            "values": [{ "param": "voice-eq.presence", "value": 1.0 }]
        }),
    );
    assert!(
        !ok && dup_err.contains("Overwriting a voice preset"),
        "{dup_err}"
    );

    let applied_preset = mcp.write_json(
        "mixer_preset",
        json!({ "channel": wm, "name": "A5 E2E Voice" }),
    );
    assert_eq!(
        mixer_param(&applied_preset, wm, "voice-eq.presence")["value"],
        3.5
    );

    // -------------------------------------------------------------------------
    // 3. analyse_start + analyse_cancel + fill_room_tone capture_only + get_take
    // -------------------------------------------------------------------------
    {
        let events = EventCollector::connect(&daemon.socket);

        let started_job = mcp.write_json(
            "analyse_start",
            json!({
                "take": take_id,
                "kind": "loudness",
            }),
        );
        let job_id = started_job["job_id"].as_str().expect("job_id").to_owned();
        assert_eq!(started_job["mutating"], false);

        let done_ev = events.wait_for(Duration::from_secs(10), |e| {
            matches!(
                e,
                Event::StudioAnalysisDone {
                    job_id: ev_job,
                    cancelled: false,
                    result: Some(_),
                    ..
                } if ev_job == &job_id
            )
        });
        assert!(
            done_ev.is_some(),
            "expected StudioAnalysisDone for {job_id}"
        );

        // Start a second background job and cancel it via analyse_cancel.
        let job2 = mcp.write_json(
            "analyse_start",
            json!({
                "take": take_id,
                "kind": "silences",
                "threshold_db": -40.0,
            }),
        );
        let job2_id = job2["job_id"].as_str().expect("job2_id").to_owned();
        let cancel_res = mcp.write_json("analyse_cancel", json!({ "job": job2_id }));
        assert_eq!(cancel_res["job_id"], job2_id);
    }

    // Room tone capture_only surfaces in get_take.room_tone without mutating edit list.
    let cap_rt = mcp.write_json(
        "fill_room_tone",
        json!({
            "take": take_id,
            "capture_from_frame": 0,
            "capture_only": true,
        }),
    );
    assert_eq!(cap_rt["capture_only"], true);
    assert_eq!(cap_rt["undoable"], false);
    assert!(cap_rt["applied"].is_null());

    let detail = mcp.tool_json("get_take", json!({ "take": take_id }));
    assert_eq!(detail["room_tone"]["captured"], true);
    assert_eq!(detail["room_tone"]["from_frame"], 0);
    assert_eq!(detail["room_tone"]["filled_spans"], 0);
    assert!(detail["room_tone"]["level_db"].as_f64().is_some());

    // Zero idle processes/threads after everything finishes and after mcp closes.
    assert_idle(pid, &daemon.socket, &at_rest);
    mcp.close();
    assert_idle(pid, &daemon.socket, &at_rest);
}
