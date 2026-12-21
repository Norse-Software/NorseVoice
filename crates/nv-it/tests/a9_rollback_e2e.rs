//! Multi-track Enhance commit rollback end-to-end integration tests (Wave A9 Pulje 2 #4).
//!
//! Exercises the real compiled binaries (`norse-voice-mcp` -> `norse-voiced` ->
//! `norse-voice-engine --audio-fake` + `norse-voice-enhance` with `NV_PROCESSING_FAKE=1`)
//! against Finding 5's multi-track rollback fix (`d4736b1`):
//!
//! 1. Fresh multi-track take (`Mix.wav` + `02 Guest.wav`) with an obstacle on track 2's
//!    commit destination (`enhanced/02 Guest.enhanced.wav/blocker` + backup-path blocker so
//!    `commit_with_rename` moves track 1 first and fails on track 2): verifies job `failed` with
//!    a descriptive error, track 1 rolled back cleanly (absent from `enhanced/` with no temp
//!    backup), `versions.toml` absent, original raw track WAVs and `take.toml` bit-unchanged,
//!    clean `.nv-processing` scratch, zero `norse-voice-enh` child processes / worker threads at
//!    idle, and clean `SIGTERM` shutdown.
//! 2. Re-enhance rollback on a multi-track take with prior enhanced files and `versions.toml`:
//!    verifies that track 2 failure restores track 1's prior `enhanced/Mix.enhanced.wav`
//!    byte-for-byte, removes track 1's `.rollback-bak` temp file, leaves `versions.toml` and raw
//!    take files bit-unchanged, and leaves zero idle processes/threads or scratch files.

mod common;

use common::{Temp, binary};
use nv_ipc::{Client, Request, Response};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use serde_json::{Value as J, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
                "clientInfo": { "name": "nv-it-a9-rollback-e2e", "version": "0" }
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
        let mut audio_client = Client::connect_to(socket, "nv-it-a9-audio").unwrap();
        let Response::AudioStatus { status } = audio_client.call(&Request::AudioStatus).unwrap()
        else {
            panic!("expected AudioStatus");
        };
        status
    };
    assert!(!ast.running, "engine still marked running: {ast:?}");
    assert!(ast.nodes.is_empty(), "active nodes remain at idle: {ast:?}");

    let pst = {
        let mut proc_client = Client::connect_to(socket, "nv-it-a9-proc").unwrap();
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

/// Seeds a finished two-voice-track take (`Mix.wav` stereo + `02 Guest.wav` mono, 1 s at 48 kHz).
fn seed_two_track_take(recordings_dir: &Path, take_id: &str) -> PathBuf {
    let take_dir = recordings_dir.join(take_id);
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        take_id,
        SAMPLE_RATE,
        CivilTime {
            year: 2026,
            month: 12,
            day: 14,
            hour: 1,
            minute: 45,
            second: 0,
        },
        vec![
            TrackSpec {
                name: "Mix".into(),
                file_name: "Mix.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 2,
            },
            TrackSpec {
                name: "Guest".into(),
                file_name: "02 Guest.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 1,
            },
        ],
    ))
    .unwrap();

    let frames = SAMPLE_RATE as usize;
    let mut mix = Vec::with_capacity(frames * 2);
    let mut guest = Vec::with_capacity(frames);
    for i in 0..frames {
        let s1 = 0.18 * (i as f32 * 0.025).sin();
        let s2 = 0.14 * (i as f32 * 0.041).sin();
        mix.push(s1);
        mix.push(s1);
        guest.push(s2);
    }
    take.write(0, &mix).unwrap();
    take.write(1, &guest).unwrap();
    take.set_stopped("2026-12-14T01:45:01", None);
    take.finish().unwrap();
    take_dir
}

/// Places a non-empty directory obstacle on track 2's destination path (and its `.rollback-bak`
/// sibling, because `commit_with_rename` moves any existing `dest` entry to `.<name>.rollback-bak`
/// before renaming `src` to `dest`), ensuring track 1 renames first and track 2 fails in commit.
fn place_track2_obstacle(take_dir: &Path) -> PathBuf {
    let enh_dir = take_dir.join("enhanced");
    fs::create_dir_all(enh_dir.join("02 Guest.enhanced.wav/blocker")).unwrap();
    fs::create_dir_all(enh_dir.join(".02 Guest.enhanced.wav.rollback-bak/blocker")).unwrap();
    enh_dir
}

#[test]
fn a9_e2e_multitrack_enhance_rollback_on_track2_obstacle() {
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

    let take_id = "2026-12-14-a9-rollback-fresh";
    let take_dir = seed_two_track_take(&env.recordings_dir(), take_id);
    let orig_mix_bytes = fs::read(take_dir.join("Mix.wav")).unwrap();
    let orig_guest_bytes = fs::read(take_dir.join("02 Guest.wav")).unwrap();
    let orig_toml_bytes = fs::read(take_dir.join("take.toml")).unwrap();

    let enh_dir = place_track2_obstacle(&take_dir);

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    let started = mcp.write_json("enhance_take", json!({ "take": take_id }));
    let job_id = started["job"]["id"].as_str().unwrap().to_owned();
    let done = wait_processing_job(&mut mcp, &job_id);

    // 1. Job ends in failed with a non-empty descriptive error message.
    assert_eq!(done["state"], "failed", "{done}");
    let err = done["error"].as_str().unwrap_or("");
    assert!(!err.trim().is_empty(), "expected non-empty error: {done}");
    assert!(
        err.contains("could not be stored"),
        "expected descriptive storage failure error, got: {err}"
    );

    // 2. Track 1 rolled back cleanly (no enhanced file, no temp backup, no versions.toml).
    assert!(
        !enh_dir.join("Mix.enhanced.wav").exists(),
        "track 1 enhanced file must be rolled back from {}",
        enh_dir.display()
    );
    assert!(
        !enh_dir.join(".Mix.enhanced.wav.rollback-bak").exists(),
        "track 1 temp backup must not exist in {}",
        enh_dir.display()
    );
    assert!(
        !take_dir.join("versions.toml").exists(),
        "versions.toml must stay absent after failed commit"
    );

    // 3. Original raw track WAVs and take.toml remain bit-unchanged.
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
    assert_eq!(
        fs::read(take_dir.join("02 Guest.wav")).unwrap(),
        orig_guest_bytes
    );
    assert_eq!(
        fs::read(take_dir.join("take.toml")).unwrap(),
        orig_toml_bytes
    );

    // 4. Clean .nv-processing scratch, zero child workers/threads at idle, clean SIGTERM exit.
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
fn a9_e2e_multitrack_reenhance_rollback_restores_prior_track1_and_versions() {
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

    let take_id = "2026-12-14-a9-rollback-reenhance";
    let take_dir = seed_two_track_take(&env.recordings_dir(), take_id);
    let orig_mix_bytes = fs::read(take_dir.join("Mix.wav")).unwrap();
    let orig_guest_bytes = fs::read(take_dir.join("02 Guest.wav")).unwrap();
    let orig_toml_bytes = fs::read(take_dir.join("take.toml")).unwrap();

    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    // First enhance succeeds for both tracks and establishes prior Mix.enhanced.wav + versions.toml.
    let first = mcp.write_json("enhance_take", json!({ "take": take_id, "strength": 0.9 }));
    let first_id = first["job"]["id"].as_str().unwrap().to_owned();
    let first_done = wait_processing_job(&mut mcp, &first_id);
    assert_eq!(first_done["state"], "completed", "{first_done}");

    let enh_dir = take_dir.join("enhanced");
    let prior_mix_enh = enh_dir.join("Mix.enhanced.wav");
    let prior_guest_enh = enh_dir.join("02 Guest.enhanced.wav");
    assert!(prior_mix_enh.is_file());
    assert!(prior_guest_enh.is_file());
    // Tag prior Track 1 enhanced bytes so rollback restoration is distinguishable from the new run.
    let mut prior_mix_enh_bytes = fs::read(&prior_mix_enh).unwrap();
    prior_mix_enh_bytes.extend_from_slice(b"PRIOR_ENHANCED_SENTINEL");
    fs::write(&prior_mix_enh, &prior_mix_enh_bytes).unwrap();
    let prior_versions_bytes = fs::read(take_dir.join("versions.toml")).unwrap();

    // Replace track 2's enhanced output with the non-empty directory obstacle.
    fs::remove_file(&prior_guest_enh).unwrap();
    place_track2_obstacle(&take_dir);

    // Re-enhance with a different strength: track 1 is backed up and replaced, track 2 fails.
    let second = mcp.write_json("enhance_take", json!({ "take": take_id, "strength": 0.4 }));
    let second_id = second["job"]["id"].as_str().unwrap().to_owned();
    let second_done = wait_processing_job(&mut mcp, &second_id);

    assert_eq!(second_done["state"], "failed", "{second_done}");
    let err = second_done["error"].as_str().unwrap_or("");
    assert!(
        err.contains("could not be stored"),
        "expected descriptive storage failure error, got: {err}"
    );

    // Track 1's prior enhanced WAV is restored bit-for-bit, temp backup is gone, versions.toml unchanged.
    assert_eq!(fs::read(&prior_mix_enh).unwrap(), prior_mix_enh_bytes);
    assert!(
        !enh_dir.join(".Mix.enhanced.wav.rollback-bak").exists(),
        "track 1 rollback backup must be removed after restoration"
    );
    assert_eq!(
        fs::read(take_dir.join("versions.toml")).unwrap(),
        prior_versions_bytes
    );

    // Original raw track WAVs and take.toml remain bit-unchanged.
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
    assert_eq!(
        fs::read(take_dir.join("02 Guest.wav")).unwrap(),
        orig_guest_bytes
    );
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
