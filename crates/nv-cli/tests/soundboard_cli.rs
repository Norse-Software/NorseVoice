//! End-to-end CLI binary tests for `norse-voice-ctl soundboard ...` against a mock Unix socket listener.

use nv_ipc::{
    Request, Response, SoundboardActivePad, SoundboardBank, SoundboardClipRef,
    SoundboardClipStorage, SoundboardPad, SoundboardPlayMode, SoundboardStatus, StudioCaller,
    VERSION, recv, send,
};
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_norse-voice-ctl")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nv-cli-it-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct FakeDaemon {
    _dir: TempDir,
    sock: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl FakeDaemon {
    fn start() -> Self {
        let dir = TempDir::new();
        let sock = dir.path.join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);

        let handle = thread::spawn(move || {
            let mut status = SoundboardStatus {
                gain_db: 0.0,
                mute: false,
                duck: false,
                cue_only: false,
                send_to_virtual_source: false,
                virtual_source_active: false,
                allow_agent_soundboard: false,
                surface_open: false,
                lease_active: false,
                recording_soundboard: false,
                available: true,
                reason: None,
                active_bank_id: Some("default".into()),
                active_pads: vec![],
            };
            let banks = vec![
                SoundboardBank {
                    id: "default".into(),
                    name: "Default".into(),
                    index: 0,
                    pads: vec![SoundboardPad {
                        id: "test-tone".into(),
                        label: "Test tone".into(),
                        slot: Some(0),
                        tint: None,
                        mode: SoundboardPlayMode::OneShot,
                        trim_start_ms: 0,
                        trim_end_ms: None,
                        fade_in_ms: 5,
                        fade_out_ms: 150,
                        normalize: true,
                        gain_db: 0.0,
                        send_to_virtual_source: true,
                        cue_only: false,
                        clip: SoundboardClipRef {
                            path: "test-tone.wav".into(),
                            storage: SoundboardClipStorage::Copied,
                            original_name: None,
                            sha256: None,
                            duration_ms: Some(400),
                        },
                        loudness: None,
                        waveform: Vec::new(),
                        playing: false,
                        unavailable_reason: None,
                        voice_fx: None,
                    }],
                },
                SoundboardBank {
                    id: "sfx".into(),
                    name: "Effects".into(),
                    index: 1,
                    pads: vec![],
                },
            ];

            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut writer = BufWriter::new(stream);
                        while let Ok(Some(req)) = recv::<Request>(&mut reader) {
                            let resp = match &req {
                                Request::Hello { .. } => Response::Hello {
                                    version: VERSION,
                                    experimental: Default::default(),
                                },
                                Request::SoundboardList { bank_id } => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    let filtered = match bank_id {
                                        Some(id) => {
                                            banks.iter().filter(|b| b.id == *id).cloned().collect()
                                        }
                                        None => banks.clone(),
                                    };
                                    Response::SoundboardList {
                                        banks: filtered,
                                        status: status.clone(),
                                    }
                                }
                                Request::SoundboardPlay {
                                    bank_id,
                                    pad_id,
                                    cue_only,
                                    by,
                                } => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    if pad_id == "missing" {
                                        Response::Error {
                                            message: "Pad \"missing\" was not found.".into(),
                                        }
                                    } else {
                                        let b = bank_id.clone().unwrap_or_else(|| "default".into());
                                        status.lease_active = true;
                                        status.active_bank_id = Some(b.clone());
                                        status.active_pads = vec![SoundboardActivePad {
                                            bank_id: b,
                                            pad_id: pad_id.clone(),
                                            label: "Test tone".into(),
                                            cue_only: *cue_only,
                                            position_ms: 0,
                                            duration_ms: Some(400),
                                            remaining_ms: Some(400),
                                            by: *by,
                                        }];
                                        Response::SoundboardStatus {
                                            status: status.clone(),
                                        }
                                    }
                                }
                                Request::SoundboardStop { pad_id, .. } => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    status.active_pads.retain(|p| p.pad_id != *pad_id);
                                    Response::SoundboardStatus {
                                        status: status.clone(),
                                    }
                                }
                                Request::SoundboardStopAll { .. } => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    status.active_pads.clear();
                                    Response::SoundboardStatus {
                                        status: status.clone(),
                                    }
                                }
                                Request::SoundboardStatus => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    Response::SoundboardStatus {
                                        status: status.clone(),
                                    }
                                }
                                Request::SoundboardSetLevel {
                                    gain_db,
                                    mute,
                                    duck,
                                    cue_only,
                                    send_to_virtual_source,
                                } => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    if let Some(g) = gain_db {
                                        status.gain_db = *g;
                                    }
                                    if let Some(m) = mute {
                                        status.mute = *m;
                                    }
                                    if let Some(d) = duck {
                                        status.duck = *d;
                                    }
                                    if let Some(c) = cue_only {
                                        status.cue_only = *c;
                                    }
                                    if let Some(v) = send_to_virtual_source {
                                        status.send_to_virtual_source = *v;
                                    }
                                    Response::SoundboardStatus {
                                        status: status.clone(),
                                    }
                                }
                                Request::SoundboardSelectBank { bank_id } => {
                                    seen_bg.lock().unwrap().push(req.clone());
                                    if banks.iter().any(|b| b.id == *bank_id) {
                                        status.active_bank_id = Some(bank_id.clone());
                                        Response::SoundboardStatus {
                                            status: status.clone(),
                                        }
                                    } else {
                                        Response::Error {
                                            message: format!(
                                                "Soundboard bank {bank_id:?} was not found."
                                            ),
                                        }
                                    }
                                }
                                other => Response::Error {
                                    message: format!("unexpected test request: {other:?}"),
                                },
                            };
                            if send(&mut writer, &resp).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            _dir: dir,
            sock,
            stop,
            handle: Some(handle),
            seen,
        }
    }

    fn socket(&self) -> &Path {
        &self.sock
    }

    fn take_seen(&self) -> Vec<Request> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_ctl(args: &[&str]) -> Output {
    Command::new(bin()).args(args).output().unwrap()
}

#[test]
fn cli_help_and_bad_args_exit_codes() {
    let top_help = run_ctl(&["--help"]);
    assert_eq!(top_help.status.code(), Some(0));
    let out = String::from_utf8_lossy(&top_help.stdout);
    assert!(out.contains("soundboard <subcommand>"), "{out}");

    let sb_help = run_ctl(&["soundboard", "--help"]);
    assert_eq!(sb_help.status.code(), Some(0));
    let out = String::from_utf8_lossy(&sb_help.stdout);
    assert!(out.contains("stop-all"), "{out}");

    let bad_cmd = run_ctl(&["soundboard", "nope"]);
    assert_eq!(bad_cmd.status.code(), Some(2));
    let err = String::from_utf8_lossy(&bad_cmd.stderr);
    assert!(err.contains("Unknown soundboard command"), "{err}");

    let missing_arg = run_ctl(&["soundboard", "play"]);
    assert_eq!(missing_arg.status.code(), Some(2));
}

#[test]
fn cli_binary_executes_all_soundboard_commands_against_fake_daemon() {
    let daemon = FakeDaemon::start();
    let sock = daemon.socket().to_str().unwrap();

    // list --json
    let out = run_ctl(&["--socket", sock, "--json", "soundboard", "list"]);
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["banks"][0]["id"], "default");
    assert_eq!(v["banks"][0]["pads"][0]["id"], "test-tone");
    let _ = daemon.take_seen();

    // play 1 --cue (resolves slot 1 -> test-tone)
    let out = run_ctl(&["--socket", sock, "soundboard", "play", "1", "--cue"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Playing 'Test tone' (test-tone)"),
        "{stdout}"
    );
    let seen = daemon.take_seen();
    assert_eq!(
        seen,
        vec![
            Request::SoundboardList { bank_id: None },
            Request::SoundboardPlay {
                bank_id: Some("default".into()),
                pad_id: "test-tone".into(),
                cue_only: true,
                by: StudioCaller::User,
            }
        ]
    );

    // stop 1 --fade-ms 100
    let out = run_ctl(&[
        "soundboard",
        "stop",
        "1",
        "--fade-ms",
        "100",
        "--socket",
        sock,
    ]);
    assert_eq!(out.status.code(), Some(0));
    let seen = daemon.take_seen();
    assert_eq!(
        seen,
        vec![
            Request::SoundboardList { bank_id: None },
            Request::SoundboardStop {
                pad_id: "test-tone".into(),
                fade_ms: Some(100),
                by: StudioCaller::User,
            }
        ]
    );

    // stop-all --fade-ms 250
    let out = run_ctl(&["--socket", sock, "soundboard", "stop-all", "--fade-ms=250"]);
    assert_eq!(out.status.code(), Some(0));
    let seen = daemon.take_seen();
    assert_eq!(
        seen,
        vec![Request::SoundboardStopAll {
            fade_ms: Some(250),
            by: StudioCaller::User,
        }]
    );

    // level query vs update
    let out = run_ctl(&["--socket", sock, "--json", "soundboard", "level"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(daemon.take_seen(), vec![Request::SoundboardStatus]);

    let out = run_ctl(&[
        "--socket",
        sock,
        "--json",
        "soundboard",
        "level",
        "--gain-db",
        "-4.5",
        "--mute",
        "off",
        "--duck",
        "on",
        "--cue",
        "off",
        "--virtual",
        "off",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["gain_db"], -4.5);
    assert_eq!(v["duck"], true);
    assert_eq!(v["send_to_virtual_source"], false);
    assert_eq!(
        daemon.take_seen(),
        vec![Request::SoundboardSetLevel {
            gain_db: Some(-4.5),
            mute: Some(false),
            duck: Some(true),
            cue_only: Some(false),
            send_to_virtual_source: Some(false),
        }]
    );

    // bank list & persistent bank switch via SoundboardSelectBank
    let out = run_ctl(&["--socket", sock, "soundboard", "bank"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("* Bank 1: Default"), "{stdout}");

    let out = run_ctl(&["--socket", sock, "soundboard", "bank", "next"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Active soundboard bank: Effects (sfx, bank 2)."),
        "{stdout}"
    );
    assert_eq!(
        daemon.take_seen(),
        vec![
            Request::SoundboardList { bank_id: None },
            Request::SoundboardList { bank_id: None },
            Request::SoundboardSelectBank {
                bank_id: "sfx".into(),
            },
        ]
    );

    let out = run_ctl(&["--socket", sock, "soundboard", "bank"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("* Bank 2: Effects (sfx"), "{stdout}");

    // daemon Response::Error exits with code 1
    let out = run_ctl(&["--socket", sock, "soundboard", "play", "missing"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Pad \"missing\" was not found"), "{stderr}");
}
