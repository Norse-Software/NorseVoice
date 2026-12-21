//! End-to-end Wave A14 integration tests (D17.39) exercising the real compiled binaries:
//! `norse-voiced` + `norse-voice-engine --audio-fake`, `norse-voice-ctl`, and
//! `norse-voice-mcp` (stdio JSON-RPC) with isolated temporary `XDG_DATA_HOME`, `HOME`, and
//! recordings directories (never touching real host Trash).
//!
//! Covers:
//! (a) Non-destructive select -> Cut -> undo: raw WAV files on disk remain byte-for-byte unchanged,
//!     and undo restores the full edited duration.
//! (b) `cut_before_playhead` and `cut_after_playhead` over MCP: single undoable assistant step each,
//!     undoable via `undo_assistant_edit`, and refused while recording or out of range.
//! (c) Delete take -> freedesktop Trash -> Undo restore:
//!     - `norse-voice-ctl studio delete-take <id>` without `--yes` is refused cleanly.
//!     - `norse-voice-ctl studio delete-take <id> --yes` and user IPC `StudioTrashTake` move the
//!       take folder to `<isolated XDG_DATA_HOME>/Trash/files/<entry>` with a valid `.trashinfo`,
//!       remove it from `StudioListTakes`, and update `StudioStatus.last_trashed_take`.
//!     - `StudioRestoreTake` restores the folder with intact raw audio, cleans up Trash files, and
//!       restores the take in `StudioListTakes`.
//! (d) Safety refusals: `StudioTrashTake` refused during recording and playback; MCP exposes zero
//!     take-deletion or trash tools and `"mcp"` IPC connections reject `StudioTrashTake` and
//!     `StudioRestoreTake`.

mod common;

use common::{Temp, binary};
use nv_ipc::{
    AudioStatus, Client, Request, Response, StudioCaller, StudioEditOp, StudioStatus,
    StudioTakeDetail, StudioTakeSummary, StudioTransportState,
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

fn signal_pid(pid: u32, sig: &str) {
    let ok = Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .expect("run kill")
        .success();
    assert!(ok, "kill {sig} {pid} failed");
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

    fn recordings_dir(&self) -> PathBuf {
        self.music_dir.join("Norse Voice")
    }

    fn trash_dir(&self) -> PathBuf {
        self.data_dir.join("Trash")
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
    fn start(env: &IsolatedEnv, sim: &str) -> Option<(Self, PathBuf, PathBuf)> {
        let daemon_bin = binary("norse-voiced")?;
        let engine_bin = binary("norse-voice-engine")?;
        let ctl_bin = binary("norse-voice-ctl")?;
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
                return Some((daemon, ctl_bin, mcp_bin));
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
                "clientInfo": { "name": "nv-it-a14-e2e", "version": "0" }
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

    fn list_tools(&mut self) -> Vec<String> {
        let resp = self.request("tools/list", json!({}));
        resp["result"]["tools"]
            .as_array()
            .expect("tools/list array")
            .iter()
            .map(|t| t["name"].as_str().expect("tool name").to_owned())
            .collect()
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

fn run_ctl(ctl_bin: &Path, env: &IsolatedEnv, args: &[&str]) -> (bool, String, String) {
    let mut cmd = Command::new(ctl_bin);
    cmd.arg("--socket").arg(env.socket()).args(args);
    env.apply_env(&mut cmd);
    let out = cmd.output().expect("run norse-voice-ctl");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn audio_status_ipc(socket: &Path) -> AudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a14-audio").unwrap();
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn studio_status_ipc(socket: &Path) -> StudioStatus {
    let mut client = Client::connect_to(socket, "nv-it-a14-studio").unwrap();
    match client.call(&Request::StudioStatus).unwrap() {
        Response::StudioStatus { status } => status,
        other => panic!("expected StudioStatus, got {other:?}"),
    }
}

fn list_takes_ipc(client: &mut Client) -> Vec<StudioTakeSummary> {
    match client.call(&Request::StudioListTakes).unwrap() {
        Response::StudioTakes { takes } => takes,
        other => panic!("expected StudioTakes, got {other:?}"),
    }
}

fn get_take_ipc(client: &mut Client, take: &str) -> StudioTakeDetail {
    match client
        .call(&Request::StudioGetTake {
            take: take.to_owned(),
        })
        .unwrap()
    {
        Response::StudioTake { take } => take,
        other => panic!("expected StudioTake, got {other:?}"),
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

fn assert_zero_at_idle(pid: u32, socket: &Path, at_rest: &[String], wait_limit: Duration) {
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
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
}

fn start_recording(
    client: &mut Client,
    name: &str,
    min_frames: u64,
    socket: &Path,
) -> (String, PathBuf) {
    let Response::StudioTransport { status: started } = client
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
            let st = studio_status_ipc(socket);
            st.state == StudioTransportState::Recording && st.position_frames >= min_frames
        }),
        "take {take_id} did not reach {min_frames} frames"
    );
    (take_id, take_dir)
}

fn stop_recording(client: &mut Client) -> u64 {
    let Response::StudioTransport { status: stopped } = client
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on StudioStop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);
    stopped.position_frames
}

fn record_take_frames(
    daemon: &RunningDaemon,
    name: &str,
    min_frames: u64,
) -> (String, PathBuf, u64) {
    let mut gui = daemon.client("nv-it-a14-rec");
    let (take_id, take_dir) = start_recording(&mut gui, name, min_frames, &daemon.socket);
    let frames = stop_recording(&mut gui);
    (take_id, take_dir, frames)
}

fn snapshot_wav_files(take_dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = fs::read_dir(take_dir)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) == Some("wav") {
                let name = e.file_name().to_string_lossy().into_owned();
                let bytes = fs::read(&path).unwrap();
                Some((name, bytes))
            } else {
                None
            }
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(
        !files.is_empty(),
        "expected WAV files in {}",
        take_dir.display()
    );
    files
}

fn assert_wav_files_unchanged(take_dir: &Path, baseline: &[(String, Vec<u8>)]) {
    let current = snapshot_wav_files(take_dir);
    assert_eq!(current.len(), baseline.len(), "WAV file count changed");
    for ((name_now, bytes_now), (name_orig, bytes_orig)) in current.iter().zip(baseline.iter()) {
        assert_eq!(name_now, name_orig);
        assert_eq!(
            bytes_now.len(),
            bytes_orig.len(),
            "raw WAV {name_now} byte count changed"
        );
        assert_eq!(
            bytes_now, bytes_orig,
            "raw WAV {name_now} contents modified by non-destructive edit"
        );
    }
}

fn assert_valid_trashinfo(trash_dir: &Path, entry: &str, expected_orig_path: &Path) {
    let info_file = trash_dir.join("info").join(format!("{entry}.trashinfo"));
    assert!(
        info_file.is_file(),
        "missing .trashinfo at {}",
        info_file.display()
    );
    let text = fs::read_to_string(&info_file).unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("[Trash Info]"),
        "trashinfo header: {text}"
    );
    let path_line = lines.next().expect("Path= line");
    let raw_path = path_line
        .strip_prefix("Path=")
        .unwrap_or_else(|| panic!("expected Path= line, got {path_line:?}"));
    assert!(
        !raw_path.contains(' '),
        "Path= in .trashinfo must be URL-encoded without raw spaces: {raw_path:?}"
    );
    let expected_name = expected_orig_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .replace(' ', "%20");
    assert!(
        raw_path.ends_with(&expected_name),
        "expected Path= to end with encoded {expected_name:?}, got {raw_path:?}"
    );
    let date_line = lines.next().expect("DeletionDate= line");
    let date = date_line
        .strip_prefix("DeletionDate=")
        .unwrap_or_else(|| panic!("expected DeletionDate= line, got {date_line:?}"));
    assert_eq!(date.len(), 19, "unexpected DeletionDate format: {date:?}");
    assert_eq!(date.as_bytes()[10], b'T');
}

#[test]
fn a14_e2e_cut_selection_and_playhead_cuts_with_undo_and_guards() {
    let env = IsolatedEnv::new();
    let Some((daemon, _ctl_bin, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    // Record a >= 4.0 s take (192,000 frames at 48 kHz).
    let (take_id, take_dir, raw_frames) = record_take_frames(&daemon, "A14 Cut E2E", 192_000);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));
    let raw_wavs = snapshot_wav_files(&take_dir);

    // (a) Non-destructive select -> Cut -> undo over user IPC.
    let mut user = daemon.client("nv-it-a14-user-cut");
    let cut_from = SAMPLE_RATE as u64; // 1.0 s
    let cut_to = SAMPLE_RATE as u64 * 2; // 2.0 s
    let Response::StudioEditApplied {
        take: applied_take,
        applied,
    } = user
        .call(&Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: cut_from,
                to: cut_to,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Cut 0:01.0-0:02.0".into(),
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied for user Cut");
    };
    assert_eq!(applied_take, take_id);
    assert_eq!(applied.by, StudioCaller::User);
    assert_eq!(applied.edited_frames, raw_frames - u64::from(SAMPLE_RATE));

    let detail_after_cut = get_take_ipc(&mut user, &take_id);
    assert_eq!(detail_after_cut.edits.cuts.len(), 1);
    assert_eq!(
        detail_after_cut.edits.edited_frames,
        raw_frames - u64::from(SAMPLE_RATE)
    );
    assert_wav_files_unchanged(&take_dir, &raw_wavs);

    let Response::StudioEditApplied {
        take: undone_take,
        applied: undone,
    } = user
        .call(&Request::StudioEditUndo {
            take: take_id.clone(),
            by: None,
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied for StudioEditUndo");
    };
    assert_eq!(undone_take, take_id);
    assert_eq!(undone.edited_frames, raw_frames);
    let detail_after_undo = get_take_ipc(&mut user, &take_id);
    assert!(detail_after_undo.edits.cuts.is_empty());
    assert_wav_files_unchanged(&take_dir, &raw_wavs);

    // (b) Cut before playhead & Cut after playhead over real MCP + guards.
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();

    let before = mcp.write_json("cut_before_playhead", json!({ "take": take_id, "at": 1.0 }));
    assert_eq!(before["by"], "assistant");
    assert_eq!(before["edited_frames"], raw_frames - u64::from(SAMPLE_RATE));
    let take_before = mcp.tool_json("get_take", json!({ "take": take_id }));
    let cuts_before = take_before["edits"]["cuts"].as_array().unwrap();
    assert_eq!(cuts_before.len(), 1);
    assert_eq!(cuts_before[0]["from"], 0);
    assert_eq!(cuts_before[0]["to"], SAMPLE_RATE);
    assert_eq!(cuts_before[0]["why"], "trim-start");
    assert_wav_files_unchanged(&take_dir, &raw_wavs);

    let undo_before = mcp.write_json("undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(undo_before["edited_frames"], raw_frames);

    let after_at = raw_frames - u64::from(SAMPLE_RATE);
    let after = mcp.write_json(
        "cut_after_playhead",
        json!({ "take": take_id, "at_frame": after_at }),
    );
    assert_eq!(after["by"], "assistant");
    assert_eq!(after["edited_frames"], raw_frames - u64::from(SAMPLE_RATE));
    let take_after = mcp.tool_json("get_take", json!({ "take": take_id }));
    let cuts_after = take_after["edits"]["cuts"].as_array().unwrap();
    assert_eq!(cuts_after.len(), 1);
    assert_eq!(cuts_after[0]["from"], after_at);
    assert_eq!(cuts_after[0]["to"], raw_frames);
    assert_eq!(cuts_after[0]["why"], "trim-end");
    assert_wav_files_unchanged(&take_dir, &raw_wavs);

    let undo_after = mcp.write_json("undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(undo_after["edited_frames"], raw_frames);

    // Out-of-range guards.
    let (ok_at0, err_at0) = mcp.write_tool(
        "cut_before_playhead",
        json!({ "take": take_id, "at_frame": 0 }),
    );
    assert!(!ok_at0, "cut_before_playhead at 0 must fail: {err_at0}");

    let (ok_at_end, err_at_end) = mcp.write_tool(
        "cut_after_playhead",
        json!({ "take": take_id, "at_frame": raw_frames }),
    );
    assert!(
        !ok_at_end,
        "cut_after_playhead at end must fail: {err_at_end}"
    );

    let (ok_past, err_past) = mcp.write_tool(
        "cut_before_playhead",
        json!({ "take": take_id, "at_frame": raw_frames + 48_000 }),
    );
    assert!(
        !ok_past,
        "cut_before_playhead past take end must fail: {err_past}"
    );

    // Refused while actively recording.
    let (live_id, _live_dir) = start_recording(
        &mut user,
        "A14 Live Guard",
        u64::from(SAMPLE_RATE),
        &daemon.socket,
    );
    let (ok_rec_before, err_rec_before) =
        mcp.write_tool("cut_before_playhead", json!({ "take": live_id, "at": 0.5 }));
    assert!(
        !ok_rec_before,
        "cut_before_playhead must be refused while recording: {err_rec_before}"
    );
    let (ok_rec_after, err_rec_after) =
        mcp.write_tool("cut_after_playhead", json!({ "take": live_id, "at": 0.5 }));
    assert!(
        !ok_rec_after,
        "cut_after_playhead must be refused while recording: {err_rec_after}"
    );
    stop_recording(&mut user);
    drop(user);

    mcp.close();
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));
    daemon.stop_cleanly();
}

#[test]
fn a14_e2e_delete_take_trash_restore_and_safety_refusals() {
    let env = IsolatedEnv::new();
    let Some((daemon, ctl_bin, mcp_bin)) = RunningDaemon::start(&env, "podmic-usb") else {
        return;
    };
    let pid = daemon.pid();

    std::thread::sleep(Duration::from_millis(250));
    let at_rest = threads(pid);
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let (take1_id, take1_dir, _) = record_take_frames(&daemon, "A14 Trash CLI", 144_000);
    let (take2_id, take2_dir, _) = record_take_frames(&daemon, "A14 Trash IPC", 96_000);
    assert!(take1_dir.starts_with(env.recordings_dir()));
    assert!(take2_dir.starts_with(env.recordings_dir()));
    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));

    let take1_wavs = snapshot_wav_files(&take1_dir);
    let take2_wavs = snapshot_wav_files(&take2_dir);

    let mut user = daemon.client("nv-it-a14-user-trash");

    // (c1) CLI delete-take without --yes is refused cleanly and leaves the take intact.
    let (ok_no_yes, _out_no_yes, err_no_yes) =
        run_ctl(&ctl_bin, &env, &["studio", "delete-take", &take1_id]);
    assert!(!ok_no_yes, "delete-take without --yes must fail cleanly");
    assert!(
        err_no_yes.contains("--yes"),
        "expected --yes explanation, got: {err_no_yes}"
    );
    assert!(take1_dir.is_dir());
    assert!(list_takes_ipc(&mut user).iter().any(|t| t.id == take1_id));

    // (c2) CLI delete-take --yes moves to isolated freedesktop Trash and updates status/list.
    let (ok_yes, out_yes, err_yes) = run_ctl(
        &ctl_bin,
        &env,
        &["--json", "studio", "delete-take", &take1_id, "--yes"],
    );
    assert!(ok_yes, "delete-take --yes failed: {err_yes}");
    let cli_resp: J = serde_json::from_str(out_yes.trim()).expect("valid JSON from delete-take");
    assert_eq!(cli_resp["take"], take1_id);
    assert_eq!(cli_resp["permanent"], false);
    let trash_entry1 = cli_resp["trash_entry"]
        .as_str()
        .expect("trash_entry")
        .to_owned();
    let trash_path1 = PathBuf::from(cli_resp["trash_path"].as_str().expect("trash_path"));

    assert!(!take1_dir.exists(), "trashed take dir should be moved");
    assert!(
        trash_path1.starts_with(env.trash_dir().join("files")),
        "trash path must live under isolated XDG_DATA_HOME/Trash/files: {}",
        trash_path1.display()
    );
    assert!(trash_path1.join("Mix.wav").is_file());
    assert_valid_trashinfo(&env.trash_dir(), &trash_entry1, &take1_dir);

    assert!(
        !list_takes_ipc(&mut user).iter().any(|t| t.id == take1_id),
        "trashed take must disappear from StudioListTakes"
    );
    let status_after_cli = studio_status_ipc(&daemon.socket);
    let last_trashed = status_after_cli
        .last_trashed_take
        .expect("StudioStatus.last_trashed_take populated");
    assert_eq!(last_trashed.id, take1_id);
    assert_eq!(last_trashed.trash_entry, trash_entry1);

    // Undo / Restore via StudioRestoreTake brings take1 back intact and removes Trash files.
    let Response::StudioTake { take: restored1 } = user
        .call(&Request::StudioRestoreTake {
            take: take1_id.clone(),
            trash_entry: Some(trash_entry1.clone()),
        })
        .unwrap()
    else {
        panic!("expected StudioTake on StudioRestoreTake");
    };
    assert_eq!(restored1.summary.id, take1_id);
    assert!(take1_dir.is_dir());
    assert_wav_files_unchanged(&take1_dir, &take1_wavs);
    assert!(!trash_path1.exists());
    assert!(
        !env.trash_dir()
            .join("info")
            .join(format!("{trash_entry1}.trashinfo"))
            .exists()
    );
    assert!(list_takes_ipc(&mut user).iter().any(|t| t.id == take1_id));

    // (c3) Direct user IPC StudioTrashTake -> StudioRestoreTake on take2.
    let Response::StudioTakeRemoved {
        take: removed_id,
        trash_path: Some(trash_path2),
        trash_entry: Some(trash_entry2),
        permanent: false,
    } = user
        .call(&Request::StudioTrashTake {
            take: take2_id.clone(),
            permanent: false,
        })
        .unwrap()
    else {
        panic!("expected non-permanent StudioTakeRemoved");
    };
    assert_eq!(removed_id, take2_id);
    assert!(!take2_dir.exists());
    assert!(trash_path2.join("Mix.wav").is_file());
    assert_valid_trashinfo(&env.trash_dir(), &trash_entry2, &take2_dir);
    assert_eq!(
        studio_status_ipc(&daemon.socket)
            .last_trashed_take
            .map(|t| t.id),
        Some(take2_id.clone())
    );

    let Response::StudioTake { take: restored2 } = user
        .call(&Request::StudioRestoreTake {
            take: take2_id.clone(),
            trash_entry: Some(trash_entry2.clone()),
        })
        .unwrap()
    else {
        panic!("expected StudioTake on StudioRestoreTake for take2");
    };
    assert_eq!(restored2.summary.id, take2_id);
    assert_wav_files_unchanged(&take2_dir, &take2_wavs);
    assert!(!trash_path2.exists());
    assert!(list_takes_ipc(&mut user).iter().any(|t| t.id == take2_id));

    // (d1) Safety refusal while recording (both active take and existing stopped take).
    let (rec_id, _rec_dir) = start_recording(
        &mut user,
        "A14 Active Rec",
        u64::from(SAMPLE_RATE / 2),
        &daemon.socket,
    );
    assert!(matches!(
        user.call(&Request::StudioTrashTake {
            take: rec_id.clone(),
            permanent: false,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(matches!(
        user.call(&Request::StudioTrashTake {
            take: take1_id.clone(),
            permanent: false,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(take1_dir.is_dir());
    stop_recording(&mut user);

    // (d2) Safety refusal during playback.
    let Response::PlaybackState { state: pb_state } = user
        .call(&Request::StudioPlay {
            take: take1_id.clone(),
            from_frame: Some(0),
            to_frame: None,
            speed: Some(1.0),
            raw: false,
        })
        .unwrap()
    else {
        panic!("expected PlaybackState on StudioPlay");
    };
    assert_eq!(pb_state.state, nv_ipc::PlaybackStatus::Playing);
    let pb_guard = user
        .call(&Request::StudioTrashTake {
            take: take1_id.clone(),
            permanent: false,
        })
        .unwrap();
    match pb_guard {
        Response::Error { message } => {
            assert!(
                message.to_lowercase().contains("playback"),
                "expected playback refusal, got {message:?}"
            );
        }
        other => panic!("expected Error during playback, got {other:?}"),
    }
    assert!(take1_dir.is_dir());
    let _ = user.call(&Request::StudioPlayStop).unwrap();

    // (d3) MCP exposes ZERO take-deletion / trash tools and "mcp" IPC rejects trash/restore.
    let mut mcp = Mcp::start(&mcp_bin, &env);
    mcp.init();
    let tools = mcp.list_tools();
    for forbidden in ["delete_take", "trash_take", "restore_take", "remove_take"] {
        assert!(
            !tools.iter().any(|t| t == forbidden),
            "MCP must never expose {forbidden}"
        );
    }
    assert!(
        !tools
            .iter()
            .any(|t| t.contains("trash") || (t.contains("delete") && t.contains("take"))),
        "MCP tool list must contain zero take-deletion/trash tools: {tools:?}"
    );
    mcp.close();

    let mut mcp_ipc = daemon.client("mcp");
    for (label, req) in [
        (
            "mcp StudioTrashTake",
            Request::StudioTrashTake {
                take: take1_id.clone(),
                permanent: false,
            },
        ),
        (
            "mcp StudioTrashTake permanent",
            Request::StudioTrashTake {
                take: take1_id.clone(),
                permanent: true,
            },
        ),
        (
            "mcp StudioRestoreTake",
            Request::StudioRestoreTake {
                take: take1_id.clone(),
                trash_entry: None,
            },
        ),
    ] {
        match mcp_ipc.call(&req).unwrap() {
            Response::Error { message } => {
                assert!(
                    message.contains("MCP") || message.contains("Refused"),
                    "{label} expected explicit MCP rejection, got {message:?}"
                );
            }
            other => panic!("{label} must be rejected, got {other:?}"),
        }
    }
    assert!(take1_dir.is_dir());
    drop(user);
    drop(mcp_ipc);

    assert_zero_at_idle(pid, &daemon.socket, &at_rest, Duration::from_secs(5));
    daemon.stop_cleanly();
}
