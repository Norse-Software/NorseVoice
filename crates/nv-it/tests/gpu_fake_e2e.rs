//! Fake-model GPU stack end-to-end integration tests (Wave A7 Pulje 2 #4).
//!
//! Exercises the real compiled binaries (`norse-voice-mcp` -> `norse-voiced` ->
//! `norse-voice-engine --audio-fake` + `norse-voice-enhance` with `NV_PROCESSING_FAKE=1`)
//! together with the `nv-models` `test-support` catalog download path against a local
//! `127.0.0.1` `TcpListener`:
//!
//! 1. `MCP -> daemon -> worker (FakeModel) -> versions.toml -> choose_version (strength 1.0) -> export_take`:
//!    verifies enhanced file + version registration, exact frame-count and PCM audio parity on
//!    export after A7 Fix #1, and untouched original `Mix.wav` / `take.toml`.
//! 2. `MCP -> daemon -> worker (FakeSpeech) -> transcript.json -> find_fillers -> cut_words -> export -> undo_assistant_edit`:
//!    verifies transcription, filler detection, single `"Assistant"` undo step, shrunk timeline
//!    and exported WAV frames, and clean restoration on undo.
//! 3. Model download catalog & local `127.0.0.1` `TcpListener` verification:
//!    verifies MCP `download_model` schema has zero URL fields, arbitrary IDs / URLs are refused
//!    with zero TCP hits against `norse-voiced`, and the `nv_models` `test-support` catalog entry
//!    download against `127.0.0.1` enforces SHA-256 + byte length cleanly (rejecting bad
//!    checksums and arbitrary IDs, installing + verifying valid downloads).
//! 4. Zero idle `norse-voice-enh` child processes, baseline daemon threads only, empty
//!    `.nv-processing` scratch, and clean `SIGTERM` shutdown with socket removed.

mod common;

use common::{Temp, binary};
use nv_export::WavReader;
use nv_ipc::{Client, Request, Response, StudioCaller, StudioTransportState};
use nv_models::test_server::{Mode, Server};
use nv_models::{ALLOWED_HOSTS, CancelToken, Error, ModelManager, ModelState, Origin, sha256_file};
use serde_json::{Value as J, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

fn signal_term(pid: u32) {
    let ok = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("run kill -TERM")
        .success();
    assert!(ok, "kill -TERM {pid} failed");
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
        signal_term(pid);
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

struct Mcp {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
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
                "clientInfo": { "name": "nv-it-gpu-fake-e2e", "version": "0" }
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

    fn list_tools(&mut self) -> Vec<J> {
        let resp = self.request("tools/list", json!({}));
        resp["result"]["tools"]
            .as_array()
            .cloned()
            .expect("tools array in tools/list")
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

    fn write_refused(&mut self, name: &str, arguments: J) -> String {
        self.pace_write();
        let (ok, text) = self.tool(name, arguments);
        assert!(!ok, "MCP tool {name} should have been refused: {text}");
        text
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
        eventually(wait_limit, || {
            !children(pid).iter().any(|(_, c)| c == WORKER_COMM) && children(pid).is_empty()
        }),
        "expected zero child processes (including {WORKER_COMM}) at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(wait_limit, || !has_worker_thread(pid)),
        "worker/processing thread still present at idle: {:?}",
        threads(pid)
    );
    let ast = {
        let mut audio_client = Client::connect_to(socket, "nv-it-gpu-audio").unwrap();
        let Response::AudioStatus { status } = audio_client.call(&Request::AudioStatus).unwrap()
        else {
            panic!("expected AudioStatus");
        };
        status
    };
    assert!(!ast.running, "engine still marked running: {ast:?}");
    assert!(ast.nodes.is_empty(), "active nodes remain at idle: {ast:?}");

    let pst = {
        let mut proc_client = Client::connect_to(socket, "nv-it-gpu-proc").unwrap();
        let Response::Processing(r) = proc_client
            .call(&Request::ProcessingStatus(Default::default()))
            .unwrap()
        else {
            panic!("expected ProcessingStatus");
        };
        r.status
    };
    assert!(!pst.worker.running, "worker still marked running: {pst:?}");
    let scratch = recordings_dir.join(".nv-processing");
    assert!(
        fs::read_dir(&scratch).map_or(true, |mut d| d.next().is_none()),
        "stray processing scratch files left behind in {}",
        scratch.display()
    );
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected baseline daemon threads {at_rest:?}, found {:?}",
        threads(pid)
    );
}

fn record_take_frames(
    daemon: &RunningDaemon,
    name: &str,
    min_frames: u64,
) -> (String, PathBuf, u64) {
    let mut gui = daemon.client("nv-it-gpu-rec");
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
        eventually(Duration::from_secs(15), || {
            let mut c = daemon.client("nv-it-gpu-poll");
            let Response::StudioStatus { status } = c.call(&Request::StudioStatus).unwrap() else {
                panic!("expected StudioStatus");
            };
            status.state == StudioTransportState::Recording && status.position_frames >= min_frames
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

fn read_all_samples(path: &Path) -> (u32, u16, u64, Vec<f32>) {
    let mut reader =
        WavReader::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let rate = reader.sample_rate();
    let channels = reader.channels();
    let frames = reader.frames();
    let audio = reader
        .read_frames(0, frames, &mut |_| Ok(()))
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    (rate, channels, frames, audio.samples)
}

fn rms(samples: &[f32]) -> f64 {
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / samples.len().max(1) as f64).sqrt()
}

#[test]
fn gpu_fake_e2e_enhance_choose_version_strength_one_and_export() {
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

    // 1. Record a real take via daemon + audio-fake engine and snapshot original files.
    let (take_id, take_dir, recorded_frames) =
        record_take_frames(&daemon, "GPU Fake Enhance E2E", 96_000);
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

    // Baseline un-normalized WAV export of "original".
    let exp_orig = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "edited": false,
            "base_name": "gpu-fake-original",
        }),
    );
    let exp_orig_done = wait_export_job(&mut mcp, exp_orig["job_id"].as_str().unwrap());
    assert_eq!(exp_orig_done["state"], "done", "{exp_orig_done}");
    let orig_export_path = PathBuf::from(exp_orig_done["files"][0]["path"].as_str().unwrap());
    let (orig_rate, orig_ch, orig_frames, orig_samples) = read_all_samples(&orig_export_path);
    assert_eq!(orig_rate, SAMPLE_RATE);
    assert_eq!(orig_ch, 2);
    assert_eq!(orig_frames, recorded_frames);
    let orig_rms = rms(&orig_samples);
    assert!(orig_rms > 0.01, "expected audible baseline export");

    // 2. MCP enhance_take -> daemon -> worker (FakeModel) -> new track version in versions.toml.
    let enh_started = mcp.write_json("enhance_take", json!({ "take": take_id }));
    let enh_job_id = enh_started["job"]["id"].as_str().unwrap().to_owned();
    let enh_done = wait_processing_job(&mut mcp, &enh_job_id);
    assert_eq!(enh_done["state"], "completed", "{enh_done}");
    assert_eq!(enh_done["backend"], "cpu");
    assert_eq!(enh_done["model"], "fake");

    let enh_wav_path = take_dir.join("enhanced/Mix.enhanced.wav");
    assert!(enh_wav_path.is_file(), "missing {}", enh_wav_path.display());
    let versions_toml_path = take_dir.join("versions.toml");
    assert!(
        versions_toml_path.is_file(),
        "missing {}",
        versions_toml_path.display()
    );
    let versions_toml = fs::read_to_string(&versions_toml_path).unwrap();
    assert!(
        versions_toml.contains("selected = \"original\""),
        "versions.toml must keep original selected initially:\n{versions_toml}"
    );
    assert!(
        versions_toml.contains("enhanced/Mix.enhanced.wav")
            && versions_toml.contains("model = \"fake\""),
        "versions.toml missing enhanced version metadata:\n{versions_toml}"
    );

    let (enh_src_rate, enh_src_ch, enh_src_frames, enh_src_samples) =
        read_all_samples(&enh_wav_path);
    assert_eq!(enh_src_rate, SAMPLE_RATE);
    assert_eq!(enh_src_ch, 2);
    assert_eq!(enh_src_frames, orig_frames);

    // 3. MCP choose_version with strength: 1.0 (verifies A7 Fix #1 exact frame parity on BWF staging).
    let chosen = mcp.write_json(
        "choose_version",
        json!({
            "take": take_id,
            "track": "Mix.wav",
            "version": "enhanced",
            "strength": 1.0,
        }),
    );
    assert_eq!(chosen["version"], "enhanced");
    assert_eq!(chosen["strength"], 1.0);
    let versions_after = fs::read_to_string(&versions_toml_path).unwrap();
    assert!(
        versions_after.contains("selected = \"enhanced\""),
        "versions.toml not switched to enhanced:\n{versions_after}"
    );

    // 4. Export Enhanced via MCP export_take -> exact output frames and PCM match
    //    enhanced/Mix.enhanced.wav (decision 7: Enhanced is its own choice).
    let exp_enh = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "enhanced": true,
            "base_name": "gpu-fake-enhanced",
        }),
    );
    let exp_enh_done = wait_export_job(&mut mcp, exp_enh["job_id"].as_str().unwrap());
    assert_eq!(exp_enh_done["state"], "done", "{exp_enh_done}");
    assert_eq!(
        exp_enh_done["files"][0]["frames"], orig_frames,
        "A7 Fix #1: 100% enhanced export must preserve exact frame count"
    );
    let enh_export_path = PathBuf::from(exp_enh_done["files"][0]["path"].as_str().unwrap());
    let (exp_rate, exp_ch, exp_frames, exp_samples) = read_all_samples(&enh_export_path);
    assert_eq!(exp_rate, SAMPLE_RATE);
    assert_eq!(exp_ch, 2);
    assert_eq!(exp_frames, orig_frames);
    assert_eq!(exp_samples.len(), enh_src_samples.len());

    // Sample-for-sample match within 24-bit integer WAV quantization (1 LSB ~ 1.2e-7).
    let max_diff = exp_samples
        .iter()
        .zip(&enh_src_samples)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_diff < 1e-5,
        "100% enhanced export samples diverged from Mix.enhanced.wav (max_diff={max_diff})"
    );
    // The last quarter: the fake enhancer's noise floor has settled by then.
    let exp_rms = rms(&exp_samples[exp_samples.len() * 3 / 4..]);
    assert!(
        exp_rms < orig_rms * 0.5,
        "expected FakeModel enhanced export RMS ({exp_rms}) < half original ({orig_rms})"
    );

    // Original stays raw even with the Enhanced version selected for playback (F35).
    let exp_raw = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "editing-wav-per-track",
            "what": "mix",
            "edited": false,
            "base_name": "gpu-fake-original-again",
        }),
    );
    let exp_raw_done = wait_export_job(&mut mcp, exp_raw["job_id"].as_str().unwrap());
    assert_eq!(exp_raw_done["state"], "done", "{exp_raw_done}");
    let raw_path = PathBuf::from(exp_raw_done["files"][0]["path"].as_str().unwrap());
    let (_, _, raw_frames, raw_samples) = read_all_samples(&raw_path);
    assert_eq!(raw_frames, orig_frames);
    assert_eq!(
        raw_samples, orig_samples,
        "an Original export is the raw recording, not the Enhanced version"
    );

    // Original take files must remain byte-for-byte untouched.
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
    assert_eq!(
        fs::read(take_dir.join("take.toml")).unwrap(),
        orig_toml_bytes
    );

    // 5. Wait past NV_PROCESSING_IDLE_SECS=1 -> zero workers, baseline threads, clean shutdown.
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
fn gpu_fake_e2e_fake_speech_transcript_find_fillers_cut_words_and_undo() {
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

    // FakeSpeech emits one word every 0.6 s starting at 0.2 s; word 8 ("eh") sits at 5.0..5.4 s.
    // Recording >= 292,000 frames (~6.08 s at 48 kHz) guarantees "eh" is present in transcript.json.
    let (take_id, take_dir, raw_frames) =
        record_take_frames(&daemon, "GPU Fake Speech E2E", 292_000);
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

    // 1. Transcribe via MCP with FakeSpeech (language "nb" so "eh" is classified as a filler) ->
    //    <take>/transcript.json written & readable via get_transcript.
    let tr_started = mcp.write_json(
        "transcribe_take",
        json!({ "take": take_id, "language": "nb" }),
    );
    let tr_job_id = tr_started["job"]["id"].as_str().unwrap().to_owned();
    let tr_done = wait_processing_job(&mut mcp, &tr_job_id);
    assert_eq!(tr_done["state"], "completed", "{tr_done}");
    assert_eq!(tr_done["model"], "fake");
    let transcript_path = take_dir.join("transcript.json");
    assert!(
        transcript_path.is_file(),
        "missing {}",
        transcript_path.display()
    );

    let transcript = mcp.tool_json("get_transcript", json!({ "take": take_id }));
    assert_eq!(transcript["model"], "fake");
    let word_count = transcript["word_count"].as_u64().unwrap();
    assert!(word_count >= 9, "expected >= 9 fake words: {transcript}");
    assert!(
        transcript["words"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["cut"] == false)
    );

    // 2. Find hesitation filler ("eh") via MCP find_fillers, then cut it via MCP cut_words.
    let fillers = mcp.tool_json("find_fillers", json!({ "take": take_id }));
    let filler_list = fillers["fillers"].as_array().unwrap();
    let eh = filler_list
        .iter()
        .find(|w| w["text"] == "eh")
        .unwrap_or_else(|| panic!("expected 'eh' filler in FakeSpeech output: {fillers}"));
    let eh_id = eh["id"].as_u64().unwrap();
    assert_eq!(eh["cut"], false);

    let cut_res = mcp.write_json("cut_words", json!({ "take": take_id, "word_ids": [eh_id] }));
    assert_eq!(cut_res["by"], "assistant");
    assert_eq!(cut_res["label"], "Assistant");
    assert_eq!(cut_res["ranges_cut"], 1);
    let cut_step = cut_res["step"].as_u64().unwrap();
    let edited_frames = cut_res["edited_frames"].as_u64().unwrap();
    assert!(
        edited_frames < raw_frames,
        "expected edited_frames ({edited_frames}) < raw_frames ({raw_frames})"
    );

    // Single assistant step recorded in edit_history; transcript & find_fillers reflect the cut.
    let history = mcp.tool_json("edit_history", json!({ "take": take_id }));
    assert_eq!(history["state"]["edited_frames"], edited_frames);
    assert_eq!(history["state"]["cuts"].as_array().unwrap().len(), 1);
    let steps = history["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1, "expected exactly 1 edit step: {history}");
    assert_eq!(steps[0]["id"], cut_step);
    assert_eq!(steps[0]["by"], "assistant");
    assert_eq!(steps[0]["label"], "Assistant");
    assert_eq!(steps[0]["reverted"], false);

    let fillers_after = mcp.tool_json("find_fillers", json!({ "take": take_id }));
    let eh_after = fillers_after["fillers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == eh_id)
        .unwrap();
    assert_eq!(eh_after["cut"], true);
    assert_eq!(eh_after["cut_state"], "cut");

    // 3. Edited export shrinks to exact edited_frames.
    let exp_cut = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "edited": true,
            "base_name": "gpu-fake-cut",
        }),
    );
    let exp_cut_done = wait_export_job(&mut mcp, exp_cut["job_id"].as_str().unwrap());
    assert_eq!(exp_cut_done["state"], "done", "{exp_cut_done}");
    assert_eq!(exp_cut_done["files"][0]["frames"], edited_frames);
    let (_, _, cut_wav_frames, _) = read_all_samples(Path::new(
        exp_cut_done["files"][0]["path"].as_str().unwrap(),
    ));
    assert_eq!(cut_wav_frames, edited_frames);

    // 4. undo_assistant_edit restores timeline, transcript, and exported frames cleanly.
    let undone = mcp.write_json("undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(undone["edited_frames"], raw_frames);

    let history_undone = mcp.tool_json("edit_history", json!({ "take": take_id }));
    assert!(
        history_undone["state"]["cuts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(history_undone["state"]["edited_frames"], raw_frames);

    let tr_undone = mcp.tool_json("get_transcript", json!({ "take": take_id }));
    assert!(
        tr_undone["words"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["cut"] == false)
    );

    let exp_restored = mcp.write_json(
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "edited": true,
            "base_name": "gpu-fake-restored",
        }),
    );
    let exp_restored_done = wait_export_job(&mut mcp, exp_restored["job_id"].as_str().unwrap());
    assert_eq!(exp_restored_done["state"], "done", "{exp_restored_done}");
    assert_eq!(exp_restored_done["files"][0]["frames"], raw_frames);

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
fn gpu_fake_e2e_catalog_download_loopback_test_support_and_mcp_refusals() {
    // Part A: Real MCP -> daemon -> worker refuses arbitrary IDs / injected URLs with 0 hits,
    // exposes zero URL fields in download_model schema, and idles cleanly to 0 child processes.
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

    let trap_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let trap_addr = trap_listener.local_addr().unwrap();
    let trap_hits = Arc::new(AtomicUsize::new(0));
    {
        let trap_hits = Arc::clone(&trap_hits);
        let _ = trap_listener.set_nonblocking(true);
        std::thread::spawn(move || {
            for stream in trap_listener.incoming() {
                match stream {
                    Ok(_) => {
                        trap_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
    }

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // Verify download_model schema has zero URL/address fields.
    let tools = mcp.list_tools();
    let dl_tool = tools
        .iter()
        .find(|t| t["name"] == "download_model")
        .expect("download_model tool in tools/list");
    let props = dl_tool["inputSchema"]["properties"]
        .as_object()
        .expect("properties object");
    let prop_keys: Vec<&str> = props.keys().map(String::as_str).collect();
    assert_eq!(prop_keys, vec!["id"], "unexpected schema: {dl_tool}");
    for forbidden in ["url", "uri", "href", "address", "endpoint", "host"] {
        assert!(
            !props.contains_key(forbidden),
            "forbidden field {forbidden} in download_model schema: {dl_tool}"
        );
    }

    // Verify list_models reflects the fixed catalog with no URL fields.
    let listed = mcp.tool_json("list_models", json!({}));
    let models = listed["models"].as_array().unwrap();
    assert!(models.iter().any(|m| m["id"] == "deepfilternet3"));
    assert!(models.iter().any(|m| m["id"] == "nb-whisper-small"));
    for m in models {
        let obj = m.as_object().unwrap();
        assert!(!obj.contains_key("url"), "unexpected url field in {m}");
        assert_eq!(m["state"], "missing");
    }

    // Attempting an arbitrary ID (even with an injected url argument) or a 127.0.0.1 URL as id
    // is refused before touching the network.
    let err1 = mcp.write_refused(
        "download_model",
        json!({
            "id": "arbitrary-evil-model",
            "url": format!("http://{trap_addr}/evil.bin"),
        }),
    );
    assert!(err1.contains("not on the list"), "{err1}");

    let err2 = mcp.write_refused(
        "download_model",
        json!({ "id": format!("http://{trap_addr}/evil.bin") }),
    );
    assert!(err2.contains("not on the list"), "{err2}");

    let err3 = mcp.write_refused("cancel_model_download", json!({ "id": "nb-whisper-small" }));
    assert!(err3.contains("No download"), "{err3}");
    assert_eq!(
        trap_hits.load(Ordering::SeqCst),
        0,
        "refused MCP download_model calls must never connect"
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

    // Part B: Fixed-catalog entry + SHA-256 download flow against local 127.0.0.1 TcpListener via
    // nv-models `test-support` (no runtime URL override; production `ModelManager::new` stays locked
    // to ALLOWED_HOSTS).
    let catalog_entry = nv_models::find("whisper-tiny").expect("whisper-tiny in fixed catalog");
    assert!(ALLOWED_HOSTS.contains(&catalog_entry.host()));
    assert!(catalog_entry.url().starts_with("https://"));

    let payload: Vec<u8> = (0..65_536u32).map(|i| (i * 17 % 251) as u8).collect();
    let payload_file = env.temp.0.join("payload.bin");
    fs::write(&payload_file, &payload).unwrap();
    let (valid_sha256, valid_len) = sha256_file(&payload_file).unwrap();
    assert_eq!(valid_len, payload.len() as u64);

    let server = Server::start(payload.clone());
    server.set_mode(Mode::Normal);

    // 1. Arbitrary ID and invalid checksum fail cleanly without leaving installed or .part files.
    let bad_dir = env.temp.0.join("models-bad");
    let bad_entry = nv_models::test_entry(
        catalog_entry.id(),
        catalog_entry.file_name(),
        server.url(&format!("/{}", catalog_entry.file_name())),
        Box::leak("0".repeat(64).into_boxed_str()),
        valid_len,
    );
    let bad_mgr = ModelManager::for_tests(&bad_dir, vec![bad_entry]);

    let unknown_err = bad_mgr
        .request("nonexistent-model-id", Origin::Assistant)
        .unwrap_err();
    assert!(
        matches!(unknown_err, Error::UnknownModel(_)),
        "expected UnknownModel, got {unknown_err:?}"
    );
    assert_eq!(server.hits(), 0);

    let bad_req = bad_mgr
        .request(catalog_entry.id(), Origin::Assistant)
        .unwrap();
    let bad_err = bad_mgr
        .download(&bad_req, &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(
        matches!(bad_err, Error::ChecksumMismatch { .. }),
        "expected ChecksumMismatch, got {bad_err:?}"
    );
    assert_eq!(server.hits(), 1);
    assert!(!bad_dir.join(catalog_entry.file_name()).exists());
    assert!(
        !bad_dir
            .join(format!(
                "{}{}",
                catalog_entry.file_name(),
                nv_models::PART_SUFFIX
            ))
            .exists()
    );

    // 2. Valid SHA-256 + byte length served from 127.0.0.1 completes, verifies, and caches.
    let good_dir = env.temp.0.join("models-good");
    let good_entry = nv_models::test_entry(
        catalog_entry.id(),
        catalog_entry.file_name(),
        server.url(&format!("/{}", catalog_entry.file_name())),
        Box::leak(valid_sha256.into_boxed_str()),
        valid_len,
    );
    let good_mgr = ModelManager::for_tests(&good_dir, vec![good_entry]);
    let req = good_mgr
        .request(catalog_entry.id(), Origin::Assistant)
        .unwrap();

    let mut progress_updates = Vec::new();
    let installed_path = good_mgr
        .download(&req, &CancelToken::new(), |p| {
            assert_eq!(p.id, catalog_entry.id());
            assert_eq!(p.by, Origin::Assistant);
            assert!(p.bytes <= p.total);
            progress_updates.push(p.bytes);
        })
        .expect("127.0.0.1 test-support download must succeed");
    assert_eq!(installed_path, good_dir.join(catalog_entry.file_name()));
    assert_eq!(fs::read(&installed_path).unwrap(), payload);
    assert_eq!(progress_updates.last().copied(), Some(valid_len));
    assert_eq!(server.hits(), 2);

    let status = good_mgr.status(catalog_entry.id()).unwrap();
    assert_eq!(status.state, ModelState::Installed { verified: true });
    assert_eq!(
        good_mgr.verified_path(catalog_entry.id()).unwrap(),
        Some(installed_path.clone())
    );

    // Repeating download when already installed & verified touches zero sockets.
    let again = good_mgr
        .download(&req, &CancelToken::new(), |_| {})
        .unwrap();
    assert_eq!(again, installed_path);
    assert_eq!(server.hits(), 2);

    // 3. Production ModelManager::new remains locked to fixed HTTPS catalog (no loopback entries).
    let prod_mgr = ModelManager::new(env.temp.0.join("models-prod"));
    assert_eq!(prod_mgr.catalog().len(), nv_models::catalog().len());
    for entry in prod_mgr.catalog() {
        assert!(
            entry.url().starts_with("https://") && ALLOWED_HOSTS.contains(&entry.host()),
            "unexpected non-HTTPS or non-allowlisted catalog entry: {}",
            entry.url()
        );
    }
}
