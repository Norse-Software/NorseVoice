//! End-to-end Soundboard MCP integration tests exercising the real compiled binaries:
//! `norse-voice-mcp` (over stdin/stdout JSON-RPC pipe) -> `norse-voiced` ->
//! `norse-voice-engine --audio-fake` (`FakeBackend`), plus GUI IPC controls.
//!
//! No real audio hardware, PipeWire session, or system logind D-Bus is touched.

mod common;

use common::{Temp, binary};
use nv_ipc::{
    AudioStatus, Client, Request, Response, SoundboardStatus, StudioCaller, StudioStatus,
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
/// and an `Audio` folder inside `$HOME`.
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
                "clientInfo": { "name": "nv-it-soundboard", "version": "0" }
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

fn audio_status(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "gui").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn soundboard_status_ipc(socket: &Path) -> SoundboardStatus {
    let mut client = Client::connect_to(socket, "gui").unwrap();
    match client.call(&Request::SoundboardStatus).unwrap() {
        Response::SoundboardStatus { status } => status,
        other => panic!("expected SoundboardStatus, got {other:?}"),
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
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

#[test]
fn soundboard_mcp_full_flow_and_path_rules() {
    let env = IsolatedEnv::new();
    let Some((daemon, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    let tools = mcp.request("tools/list", json!({}));
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for required in [
        "soundboard_list",
        "soundboard_status",
        "soundboard_create_bank",
        "soundboard_configure_pad",
        "soundboard_play",
        "soundboard_stop",
        "soundboard_stop_all",
        "soundboard_set_level",
    ] {
        assert!(
            tool_names.contains(&required),
            "expected MCP tool {required} in {tool_names:?}"
        );
    }

    // 1. `soundboard_list` and `soundboard_status` on fresh daemon.
    let initial_list = mcp.tool_json("soundboard_list", json!({}));
    assert!(
        initial_list["banks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "bank-1"
                && b["pads"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["id"] == "test-tone")),
        "missing default bank-1/test-tone in {initial_list}"
    );
    let initial_status = mcp.tool_json("soundboard_status", json!({}));
    assert_eq!(initial_status["allow_agent_soundboard"], false);
    assert_eq!(initial_status["lease_active"], false);
    assert_eq!(initial_status["surface_open"], false);
    assert_eq!(initial_status["available"], true);
    assert!(initial_status["active_pads"].as_array().unwrap().is_empty());

    // 2. `soundboard_create_bank` creates a new bank as an undoable assistant step.
    let created_bank = mcp.write_json(
        "soundboard_create_bank",
        json!({ "name": "MCP Effects", "id": "mcp-fx" }),
    );
    assert_eq!(created_bank["bank"]["id"], "mcp-fx");
    assert_eq!(created_bank["bank"]["name"], "MCP Effects");
    assert_eq!(created_bank["by"], "assistant");
    assert_eq!(created_bank["undoable"], true);

    // 3. Path rules in `soundboard_configure_pad`:
    //    - outside $HOME is refused
    //    - hidden paths inside $HOME are refused
    //    - `..` traversal is refused
    //    - valid WAV inside $HOME succeeds and persists pad + loudness metadata.
    let outside_dir = Temp::new();
    let outside_wav = outside_dir.0.join("outside.wav");
    write_tone_wav(&outside_wav, 1_500, 8_000);

    let (ok, outside_err) = mcp.write_tool(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "outside-pad",
            "audio_path": outside_wav,
        }),
    );
    assert!(
        !ok,
        "WAV outside $HOME must be rejected by soundboard_configure_pad: {outside_err}"
    );
    assert!(
        outside_err.contains("$HOME") || outside_err.contains("outside"),
        "expected $HOME refusal, got: {outside_err}"
    );

    let hidden_dir = env.temp.0.join(".hidden");
    fs::create_dir_all(&hidden_dir).unwrap();
    let hidden_dir_wav = hidden_dir.join("secret.wav");
    write_tone_wav(&hidden_dir_wav, 1_500, 8_000);
    let (ok, hidden_err) = mcp.write_tool(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "hidden-dir-pad",
            "audio_path": hidden_dir_wav,
        }),
    );
    assert!(
        !ok,
        "hidden directory WAV inside $HOME must be rejected: {hidden_err}"
    );
    assert!(
        hidden_err.contains("hidden"),
        "expected hidden path refusal, got: {hidden_err}"
    );

    let dotfile_wav = env.temp.0.join(".dotfile.wav");
    write_tone_wav(&dotfile_wav, 1_500, 8_000);
    let (ok, dotfile_err) = mcp.write_tool(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "dotfile-pad",
            "audio_path": dotfile_wav,
        }),
    );
    assert!(!ok, "hidden filename WAV must be rejected: {dotfile_err}");
    assert!(dotfile_err.contains("hidden"), "{dotfile_err}");

    let valid_wav = env.clips_src.join("stinger.wav");
    write_tone_wav(&valid_wav, 1_500, 8_000);
    let traversal_path = format!("{}/../Audio/stinger.wav", env.clips_src.display());
    let (ok, trav_err) = mcp.write_tool(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "traversal-pad",
            "audio_path": traversal_path,
        }),
    );
    assert!(!ok, "path with '..' must be rejected: {trav_err}");
    assert!(trav_err.contains(".."), "{trav_err}");

    let configured_1 = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "stinger",
            "slot": 0,
            "label": "Stinger",
            "tint": "accent",
            "mode": "loop",
            "fade_in_ms": 10,
            "fade_out_ms": 20,
            "normalize": true,
            "gain_db": -3.0,
            "audio_path": valid_wav,
        }),
    );
    assert_eq!(configured_1["bank_id"], "mcp-fx");
    assert_eq!(configured_1["by"], "assistant");
    assert_eq!(configured_1["undoable"], true);
    let pad = &configured_1["pad"];
    assert_eq!(pad["id"], "stinger");
    assert_eq!(pad["label"], "Stinger");
    assert_eq!(pad["slot"], 0);
    assert_eq!(pad["tint"], "accent");
    assert_eq!(pad["mode"], "loop");
    assert_eq!(pad["normalize"], true);
    assert_eq!(pad["gain_db"], -3.0);
    assert_eq!(pad["clip"]["storage"], "copied");
    assert!(
        pad["loudness"]["duration_ms"].as_u64().unwrap_or(0) >= 1_400,
        "expected loudness duration_ms in {configured_1}"
    );
    assert_eq!(pad["loudness"]["basis"], "integrated");
    assert_eq!(pad["loudness"]["target_lufs"], -18.0);
    assert_eq!(pad["loudness"]["ceiling_dbtp"], -1.0);
    assert!(pad["loudness"]["computed_gain_db"].as_f64().is_some());

    // Pad gain_db ±6 dB per-call step bound is enforced on updates too (-3.0 -> +4.0 = 7 dB).
    let (ok, pad_step_err) = mcp.write_tool(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "stinger",
            "gain_db": 4.0,
        }),
    );
    assert!(
        !ok,
        "pad gain_db step > 6 dB must be refused: {pad_step_err}"
    );
    assert!(pad_step_err.contains("6 dB"), "{pad_step_err}");

    // Verify pad and loudness metadata persisted via `soundboard_list`.
    let listed_fx = mcp.tool_json("soundboard_list", json!({ "bank_id": "mcp-fx" }));
    assert_eq!(listed_fx["bank_count"], 1);
    let persisted_pad = listed_fx["banks"][0]["pads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "stinger")
        .expect("stinger pad persisted in mcp-fx");
    assert_eq!(persisted_pad["loudness"], pad["loudness"]);
    assert_eq!(persisted_pad["gain_db"], -3.0);

    // Add a second loop pad so we can test `soundboard_stop_all` on multiple active pads.
    let valid_wav_2 = env.clips_src.join("bed.wav");
    write_tone_wav(&valid_wav_2, 1_500, 6_000);
    let configured_2 = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "mcp-fx",
            "pad_id": "bed",
            "slot": 1,
            "label": "Bed",
            "mode": "loop",
            "audio_path": valid_wav_2,
        }),
    );
    assert_eq!(configured_2["pad"]["id"], "bed");

    // 4. `soundboard_set_level` enforces ±6 dB step limit and blocks enabling virtual source.
    let (ok, bus_step_err) = mcp.write_tool("soundboard_set_level", json!({ "gain_db": -8.0 }));
    assert!(
        !ok,
        "bus gain_db step > 6 dB must be refused: {bus_step_err}"
    );
    assert!(bus_step_err.contains("6 dB"), "{bus_step_err}");

    let (ok, vs_err) = mcp.write_tool(
        "soundboard_set_level",
        json!({ "send_to_virtual_source": true }),
    );
    assert!(
        !ok,
        "enabling send_to_virtual_source via MCP must be refused: {vs_err}"
    );

    let level_1 = mcp.write_json(
        "soundboard_set_level",
        json!({ "gain_db": -4.5, "duck": true }),
    );
    assert_eq!(level_1["gain_db"], -4.5);
    assert_eq!(level_1["duck"], true);

    let level_2 = mcp.write_json("soundboard_set_level", json!({ "gain_db": -9.0 }));
    assert_eq!(level_2["gain_db"], -9.0);

    // 5. `soundboard_play`, `soundboard_stop`, and `soundboard_stop_all`.
    let play_1 = mcp.write_json(
        "soundboard_play",
        json!({ "bank_id": "mcp-fx", "pad_id": "stinger" }),
    );
    assert_eq!(play_1["lease_active"], true);
    let active_1 = play_1["active_pads"].as_array().unwrap();
    assert_eq!(active_1.len(), 1, "{play_1}");
    assert_eq!(active_1[0]["pad_id"], "stinger");
    assert_eq!(active_1[0]["by"], "assistant");

    assert!(
        eventually(Duration::from_secs(3), || {
            children(pid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "expected norse-voice-engine child process during soundboard playback"
    );
    let ast_playing = audio_status(&daemon.socket);
    assert!(ast_playing.running, "{ast_playing:?}");
    assert!(
        ast_playing.nodes.is_empty(),
        "soundboard playback must open zero mic capture nodes: {ast_playing:?}"
    );

    let stopped_one = mcp.write_json(
        "soundboard_stop",
        json!({ "pad_id": "stinger", "fade_ms": 20 }),
    );
    assert!(
        stopped_one["active_pads"].as_array().unwrap().is_empty(),
        "expected stinger stopped: {stopped_one}"
    );

    // Space starts to stay well clear of the 2 plays/s limiter while launching two pads.
    std::thread::sleep(Duration::from_millis(600));
    let play_a = mcp.write_json(
        "soundboard_play",
        json!({ "bank_id": "mcp-fx", "pad_id": "stinger" }),
    );
    assert_eq!(play_a["active_pads"].as_array().unwrap().len(), 1);

    std::thread::sleep(Duration::from_millis(600));
    let play_b = mcp.write_json(
        "soundboard_play",
        json!({ "bank_id": "mcp-fx", "pad_id": "bed" }),
    );
    assert_eq!(play_b["active_pads"].as_array().unwrap().len(), 2);

    let stopped_all = mcp.write_json("soundboard_stop_all", json!({ "fade_ms": 10 }));
    assert!(
        stopped_all["active_pads"].as_array().unwrap().is_empty(),
        "expected all pads stopped: {stopped_all}"
    );

    mcp.close();
    // Wait for 5 s SOUNDBOARD_IDLE_SHUTDOWN + margin and verify 0 engine children & idle threads.
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_millis(7_500));
}

#[test]
fn soundboard_mcp_recording_lock_and_stop_all_always_allowed() {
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

    // Configure two loop pads in default bank-1 so playback remains active until stopped.
    let wav_a = env.clips_src.join("alarm.wav");
    write_tone_wav(&wav_a, 1_500, 8_000);
    let _ = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "bank-1",
            "pad_id": "alarm",
            "slot": 1,
            "label": "Alarm",
            "mode": "loop",
            "audio_path": wav_a,
        }),
    );

    // 1. Start real studio recording as GUI user against fake audio source.
    let Response::StudioTransport { status: rec_st } = gui
        .call(&Request::StudioStart {
            name: Some("MCP Lock Test".into()),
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
    assert!(
        eventually(Duration::from_secs(3), || {
            studio_status_ipc(&daemon.socket).position_frames >= 2_400
        }),
        "fake audio frames did not advance during recording"
    );

    // 2. While recording is active (`allow_agent_soundboard == false`), `soundboard_play` and
    //    `soundboard_set_level` via MCP are refused cleanly.
    let sb_before = mcp.tool_json("soundboard_status", json!({}));
    assert_eq!(sb_before["allow_agent_soundboard"], false);

    let (ok, play_refused) = mcp.write_tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "alarm" }),
    );
    assert!(
        !ok,
        "soundboard_play via MCP must be refused during active recording: {play_refused}"
    );
    assert!(
        play_refused.contains("Allow the assistant to trigger soundboard clips"),
        "expected recording lock message, got: {play_refused}"
    );

    let (ok, level_refused) = mcp.write_tool("soundboard_set_level", json!({ "gain_db": -2.0 }));
    assert!(
        !ok,
        "soundboard_set_level via MCP must be refused during active recording: {level_refused}"
    );
    assert!(
        soundboard_status_ipc(&daemon.socket).active_pads.is_empty(),
        "refused MCP play must not start any pad"
    );
    assert_eq!(
        studio_status_ipc(&daemon.socket).state,
        StudioTransportState::Recording
    );

    // 3. GUI triggers playback -> MCP `soundboard_stop` STILL SUCCEEDS during active recording
    //    while `allow_agent_soundboard == false`.
    let Response::SoundboardStatus { status: gui_played } = gui
        .call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "alarm".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on GUI SoundboardPlay");
    };
    assert_eq!(gui_played.active_pads.len(), 1);

    let (ok, stop_text) = mcp.tool("soundboard_stop", json!({ "pad_id": "alarm" }));
    assert!(
        ok,
        "soundboard_stop via MCP must succeed during active recording: {stop_text}"
    );
    let stop_json: J = serde_json::from_str(&stop_text).unwrap();
    assert!(stop_json["active_pads"].as_array().unwrap().is_empty());

    // 4. Enable `allow_agent_soundboard`, trigger 2 rapid MCP starts + 3rd rate-limited burst,
    //    disable `allow_agent_soundboard` again, and verify `soundboard_stop_all` STILL SUCCEEDS
    //    immediately during active recording right after the rate-limit burst.
    let Response::SoundboardStatus { status: allowed } = gui
        .call(&Request::SoundboardSetAllowAgent { allow: true })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardSetAllowAgent(true)");
    };
    assert!(allowed.allow_agent_soundboard);

    let (ok1, text1) = mcp.tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "alarm" }),
    );
    assert!(
        ok1,
        "1st MCP play with allow_agent_soundboard=true failed: {text1}"
    );
    let (ok2, text2) = mcp.tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "test-tone" }),
    );
    assert!(
        ok2,
        "2nd MCP play within 1s with allow_agent_soundboard=true failed: {text2}"
    );
    let (ok3, burst_err) = mcp.tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "alarm" }),
    );
    assert!(
        !ok3,
        "3rd rapid soundboard_play within 1s must hit rate limit: {burst_err}"
    );
    assert!(
        burst_err.contains("at most 2 soundboard clips per second"),
        "expected 2/s rate limit refusal, got: {burst_err}"
    );

    let Response::SoundboardStatus { status: relocked } = gui
        .call(&Request::SoundboardSetAllowAgent { allow: false })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on SoundboardSetAllowAgent(false)");
    };
    assert!(!relocked.allow_agent_soundboard);
    assert!(
        !relocked.active_pads.is_empty(),
        "expected active pad before stop_all"
    );

    // Immediately (no sleep) call `soundboard_stop_all` right after rate-limit burst & re-lock.
    let (ok_stop_all, stop_all_text) = mcp.tool("soundboard_stop_all", json!({}));
    assert!(
        ok_stop_all,
        "soundboard_stop_all must always succeed during active recording and after rate-limit burst: {stop_all_text}"
    );
    let stop_all_json: J = serde_json::from_str(&stop_all_text).unwrap();
    assert!(stop_all_json["active_pads"].as_array().unwrap().is_empty());

    // 5. Stop recording cleanly and return to zero at idle.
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
    mcp.close();
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_millis(7_500));
}

#[test]
fn soundboard_mcp_rate_limit_and_zero_at_idle() {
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

    // Configure a loop pad so playback remains active until `soundboard_stop_all`.
    let wav = env.clips_src.join("rapid.wav");
    write_tone_wav(&wav, 1_500, 8_000);
    let _ = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "bank-1",
            "pad_id": "rapid-loop",
            "slot": 2,
            "label": "Rapid Loop",
            "mode": "loop",
            "audio_path": wav,
        }),
    );

    // Open the soundboard surface so the playback lease stays held until closed.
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

    // Wait >1s so the general 5/s write limiter is completely fresh before the rapid burst.
    std::thread::sleep(Duration::from_millis(1_100));

    // Fire 3 rapid `soundboard_play` calls with zero pacing: 1st and 2nd succeed, 3rd is refused
    // by the dedicated 2 starts/s limit.
    let (ok1, text1) = mcp.tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "rapid-loop" }),
    );
    assert!(ok1, "1st rapid soundboard_play must succeed: {text1}");

    let (ok2, text2) = mcp.tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "test-tone" }),
    );
    assert!(ok2, "2nd rapid soundboard_play must succeed: {text2}");

    let (ok3, rate_err) = mcp.tool(
        "soundboard_play",
        json!({ "bank_id": "bank-1", "pad_id": "rapid-loop" }),
    );
    assert!(
        !ok3,
        "3rd rapid soundboard_play within 1 second must be refused: {rate_err}"
    );
    assert!(
        rate_err.contains("at most 2 soundboard clips per second"),
        "expected 2/s rate limit error, got: {rate_err}"
    );

    // `soundboard_stop_all` still succeeds immediately without delay or rate-limit interference.
    let (ok_stop, stop_text) = mcp.tool("soundboard_stop_all", json!({}));
    assert!(
        ok_stop,
        "soundboard_stop_all must succeed immediately after rate limit refusal: {stop_text}"
    );
    let stop_json: J = serde_json::from_str(&stop_text).unwrap();
    assert!(stop_json["active_pads"].as_array().unwrap().is_empty());

    // Close surface -> wait for 5 s idle shutdown -> assert 0 engine child processes and idle state.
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

    assert_no_engine_or_workers(pid, &daemon.socket, Duration::from_millis(7_500));

    let sb_idle = mcp.tool_json("soundboard_status", json!({}));
    assert_eq!(sb_idle["lease_active"], false, "{sb_idle}");
    assert_eq!(sb_idle["surface_open"], false, "{sb_idle}");
    assert!(sb_idle["active_pads"].as_array().unwrap().is_empty());

    let ast_idle = audio_status(&daemon.socket);
    assert!(!ast_idle.running, "{ast_idle:?}");
    assert!(children(pid).is_empty(), "expected 0 engine children");

    drop(gui);
    mcp.close();
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(2));
}

/// "Make the mix available to other programs" (D17.54) through the real binaries: the CLI and
/// MCP switch it and read it, the service keeps the engine up for it alone, and while it is on
/// the assistant needs "Allow the assistant to trigger soundboard clips" to play a pad.
#[test]
fn voice_mix_switch_from_cli_and_mcp_and_the_soundboard_gate() {
    let env = IsolatedEnv::new();
    let Some((daemon, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let Some(ctl) = binary("norse-voice-ctl") else {
        return;
    };
    let pid = daemon.pid();
    let run = |args: &[&str]| {
        let mut c = Command::new(&ctl);
        c.arg("--socket").arg(&daemon.socket).args(args);
        env.apply_env(&mut c);
        let out = c.output().expect("run norse-voice-ctl");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // Off at first, and nothing runs for it.
    let (ok, out, err) = run(&["voice-mix"]);
    assert!(ok, "{err}");
    assert!(out.contains("Norse Voice Mix is off"), "{out}");
    assert!(!audio_status(&daemon.socket).running);
    // Routing the soundboard to it cannot be claimed while it is off.
    let (ok, _, err) = run(&["soundboard", "level", "--virtual", "on"]);
    assert!(!ok && err.contains("Norse Voice Mix is off"), "{err}");

    // On from the CLI: the engine starts for it alone and the source holds the microphone.
    let (ok, _, err) = run(&["voice-mix", "on"]);
    assert!(ok, "{err}");
    let active = || {
        let (_, out, _) = run(&["--json", "voice-mix"]);
        serde_json::from_str::<J>(out.trim()).unwrap_or(J::Null)
    };
    assert!(
        eventually(Duration::from_secs(10), || {
            let s = active();
            s["active"] == true
                && s["node"] == "norse_voice.mix"
                && s["devices"] == json!(["sim-podmic-usb"])
        }),
        "the source did not come up: {}",
        active()
    );
    let (_, out, _) = run(&["voice-mix", "status"]);
    assert!(
        out.contains("choose it as the microphone in OBS, Discord or Audacity"),
        "{out}"
    );
    assert!(audio_status(&daemon.socket).running);
    assert!(
        fs::read_to_string(env.temp.0.join("config/norse-voice/config.toml"))
            .unwrap()
            .contains("voice-mix = true"),
        "the switch is saved in config.toml"
    );

    // MCP reads it, and the assistant may not play a pad into it without the D17.33 switch.
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();
    let s = mcp.tool_json("get_voice_mix", json!({}));
    assert_eq!(s["on"], true, "{s}");
    assert_eq!(s["description"], "Norse Voice Mix");
    let wav = env.clips_src.join("vm.wav");
    write_tone_wav(&wav, 300, 8_000);
    let _ = mcp.write_json(
        "soundboard_configure_pad",
        json!({
            "bank_id": "bank-1", "pad_id": "vm", "slot": 1, "label": "VM", "audio_path": wav,
        }),
    );
    let sb = soundboard_status_ipc(&daemon.socket);
    assert!(sb.virtual_source_active, "{sb:?}");
    let (ok, refused) = mcp.write_tool("soundboard_play", json!({ "pad_id": "vm" }));
    assert!(!ok, "the assistant must not play into the mix: {refused}");
    let mut gui = daemon.client("gui");
    assert!(matches!(
        gui.call(&Request::SoundboardSetAllowAgent { allow: true })
            .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    let (ok, played) = mcp.write_tool("soundboard_play", json!({ "pad_id": "vm" }));
    assert!(ok, "with the switch on the assistant may play: {played}");

    // Off from MCP: the node goes and, with nothing else holding it, the engine stops.
    let s = mcp.write_json("set_voice_mix", json!({ "on": false }));
    assert_eq!(s["on"], false, "{s}");
    assert_eq!(s["active"], false, "{s}");
    assert!(
        eventually(Duration::from_secs(10), || !audio_status(&daemon.socket)
            .running),
        "the engine stops with the switch"
    );
    assert!(!soundboard_status_ipc(&daemon.socket).virtual_source_active);
    // And on again from MCP.
    let s = mcp.write_json("set_voice_mix", json!({ "on": true }));
    assert_eq!(s["on"], true, "{s}");
    assert!(eventually(Duration::from_secs(10), || active()["active"] == true));
    let _ = mcp.write_json("set_voice_mix", json!({ "on": false }));
    mcp.close();
    let _ = pid;
}
