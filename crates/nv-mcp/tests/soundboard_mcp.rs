//! Mock-IPC integration tests for Soundboard MCP tools (SB7, D17.33).
//!
//! Runs a local Unix socket mock daemon recording every received `Request` and exercising:
//! * tool schemas & annotations for all 9 soundboard tools;
//! * `soundboard_list` & `soundboard_status`;
//! * `soundboard_create_bank` (`StudioCaller::Agent`, undo step reporting, 5 writes/sec limit);
//! * `soundboard_configure_pad` (`$HOME` path safety, traversal, hidden files, symlinked `$HOME`
//!   escape, > 50 MB rejection, > 15 min rejection, ±6 dB step limit, `StudioCaller::Agent`);
//! * `soundboard_play` (2 starts/sec sliding window limit, recording/count-in/pause &
//!   virtual-source lock unless `allow_agent_soundboard == true`, `StudioCaller::Agent`);
//! * `soundboard_stop` & `soundboard_stop_all` bypassing recording lock, virtual-source lock, AND
//!   all rate limiters even immediately after a burst;
//! * `soundboard_set_level` (±6 dB step limit, recording/virtual-source lock, virtual-source enable
//!   refusal, 5 writes/sec limit);
//! * `soundboard_undo` (`StudioCaller::Agent`, user-step boundary refusal, recording/virtual-source
//!   lock, 5 writes/sec limit).

use nv_ipc::{
    Request, Response, SoundboardActivePad, SoundboardBank, SoundboardClipRef,
    SoundboardClipStorage, SoundboardPad, SoundboardPadTint, SoundboardPlayMode, SoundboardStatus,
    StudioCaller, StudioStatus, StudioTransportState, recv, send,
};
use nv_mcp::{NorseVoiceMcp, limits, tool_list};
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

struct UndoEntry {
    by: StudioCaller,
    banks: Vec<SoundboardBank>,
    status: SoundboardStatus,
}

struct MockState {
    transport: StudioTransportState,
    banks: Vec<SoundboardBank>,
    status: SoundboardStatus,
    undo_stack: Vec<UndoEntry>,
    requests: Vec<Request>,
}

struct MockSoundboardDaemon {
    dir: PathBuf,
    home: PathBuf,
    socket: PathBuf,
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockSoundboardDaemon {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-sb-mock-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let default_bank = SoundboardBank {
            id: "default".into(),
            name: "Soundboard".into(),
            index: 0,
            pads: vec![SoundboardPad {
                id: "intro".into(),
                label: "Intro".into(),
                slot: Some(0),
                tint: Some(SoundboardPadTint::Accent),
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
                    path: "clips/intro.wav".into(),
                    storage: SoundboardClipStorage::Copied,
                    original_name: Some("intro.wav".into()),
                    sha256: None,
                    duration_ms: Some(1_000),
                },
                loudness: None,
                waveform: Vec::new(),
                playing: false,
                voice_fx: None,
                unavailable_reason: None,
            }],
        };

        let state = Arc::new(Mutex::new(MockState {
            transport: StudioTransportState::Stopped,
            banks: vec![default_bank],
            status: SoundboardStatus {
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
                active_pads: Vec::new(),
            },
            undo_stack: Vec::new(),
            requests: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let handle = {
            let state = Arc::clone(&state);
            let stop = Arc::clone(&stop);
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
                        let resp = handle_mock_request(&state, req);
                        if send(&mut w, &resp).is_err() {
                            break;
                        }
                    }
                }
            })
        };

        Self {
            dir,
            home,
            socket,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_home_dir(Some(self.socket.clone()), self.home.clone())
    }

    fn set_transport(&self, transport: StudioTransportState) {
        self.state.lock().unwrap().transport = transport;
    }

    fn set_allow_agent(&self, allow: bool) {
        self.state.lock().unwrap().status.allow_agent_soundboard = allow;
    }

    fn set_virtual_source_active(&self, active: bool) {
        self.state.lock().unwrap().status.virtual_source_active = active;
    }

    fn set_available(&self, available: bool, reason: Option<&str>) {
        let mut st = self.state.lock().unwrap();
        st.status.available = available;
        st.status.reason = reason.map(str::to_owned);
    }

    fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    fn clear_requests(&self) {
        self.state.lock().unwrap().requests.clear();
    }
}

impl Drop for MockSoundboardDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn handle_mock_request(state: &Arc<Mutex<MockState>>, req: Request) -> Response {
    let mut st = state.lock().unwrap();
    st.requests.push(req.clone());

    match req {
        Request::StudioStatus => Response::StudioStatus {
            status: StudioStatus {
                state: st.transport,
                ..Default::default()
            },
        },
        Request::SoundboardStatus => Response::SoundboardStatus {
            status: st.status.clone(),
        },
        Request::SoundboardList { bank_id } => {
            let banks = match bank_id {
                Some(id) => match st.banks.iter().find(|b| b.id == id) {
                    Some(b) => vec![b.clone()],
                    None => {
                        return Response::Error {
                            message: format!("Soundboard bank {id:?} was not found."),
                        };
                    }
                },
                None => st.banks.clone(),
            };
            Response::SoundboardList {
                banks,
                status: st.status.clone(),
            }
        }
        Request::SoundboardCreateBank { name, id, by } => {
            let bank_id = id.unwrap_or_else(|| name.to_ascii_lowercase().replace(' ', "-"));
            if st.banks.iter().any(|b| b.id == bank_id) {
                return Response::Error {
                    message: format!("A soundboard bank with id {bank_id:?} already exists."),
                };
            }
            let snap = UndoEntry {
                by,
                banks: st.banks.clone(),
                status: st.status.clone(),
            };
            st.undo_stack.push(snap);
            let bank = SoundboardBank {
                id: bank_id.clone(),
                name,
                index: st.banks.len() as u8,
                pads: Vec::new(),
            };
            st.banks.push(bank.clone());
            st.status.active_bank_id = Some(bank_id);
            Response::SoundboardBank { bank }
        }
        Request::SoundboardConfigurePad {
            bank_id,
            pad_id,
            slot,
            label,
            tint,
            mode,
            trim_start_ms,
            trim_end_ms,
            fade_in_ms,
            fade_out_ms,
            normalize,
            gain_db,
            send_to_virtual_source,
            cue_only,
            audio_path,
            link_only,
            by,
        } => {
            if !st.banks.iter().any(|b| b.id == bank_id) {
                return Response::Error {
                    message: format!("Soundboard bank {bank_id:?} was not found."),
                };
            }
            let snap = UndoEntry {
                by,
                banks: st.banks.clone(),
                status: st.status.clone(),
            };
            let bank = st.banks.iter_mut().find(|b| b.id == bank_id).unwrap();
            let existing = bank.pads.iter_mut().find(|p| p.id == pad_id);
            let pad = if let Some(pad) = existing {
                if let Some(s) = slot {
                    pad.slot = Some(s);
                }
                if let Some(l) = label {
                    pad.label = l;
                }
                if let Some(t) = tint {
                    pad.tint = Some(t);
                }
                if let Some(m) = mode {
                    pad.mode = m;
                }
                if let Some(ts) = trim_start_ms {
                    pad.trim_start_ms = ts;
                }
                if let Some(te) = trim_end_ms {
                    pad.trim_end_ms = Some(te);
                }
                if let Some(fi) = fade_in_ms {
                    pad.fade_in_ms = fi;
                }
                if let Some(fo) = fade_out_ms {
                    pad.fade_out_ms = fo;
                }
                if let Some(n) = normalize {
                    pad.normalize = n;
                }
                if let Some(g) = gain_db {
                    pad.gain_db = g;
                }
                if let Some(sv) = send_to_virtual_source {
                    pad.send_to_virtual_source = sv;
                }
                if let Some(co) = cue_only {
                    pad.cue_only = co;
                }
                if let Some(path) = audio_path {
                    pad.clip.path = path.display().to_string();
                    pad.clip.storage = if link_only {
                        SoundboardClipStorage::Linked
                    } else {
                        SoundboardClipStorage::Copied
                    };
                }
                pad.clone()
            } else {
                let Some(path) = audio_path else {
                    return Response::Error {
                        message: format!("Pad {pad_id:?} does not exist; provide audio_path."),
                    };
                };
                let new_pad = SoundboardPad {
                    id: pad_id,
                    label: label.unwrap_or_else(|| "New Pad".into()),
                    slot,
                    tint,
                    mode: mode.unwrap_or_default(),
                    trim_start_ms: trim_start_ms.unwrap_or(0),
                    trim_end_ms,
                    fade_in_ms: fade_in_ms.unwrap_or(5),
                    fade_out_ms: fade_out_ms.unwrap_or(150),
                    normalize: normalize.unwrap_or(true),
                    gain_db: gain_db.unwrap_or(0.0),
                    send_to_virtual_source: send_to_virtual_source.unwrap_or(true),
                    cue_only: cue_only.unwrap_or(false),
                    clip: SoundboardClipRef {
                        path: path.display().to_string(),
                        storage: if link_only {
                            SoundboardClipStorage::Linked
                        } else {
                            SoundboardClipStorage::Copied
                        },
                        original_name: path.file_name().map(|s| s.to_string_lossy().into_owned()),
                        sha256: None,
                        duration_ms: Some(500),
                    },
                    loudness: None,
                    waveform: Vec::new(),
                    playing: false,
                    voice_fx: None,
                    unavailable_reason: None,
                };
                bank.pads.push(new_pad.clone());
                new_pad
            };
            st.undo_stack.push(snap);
            Response::SoundboardPad { bank_id, pad }
        }
        Request::SoundboardPlay {
            bank_id,
            pad_id,
            cue_only,
            by,
        } => {
            let b_id = bank_id
                .or_else(|| st.status.active_bank_id.clone())
                .unwrap_or_else(|| "default".into());
            let Some(pad) = st
                .banks
                .iter()
                .find(|b| b.id == b_id)
                .and_then(|b| b.pads.iter().find(|p| p.id == pad_id))
                .cloned()
            else {
                return Response::Error {
                    message: format!("Pad {pad_id:?} was not found in bank {b_id:?}."),
                };
            };
            let effective_cue_only = cue_only || st.status.cue_only || pad.cue_only;
            st.status.active_pads.retain(|p| p.pad_id != pad_id);
            st.status.active_pads.push(SoundboardActivePad {
                bank_id: b_id,
                pad_id,
                label: pad.label,
                cue_only: effective_cue_only,
                position_ms: 0,
                duration_ms: pad.clip.duration_ms,
                remaining_ms: pad.clip.duration_ms,
                by,
            });
            Response::SoundboardStatus {
                status: st.status.clone(),
            }
        }
        Request::SoundboardStop { pad_id, .. } => {
            st.status.active_pads.retain(|p| p.pad_id != pad_id);
            Response::SoundboardStatus {
                status: st.status.clone(),
            }
        }
        Request::SoundboardStopAll { .. } => {
            st.status.active_pads.clear();
            Response::SoundboardStatus {
                status: st.status.clone(),
            }
        }
        Request::SoundboardSetLevel {
            gain_db,
            mute,
            duck,
            cue_only,
            send_to_virtual_source,
        } => {
            let snap = UndoEntry {
                by: StudioCaller::Agent,
                banks: st.banks.clone(),
                status: st.status.clone(),
            };
            st.undo_stack.push(snap);
            if let Some(g) = gain_db {
                st.status.gain_db = g;
            }
            if let Some(m) = mute {
                st.status.mute = m;
            }
            if let Some(d) = duck {
                st.status.duck = d;
            }
            if let Some(c) = cue_only {
                st.status.cue_only = c;
            }
            if let Some(sv) = send_to_virtual_source {
                st.status.send_to_virtual_source = sv;
            }
            Response::SoundboardStatus {
                status: st.status.clone(),
            }
        }
        Request::SoundboardUndo { by } => {
            let Some(top) = st.undo_stack.last() else {
                return Response::Error {
                    message: "Nothing to undo in the soundboard.".into(),
                };
            };
            if by == StudioCaller::Agent && top.by != StudioCaller::Agent {
                return Response::Error {
                    message: "Cannot undo: the latest soundboard change was made by the person, \
                              not the assistant."
                        .into(),
                };
            }
            let top = st.undo_stack.pop().unwrap();
            let allow_agent = st.status.allow_agent_soundboard;
            let virtual_source_active = st.status.virtual_source_active;
            let available = st.status.available;
            let reason = st.status.reason.clone();
            st.banks = top.banks;
            st.status = top.status;
            st.status.allow_agent_soundboard = allow_agent;
            st.status.virtual_source_active = virtual_source_active;
            st.status.available = available;
            st.status.reason = reason;
            Response::SoundboardList {
                banks: st.banks.clone(),
                status: st.status.clone(),
            }
        }
        other => Response::Error {
            message: format!("Unexpected mock request: {other:?}"),
        },
    }
}

fn args(v: J) -> Map<String, J> {
    match v {
        J::Object(m) => m,
        _ => panic!("arguments must be a JSON object"),
    }
}

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let r: CallToolResult = mcp.call_tool_blocking(tool, Some(&args(a)));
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
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON from {tool}: {e}\n{text}"))
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(!ok, "{tool} should have been refused, got: {text}");
    text
}

fn write_test_wav(path: &Path, sample_rate: u32, duration_ms: u64) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let num_samples = (u64::from(sample_rate) * duration_ms / 1_000).max(1) as u32;
    let data_len = num_samples;
    let riff_len = 36u32.saturating_add(data_len);
    let mut buf = Vec::with_capacity(44 + data_len as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_len.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.resize(44 + data_len as usize, 128u8);
    fs::write(path, buf).unwrap();
}

#[test]
fn soundboard_tools_schemas_and_annotations_match_spec() {
    let tools = tool_list();
    let expected = [
        ("soundboard_list", true, vec![]),
        ("soundboard_status", true, vec![]),
        ("soundboard_create_bank", false, vec!["name"]),
        ("soundboard_configure_pad", false, vec!["bank_id", "pad_id"]),
        ("soundboard_play", false, vec!["pad_id"]),
        ("soundboard_stop", false, vec!["pad_id"]),
        ("soundboard_stop_all", false, vec![]),
        ("soundboard_set_level", false, vec![]),
        ("soundboard_undo", false, vec![]),
    ];

    for (name, ro, req_fields) in expected {
        let t = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        let ann = t.annotations.as_ref().expect("tool has annotations");
        assert_eq!(ann.read_only_hint, Some(ro), "read_only_hint for {name}");
        assert_eq!(ann.destructive_hint, Some(false), "destructive for {name}");
        let req = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let expected_req: Vec<String> = req_fields.into_iter().map(str::to_owned).collect();
        assert_eq!(req, expected_req, "required fields for {name}");
    }
}

#[test]
fn list_status_and_create_bank_with_caller_and_undo_step() {
    let d = MockSoundboardDaemon::start();
    let mcp = d.mcp();

    let listed = ok_json(&mcp, "soundboard_list", json!({}));
    assert_eq!(listed["bank_count"], 1);
    assert_eq!(listed["banks"][0]["id"], "default");
    assert_eq!(listed["banks"][0]["pads"][0]["id"], "intro");

    let status = ok_json(&mcp, "soundboard_status", json!({}));
    assert_eq!(status["available"], true);
    assert_eq!(status["allow_agent_soundboard"], false);
    assert_eq!(status["gain_db"], 0.0);

    d.clear_requests();
    let created = ok_json(
        &mcp,
        "soundboard_create_bank",
        json!({ "name": "Podcast Stingers", "id": "stingers" }),
    );
    assert_eq!(created["bank"]["id"], "stingers");
    assert_eq!(created["undoable"], true);
    assert_eq!(created["by"], "assistant");
    assert!(
        created["note"].as_str().unwrap().contains("Assistant"),
        "{created}"
    );

    assert!(
        d.requests().iter().any(|r| matches!(
            r,
            Request::SoundboardCreateBank {
                name,
                id: Some(id),
                by: StudioCaller::Agent
            } if name == "Podcast Stingers" && id == "stingers"
        )),
        "requests: {:?}",
        d.requests()
    );
}

#[test]
fn configure_pad_enforces_path_safety_size_duration_and_gain_steps() {
    let d = MockSoundboardDaemon::start();
    let mcp = d.mcp();

    let valid_clip = d.home.join("clips/applause.wav");
    let hidden_clip = d.home.join(".hidden.wav");
    let hidden_dir_clip = d.home.join(".secret/clip.wav");
    let outside_clip = d.dir.join("outside.wav");
    let too_long_clip = d.home.join("clips/long.wav");
    let too_big_clip = d.home.join("clips/huge.wav");

    write_test_wav(&valid_clip, 8_000, 200);
    write_test_wav(&hidden_clip, 8_000, 200);
    write_test_wav(&hidden_dir_clip, 8_000, 200);
    write_test_wav(&outside_clip, 8_000, 200);
    write_test_wav(&too_long_clip, 1_000, 901_000);
    fs::create_dir_all(too_big_clip.parent().unwrap()).unwrap();
    fs::File::create(&too_big_clip)
        .unwrap()
        .set_len(limits::MAX_SOUNDBOARD_CLIP_BYTES + 1)
        .unwrap();

    #[cfg(unix)]
    let escape_symlink = {
        let link = d.home.join("clips/escape.wav");
        std::os::unix::fs::symlink(&outside_clip, &link).unwrap();
        link
    };

    d.clear_requests();
    // All unsafe/invalid paths must be rejected BEFORE sending anything to the daemon.
    let bad_paths = vec![
        "../outside.wav".to_owned(),
        "~/clips/../../outside.wav".to_owned(),
        "clips/applause.wav".to_owned(),
        hidden_clip.to_string_lossy().into_owned(),
        hidden_dir_clip.to_string_lossy().into_owned(),
        "~/.hidden.wav".to_owned(),
        outside_clip.to_string_lossy().into_owned(),
        too_big_clip.to_string_lossy().into_owned(),
        too_long_clip.to_string_lossy().into_owned(),
        #[cfg(unix)]
        escape_symlink.to_string_lossy().into_owned(),
    ];
    for path in bad_paths {
        let err = refused(
            &mcp,
            "soundboard_configure_pad",
            json!({
                "bank_id": "default",
                "pad_id": "bad",
                "audio_path": path,
            }),
        );
        assert!(!err.is_empty());
    }
    assert!(
        d.requests().is_empty(),
        "rejected paths must not reach daemon: {:?}",
        d.requests()
    );

    // Symlinked $HOME escape must also be rejected without hitting daemon.
    #[cfg(unix)]
    {
        let home_link = d.dir.join("home_link");
        std::os::unix::fs::symlink(&d.home, &home_link).unwrap();
        let mcp_link = NorseVoiceMcp::with_home_dir(Some(d.socket.clone()), home_link.clone());
        let link_escape = home_link.join("clips/escape.wav");
        let err = refused(
            &mcp_link,
            "soundboard_configure_pad",
            json!({
                "bank_id": "default",
                "pad_id": "escape",
                "audio_path": link_escape.to_string_lossy(),
            }),
        );
        assert!(err.contains("outside $HOME"), "{err}");
        assert!(d.requests().is_empty());
    }

    // Reject gain_db step > 6 dB on new or existing pad without burning write tokens.
    let err = refused(
        &mcp,
        "soundboard_configure_pad",
        json!({
            "bank_id": "default",
            "pad_id": "intro",
            "gain_db": -6.5,
        }),
    );
    assert!(err.contains("at most 6 dB"), "{err}");

    // Valid configuration with ~/ path succeeds and passes StudioCaller::Agent + canonical path.
    d.clear_requests();
    let configured = ok_json(
        &mcp,
        "soundboard_configure_pad",
        json!({
            "bank_id": "default",
            "pad_id": "applause",
            "slot": 1,
            "label": "Applause",
            "tint": "success",
            "mode": "one-shot",
            "gain_db": -4.0,
            "audio_path": "~/clips/applause.wav",
            "link_only": true,
        }),
    );
    assert_eq!(configured["pad"]["id"], "applause");
    assert_eq!(configured["undoable"], true);
    assert_eq!(configured["by"], "assistant");
    assert!(
        configured["note"].as_str().unwrap().contains("Assistant"),
        "{configured}"
    );

    let canon_clip = fs::canonicalize(&valid_clip).unwrap();
    assert!(
        d.requests().iter().any(|r| matches!(
            r,
            Request::SoundboardConfigurePad {
                bank_id,
                pad_id,
                audio_path: Some(p),
                link_only: true,
                by: StudioCaller::Agent,
                ..
            } if bank_id == "default" && pad_id == "applause" && *p == canon_clip
        )),
        "requests: {:?}",
        d.requests()
    );
}

#[test]
fn play_enforces_two_starts_per_sec_and_recording_virtual_source_locks_while_stop_always_works() {
    let d = MockSoundboardDaemon::start();
    let mcp = d.mcp();

    // 1) Recording, CountIn, Paused, and virtual_source_active block play when allow_agent_soundboard == false.
    for state in [
        StudioTransportState::Recording,
        StudioTransportState::CountIn,
        StudioTransportState::Paused,
    ] {
        d.set_transport(state);
        let err = refused(
            &mcp,
            "soundboard_play",
            json!({ "pad_id": "intro", "cue_only": true }),
        );
        assert!(
            err.contains("Soundboard playback was not started")
                && err.contains("recording is currently active or paused")
                && err.contains("Allow the assistant to trigger soundboard clips")
                && err.contains("Ask the person"),
            "{err}"
        );
    }
    d.set_transport(StudioTransportState::Stopped);

    d.set_virtual_source_active(true);
    let err = refused(&mcp, "soundboard_play", json!({ "pad_id": "intro" }));
    assert!(
        err.contains("Soundboard playback was not started")
            && err.contains("Norse Voice Mix virtual source is active")
            && err.contains("Allow the assistant to trigger soundboard clips")
            && err.contains("Ask the person"),
        "{err}"
    );

    // 2) soundboard_stop and soundboard_stop_all ALWAYS work even while locked!
    d.set_transport(StudioTransportState::Recording);
    ok_json(
        &mcp,
        "soundboard_stop",
        json!({ "pad_id": "intro", "fade_ms": 50 }),
    );
    ok_json(&mcp, "soundboard_stop_all", json!({ "fade_ms": 100 }));

    // 3) Enabling allow_agent_soundboard lets play proceed even during recording + virtual source,
    //    subject to max 2 starts per second.
    d.set_allow_agent(true);
    d.clear_requests();

    let p1 = ok_json(&mcp, "soundboard_play", json!({ "pad_id": "intro" }));
    assert_eq!(p1["active_pads"].as_array().unwrap().len(), 1);
    ok_json(
        &mcp,
        "soundboard_play",
        json!({ "pad_id": "intro", "cue_only": true }),
    );

    // 3rd start within 1 second is rate-limited before hitting daemon.
    let play_calls_before = d
        .requests()
        .iter()
        .filter(|r| matches!(r, Request::SoundboardPlay { .. }))
        .count();
    assert_eq!(play_calls_before, 2);

    let err = refused(&mcp, "soundboard_play", json!({ "pad_id": "intro" }));
    assert!(
        err.contains("at most 2 soundboard clips per second"),
        "{err}"
    );
    let play_calls_after = d
        .requests()
        .iter()
        .filter(|r| matches!(r, Request::SoundboardPlay { .. }))
        .count();
    assert_eq!(play_calls_after, 2);

    // 4) Also exhaust the 5 writes/sec limiter and verify stop + stop_all STILL bypass all rate limits!
    for i in 0..5 {
        ok_json(&mcp, "soundboard_set_level", json!({ "mute": i % 2 == 0 }));
    }
    let write_limited = refused(&mcp, "soundboard_set_level", json!({ "mute": true }));
    assert!(
        write_limited.contains("at most 5 changes per second"),
        "{write_limited}"
    );

    // Immediately after BOTH bursts, stop and stop_all MUST still succeed.
    let stopped_one = ok_json(&mcp, "soundboard_stop", json!({ "pad_id": "intro" }));
    assert!(stopped_one["active_pads"].as_array().unwrap().is_empty());

    let stopped_all = ok_json(&mcp, "soundboard_stop_all", json!({}));
    assert!(stopped_all["active_pads"].as_array().unwrap().is_empty());

    assert!(d.requests().iter().any(|r| matches!(
        r,
        Request::SoundboardPlay {
            by: StudioCaller::Agent,
            ..
        }
    )));
    assert!(d.requests().iter().any(|r| matches!(
        r,
        Request::SoundboardStop {
            by: StudioCaller::Agent,
            ..
        }
    )));
    assert!(d.requests().iter().any(|r| matches!(
        r,
        Request::SoundboardStopAll {
            by: StudioCaller::Agent,
            ..
        }
    )));

    // 5) After 1 second, playback start budget refills.
    std::thread::sleep(Duration::from_millis(1050));
    ok_json(&mcp, "soundboard_play", json!({ "pad_id": "intro" }));

    // 6) Unavailable soundboard rejects play cleanly.
    d.set_available(false, Some("audio engine fault"));
    let err = refused(&mcp, "soundboard_play", json!({ "pad_id": "intro" }));
    assert!(err.contains("audio engine fault"), "{err}");
}

#[test]
fn set_level_enforces_gain_steps_locks_and_virtual_source_rule() {
    let d = MockSoundboardDaemon::start();
    let mcp = d.mcp();

    // Step > 6 dB is refused before write rate limit or daemon call.
    d.clear_requests();
    let err = refused(&mcp, "soundboard_set_level", json!({ "gain_db": -6.5 }));
    assert!(err.contains("at most 6 dB"), "{err}");
    assert!(
        !d.requests()
            .iter()
            .any(|r| matches!(r, Request::SoundboardSetLevel { .. }))
    );

    // Enabling send_to_virtual_source is refused for MCP.
    let err = refused(
        &mcp,
        "soundboard_set_level",
        json!({ "send_to_virtual_source": true }),
    );
    assert!(err.contains("virtual source"), "{err}");

    // Valid step <= 6 dB succeeds.
    let st = ok_json(
        &mcp,
        "soundboard_set_level",
        json!({ "gain_db": -6.0, "duck": true }),
    );
    assert_eq!(st["gain_db"], -6.0);
    assert_eq!(st["duck"], true);

    // Next step from -6 dB to -12 dB succeeds; -12 dB to -19 dB is refused.
    let st = ok_json(&mcp, "soundboard_set_level", json!({ "gain_db": -12.0 }));
    assert_eq!(st["gain_db"], -12.0);
    let err = refused(&mcp, "soundboard_set_level", json!({ "gain_db": -19.0 }));
    assert!(err.contains("at most 6 dB"), "{err}");

    // Locked during recording when allow_agent_soundboard == false.
    d.set_transport(StudioTransportState::Recording);
    let err = refused(&mcp, "soundboard_set_level", json!({ "mute": true }));
    assert!(
        err.contains("Soundboard level was not changed")
            && err.contains("Allow the assistant to trigger soundboard clips")
            && err.contains("Ask the person"),
        "{err}"
    );
}

#[test]
fn undo_reverts_assistant_steps_respects_user_boundary_locks_and_rate_limit() {
    let d = MockSoundboardDaemon::start();
    let mcp = d.mcp();

    // 1) Empty undo stack returns descriptive error.
    let err = refused(&mcp, "soundboard_undo", json!({}));
    assert!(err.contains("Nothing to undo"), "{err}");

    // 2) User creates a bank -> assistant MUST NOT undo user's step.
    {
        let mut st = d.state.lock().unwrap();
        let snap = UndoEntry {
            by: StudioCaller::User,
            banks: st.banks.clone(),
            status: st.status.clone(),
        };
        st.undo_stack.push(snap);
        st.banks.push(SoundboardBank {
            id: "user-bank".into(),
            name: "User Bank".into(),
            index: 1,
            pads: Vec::new(),
        });
    }
    let err = refused(&mcp, "soundboard_undo", json!({}));
    assert!(err.contains("person"), "{err}");
    assert_eq!(d.state.lock().unwrap().banks.len(), 2);

    // 3) Assistant configures pad and adjusts level, then undoes both cleanly.
    std::thread::sleep(Duration::from_millis(1050));
    ok_json(
        &mcp,
        "soundboard_configure_pad",
        json!({
            "bank_id": "default",
            "pad_id": "intro",
            "label": "Agent Intro",
        }),
    );
    ok_json(&mcp, "soundboard_set_level", json!({ "gain_db": -3.0 }));

    d.clear_requests();
    let undone_level = ok_json(&mcp, "soundboard_undo", json!({}));
    assert_eq!(undone_level["by"], "assistant");
    assert_eq!(undone_level["status"]["gain_db"], 0.0);
    assert!(
        d.requests().iter().any(|r| matches!(
            r,
            Request::SoundboardUndo {
                by: StudioCaller::Agent
            }
        )),
        "requests: {:?}",
        d.requests()
    );

    let undone_pad = ok_json(&mcp, "soundboard_undo", json!({}));
    assert_eq!(undone_pad["banks"][0]["pads"][0]["label"], "Intro");

    // Top step is now the user's again -> refused cleanly.
    let err = refused(&mcp, "soundboard_undo", json!({}));
    assert!(err.contains("person"), "{err}");

    // 4) Recording / virtual-source locks block soundboard_undo before hitting daemon or burning write tokens.
    std::thread::sleep(Duration::from_millis(1050));
    ok_json(&mcp, "soundboard_set_level", json!({ "gain_db": -2.0 }));

    d.set_transport(StudioTransportState::Recording);
    d.clear_requests();
    let err = refused(&mcp, "soundboard_undo", json!({}));
    assert!(
        err.contains("Soundboard undo was not performed")
            && err.contains("recording is currently active or paused")
            && err.contains("Allow the assistant to trigger soundboard clips"),
        "{err}"
    );
    assert!(
        !d.requests()
            .iter()
            .any(|r| matches!(r, Request::SoundboardUndo { .. }))
    );

    d.set_transport(StudioTransportState::Stopped);
    d.set_virtual_source_active(true);
    let err = refused(&mcp, "soundboard_undo", json!({}));
    assert!(
        err.contains("Soundboard undo was not performed")
            && err.contains("Norse Voice Mix virtual source is active"),
        "{err}"
    );

    // 5) With allow_agent_soundboard == true, undo succeeds while virtual source is active.
    d.set_allow_agent(true);
    let undone = ok_json(&mcp, "soundboard_undo", json!({}));
    assert_eq!(undone["status"]["gain_db"], 0.0);

    // 6) Enforce 5 writes/sec rate limit across soundboard writes and soundboard_undo.
    d.set_virtual_source_active(false);
    d.set_allow_agent(false);
    std::thread::sleep(Duration::from_millis(1050));
    for i in 0..5 {
        ok_json(&mcp, "soundboard_set_level", json!({ "mute": i % 2 == 0 }));
    }
    let err = refused(&mcp, "soundboard_undo", json!({}));
    assert!(err.contains("at most 5 changes per second"), "{err}");
}
