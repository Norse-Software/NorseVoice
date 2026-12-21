//! MCP tools for the soundboard library, folder import and bank folders (W2-C): argument
//! checks, `$HOME` path rules, what is sent to the service, and the write limit.

use nv_ipc::{
    Request, Response, SoundboardBankExport, SoundboardClipInfo, SoundboardCreditsInfo,
    SoundboardImportReport, SoundboardLibraryClip, SoundboardStatus, StudioCaller, StudioStatus,
    recv, send,
};
use nv_mcp::{NorseVoiceMcp, tool_list};
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

struct Mock {
    dir: PathBuf,
    home: PathBuf,
    socket: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    /// What the fake service says about the virtual source and the assistant's permission.
    locked: Arc<AtomicBool>,
    allow_agent: Arc<AtomicBool>,
}

impl Mock {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-sblib-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(home.join("Sounds/pack")).unwrap();
        fs::create_dir_all(home.join(".hidden/pack")).unwrap();
        fs::create_dir_all(dir.join("outside")).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let locked = Arc::new(AtomicBool::new(false));
        let allow_agent = Arc::new(AtomicBool::new(false));
        {
            let requests = Arc::clone(&requests);
            let stop = Arc::clone(&stop);
            let locked = Arc::clone(&locked);
            let allow_agent = Arc::clone(&allow_agent);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut w = stream.try_clone().unwrap();
                    let mut r = BufReader::new(stream);
                    let Ok(Some(Request::Hello { version, .. })) = recv::<Request>(&mut r) else {
                        continue;
                    };
                    let _ = send(
                        &mut w,
                        &Response::Hello {
                            version,
                            experimental: Default::default(),
                        },
                    );
                    while let Ok(Some(req)) = recv::<Request>(&mut r) {
                        let resp = match &req {
                            Request::SoundboardStatus => Response::SoundboardStatus {
                                status: SoundboardStatus {
                                    virtual_source_active: locked.load(Ordering::SeqCst),
                                    allow_agent_soundboard: allow_agent.load(Ordering::SeqCst),
                                    available: true,
                                    ..SoundboardStatus::default()
                                },
                            },
                            Request::StudioStatus => Response::StudioStatus {
                                status: StudioStatus::default(),
                            },
                            _ => answer(&req),
                        };
                        requests.lock().unwrap().push(req);
                        if send(&mut w, &resp).is_err() {
                            break;
                        }
                    }
                }
            });
        }
        Self {
            dir,
            home,
            socket,
            requests,
            stop,
            locked,
            allow_agent,
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_home_dir(Some(self.socket.clone()), self.home.clone())
    }

    /// The requests that changed or read the library (not the status checks).
    fn sent(&self) -> Vec<Request> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !matches!(r, Request::SoundboardStatus | Request::StudioStatus))
            .cloned()
            .collect()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&self.socket);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn answer(req: &Request) -> Response {
    match req {
        Request::SoundboardImportFolder { .. } | Request::SoundboardImportBank { .. } => {
            Response::SoundboardImportReport {
                report: SoundboardImportReport {
                    found: 3,
                    added: 2,
                    ..SoundboardImportReport::default()
                },
            }
        }
        Request::SoundboardLibraryList { .. } | Request::SoundboardSetClipInfo { .. } => {
            Response::SoundboardLibrary {
                clips: vec![SoundboardLibraryClip {
                    sha256: Some("a".repeat(64)),
                    file: "x.wav".into(),
                    storage: nv_ipc::SoundboardClipStorage::Copied,
                    title: "x.wav".into(),
                    duration_ms: Some(100),
                    info: SoundboardClipInfo::default(),
                    used_by: Vec::new(),
                    present: true,
                }],
            }
        }
        Request::SoundboardPutLibraryClip { slot, .. } => Response::SoundboardPad {
            bank_id: "default".into(),
            pad: serde_json::from_value(json!({
                "id": "chime",
                "label": "Chime",
                "slot": slot,
                "clip": { "path": "a.wav", "sha256": "a".repeat(64) },
            }))
            .unwrap(),
        },
        Request::SoundboardExportBank {
            bank_id, folder, ..
        } => Response::SoundboardBankExport {
            export: SoundboardBankExport {
                bank_id: bank_id.clone(),
                folder: folder.clone(),
                pads: 2,
                clips: 2,
                skipped: Vec::new(),
            },
        },
        Request::SoundboardCredits { .. } => Response::SoundboardCredits {
            credits: SoundboardCreditsInfo {
                text: "Sound credits\n".into(),
                credited: 1,
                ..SoundboardCreditsInfo::default()
            },
        },
        other => Response::Error {
            message: format!("Unexpected mock request: {other:?}"),
        },
    }
}

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let J::Object(m): J = a else { panic!() };
    let m: Map<String, J> = m;
    let r: CallToolResult = mcp.call_tool_blocking(tool, Some(&m));
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (r.is_error != Some(true), text)
}

fn ok_json(mcp: &NorseVoiceMcp, tool: &str, a: J) -> J {
    let (ok, text) = call(mcp, tool, a);
    assert!(ok, "{tool} failed: {text}");
    serde_json::from_str(&text).unwrap()
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(!ok, "{tool} should have been refused, got: {text}");
    text
}

#[test]
fn the_new_tools_are_listed_with_the_right_annotations() {
    let tools = tool_list();
    for (name, read_only) in [
        ("soundboard_import_folder", false),
        ("soundboard_library_list", true),
        ("soundboard_set_clip_info", false),
        ("soundboard_put_library_clip", false),
        ("soundboard_export_bank", false),
        ("soundboard_import_bank", false),
        ("soundboard_credits", true),
    ] {
        let t = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name} missing"));
        let ann = t.annotations.as_ref().unwrap();
        assert_eq!(ann.read_only_hint, Some(read_only), "{name}");
        assert_eq!(ann.destructive_hint, Some(false), "{name}");
    }
}

#[test]
fn import_folder_sends_the_resolved_folder_as_the_assistant() {
    let m = Mock::start();
    let mcp = m.mcp();
    let v = ok_json(
        &mcp,
        "soundboard_import_folder",
        json!({
            "folder": "~/Sounds/pack",
            "new_banks": true,
            "max_files": 20,
            "license": "CC0",
            "tags": ["Ui", "click"]
        }),
    );
    assert_eq!(v["report"]["added"], 2);
    assert_eq!(v["by"], "assistant");
    let sent = m.sent();
    let Request::SoundboardImportFolder {
        folder,
        new_banks,
        max_files,
        info,
        by,
        ..
    } = &sent[0]
    else {
        panic!("{sent:?}");
    };
    assert_eq!(
        folder,
        &fs::canonicalize(m.home.join("Sounds/pack")).unwrap()
    );
    assert!(*new_banks);
    assert_eq!(*max_files, Some(20));
    assert_eq!(*by, StudioCaller::Agent);
    let info = info.as_ref().unwrap();
    assert_eq!(info.license.as_deref(), Some("CC0"));
    assert_eq!(info.tags.as_ref().unwrap().len(), 2);
}

#[test]
fn folder_paths_follow_the_home_rules() {
    let m = Mock::start();
    let mcp = m.mcp();
    let home = m.home.display().to_string();
    let outside = m.dir.join("outside").display().to_string();
    for bad in [
        outside.clone(),
        format!("{home}/.hidden/pack"),
        format!("{home}/Sounds/../.hidden/pack"),
        "~".to_owned(),
        home.clone(),
        "Sounds/pack".to_owned(),
        format!("{home}/Sounds/missing"),
        String::new(),
    ] {
        let why = refused(&mcp, "soundboard_import_folder", json!({ "folder": bad }));
        assert!(!why.is_empty());
        refused(&mcp, "soundboard_import_bank", json!({ "folder": bad }));
        // A folder that does not exist yet is fine for an export, so it is not tried here.
        if !bad.ends_with("/Sounds/missing") {
            refused(
                &mcp,
                "soundboard_export_bank",
                json!({ "bank_id": "default", "folder": bad }),
            );
        }
    }
    // A link out of $HOME is refused after it is resolved.
    std::os::unix::fs::symlink(m.dir.join("outside"), m.home.join("Sounds/out")).unwrap();
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": format!("{home}/Sounds/out") }),
    );
    refused(
        &mcp,
        "soundboard_export_bank",
        json!({ "bank_id": "default", "folder": format!("{home}/Sounds/out/new") }),
    );
    // A link to a hidden folder inside $HOME too.
    std::os::unix::fs::symlink(m.home.join(".hidden"), m.home.join("Sounds/hid")).unwrap();
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": format!("{home}/Sounds/hid") }),
    );
    assert!(
        m.sent().is_empty(),
        "nothing reached the service: {:?}",
        m.sent()
    );

    // A new export folder inside a visible folder is fine, and goes to the service.
    let v = ok_json(
        &mcp,
        "soundboard_export_bank",
        json!({ "bank_id": "default", "folder": "~/Sounds/new/bank" }),
    );
    assert_eq!(v["export"]["pads"], 2);
    assert!(matches!(
        m.sent()[0],
        Request::SoundboardExportBank {
            by: StudioCaller::Agent,
            ..
        }
    ));
}

#[test]
fn arguments_are_checked_before_the_service_is_asked() {
    let m = Mock::start();
    let mcp = m.mcp();
    let ok_folder = "~/Sounds/pack";
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": ok_folder, "max_files": 0 }),
    );
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": ok_folder, "max_files": 1000 }),
    );
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": ok_folder, "source_url": "javascript:alert(1)" }),
    );
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": ok_folder, "tags": "not-a-list" }),
    );
    refused(
        &mcp,
        "soundboard_import_folder",
        json!({ "folder": ok_folder, "bank_id": "Bad Id" }),
    );
    refused(
        &mcp,
        "soundboard_set_clip_info",
        json!({ "sha256": "xyz", "license": "CC0" }),
    );
    refused(
        &mcp,
        "soundboard_set_clip_info",
        json!({ "sha256": "a".repeat(64) }),
    );
    refused(
        &mcp,
        "soundboard_set_clip_info",
        json!({ "sha256": "a".repeat(64), "license": "x".repeat(65) }),
    );
    refused(&mcp, "soundboard_credits", json!({ "bank_id": "Bad Id" }));
    assert!(m.sent().is_empty(), "{:?}", m.sent());

    let v = ok_json(
        &mcp,
        "soundboard_set_clip_info",
        json!({ "sha256": "A".repeat(64), "license": "CC BY 4.0", "tags": ["a", "b"] }),
    );
    assert_eq!(v["undoable"], true);
    let Request::SoundboardSetClipInfo { sha256, by, .. } = &m.sent()[0] else {
        panic!();
    };
    assert_eq!(sha256, &"a".repeat(64));
    assert_eq!(*by, StudioCaller::Agent);
}

#[test]
fn reads_are_free_and_writes_count_toward_the_limit() {
    let m = Mock::start();
    let mcp = m.mcp();
    // Reads do not use up writes.
    for _ in 0..12 {
        let v = ok_json(&mcp, "soundboard_library_list", json!({ "query": "x" }));
        assert_eq!(v["clip_count"], 1);
        let c = ok_json(&mcp, "soundboard_credits", json!({}));
        assert_eq!(c["credits"]["credited"], 1);
    }
    // Five writes pass, the sixth within the second is refused.
    for _ in 0..5 {
        ok_json(
            &mcp,
            "soundboard_import_folder",
            json!({ "folder": "~/Sounds/pack" }),
        );
    }
    let why = refused(
        &mcp,
        "soundboard_import_bank",
        json!({ "folder": "~/Sounds/pack" }),
    );
    assert!(
        why.to_lowercase().contains("rate") || why.contains("per second") || why.contains("wait"),
        "{why}"
    );
    let writes = m
        .sent()
        .iter()
        .filter(|r| matches!(r, Request::SoundboardImportFolder { .. }))
        .count();
    assert_eq!(writes, 5);
}

#[test]
fn import_and_info_tools_wait_while_the_virtual_source_is_on_unless_allowed() {
    let m = Mock::start();
    let mcp = m.mcp();
    m.locked.store(true, Ordering::SeqCst);
    let sha = "a".repeat(64);
    let calls = [
        (
            "soundboard_import_folder",
            json!({ "folder": "~/Sounds/pack" }),
        ),
        (
            "soundboard_import_bank",
            json!({ "folder": "~/Sounds/pack" }),
        ),
        (
            "soundboard_set_clip_info",
            json!({ "sha256": sha, "license": "CC0" }),
        ),
        ("soundboard_put_library_clip", json!({ "sha256": sha })),
    ];
    for (tool, args) in &calls {
        let why = refused(&mcp, tool, args.clone());
        assert!(
            why.contains("Allow the assistant to trigger soundboard clips"),
            "{tool}: {why}"
        );
    }
    assert!(
        m.sent().is_empty(),
        "nothing reached the service: {:?}",
        m.sent()
    );

    // With the person's permission they go through.
    m.allow_agent.store(true, Ordering::SeqCst);
    for (tool, args) in &calls {
        let _ = ok_json(&mcp, tool, args.clone());
    }
    assert_eq!(m.sent().len(), 4);
}

#[test]
fn put_library_clip_sends_the_sha_bank_and_slot_as_the_assistant() {
    let m = Mock::start();
    let mcp = m.mcp();
    let sha = "A".repeat(64);
    let v = ok_json(
        &mcp,
        "soundboard_put_library_clip",
        json!({ "sha256": sha, "bank_id": "default", "slot": 5 }),
    );
    assert_eq!(v["by"], "assistant");
    assert_eq!(v["undoable"], true);
    assert_eq!(v["pad"]["slot"], 5);
    let sent = m.sent();
    let Request::SoundboardPutLibraryClip {
        sha256,
        bank_id,
        slot,
        by,
    } = &sent[0]
    else {
        panic!("{sent:?}");
    };
    assert_eq!(sha256, &"a".repeat(64), "lowercased");
    assert_eq!(bank_id.as_deref(), Some("default"));
    assert_eq!(*slot, Some(5));
    assert_eq!(*by, StudioCaller::Agent);
}

#[test]
fn put_library_clip_checks_its_arguments_and_counts_as_a_write() {
    let m = Mock::start();
    let mcp = m.mcp();
    for bad in [
        json!({ "sha256": "abc" }),
        json!({ "sha256": "z".repeat(64) }),
        json!({ "sha256": "a".repeat(64), "slot": 16 }),
        json!({ "sha256": "a".repeat(64), "bank_id": "Bad Id!" }),
        json!({}),
    ] {
        let _ = refused(&mcp, "soundboard_put_library_clip", bad);
    }
    assert!(m.sent().is_empty(), "{:?}", m.sent());
    for _ in 0..5 {
        ok_json(
            &mcp,
            "soundboard_put_library_clip",
            json!({ "sha256": "a".repeat(64) }),
        );
    }
    let why = refused(
        &mcp,
        "soundboard_put_library_clip",
        json!({ "sha256": "a".repeat(64) }),
    );
    assert!(
        why.to_lowercase().contains("rate") || why.contains("per second") || why.contains("wait"),
        "{why}"
    );
}
