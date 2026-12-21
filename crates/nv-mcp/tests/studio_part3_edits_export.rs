//! Integration tests for Part 3 Studio Takes, Waveform, Non-destructive Editing, and Bounded
//! Export MCP tools (D17.16, D17.17, D17.29).
//!
//! Runs against the real `nv-daemon` `Service` in-process on a temporary Unix socket.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_ipc::{Client, Request, Response, StudioCaller, StudioEditOp, StudioTransportState};
use nv_mcp::NorseVoiceMcp;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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
            "nv-mcp-part3-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::create_dir_all(dir.join("voice-presets")).unwrap();
        let socket = dir.join("run/daemon.sock");
        let app_config = dir.join("config/norse-voice/app.toml");

        let guard = GuardBuilder::new("nv-mcp-part3-test")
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

fn wait_export_done(mcp: &NorseVoiceMcp, job_id: &str) -> J {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = ok_json(mcp, "export_status", json!({ "job": job_id }));
        let state = status["state"].as_str().unwrap();
        if matches!(state, "done" | "failed" | "cancelled") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "export job {job_id} timed out: {status}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn takes_waveform_and_non_destructive_edits_work_and_respect_undo_and_versions() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    // Initially empty takes list.
    let initial = ok_json(&mcp, "list_takes", json!({}));
    assert_eq!(initial["takes"].as_array().unwrap().len(), 0);

    // Record a 3-second take with real audio & peak pyramid.
    let (take_id, _take_dir) = svc.record_sine_take("Episode 1", 3);

    let list = ok_json(&mcp, "list_takes", json!({}));
    let takes = list["takes"].as_array().unwrap();
    assert_eq!(takes.len(), 1);
    assert_eq!(takes[0]["id"], take_id);
    assert_eq!(takes[0]["name"], "Episode 1");
    assert_eq!(takes[0]["frames"], 144_000);

    let detail = ok_json(&mcp, "get_take", json!({ "take": take_id }));
    assert_eq!(detail["summary"]["frames"], 144_000);
    assert_eq!(detail["edits"]["version"], 0);
    assert_eq!(detail["markers"].as_array().unwrap().len(), 1);
    let marker_id = detail["markers"][0]["id"].as_str().unwrap().to_owned();

    // Waveform: supports seconds, hh:mm:ss, and frames, and caps points <= 2000.
    let wf = ok_json(
        &mcp,
        "get_waveform",
        json!({ "take": take_id, "track": "Mix", "from": "00:00:00.500", "to": 2.5, "points": 120 }),
    );
    assert_eq!(wf["from_frame"], 24_000);
    assert_eq!(wf["to_frame"], 120_000);
    assert_eq!(wf["points_capped"], false);
    assert_eq!(wf["bins"].as_array().unwrap().len(), 120);
    assert!(wf["bins"][0]["max"].as_f64().unwrap() > 0.1);

    let wf_capped = ok_json(
        &mcp,
        "get_waveform",
        json!({ "take": take_id, "track": "Mix", "from_frame": 0, "to_frame": 144_000, "points": 5000 }),
    );
    assert_eq!(wf_capped["points_capped"], true);
    assert!(wf_capped["bins"].as_array().unwrap().len() <= 2000);

    assert!(
        refused(
            &mcp,
            "get_waveform",
            json!({ "take": take_id, "track": "Mix", "points": 0 })
        )
        .contains("at least 1")
    );
    assert!(
        refused(
            &mcp,
            "get_waveform",
            json!({ "take": take_id, "track": "MissingTrack" })
        )
        .contains("no track named")
    );

    // Non-destructive cut -> version 1, edited_frames reduced by 1s (48,000 frames).
    let cut1 = ok_json(
        &mcp,
        "cut",
        json!({ "take": take_id, "from": 0.5, "to": "00:00:01.500", "why": "retake", "expect_version": 0 }),
    );
    assert_eq!(cut1["version"], 1);
    assert_eq!(cut1["by"], "assistant");
    assert_eq!(cut1["edited_frames"], 96_000);

    // Stale expect_version must be rejected without modifying the edit list.
    let conflict = refused(
        &mcp,
        "cut",
        json!({ "take": take_id, "from": 2.0, "to": 2.5, "expect_version": 0 }),
    );
    assert!(
        conflict.contains("changed since you read them"),
        "{conflict}"
    );

    // split_part + rename_part.
    let split = ok_json(
        &mcp,
        "split_part",
        json!({ "take": take_id, "at": 2.0, "name": "Body", "expect_version": 1 }),
    );
    assert_eq!(split["version"], 2);

    let renamed = ok_json(
        &mcp,
        "rename_part",
        json!({ "take": take_id, "id": "Body", "name": "Main Chapter", "expect_version": 2 }),
    );
    assert_eq!(renamed["version"], 3);

    // silence_range + shift_track.
    let sil = ok_json(
        &mcp,
        "silence_range",
        json!({ "take": take_id, "track": "Mix", "from": 0.0, "to": 0.25, "fill": "room-tone", "expect_version": 3 }),
    );
    assert_eq!(sil["version"], 4);

    std::thread::sleep(Duration::from_millis(1050));

    let shifted = ok_json(
        &mcp,
        "shift_track",
        json!({ "take": take_id, "track": "Mix", "samples": 480, "expect_version": 4 }),
    );
    assert_eq!(shifted["version"], 5);

    // restore_cut by cut id ("c1").
    let after_edits = ok_json(&mcp, "get_take", json!({ "take": take_id }));
    assert_eq!(after_edits["edits"]["parts"][0]["name"], "Main Chapter");
    assert_eq!(
        after_edits["edits"]["silences"].as_array().unwrap().len(),
        1
    );
    assert_eq!(after_edits["edits"]["shifts"][0]["samples"], 480);
    let cut_id = after_edits["edits"]["cuts"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let restored = ok_json(
        &mcp,
        "restore_cut",
        json!({ "take": take_id, "id": cut_id, "expect_version": 5 }),
    );
    assert_eq!(restored["version"], 6);
    assert_eq!(restored["edited_frames"], 144_000);

    // remove_marker removes the marker from take.toml.
    let rm = ok_json(
        &mcp,
        "remove_marker",
        json!({ "take": take_id, "id": marker_id }),
    );
    assert_eq!(rm["marker_count"], 0);

    // undo_assistant_edit undoes the top assistant step (restore_cut -> back to 96,000 edited_frames).
    let undone = ok_json(
        &mcp,
        "undo_assistant_edit",
        json!({ "take": take_id, "expect_version": 6 }),
    );
    assert_eq!(undone["version"], 7);
    assert_eq!(undone["edited_frames"], 96_000);

    // Person applies an edit -> undo_assistant_edit MUST refuse because top step is User's.
    let mut app = svc.app_client();
    match app
        .call(&Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: 120_000,
                to: 132_000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Person cut".into(),
            expect_version: Some(7),
        })
        .unwrap()
    {
        Response::StudioEditApplied { applied, .. } => {
            assert_eq!(applied.version, 8);
            assert_eq!(applied.by, StudioCaller::User);
        }
        other => panic!("unexpected user edit response: {other:?}"),
    }

    let err = refused(&mcp, "undo_assistant_edit", json!({ "take": take_id }));
    assert!(err.contains("person"), "{err}");

    let hist = ok_json(&mcp, "edit_history", json!({ "take": take_id }));
    assert_eq!(hist["version"], 8);
    assert_eq!(hist["steps"].as_array().unwrap().len(), 6);

    // Pre-validated edit rejections (missing marker, missing cut, stale expect_version,
    // user-top undo) MUST NOT consume rate-limit tokens.
    std::thread::sleep(Duration::from_millis(1050));
    assert!(
        refused(
            &mcp,
            "remove_marker",
            json!({ "take": take_id, "id": "m99" })
        )
        .contains("no markers")
    );
    assert!(
        refused(&mcp, "restore_cut", json!({ "take": take_id, "id": "c99" }))
            .contains("Active cut ids")
    );
    assert!(
        refused(
            &mcp,
            "cut",
            json!({ "take": take_id, "from": 0.0, "to": 0.25, "expect_version": 0 })
        )
        .contains("changed since you read them")
    );
    assert!(refused(&mcp, "undo_assistant_edit", json!({ "take": take_id })).contains("person"));
    for i in 0..5 {
        let from = f64::from(i) * 0.05;
        ok_json(
            &mcp,
            "cut",
            json!({ "take": take_id, "from": from, "to": from + 0.02 }),
        );
    }
}

#[test]
fn edit_batch_rejects_over_200_without_consuming_rate_limit_and_applies_as_one_undo_step() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, _) = svc.record_sine_take("BatchTest", 5);

    // > 200 ops must be rejected in limits.rs BEFORE consuming any write rate-limit token.
    let too_many: Vec<J> = (0..201)
        .map(|i| {
            let f = i * 480;
            json!({ "op": "cut", "from_frame": f, "to_frame": f + 240 })
        })
        .collect();
    let err = refused(
        &mcp,
        "edit_batch",
        json!({ "take": take_id, "label": "Too big", "ops": too_many }),
    );
    assert!(err.contains("at most 200"), "{err}");

    // All 5 rate-limit tokens must still be intact after the rejected >200 batch!
    for i in 0..5 {
        let f = i * 2400;
        ok_json(
            &mcp,
            "cut",
            json!({ "take": take_id, "from_frame": f, "to_frame": f + 1200 }),
        );
    }

    std::thread::sleep(Duration::from_millis(1050));

    // Apply a 10-op batch -> counts as ONE undo step in edit_history.
    let batch_ops: Vec<J> = (0..10)
        .map(|i| {
            let f = 48_000 + i * 2400;
            json!({ "op": "cut", "from_frame": f, "to_frame": f + 1200, "why": "silence-agent" })
        })
        .collect();
    let batch_res = ok_json(
        &mcp,
        "edit_batch",
        json!({ "take": take_id, "label": "Remove 10 pauses", "ops": batch_ops, "expect_version": 5 }),
    );
    assert_eq!(batch_res["version"], 6);
    assert_eq!(batch_res["by"], "assistant");
    assert_eq!(batch_res["label"], "Remove 10 pauses");

    let hist = ok_json(&mcp, "edit_history", json!({ "take": take_id }));
    let steps = hist["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 6);
    assert_eq!(steps[5]["label"], "Remove 10 pauses");
    assert_eq!(steps[5]["change_count"], 10);

    // One undo reverts all 10 operations from the batch.
    let undone = ok_json(
        &mcp,
        "undo_assistant_edit",
        json!({ "take": take_id, "expect_version": 6 }),
    );
    assert_eq!(undone["version"], 7);
    assert_eq!(undone["edited_frames"], 240_000 - 5 * 1200);
}

#[test]
fn editing_and_export_are_blocked_while_recording_or_paused() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let mut app = svc.app_client();

    let started = app
        .call(&Request::StudioStart {
            name: Some("LockTest".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    let take_id = match started {
        Response::StudioTransport { status } => status.take_id.unwrap(),
        other => panic!("unexpected start response: {other:?}"),
    };

    assert!(
        refused(
            &mcp,
            "cut",
            json!({ "take": take_id, "from": 0, "to": 0.5 })
        )
        .contains("Stop the recording")
    );
    assert!(
        refused(
            &mcp,
            "export_take",
            json!({ "take": take_id, "preset": "archive-flac", "what": "mix" })
        )
        .contains("Stop the recording")
    );

    app.call(&Request::StudioPause {
        by: StudioCaller::User,
        reason: None,
    })
    .unwrap();

    assert!(
        refused(
            &mcp,
            "export_take",
            json!({ "take": take_id, "preset": "archive-flac", "what": "mix" })
        )
        .contains("Stop the recording")
    );
    assert!(
        !refused(
            &mcp,
            "split_part",
            json!({ "take": take_id, "at": 10.0, "name": "P" })
        )
        .is_empty()
    );

    app.call(&Request::StudioStop {
        by: StudioCaller::User,
    })
    .unwrap();
}

#[test]
fn export_enforces_d17_29_folder_bounds_never_overwrites_and_supports_status_and_cancel() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, take_dir) = svc.record_sine_take("ExportTest", 2);

    // list_export_presets includes youtube-voice-wav and archive-flac.
    let presets_res = ok_json(&mcp, "list_export_presets", json!({}));
    let presets = presets_res["presets"].as_array().unwrap();
    assert!(presets.iter().any(|p| p["id"] == "youtube-voice-wav"));
    assert!(presets.iter().any(|p| p["id"] == "archive-flac"));

    // Arbitrary folders and `..` traversal MUST be refused before consuming rate limits.
    let outside = svc.dir.join("arbitrary-outside");
    fs::create_dir_all(&outside).unwrap();
    let err = refused(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "folder": outside.to_string_lossy()
        }),
    );
    assert!(err.contains("D17.29") && err.contains("Export/"), "{err}");

    let err_tmp = refused(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "folder": "/tmp/norse-voice-forbidden-export"
        }),
    );
    assert!(err_tmp.contains("D17.29"), "{err_tmp}");

    let err_trav = refused(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "folder": "../outside"
        }),
    );
    assert!(err_trav.contains(".."), "{err_trav}");

    // 1. Default Export/ folder (folder omitted) succeeds and produces a file.
    let job1 = ok_json(
        &mcp,
        "export_take",
        json!({ "take": take_id, "preset": "archive-flac", "what": "mix" }),
    );
    let job1_id = job1["job"].as_str().unwrap().to_owned();
    assert_eq!(
        Path::new(job1["target_dir"].as_str().unwrap()),
        fs::canonicalize(&take_dir).unwrap().join("Export")
    );
    let done1 = wait_export_done(&mcp, &job1_id);
    assert_eq!(done1["state"], "done", "{done1}");
    let out1 = PathBuf::from(done1["files"][0]["path"].as_str().unwrap());
    assert!(
        out1.is_file(),
        "expected exported file at {}",
        out1.display()
    );

    // 2. Exporting again to Export/ NEVER overwrites: produces a unique "(2)" file.
    let job2 = ok_json(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "folder": take_dir.join("Export").to_string_lossy()
        }),
    );
    let done2 = wait_export_done(&mcp, job2["job"].as_str().unwrap());
    assert_eq!(done2["state"], "done", "{done2}");
    let out2 = PathBuf::from(done2["files"][0]["path"].as_str().unwrap());
    assert!(out2.is_file());
    assert_ne!(out1, out2);
    assert!(
        out2.file_name().unwrap().to_string_lossy().contains("(2)"),
        "expected unique suffix, got {}",
        out2.display()
    );

    // 3. Approve a folder in the app -> export_take succeeds into it and into its subdir.
    let approved = svc.dir.join("my-youtube-exports");
    fs::create_dir_all(&approved).unwrap();
    let mut app = svc.app_client();
    match app
        .call(&Request::StudioExportAllowDir {
            dir: approved.clone(),
        })
        .unwrap()
    {
        Response::StudioExportDirs { dirs } => {
            assert!(!dirs.is_empty());
        }
        other => panic!("unexpected allow dir response: {other:?}"),
    }

    // Traversal out of an approved dir must STILL be refused.
    let err_esc = refused(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "folder": approved.join("../arbitrary-outside").to_string_lossy()
        }),
    );
    assert!(err_esc.contains(".."), "{err_esc}");

    let job3 = ok_json(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "folder": approved.to_string_lossy()
        }),
    );
    let done3 = wait_export_done(&mcp, job3["job"].as_str().unwrap());
    assert_eq!(done3["state"], "done", "{done3}");
    assert!(done3["files"][0]["loudness"].is_object());

    std::thread::sleep(Duration::from_millis(1050));

    // 4. Split parts and export what="parts" into approved folder -> one file per part.
    ok_json(
        &mcp,
        "rename_part",
        json!({ "take": take_id, "at": 0, "name": "Intro" }),
    );
    ok_json(
        &mcp,
        "split_part",
        json!({ "take": take_id, "at": 1.0, "name": "Outro" }),
    );
    let job4 = ok_json(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "parts",
            "folder": approved.to_string_lossy()
        }),
    );
    let done4 = wait_export_done(&mcp, job4["job"].as_str().unwrap());
    assert_eq!(done4["state"], "done", "{done4}");
    let part_files = done4["files"].as_array().unwrap();
    assert_eq!(part_files.len(), 2, "{done4}");

    // 5. export_cancel stops a running export job cleanly and leaves zero active worker threads.
    let (long_id, _) = svc.record_sine_take("LongExport", 8);
    let job5 = ok_json(
        &mcp,
        "export_take",
        json!({
            "take": long_id,
            "preset": "youtube-voice-wav",
            "what": "mix",
            "folder": approved.to_string_lossy()
        }),
    );
    let job5_id = job5["job"].as_str().unwrap().to_owned();
    let cancelled = ok_json(&mcp, "export_cancel", json!({ "job": job5_id }));
    let final_state = cancelled["state"].as_str().unwrap();
    assert!(
        matches!(final_state, "cancelled" | "done"),
        "unexpected state after cancel: {cancelled}"
    );
    svc.service.studio_wait_exports();
    assert_eq!(svc.service.studio_active_export_workers(), 0);

    std::thread::sleep(Duration::from_millis(1050));

    // 6. MCP export_take MUST refuse conflict="replace", and returns files_planned immediately.
    let err_replace = refused(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "conflict": "replace"
        }),
    );
    assert!(
        err_replace.contains("overwrite") || err_replace.contains("keep-both"),
        "{err_replace}"
    );

    let job6 = ok_json(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "archive-flac",
            "what": "mix",
            "base_name": "CustomMcpName",
            "conflict": "keep-both"
        }),
    );
    let planned = job6["files_planned"].as_array().unwrap();
    assert_eq!(planned.len(), 1, "{job6}");
    assert!(
        planned[0].as_str().unwrap().ends_with("CustomMcpName.flac"),
        "{job6}"
    );
    let done6 = wait_export_done(&mcp, job6["job"].as_str().unwrap());
    assert_eq!(done6["state"], "done", "{done6}");
    assert_eq!(done6["files"][0]["path"], planned[0]);
}

#[test]
fn small_file_preset_is_listed_and_exports_a_mono_opus_through_mcp() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, _) = svc.record_sine_take("SmallFile", 3);

    let presets_res = ok_json(&mcp, "list_export_presets", json!({}));
    let small = presets_res["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "small-opus-speech-32")
        .unwrap_or_else(|| panic!("small file preset missing: {presets_res}"));
    assert_eq!(small["name"], "Small file: Opus for speech");
    assert_eq!(small["extension"], "opus");
    assert_eq!(small["lossy"], true);
    assert_eq!(small["available"], true);

    let job = ok_json(
        &mcp,
        "export_take",
        json!({ "take": take_id, "preset": "small-opus-speech-32", "what": "mix" }),
    );
    let done = wait_export_done(&mcp, job["job"].as_str().unwrap());
    assert_eq!(done["state"], "done", "{done}");
    let out = PathBuf::from(done["files"][0]["path"].as_str().unwrap());
    assert_eq!(out.extension().and_then(|e| e.to_str()), Some("opus"));
    let bytes = fs::read(&out).unwrap();
    assert_eq!(&bytes[..4], b"OggS");
    assert!(bytes.windows(8).any(|w| w == b"OpusHead"));
    // Three seconds at 32 kbps is about 12 kB; a mono file with a few kB of headers.
    assert!(
        bytes.len() > 2_000 && bytes.len() < 40_000,
        "{} bytes",
        bytes.len()
    );
}

#[test]
fn chapter_mcp_tools_crud_undo_guards_and_chapter_export_with_timestamps() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, take_dir) = svc.record_sine_take("ChapterShow", 4);

    // Initially empty chapters list.
    let initial = ok_json(&mcp, "list_chapters", json!({ "take": take_id }));
    assert_eq!(initial["chapters"].as_array().unwrap().len(), 0);
    assert_eq!(initial["youtube_timestamps"], "");

    // Add chapters at 0s and 2s, rename, move, remove, and undo as single assistant steps.
    let c1 = ok_json(
        &mcp,
        "add_chapter",
        json!({ "take": take_id, "at": 0, "name": "Intro", "expect_version": 0 }),
    );
    assert_eq!(c1["version"], 1);
    assert_eq!(c1["by"], "assistant");

    let c2 = ok_json(
        &mcp,
        "add_chapter",
        json!({ "take": take_id, "at": 2.0, "name": "Topic A", "expect_version": 1 }),
    );
    assert_eq!(c2["version"], 2);

    let r1 = ok_json(
        &mcp,
        "rename_chapter",
        json!({ "take": take_id, "id": "Topic A", "name": "Deep Dive", "expect_version": 2 }),
    );
    assert_eq!(r1["version"], 3);

    let m1 = ok_json(
        &mcp,
        "move_chapter",
        json!({ "take": take_id, "id": "Deep Dive", "to": 1.0, "expect_version": 3 }),
    );
    assert_eq!(m1["version"], 4);

    // Refused operations (cannot move frame 0, cannot move past take end, stale expect_version)
    // do not change the edit list or consume rate-limit tokens.
    std::thread::sleep(Duration::from_millis(1050));
    assert!(
        refused(
            &mcp,
            "move_chapter",
            json!({ "take": take_id, "id": "Deep Dive", "from_frame": 0, "to": 0.5 })
        )
        .contains("either")
    );
    assert!(
        refused(
            &mcp,
            "move_chapter",
            json!({ "take": take_id, "from_frame": 0, "to": 0.5 })
        )
        .contains("frame 0")
    );
    assert!(
        refused(
            &mcp,
            "move_chapter",
            json!({ "take": take_id, "id": "Deep Dive", "to": 99.0 })
        )
        .contains("exceeds take length")
    );
    assert!(
        refused(
            &mcp,
            "remove_chapter",
            json!({ "take": take_id, "id": "Missing" })
        )
        .contains("No part matching")
    );

    // Cut [0.25s..0.75s) -> 0.5s out of Intro; Deep Dive shifts from 1.0s raw to 0.5s edited!
    // Wait 1s so the 5 writes/sec budget is clean.
    std::thread::sleep(Duration::from_millis(1050));
    ok_json(
        &mcp,
        "cut",
        json!({ "take": take_id, "from": 0.25, "to": 0.75, "expect_version": 4 }),
    );

    let listed = ok_json(&mcp, "list_chapters", json!({ "take": take_id }));
    let chs = listed["chapters"].as_array().unwrap();
    assert_eq!(chs.len(), 2, "{listed}");
    assert_eq!(chs[0]["name"], "Intro");
    assert_eq!(chs[0]["timestamp"], "00:00");
    assert_eq!(chs[1]["name"], "Deep Dive");
    assert_eq!(chs[1]["edited_from_frame"], 24_000);
    assert_eq!(
        listed["youtube_timestamps"],
        "00:00 Intro\n00:01 Deep Dive\n"
    );

    // Undo the cut, then remove Deep Dive and undo the remove cleanly.
    ok_json(&mcp, "undo_assistant_edit", json!({ "take": take_id }));
    let rem = ok_json(
        &mcp,
        "remove_chapter",
        json!({ "take": take_id, "id": "Deep Dive" }),
    );
    assert_eq!(rem["by"], "assistant");
    assert_eq!(
        ok_json(&mcp, "list_chapters", json!({ "take": take_id }))["chapters"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    ok_json(&mcp, "undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(
        ok_json(&mcp, "list_chapters", json!({ "take": take_id }))["chapters"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Export one file per chapter + chapter_timestamps=true.
    std::thread::sleep(Duration::from_millis(1050));
    let job = ok_json(
        &mcp,
        "export_take",
        json!({
            "take": take_id,
            "preset": "youtube-voice-wav",
            "what": "chapters",
            "chapter_timestamps": true
        }),
    );
    let done = wait_export_done(&mcp, job["job"].as_str().unwrap());
    assert_eq!(done["state"], "done", "{done}");
    let files: Vec<String> = done["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            Path::new(f["path"].as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        files,
        [
            "ChapterShow - 01 Intro.wav",
            "ChapterShow - 02 Deep Dive.wav"
        ]
    );
    let ts_path = PathBuf::from(done["chapter_timestamps_file"].as_str().unwrap());
    assert!(ts_path.is_file());
    assert_eq!(ts_path.file_name().unwrap(), "ChapterShow - chapters.txt");
    assert!(ts_path.starts_with(fs::canonicalize(&take_dir).unwrap().join("Export")));
    let ts_text = fs::read_to_string(&ts_path).unwrap();
    assert_eq!(ts_text, "00:00 Intro\n00:01 Deep Dive\n");
}

#[test]
fn cut_before_and_after_playhead_mcp_tools_respect_guards_and_undo() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, take_dir) = svc.record_sine_take("EdgeCuts", 4);
    let mix_path = take_dir.join("Mix.wav");
    let raw_bytes_before = fs::read(&mix_path).unwrap();

    // Boundary rejections before consuming rate-limit tokens.
    assert!(
        refused(
            &mcp,
            "cut_before_playhead",
            json!({ "take": take_id, "at": 0.0 })
        )
        .contains("after 0")
    );
    assert!(
        refused(
            &mcp,
            "cut_after_playhead",
            json!({ "take": take_id, "at": 4.0 })
        )
        .contains("before the end")
    );
    assert!(
        refused(
            &mcp,
            "cut_before_playhead",
            json!({ "take": take_id, "at": 5.0 })
        )
        .contains("exceeds take length")
    );

    // Cut before 1.0 s -> [0, 48_000), leaving 3.0 s (144_000 frames).
    let before = ok_json(
        &mcp,
        "cut_before_playhead",
        json!({ "take": take_id, "at": 1.0, "expect_version": 0 }),
    );
    assert_eq!(before["version"], 1);
    assert_eq!(before["by"], "assistant");
    assert_eq!(before["edited_frames"], 144_000);

    // Stale expect_version refused cleanly.
    assert!(
        refused(
            &mcp,
            "cut_after_playhead",
            json!({ "take": take_id, "at_frame": 144_000, "expect_version": 0 })
        )
        .contains("changed since you read them")
    );

    // Cut after 3.0 s (144_000 frames) -> [144_000, 192_000), leaving 2.0 s (96_000 frames).
    let after = ok_json(
        &mcp,
        "cut_after_playhead",
        json!({ "take": take_id, "at_frame": 144_000, "expect_version": 1 }),
    );
    assert_eq!(after["version"], 2);
    assert_eq!(after["by"], "assistant");
    assert_eq!(after["edited_frames"], 96_000);

    // Raw WAV file is completely untouched.
    assert_eq!(fs::read(&mix_path).unwrap(), raw_bytes_before);

    // Single undo step for each cut.
    let undone1 = ok_json(
        &mcp,
        "undo_assistant_edit",
        json!({ "take": take_id, "expect_version": 2 }),
    );
    assert_eq!(undone1["edited_frames"], 144_000);
    let undone2 = ok_json(
        &mcp,
        "undo_assistant_edit",
        json!({ "take": take_id, "expect_version": 3 }),
    );
    assert_eq!(undone2["edited_frames"], 192_000);

    // Refused while actively recording on a live take.
    let mut app = svc.app_client();
    let live_id = match app
        .call(&Request::StudioStart {
            name: Some("LiveCutGuard".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    {
        Response::StudioTransport { status } => status.take_id.unwrap(),
        other => panic!("unexpected start response: {other:?}"),
    };
    svc.service
        .studio_write_frames(0, &sine_samples(48_000, 1, 220.0, 0.2))
        .unwrap();
    assert!(
        refused(
            &mcp,
            "cut_before_playhead",
            json!({ "take": live_id, "at": 0.5 })
        )
        .contains("Stop the recording")
    );
    assert!(
        refused(
            &mcp,
            "cut_after_playhead",
            json!({ "take": live_id, "at": 0.5 })
        )
        .contains("Stop the recording")
    );
    app.call(&Request::StudioStop {
        by: StudioCaller::User,
    })
    .unwrap();
}

#[test]
fn split_at_delete_piece_and_clear_take_are_undoable_ripple_edits() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let (take_id, take_dir) = svc.record_sine_take("SplitPieces", 4);
    let mix_path = take_dir.join("Mix.wav");
    let raw_before = fs::read(&mix_path).unwrap();

    // No split points yet: delete_piece says how to make them.
    assert!(
        refused(&mcp, "delete_piece", json!({ "take": take_id, "at": 2.0 }))
            .contains("no split points")
    );
    assert!(refused(&mcp, "split_at", json!({ "take": take_id, "at": 0.0 })).contains("inside"));

    let one = ok_json(
        &mcp,
        "split_at",
        json!({ "take": take_id, "at": 1.0, "expect_version": 0 }),
    );
    assert_eq!(one["version"], 1);
    assert_eq!(one["by"], "assistant");
    assert_eq!(one["edited_frames"], 192_000, "a split cuts nothing");
    assert!(
        refused(
            &mcp,
            "split_at",
            json!({ "take": take_id, "at_frame": 48_000 })
        )
        .contains("already")
    );
    ok_json(&mcp, "split_at", json!({ "take": take_id, "at": 3.0 }));
    let detail = ok_json(&mcp, "get_take", json!({ "take": take_id }));
    let splits: Vec<u64> = detail["markers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["kind"] == "split")
        .map(|m| m["frame"].as_u64().unwrap())
        .collect();
    assert_eq!(splits, [48_000, 144_000]);

    // The piece around 2.0 s is [1 s, 3 s): it goes, and the gap closes in Edited.
    let gone = ok_json(&mcp, "delete_piece", json!({ "take": take_id, "at": 2.0 }));
    assert_eq!(gone["edited_frames"], 96_000);
    let back = ok_json(&mcp, "undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(back["edited_frames"], 192_000);

    // Clear everything, and back (after the five writes a second the assistant may make).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let cleared = ok_json(&mcp, "clear_take", json!({ "take": take_id }));
    assert_eq!(cleared["edited_frames"], 0);
    let back = ok_json(&mcp, "undo_assistant_edit", json!({ "take": take_id }));
    assert_eq!(back["edited_frames"], 192_000);

    // Undo takes a split point back too.
    ok_json(&mcp, "undo_assistant_edit", json!({ "take": take_id }));
    let detail = ok_json(&mcp, "get_take", json!({ "take": take_id }));
    let left = detail["markers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["kind"] == "split")
        .count();
    assert_eq!(left, 1);

    assert_eq!(
        fs::read(&mix_path).unwrap(),
        raw_before,
        "raw audio untouched"
    );
}
