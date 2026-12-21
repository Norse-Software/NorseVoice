//! Studio service additions of wave 5: level changes ("Reduce breaths", "Fix pops") in
//! `get_take`, `rename_take`, and `list_soundboard_hits`, against the real `nv-daemon` service
//! in-process on a temporary socket. No sound devices.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_ipc::{Client, Request, Response, StudioCaller, StudioTransportState};
use nv_mcp::NorseVoiceMcp;
use nv_record::edits::Op;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;

struct TestService {
    dir: PathBuf,
    socket: PathBuf,
    app_config: PathBuf,
    service: Arc<Service>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-w5-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::create_dir_all(dir.join("voice-presets")).unwrap();
        let socket = dir.join("run/daemon.sock");
        let app_config = dir.join("config/norse-voice/app.toml");

        let guard = GuardBuilder::new("nv-mcp-w5-test")
            .log(LogConfig::off())
            .start_detached();
        let sentinel = nv_guard::Sentinel::new(guard);
        let store = nv_profile::Store::new(dir.join("profiles"));
        let service = Service::new(sentinel, Some(store), None);
        service.configure_studio(StudioConfig {
            recordings_dir: Some(dir.join("recordings")),
            voice_presets_dir: Some(dir.join("voice-presets")),
            export_dirs_path: Some(dir.join("export-dirs.toml")),
            logind: nv_daemon::autopause::LogindTarget::Disabled,
        });
        service.add_simulated(&nv_drivers::models::PODMIC_USB);

        let listener = Listener::bind(&socket, false).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            let svc = Arc::clone(&service);
            std::thread::spawn(move || {
                listener.serve(&svc, &stop);
                svc.stop_studio();
                svc.remove_all();
                drop(listener);
            })
        };
        Self {
            dir,
            socket,
            app_config,
            service,
            stop,
            thread: Some(thread),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_app_config(Some(self.socket.clone()), Some(self.app_config.clone()))
    }

    fn app_client(&self) -> Client {
        Client::connect_to(&self.socket, "gui").unwrap()
    }

    fn record_sine_take(&self, name: &str, secs: usize) -> (String, PathBuf) {
        let mut app = self.app_client();
        let resp = app
            .call(&Request::StudioStart {
                name: Some(name.into()),
                sources: vec!["sim-podmic-usb".into()],
                count_in_secs: None,
                by: StudioCaller::User,
                confirm_token: None,
            })
            .unwrap();
        let (take_id, take_dir) = match resp {
            Response::StudioTransport { status } => {
                assert_eq!(status.state, StudioTransportState::Recording);
                (status.take_id.unwrap(), status.take_dir.unwrap())
            }
            other => panic!("unexpected start response: {other:?}"),
        };

        let frames = 48_000 * secs;
        self.service
            .studio_write_frames(0, &sine_samples(frames, 1, 220.0, 0.25))
            .unwrap();
        self.service
            .studio_write_frames(1, &sine_samples(frames, 2, 220.0, 0.25))
            .unwrap();

        match app
            .call(&Request::StudioRecordMarker {
                label: Some("cough".into()),
                kind: nv_ipc::StudioMarkerKind::Mistake,
                by: StudioCaller::User,
            })
            .unwrap()
        {
            Response::StudioMarkerAdded { .. } => {}
            other => panic!("unexpected marker response: {other:?}"),
        }

        match app
            .call(&Request::StudioStop {
                by: StudioCaller::User,
            })
            .unwrap()
        {
            Response::StudioTransport { status } => {
                assert_eq!(status.state, StudioTransportState::Stopped);
            }
            other => panic!("unexpected stop response: {other:?}"),
        }
        (take_id, take_dir)
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sine_samples(frames: usize, channels: usize, freq_hz: f32, amp: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let s = (2.0 * std::f32::consts::PI * freq_hz * (i as f32 / 48_000.0)).sin() * amp;
        for _ in 0..channels {
            out.push(s);
        }
    }
    out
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
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool} returned non-JSON ({e}): {text}"))
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(!ok, "{tool} should have been refused, got: {text}");
    text
}

#[test]
fn get_take_shows_level_changes_and_rename_take_keeps_the_folder() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, take_dir) = svc.record_sine_take("Episode 1", 3);

    // "Reduce breaths" writes a level change into the edit list; get_take shows it.
    let mut edits = nv_record::EditList::open(&take_dir, 48_000).unwrap();
    edits
        .apply(
            nv_record::Caller::User,
            "Reduce breaths",
            &[Op::gain(None, 48_000, 72_000, -10.0, 20.0, "breath")],
            None,
            nv_record::CivilTime::from_unix_utc(1_800_000_000),
        )
        .unwrap();
    let detail = ok_json(&mcp, "get_take", json!({ "take": take_id }));
    let gains = detail["edits"]["gains"].as_array().expect("gains");
    assert_eq!(gains.len(), 1, "{detail}");
    assert_eq!(gains[0]["gain_db"], -10.0);
    assert_eq!(gains[0]["why"], "breath");
    assert_eq!(gains[0]["from_secs"], 1.0);
    assert_eq!(gains[0]["to_secs"], 1.5);
    assert_eq!(gains[0]["track"], J::Null);
    let hist = ok_json(&mcp, "edit_history", json!({ "take": take_id }));
    assert_eq!(
        hist["state"]["gains"].as_array().map(Vec::len),
        Some(1),
        "{hist}"
    );

    // rename_take changes the name only.
    let renamed = ok_json(
        &mcp,
        "rename_take",
        json!({ "take": take_id, "name": "Episode 1 (final)" }),
    );
    assert_eq!(renamed["take"]["id"], take_id);
    assert_eq!(renamed["take"]["name"], "Episode 1 (final)");
    assert!(take_dir.is_dir());
    let list = ok_json(&mcp, "list_takes", json!({}));
    assert_eq!(list["takes"][0]["name"], "Episode 1 (final)");
    assert!(
        refused(
            &mcp,
            "rename_take",
            json!({ "take": take_id, "name": "  " })
        )
        .contains("empty")
    );
    assert!(
        refused(
            &mcp,
            "rename_take",
            json!({ "take": take_id, "name": "x".repeat(121) })
        )
        .contains("120")
    );
}

#[test]
fn list_soundboard_hits_reads_the_take() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, take_dir) = svc.record_sine_take("Pads", 2);
    let none = ok_json(&mcp, "list_soundboard_hits", json!({ "take": take_id }));
    assert_eq!(none["hits"].as_array().map(Vec::len), Some(0));
    assert!(
        none["note"]
            .as_str()
            .unwrap()
            .contains("No soundboard pads")
    );

    nv_record::add_soundboard_hits(
        &take_dir,
        &[nv_record::SoundboardHit {
            pad: "pad-3".into(),
            bank: Some("default".into()),
            label: "Applause".into(),
            frame: 24_000,
            end_frame: Some(72_000),
            by: nv_record::Caller::Agent,
            removed: false,
        }],
    )
    .unwrap();
    let got = ok_json(&mcp, "list_soundboard_hits", json!({ "take": take_id }));
    let hits = got["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{got}");
    assert_eq!(hits[0]["pad"], "pad-3");
    assert_eq!(hits[0]["from_secs"], 0.5);
    assert_eq!(hits[0]["to_secs"], 1.5);
    assert_eq!(hits[0]["by"], "assistant");
    assert!(
        !refused(
            &mcp,
            "list_soundboard_hits",
            json!({ "take": "no-such-take" })
        )
        .is_empty()
    );
}

/// A stopped take with a mix and a Soundboard track (the hit is in both, as when recorded).
fn take_with_soundboard(svc: &TestService, id: &str) -> PathBuf {
    use nv_record::{SampleFormat, Take, TakeOptions, TrackSpec};
    let dir = svc.dir.join("recordings").join(id);
    let tracks = ["Mix", "Soundboard"]
        .iter()
        .map(|n| TrackSpec {
            name: (*n).into(),
            file_name: format!("{n}.wav"),
            sample_format: SampleFormat::Float32,
            channels: 2,
        })
        .collect();
    let start = nv_record::CivilTime {
        year: 2026,
        month: 12,
        day: 18,
        hour: 9,
        minute: 0,
        second: 0,
    };
    let mut take =
        Take::create(TakeOptions::new(dir.clone(), "Pads", 48_000, start, tracks)).unwrap();
    let voice = sine_samples(96_000, 2, 220.0, 0.2);
    let mut sb = vec![0.0f32; voice.len()];
    for (i, s) in sb.iter_mut().enumerate().skip(48_000).take(48_000) {
        *s = ((i as f32) * 0.2).sin() * 0.4;
    }
    let mix: Vec<f32> = voice.iter().zip(&sb).map(|(v, s)| v + s).collect();
    take.write(0, &mix).unwrap();
    take.write(1, &sb).unwrap();
    take.set_stopped("2026-12-18T09:00:02", None);
    take.finish().unwrap();
    nv_record::add_soundboard_hits(
        &dir,
        &[nv_record::SoundboardHit {
            pad: "pad-1".into(),
            bank: Some("default".into()),
            label: "Airhorn".into(),
            frame: 24_000,
            end_frame: Some(48_000),
            by: nv_record::Caller::User,
            removed: false,
        }],
    )
    .unwrap();
    dir
}

#[test]
fn remove_and_restore_soundboard_hit_make_a_new_mix_and_keep_the_recording() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let dir = take_with_soundboard(&svc, "pads");
    let mix_bytes = fs::read(dir.join("Mix.wav")).unwrap();

    let got = ok_json(
        &mcp,
        "remove_soundboard_hit",
        json!({ "take": "pads", "hits": [1] }),
    );
    assert_eq!(got["removed_now"], json!([1]), "{got}");
    assert!(
        got["note"].as_str().unwrap().contains("taken out exactly"),
        "{got}"
    );
    let list = ok_json(&mcp, "list_soundboard_hits", json!({ "take": "pads" }));
    assert_eq!(list["hits"][0]["hit"], 1);
    assert_eq!(list["hits"][0]["removed"], true);
    assert_eq!(fs::read(dir.join("Mix.wav")).unwrap(), mix_bytes);
    assert!(dir.join("soundboard-mix").is_dir());

    let got = ok_json(
        &mcp,
        "restore_soundboard_hit",
        json!({ "take": "pads", "hits": [1] }),
    );
    assert_eq!(got["removed_now"], json!([]), "{got}");
    let list = ok_json(&mcp, "list_soundboard_hits", json!({ "take": "pads" }));
    assert_eq!(list["hits"][0]["removed"], false);

    assert!(
        refused(
            &mcp,
            "remove_soundboard_hit",
            json!({ "take": "pads", "hits": [2] })
        )
        .contains("no soundboard hit 2")
    );
    assert!(
        refused(
            &mcp,
            "remove_soundboard_hit",
            json!({ "take": "pads", "hits": [0] })
        )
        .contains("from 1")
    );

    // Not while recording (the assistant's studio writes wait for the stop).
    let mut app = svc.app_client();
    let resp = app
        .call(&Request::StudioStart {
            name: Some("Live".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    assert!(matches!(resp, Response::StudioTransport { .. }), "{resp:?}");
    let text = refused(
        &mcp,
        "remove_soundboard_hit",
        json!({ "take": "pads", "hits": [1] }),
    );
    assert!(text.contains("while recording"), "{text}");
    // The service refuses the assistant on its own too, whatever the client says.
    let mut raw = Client::connect_to(&svc.socket, "mcp").unwrap();
    match raw
        .call(&Request::StudioSoundboardHitsEdit {
            take: "pads".into(),
            remove: vec![0],
            restore: vec![],
            undo: false,
            wait: true,
            by: StudioCaller::User,
        })
        .unwrap()
    {
        Response::Error { message } => assert!(message.contains("assistant"), "{message}"),
        other => panic!("{other:?}"),
    }
    app.call(&Request::StudioStop {
        by: StudioCaller::User,
    })
    .unwrap();
    let list = ok_json(&mcp, "list_soundboard_hits", json!({ "take": "pads" }));
    assert_eq!(list["hits"][0]["removed"], false);
}
