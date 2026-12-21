//! The processing MCP tools (E1, D17.32 point 9) against the real service in this process, with
//! the worker on a thread. Downloads come from a server on 127.0.0.1 through the test-only model
//! list of `nv-models` (`test_entry`, `ModelManager::for_tests`); the program has no way to take
//! an address at run time.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::autopause::LogindTarget;
use nv_daemon::processing::{LaunchSpec, Launcher, ProcessingConfig, WorkerConn};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_mcp::NorseVoiceMcp;
use nv_models::test_server::{Mode, Server};
use nv_models::{ModelInfo, ModelManager};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use serde_json::{Value as J, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct TestService {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    rec: PathBuf,
    models: PathBuf,
    service: Arc<Service>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    /// `entries`: the model list (test entries on 127.0.0.1); `fake`: run the fake models.
    fn start(entries: Vec<ModelInfo>, fake: bool) -> Self {
        Self::start_as(entries, fake, false)
    }

    /// [`TestService::start`], with voice effects switched on or off (D17.58).
    fn start_as(entries: Vec<ModelInfo>, fake: bool, voice_fx: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("recordings");
        let models = dir.path().join("models");
        fs::create_dir_all(&rec).unwrap();
        let socket = dir.path().join("run/daemon.sock");
        let guard = GuardBuilder::new("nv-mcp-processing-test")
            .log(LogConfig::off())
            .start_detached();
        let config = voice_fx.then(|| dir.path().join("config.toml"));
        if let Some(path) = &config {
            fs::write(path, "[experimental]\nvoice_fx = true\n").unwrap();
        }
        let service = Service::new(nv_guard::Sentinel::new(guard), None, config);
        service.configure_studio(StudioConfig {
            recordings_dir: Some(rec.clone()),
            voice_presets_dir: None,
            export_dirs_path: None,
            logind: LogindTarget::Disabled,
        });
        let worker_entries = entries.clone();
        let launcher: Launcher = Arc::new(move |spec: &LaunchSpec| {
            let (ours, theirs) = UnixStream::pair()?;
            let cfg = nv_worker::WorkerConfig {
                models: Arc::new(ModelManager::for_tests(
                    &spec.models,
                    worker_entries.clone(),
                )),
                idle: spec.idle,
                fake: spec.fake,
                sandbox_jobs: false,
                download_only: spec.download_only,
                sandbox_status: "none: test worker on a thread".into(),
            };
            let thread = std::thread::spawn(move || {
                let _ = nv_worker::serve(theirs, cfg);
            });
            Ok(WorkerConn {
                stream: ours,
                child: None,
                thread: Some(thread),
            })
        });
        service.configure_processing(ProcessingConfig {
            models: Arc::new(ModelManager::for_tests(&models, entries)),
            launcher,
            installed: true,
            fake,
            idle: Duration::from_millis(500),
            watchdog: Duration::from_secs(60),
            ready_timeout: Duration::from_secs(20),
            threads: 2,
        });
        let listener = Listener::bind(&socket, false).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            let svc = Arc::clone(&service);
            std::thread::spawn(move || {
                listener.serve(&svc, &stop);
                svc.stop_processing();
                svc.stop_studio();
                drop(listener);
            })
        };
        TestService {
            _dir: dir,
            socket,
            rec,
            models,
            service,
            stop,
            thread: Some(thread),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_app_config(
            Some(self.socket.clone()),
            Some(self.socket.with_file_name("app.toml")),
        )
    }

    fn seed_take(&self, id: &str, secs: u32) -> PathBuf {
        let dir = self.rec.join(id);
        let mut t = Take::create(TakeOptions::new(
            dir.clone(),
            id,
            48_000,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 11,
                minute: 0,
                second: 0,
            },
            vec![TrackSpec {
                name: "Mix".into(),
                file_name: "Mix.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 2,
            }],
        ))
        .unwrap();
        for _ in 0..secs {
            let block: Vec<f32> = (0..96_000)
                .map(|i| 0.2 * ((i / 2) as f32 * 0.03).sin())
                .collect();
            t.write(0, &block).unwrap();
        }
        t.set_stopped("2026-12-13T11:01:00", None);
        t.finish().unwrap();
        dir
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let J::Object(args) = a else {
        panic!("arguments must be an object")
    };
    // These tests make many writes in a row; wait out the 5 writes/s limit (F13) rather than
    // fail on it. The limit itself is tested in limits_and_auto_pause.rs.
    for _ in 0..20 {
        let r = mcp.call_tool_blocking(tool, Some(&args));
        let text = r
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains("at most 5 changes per second") {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        return (r.is_error != Some(true), text);
    }
    panic!("{tool} stayed rate limited");
}

fn ok(mcp: &NorseVoiceMcp, tool: &str, a: J) -> J {
    let (good, text) = call(mcp, tool, a);
    assert!(good, "{tool} failed: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool} gave no JSON ({e}): {text}"))
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (good, text) = call(mcp, tool, a);
    assert!(!good, "{tool} should have been refused: {text}");
    text
}

fn wait_job(mcp: &NorseVoiceMcp, id: &str) -> J {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let s = ok(mcp, "processing_status", json!({ "job": id }));
        let j = s["jobs"][0].clone();
        if matches!(
            j["state"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ) {
            return j;
        }
        assert!(Instant::now() < until, "the job did not end: {j}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_download(mcp: &NorseVoiceMcp, id: &str) -> J {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let list = ok(mcp, "list_models", json!({}));
        let m = list["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
            .expect("the model is listed");
        if m.get("download").is_none_or(J::is_null) {
            return m;
        }
        assert!(Instant::now() < until, "the download did not end: {m}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn test_model(server: &Server, id: &'static str, data: &[u8]) -> ModelInfo {
    let sum = nv_enhance::sha256_hex(data);
    nv_models::test_entry(
        id,
        Box::leak(format!("{id}.bin").into_boxed_str()),
        server.url(&format!("/{id}.bin")),
        Box::leak(sum.into_boxed_str()),
        data.len() as u64,
    )
}

#[test]
fn the_assistant_enhances_and_transcribes_existing_takes_one_job_at_a_time() {
    let ts = TestService::start(Vec::new(), true);
    let take = ts.seed_take("take-1", 3);
    ts.seed_take("long", 60);
    let original = fs::read(take.join("Mix.wav")).unwrap();
    let mcp = ts.mcp();

    // A missing take is refused with what to do.
    let e = refused(&mcp, "enhance_take", json!({ "take": "nope" }));
    assert!(e.contains("list_takes"), "{e}");

    let job = ok(
        &mcp,
        "enhance_take",
        json!({ "take": "take-1", "strength": 0.8 }),
    );
    assert_eq!(job["job"]["by"], "assistant");
    let id = job["job"]["id"].as_str().unwrap().to_owned();
    let j = wait_job(&mcp, &id);
    assert_eq!(j["state"], "completed", "{j}");
    assert_eq!(j["version"], "enhanced");
    assert!(take.join("enhanced/Mix.enhanced.wav").is_file());
    assert_eq!(fs::read(take.join("Mix.wav")).unwrap(), original);

    // One job at a time for the assistant.
    let long = ok(&mcp, "enhance_take", json!({ "take": "long" }));
    let long_id = long["job"]["id"].as_str().unwrap().to_owned();
    let e = refused(&mcp, "transcribe_take", json!({ "take": "take-1" }));
    assert!(e.contains("one processing job"), "{e}");
    let c = ok(&mcp, "cancel_processing", json!({ "job": long_id }));
    assert_eq!(c["job"]["id"], long_id.as_str());
    let j = wait_job(&mcp, &long_id);
    assert!(
        j["state"] == "cancelled" || j["state"] == "completed",
        "{j}"
    );

    // Transcribe, then read it back.
    let job = ok(
        &mcp,
        "transcribe_take",
        json!({ "take": "take-1", "language": "en" }),
    );
    let id = job["job"]["id"].as_str().unwrap().to_owned();
    let j = wait_job(&mcp, &id);
    assert_eq!(j["state"], "completed", "{j}");
    let t = ok(&mcp, "get_transcript", json!({ "take": "take-1" }));
    assert_eq!(t["track"], "Mix.wav");
    assert!(t["word_count"].as_u64().unwrap() > 0, "{t}");
    assert!(!t["text"].as_str().unwrap().is_empty());

    // A preview of 1 s.
    let job = ok(
        &mcp,
        "enhance_take",
        json!({ "take": "take-1", "preview_from_s": 1.0, "preview_seconds": 1.0 }),
    );
    let j = wait_job(&mcp, job["job"]["id"].as_str().unwrap());
    assert_eq!(j["state"], "completed", "{j}");
    assert!(take.join("enhanced/Mix.preview.wav").is_file());
    let e = refused(
        &mcp,
        "enhance_take",
        json!({ "take": "take-1", "preview_seconds": 31 }),
    );
    assert!(e.contains("30"), "{e}");
}

#[test]
fn choose_version_mcp_switches_versions_checks_guards_and_exports() {
    let ts = TestService::start(Vec::new(), true);
    let take = ts.seed_take("take-1", 2);
    let original = fs::read(take.join("Mix.wav")).unwrap();
    let orig_toml = fs::read(take.join("take.toml")).unwrap();
    let mcp = ts.mcp();

    // Choosing "enhanced" before running enhance_take is refused.
    let e = refused(
        &mcp,
        "choose_version",
        json!({ "take": "take-1", "version": "enhanced" }),
    );
    assert!(e.contains("enhanced"), "{e}");

    // Enhance take-1 first.
    let job = ok(
        &mcp,
        "enhance_take",
        json!({ "take": "take-1", "strength": 0.8 }),
    );
    let j = wait_job(&mcp, job["job"]["id"].as_str().unwrap());
    assert_eq!(j["state"], "completed", "{j}");

    // Bad inputs are refused cleanly.
    let e = refused(
        &mcp,
        "choose_version",
        json!({ "take": "take-1", "version": "clean" }),
    );
    assert!(e.contains("original"), "{e}");
    let e = refused(
        &mcp,
        "choose_version",
        json!({ "take": "take-1", "version": "enhanced", "strength": 1.5 }),
    );
    assert!(e.contains("0") && e.contains("1"), "{e}");
    let e = refused(
        &mcp,
        "choose_version",
        json!({ "take": "take-1", "track": "Nope.wav", "version": "enhanced" }),
    );
    assert!(e.contains("Nope.wav"), "{e}");

    // Switch to enhanced at 65% strength -> writes versions.toml, keeps original & take.toml untouched.
    let res = ok(
        &mcp,
        "choose_version",
        json!({ "take": "take-1", "track": "Mix.wav", "version": "enhanced", "strength": 0.65 }),
    );
    assert_eq!(res["take"], "take-1");
    assert_eq!(res["version"], "enhanced");
    assert!((res["strength"].as_f64().unwrap() - 0.65).abs() < 1e-5);
    assert!(take.join("versions.toml").is_file());
    assert_eq!(fs::read(take.join("Mix.wav")).unwrap(), original);
    assert_eq!(fs::read(take.join("take.toml")).unwrap(), orig_toml);

    // processing_status reflects selected version + strength.
    let st = ok(&mcp, "processing_status", json!({}));
    let versions = st["versions"].as_array().expect("versions array");
    let tv = versions
        .iter()
        .find(|v| v["take"] == "take-1")
        .expect("take-1 versions");
    let mix = &tv["tracks"][0];
    assert_eq!(mix["file"], "Mix.wav");
    assert_eq!(mix["selected"], "enhanced");
    let mix_enh = mix["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == "enhanced")
        .unwrap();
    assert!((mix_enh["strength"].as_f64().unwrap() - 0.65).abs() < 1e-5);

    // An Enhanced export takes the enhanced version cleanly and cleans up its staging dir.
    let out_dir = ts._dir.path().join("exports");
    fs::create_dir_all(&out_dir).unwrap();
    ts.service.handle(nv_ipc::Request::StudioExportAllowDir {
        dir: out_dir.clone(),
    });
    let e = refused(
        &mcp,
        "export_take",
        json!({
            "take": "take-1",
            "preset": "youtube-voice-wav",
            "what": "mix",
            "edited": false,
            "enhanced": true
        }),
    );
    assert!(e.contains("enhanced"), "{e}");
    let exp = ok(
        &mcp,
        "export_take",
        json!({
            "take": "take-1",
            "preset": "youtube-voice-wav",
            "what": "mix",
            "folder": out_dir.to_string_lossy(),
            "enhanced": true
        }),
    );
    let exp_id = exp["job_id"].as_str().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let s = ok(&mcp, "export_status", json!({ "job": exp_id }));
        let state = s["state"].as_str().unwrap_or("");
        if state == "done" {
            let files = s["files"].as_array().unwrap();
            assert!(!files.is_empty());
            break;
        }
        assert!(Instant::now() < until, "export did not finish: {s}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let stage_root = ts.rec.join(nv_ipc::worker::SCRATCH_DIR);
    if stage_root.exists() {
        let has_export_stage = fs::read_dir(&stage_root)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with("export-"));
        assert!(!has_export_stage, "export staging dir must be cleaned up");
    }

    // Blocked while recording is open.
    let dev_id = ts.service.add_simulated(&nv_drivers::models::PODMIC_USB);
    let _ = ts.service.handle(nv_ipc::Request::StudioStart {
        name: Some("LiveRec".into()),
        sources: vec![dev_id],
        count_in_secs: None,
        by: nv_ipc::StudioCaller::User,
        confirm_token: None,
    });
    let e = refused(
        &mcp,
        "choose_version",
        json!({ "take": "take-1", "version": "original" }),
    );
    assert!(
        e.to_lowercase().contains("record"),
        "expected recording-active refusal, got: {e}"
    );
    let _ = ts.service.handle(nv_ipc::Request::StudioStop {
        by: nv_ipc::StudioCaller::User,
    });
}

#[test]
fn the_assistant_downloads_only_by_id_from_the_list_and_needs_a_downloaded_model() {
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 13 % 251) as u8).collect();
    let server = Server::start(data.clone());
    let entry = test_model(&server, "test-speech", &data);
    let ts = TestService::start(vec![entry], false);
    ts.seed_take("take-1", 1);
    let mcp = ts.mcp();

    let list = ok(&mcp, "list_models", json!({}));
    let m = &list["models"][0];
    assert_eq!(m["id"], "test-speech");
    assert_eq!(m["state"], "missing");

    // Without the model, a transcription is refused with what to do.
    let e = refused(
        &mcp,
        "transcribe_take",
        json!({ "take": "take-1", "model": "test-speech" }),
    );
    assert!(
        e.contains("not downloaded") && e.contains("download_model"),
        "{e}"
    );

    // An id that is not on the list is refused without a connection; there is no address
    // argument (an extra one is not part of the tool).
    let e = refused(
        &mcp,
        "download_model",
        json!({ "id": "evil-model", "url": server.url("/x") }),
    );
    assert!(e.contains("not on the list"), "{e}");
    assert_eq!(server.hits(), 0);

    // By id: fetched from the list's address and checked.
    let d = ok(&mcp, "download_model", json!({ "id": "test-speech" }));
    assert_eq!(d["download"]["by"], "assistant");
    let m = wait_download(&mcp, "test-speech");
    assert_eq!(m["state"], "installed", "{m}");
    assert_eq!(m["verified"], true, "{m}");
    assert_eq!(fs::read(ts.models.join("test-speech.bin")).unwrap(), data);
    assert_eq!(server.hits(), 1);
    // Downloading it again fetches nothing.
    let d = ok(&mcp, "download_model", json!({ "id": "test-speech" }));
    assert_eq!(d["download"]["state"], "completed");
    assert_eq!(server.hits(), 1);
}

#[test]
fn the_assistant_cancels_its_own_download() {
    let data: Vec<u8> = (0..2_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
    let server = Server::start(data.clone());
    server.set_mode(Mode::Slow(Duration::from_millis(50)));
    let entry = test_model(&server, "slow-model", &data);
    let ts = TestService::start(vec![entry], false);
    let mcp = ts.mcp();
    ok(&mcp, "download_model", json!({ "id": "slow-model" }));
    // Wait until bytes arrive, then cancel.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let s = ok(&mcp, "processing_status", json!({}));
        if s["downloads"][0]["bytes"].as_u64().unwrap_or(0) > 0 {
            break;
        }
        assert!(Instant::now() < until, "no progress: {s}");
        std::thread::sleep(Duration::from_millis(20));
    }
    ok(&mcp, "cancel_model_download", json!({ "id": "slow-model" }));
    let m = wait_download(&mcp, "slow-model");
    assert_ne!(m["state"], "installed", "{m}");
    assert!(!ts.models.join("slow-model.bin").exists());
    let e = refused(&mcp, "cancel_model_download", json!({ "id": "slow-model" }));
    assert!(e.contains("No download"), "{e}");
    // Nothing keeps running.
    let until = Instant::now() + Duration::from_secs(20);
    while ts.service.processing_busy() {
        assert!(Instant::now() < until, "processing did not go idle");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn write_sample_transcript(take_dir: &std::path::Path, take_id: &str) {
    let mut words = Vec::new();
    for i in 0..105u32 {
        let start = f64::from(i) * 0.08;
        let end = start + 0.06;
        let text = match i {
            0 => "Welcome".to_owned(),
            1 => "uhm,".to_owned(),
            2 => "back".to_owned(),
            3 => "uh".to_owned(),
            _ => format!("word{i}"),
        };
        words.push(nv_ipc::TranscriptWord {
            id: i,
            text,
            start,
            end,
            raw_start: start,
            raw_end: end,
            p: 0.91,
            segment: i / 10,
            filler: i == 1 || i == 3,
            low: false,
        });
    }
    let doc = nv_ipc::TranscriptDoc {
        schema: nv_ipc::TRANSCRIPT_SCHEMA,
        take: take_id.to_owned(),
        track: "Mix.wav".to_owned(),
        language: "en".to_owned(),
        model: nv_ipc::TranscriptModelRef {
            id: "fake".to_owned(),
            sha256: "0".repeat(64),
        },
        device: "cpu".to_owned(),
        rate: 48_000,
        duration: 10.0,
        words,
        segments: Vec::new(),
        gaps: vec![nv_ipc::TranscriptGap {
            id: 0,
            start: 0.145,
            end: 0.158,
            after: 1,
            kind: "possible-filler".to_owned(),
        }],
    };
    fs::write(
        take_dir.join(nv_ipc::worker::TRANSCRIPT_FILE),
        doc.to_json(),
    )
    .unwrap();
}

#[test]
fn find_fillers_and_cut_words_enforce_limits_single_undo_step_and_cut_sync() {
    let ts = TestService::start(Vec::new(), true);
    let dir = ts.seed_take("take-edit", 10);
    write_sample_transcript(&dir, "take-edit");
    let mcp = ts.mcp();

    // 1. find_fillers lists hesitation words with id, text, frames, seconds, and cut state.
    let found = ok(&mcp, "find_fillers", json!({ "take": "take-edit" }));
    assert_eq!(found["take"], "take-edit");
    assert_eq!(found["language"], "en");
    let fillers = found["fillers"].as_array().unwrap();
    assert_eq!(fillers.len(), 2, "{found}");
    assert_eq!(fillers[0]["id"], 1);
    assert_eq!(fillers[0]["text"], "uhm,");
    assert_eq!(fillers[0]["cut"], false);
    assert_eq!(fillers[1]["id"], 3);
    assert_eq!(fillers[1]["text"], "uh");
    assert!(
        fillers[0]["start_frame"].as_u64().unwrap() < fillers[0]["end_frame"].as_u64().unwrap()
    );

    // 2. More than 50 non-adjacent ranges in one cut_words call is refused cleanly.
    let non_adj: Vec<u32> = (0..51).map(|i| i * 2).collect();
    let e = refused(
        &mcp,
        "cut_words",
        json!({ "take": "take-edit", "word_ids": non_adj }),
    );
    assert!(e.contains("50"), "{e}");

    // 3. Stale expect_version is refused.
    let e = refused(
        &mcp,
        "cut_words",
        json!({ "take": "take-edit", "word_ids": [1, 3], "expect_version": 99 }),
    );
    assert!(
        e.contains("99") || e.contains("changed") || e.contains("version"),
        "{e}"
    );

    // 4. cut_words applies all valid spans as ONE undo step labeled "Assistant".
    let cut = ok(
        &mcp,
        "cut_words",
        json!({ "take": "take-edit", "word_ids": [1, 3], "expect_version": 0 }),
    );
    assert_eq!(cut["word_ids"], json!([1, 3]));
    assert_eq!(cut["ranges_cut"], 2);
    assert_eq!(cut["version"], 1);
    assert_eq!(cut["label"], "Assistant");

    // 5. get_transcript and find_fillers reflect cut state synchronized with take.edits.cuts.
    let tr = ok(&mcp, "get_transcript", json!({ "take": "take-edit" }));
    let words = tr["words"].as_array().unwrap();
    assert_eq!(words[0]["cut_state"], "kept");
    assert_eq!(words[1]["cut_state"], "cut");
    assert_eq!(words[2]["cut_state"], "kept");
    assert_eq!(words[3]["cut_state"], "cut");
    let found_after = ok(&mcp, "find_fillers", json!({ "take": "take-edit" }));
    let fillers_after = found_after["fillers"].as_array().unwrap();
    assert!(
        fillers_after.iter().all(|f| f["cut"] == true),
        "{found_after}"
    );

    // 6. Edit history has ONE step labeled "Assistant", and undo_assistant_edit reverts both cuts.
    let hist = ok(&mcp, "edit_history", json!({ "take": "take-edit" }));
    assert_eq!(hist["version"], 1);
    assert_eq!(hist["cursor"], 1);
    assert_eq!(hist["steps"].as_array().unwrap().len(), 1, "{hist}");
    assert_eq!(hist["steps"][0]["label"], "Assistant");

    ok(&mcp, "undo_assistant_edit", json!({ "take": "take-edit" }));
    let found_undone = ok(&mcp, "find_fillers", json!({ "take": "take-edit" }));
    assert!(
        found_undone["fillers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["cut"] == false),
        "{found_undone}"
    );

    // 7. Adjacent words (even 51 words) merge into 1 range and succeed in one call.
    let adj: Vec<u32> = (10..61).collect();
    let bulk = ok(
        &mcp,
        "cut_words",
        json!({ "take": "take-edit", "word_ids": adj }),
    );
    assert_eq!(bulk["ranges_cut"], 1, "{bulk}");

    // 8. Recording lock refuses cut_words on the active take while recording or paused.
    ts.service.add_simulated(&nv_drivers::models::PODMIC_USB);
    let mut app = nv_ipc::Client::connect_to(&ts.socket, "gui").unwrap();
    let started = app
        .call(&nv_ipc::Request::StudioStart {
            name: Some("Live".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: nv_ipc::StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    let live_id = match started {
        nv_ipc::Response::StudioTransport { status } => status.take_id.unwrap(),
        other => panic!("unexpected start response: {other:?}"),
    };
    write_sample_transcript(&ts.rec.join(&live_id), &live_id);
    let e = refused(
        &mcp,
        "cut_words",
        json!({ "take": live_id, "word_ids": [0] }),
    );
    assert!(e.contains("recording"), "{e}");
    let _ = app.call(&nv_ipc::Request::StudioStop {
        by: nv_ipc::StudioCaller::User,
    });
    ts.service.remove_all();
}

#[test]
fn processing_status_exposes_listen_enhanced_without_new_tools() {
    let ts = TestService::start(Vec::new(), true);
    let take = ts.seed_take("take-listen", 2);
    let mcp = ts.mcp();

    // Assistant never gained any live-listen toggle tool.
    let tools = nv_mcp::tool_list();
    assert!(
        !tools.iter().any(|t| t.name.contains("listen")),
        "MCP must expose zero live-listen assistant tools: {:?}",
        tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>()
    );

    let st0 = ok(&mcp, "processing_status", json!({}));
    assert_eq!(st0["listen_enhanced"], false, "{st0}");

    // User toggles Listen enhanced on; MCP processing_status reflects it.
    let mut app = nv_ipc::Client::connect_to(&ts.socket, "gui").unwrap();
    let resp = app
        .call(&nv_ipc::Request::ProcessingStart(
            nv_ipc::ProcessingStartRequest {
                job: nv_ipc::ProcessingJobSpec::ListenEnhanced {
                    take: "take-listen".into(),
                    enabled: true,
                    strength: Some(0.6),
                },
                by: nv_ipc::StudioCaller::User,
            },
        ))
        .unwrap();
    assert!(
        matches!(resp, nv_ipc::Response::ProcessingJob(_)),
        "{resp:?}"
    );

    let st1 = ok(&mcp, "processing_status", json!({}));
    assert_eq!(st1["listen_enhanced"], true, "{st1}");
    assert_eq!(st1["listen_enhanced_take"], "take-listen", "{st1}");

    // Turning it off returns processing_status to false and writes zero files into take_dir.
    let _ = app
        .call(&nv_ipc::Request::ProcessingStart(
            nv_ipc::ProcessingStartRequest {
                job: nv_ipc::ProcessingJobSpec::ListenEnhanced {
                    take: "take-listen".into(),
                    enabled: false,
                    strength: None,
                },
                by: nv_ipc::StudioCaller::User,
            },
        ))
        .unwrap();
    let st2 = ok(&mcp, "processing_status", json!({}));
    assert_eq!(st2["listen_enhanced"], false, "{st2}");
    assert!(!take.join("versions.toml").exists());
    assert!(!take.join("enhanced").exists());
}

/// `voice_fx_apply` (VX7): a new version from the raw track, not chosen by itself, then chosen
/// and put back with `choose_version`; the recorded files keep their bytes.
#[test]
fn the_assistant_applies_a_voice_effect_as_a_new_version() {
    let ts = TestService::start_as(Vec::new(), true, true);
    let dir = ts.rec.join("voices");
    let track = |name: &str, channels| TrackSpec {
        name: name.into(),
        file_name: format!("{name}.wav"),
        sample_format: SampleFormat::Float32,
        channels,
    };
    let when = CivilTime {
        year: 2026,
        month: 12,
        day: 21,
        hour: 11,
        minute: 0,
        second: 0,
    };
    let mut t = Take::create(TakeOptions::new(
        dir.clone(),
        "voices",
        48_000,
        when,
        vec![track("Host", 1), track("Mix", 2)],
    ))
    .unwrap();
    let mono: Vec<f32> = (0..96_000).map(|i| 0.2 * (i as f32 * 0.03).sin()).collect();
    let stereo: Vec<f32> = mono.iter().flat_map(|s| [*s, *s]).collect();
    t.write(0, &mono).unwrap();
    t.write(1, &stereo).unwrap();
    t.set_stopped("2026-12-21T11:01:00", None);
    t.finish().unwrap();
    let bytes = || ["Host.wav", "Mix.wav"].map(|f| fs::read(dir.join(f)).unwrap());
    let before = bytes();
    let mcp = ts.mcp();

    let e = refused(
        &mcp,
        "voice_fx_apply",
        json!({ "take": "voices", "effect": "helium" }),
    );
    assert!(e.contains("robot"), "{e}");
    let e = refused(
        &mcp,
        "choose_version",
        json!({ "take": "voices", "version": "voice-fx" }),
    );
    assert!(e.contains("voice_fx_apply"), "{e}");

    let job = ok(
        &mcp,
        "voice_fx_apply",
        json!({ "take": "voices", "effect": "robot", "amount": 60 }),
    );
    assert_eq!(job["job"]["by"], "assistant");
    let j = wait_job(&mcp, job["job"]["id"].as_str().unwrap());
    assert_eq!(j["state"], "completed", "{j}");
    let host = &j["versions"]["tracks"][0];
    assert_eq!(host["selected"], "original", "not used by itself: {j}");
    let fx = &host["versions"][0]["voice_fx"];
    assert_eq!(fx["effect"], "robot");
    assert_eq!(fx["amount"], 60.0);
    assert_eq!(fx["applied_afterwards"], true);
    assert!(dir.join("voice-fx/Host.voice-fx.wav").is_file());

    let v = ok(
        &mcp,
        "choose_version",
        json!({ "take": "voices", "version": "voice-fx" }),
    );
    assert_eq!(v["versions"]["tracks"][1]["selected"], "voice-fx", "{v}");
    ok(
        &mcp,
        "choose_version",
        json!({ "take": "voices", "version": "original" }),
    );
    assert_eq!(bytes(), before, "the recorded files are unchanged");
}
