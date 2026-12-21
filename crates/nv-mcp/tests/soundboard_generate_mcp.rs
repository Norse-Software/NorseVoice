//! MCP tools for "Generate a sound…" (D17.44): `soundboard_list_sound_recipes` (read-only) and
//! `soundboard_generate_sound` (argument checks, what is sent to the service, the recording and
//! virtual-source hold, and the write limit).

use nv_ipc::{
    Request, Response, SoundboardClipInfo, SoundboardGeneratedSound, SoundboardRecipe,
    SoundboardStatus, SoundboardSynthParams, StudioCaller, StudioStatus, recv, send,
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
    locked: Arc<AtomicBool>,
    allow_agent: Arc<AtomicBool>,
}

impl Mock {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-sbgen-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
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
        Request::SoundboardRecipes => Response::SoundboardRecipes {
            recipes: vec![SoundboardRecipe {
                id: "ding".into(),
                name: "Ding".into(),
                description: "One bell-like ding.".into(),
                default_length_ms: 1_500,
                min_length_ms: 300,
                max_length_ms: 5_000,
                min_pitch: -12.0,
                max_pitch: 12.0,
                brightness_does: "makes the upper bell tones stronger".into(),
            }],
        },
        Request::SoundboardGenerateSound {
            recipe,
            slot,
            library_only,
            ..
        } => Response::SoundboardGenerated {
            sound: SoundboardGeneratedSound {
                sha256: "a".repeat(64),
                title: "Ding".into(),
                recipe: recipe.clone(),
                file: format!("{}.wav", "a".repeat(64)),
                duration_ms: 1_500,
                params: SoundboardSynthParams {
                    length_ms: Some(1_500),
                    pitch: Some(0.0),
                    brightness: Some(50.0),
                },
                info: SoundboardClipInfo {
                    license: Some("CC0, generated with Norse Voice".into()),
                    ..SoundboardClipInfo::default()
                },
            },
            bank_id: (!library_only).then(|| "default".to_owned()),
            pad: (!library_only).then(|| {
                Box::new(
                    serde_json::from_value(json!({
                        "id": "ding",
                        "label": "Ding",
                        "slot": slot.unwrap_or(1),
                        "clip": { "path": "a.wav", "sha256": "a".repeat(64) },
                    }))
                    .unwrap(),
                )
            }),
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
fn the_tools_are_listed_with_the_right_annotations() {
    let tools = tool_list();
    for (name, read_only) in [
        ("soundboard_list_sound_recipes", true),
        ("soundboard_generate_sound", false),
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
fn the_recipes_come_from_the_service() {
    let m = Mock::start();
    let v = ok_json(&m.mcp(), "soundboard_list_sound_recipes", json!({}));
    assert_eq!(v["recipes"][0]["id"], "ding");
    assert_eq!(v["recipes"][0]["max_length_ms"], 5_000);
    assert!(matches!(m.sent()[..], [Request::SoundboardRecipes]));
}

#[test]
fn generate_sends_the_recipe_params_bank_and_slot_as_the_assistant() {
    let m = Mock::start();
    let mcp = m.mcp();
    let v = ok_json(
        &mcp,
        "soundboard_generate_sound",
        json!({
            "recipe": "ding",
            "params": { "length_ms": 800, "pitch": -2.5, "brightness": 80 },
            "bank_id": "default",
            "slot": 5
        }),
    );
    assert_eq!(v["by"], "assistant");
    assert_eq!(v["undoable"], true);
    assert_eq!(v["pad"]["slot"], 5);
    assert_eq!(
        v["sound"]["info"]["license"],
        "CC0, generated with Norse Voice"
    );
    let sent = m.sent();
    let Request::SoundboardGenerateSound {
        recipe,
        params,
        bank_id,
        slot,
        library_only,
        by,
    } = &sent[0]
    else {
        panic!("{sent:?}");
    };
    assert_eq!(recipe, "ding");
    assert_eq!(
        *params,
        SoundboardSynthParams {
            length_ms: Some(800),
            pitch: Some(-2.5),
            brightness: Some(80.0),
        }
    );
    assert_eq!(bank_id.as_deref(), Some("default"));
    assert_eq!(*slot, Some(5));
    assert!(!library_only);
    assert_eq!(*by, StudioCaller::Agent);

    // For the library only: no pad, nothing to undo.
    let v = ok_json(
        &mcp,
        "soundboard_generate_sound",
        json!({ "recipe": "ding", "library_only": true }),
    );
    assert_eq!(v["undoable"], false);
    assert!(v["pad"].is_null());
    assert!(v["note"].as_str().unwrap().contains("library only"));
}

#[test]
fn generate_checks_its_arguments_and_counts_as_a_write() {
    let m = Mock::start();
    let mcp = m.mcp();
    for bad in [
        json!({}),
        json!({ "recipe": "" }),
        json!({ "recipe": "ding", "slot": 16 }),
        json!({ "recipe": "ding", "bank_id": "Bad Id!" }),
        json!({ "recipe": "ding", "params": "loud" }),
        json!({ "recipe": "ding", "params": { "volume": 3 } }),
        json!({ "recipe": "ding", "params": { "pitch": 13 } }),
        json!({ "recipe": "ding", "params": { "brightness": -1 } }),
        json!({ "recipe": "ding", "params": { "length_ms": 60000 } }),
        json!({ "recipe": "ding", "params": { "length_ms": 1.5 } }),
        json!({ "recipe": "ding", "library_only": true, "slot": 2 }),
    ] {
        let _ = refused(&mcp, "soundboard_generate_sound", bad);
    }
    assert!(m.sent().is_empty(), "{:?}", m.sent());
    for _ in 0..5 {
        ok_json(
            &mcp,
            "soundboard_generate_sound",
            json!({ "recipe": "ding" }),
        );
    }
    let why = refused(
        &mcp,
        "soundboard_generate_sound",
        json!({ "recipe": "ding" }),
    );
    assert!(
        why.to_lowercase().contains("rate") || why.contains("per second") || why.contains("wait"),
        "{why}"
    );
}

#[test]
fn generate_is_held_back_while_streaming_unless_the_person_allowed_it() {
    let m = Mock::start();
    let mcp = m.mcp();
    m.locked.store(true, Ordering::SeqCst);
    let why = refused(
        &mcp,
        "soundboard_generate_sound",
        json!({ "recipe": "ding" }),
    );
    assert!(
        why.contains("Allow the assistant to trigger soundboard clips"),
        "{why}"
    );
    assert!(m.sent().is_empty());
    m.allow_agent.store(true, Ordering::SeqCst);
    let _ = ok_json(
        &mcp,
        "soundboard_generate_sound",
        json!({ "recipe": "ding" }),
    );
    assert_eq!(m.sent().len(), 1);
}
