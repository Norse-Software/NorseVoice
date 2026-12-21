//! Tests of the processing queue in the service, with the worker on a thread (fake models) or a
//! stand-in process, never real models or the network.

use super::*;
use crate::autopause::LogindTarget;
use crate::studio::StudioConfig;
use norse_rustguard::{GuardBuilder, LogConfig};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use std::io::BufRead;
use std::sync::atomic::AtomicU32;

pub(crate) struct Fx {
    _dir: tempfile::TempDir,
    pub(crate) service: Arc<Service>,
    pub(crate) rec: PathBuf,
}

fn thread_launcher() -> Launcher {
    Arc::new(|spec: &LaunchSpec| {
        let (ours, theirs) = UnixStream::pair()?;
        let cfg = nv_worker::WorkerConfig {
            models: Arc::new(ModelManager::new(&spec.models)),
            idle: spec.idle,
            fake: spec.fake,
            sandbox_jobs: false,
            download_only: spec.download_only,
            sandbox_status: "none: test worker on a thread".into(),
        };
        let thread = std::thread::Builder::new()
            .name("test-worker".into())
            .spawn(move || {
                let _ = nv_worker::serve(theirs, cfg);
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    })
}

/// This build's engine with its fake backend: a playback here must never reach the sound server of
/// the person who runs the tests.
fn fake_engine() -> crate::audio::EngineConfig {
    let exe = std::env::current_exe().unwrap();
    let program = exe
        .ancestors()
        .map(|d| d.join(nv_audio::ENGINE_BINARY))
        .find(|p| p.is_file())
        .unwrap_or_else(|| exe.with_file_name("norse-voice-engine-is-not-built"));
    crate::audio::EngineConfig {
        program: Some(program),
        fake: Some("signal=silence,channels=2".into()),
    }
}

fn fx_with(fake: bool, launcher: Launcher, watchdog: Duration, ready: Duration) -> Fx {
    fx_config(fake, launcher, watchdog, ready, false)
}

fn fx_config(
    fake: bool,
    launcher: Launcher,
    watchdog: Duration,
    ready: Duration,
    voice_fx: bool,
) -> Fx {
    fx_engine(
        fake,
        launcher,
        watchdog,
        ready,
        voice_fx,
        crate::audio::EngineConfig::default(),
    )
}

fn fx_engine(
    fake: bool,
    launcher: Launcher,
    watchdog: Duration,
    ready: Duration,
    voice_fx: bool,
    engine: crate::audio::EngineConfig,
) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let rec = dir.path().join("recordings");
    let models = dir.path().join("models");
    fs::create_dir_all(&rec).unwrap();
    let guard = GuardBuilder::new("nv-daemon-processing-test")
        .log(LogConfig::off())
        .start_detached();
    let config = voice_fx.then(|| dir.path().join("config/config.toml"));
    if let Some(path) = &config {
        crate::config::voice_fx_on(path);
    }
    let service = Service::with_engine(nv_guard::Sentinel::new(guard), None, config, engine);
    service.configure_studio(StudioConfig {
        recordings_dir: Some(rec.clone()),
        voice_presets_dir: None,
        export_dirs_path: None,
        logind: LogindTarget::Disabled,
    });
    service.configure_processing(ProcessingConfig {
        models: Arc::new(ModelManager::new(models)),
        launcher,
        installed: true,
        fake,
        idle: Duration::from_millis(300),
        watchdog,
        ready_timeout: ready,
        threads: 2,
    });
    Fx {
        _dir: dir,
        service,
        rec,
    }
}

/// [`fx`] with voice effects switched on (D17.58).
pub(crate) fn fx_voice_fx() -> Fx {
    fx_config(
        true,
        thread_launcher(),
        Duration::from_secs(60),
        Duration::from_secs(20),
        true,
    )
}

pub(crate) fn fx() -> Fx {
    fx_with(
        true,
        thread_launcher(),
        Duration::from_secs(60),
        Duration::from_secs(20),
    )
}

fn seed_take(rec: &Path, id: &str, secs: u32) -> PathBuf {
    let dir = rec.join(id);
    let mut t = Take::create(TakeOptions::new(
        dir.clone(),
        id,
        48_000,
        CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 10,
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
    let mut seed = 7u32;
    for _ in 0..secs {
        let mut block = Vec::with_capacity(96_000);
        for i in 0..48_000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let s = 0.2 * (i as f32 * 0.02).sin() + 0.01 * ((seed >> 9) as f32 / 8e6 - 0.5);
            block.push(s);
            block.push(s);
        }
        t.write(0, &block).unwrap();
    }
    t.set_stopped("2026-12-13T10:01:00", None);
    t.finish().unwrap();
    dir
}

pub(crate) fn start(
    svc: &Service,
    job: ProcessingJobSpec,
    by: StudioCaller,
) -> Result<String, String> {
    match svc.handle(Request::ProcessingStart(ProcessingStartRequest { job, by })) {
        Response::ProcessingJob(r) => Ok(r.job.id),
        Response::Error { message } => Err(message),
        other => panic!("{other:?}"),
    }
}

fn enhance(take: &str) -> ProcessingJobSpec {
    ProcessingJobSpec::Enhance {
        take: take.into(),
        track: None,
        strength: Some(0.7),
        preview: None,
        model: None,
    }
}

pub(crate) fn job(svc: &Service, id: &str) -> ProcessingJobStatus {
    match svc.handle(Request::ProcessingStatus(ProcessingStatusRequest {
        job: Some(id.into()),
    })) {
        Response::Processing(r) => r.status.jobs.into_iter().next().expect("the job"),
        other => panic!("{other:?}"),
    }
}

pub(crate) fn wait_for(
    svc: &Service,
    id: &str,
    what: impl Fn(&ProcessingJobStatus) -> bool,
) -> ProcessingJobStatus {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let j = job(svc, id);
        if what(&j) {
            return j;
        }
        assert!(Instant::now() < until, "timed out; the job is {j:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_idle(svc: &Service) {
    let until = Instant::now() + Duration::from_secs(20);
    while svc.processing_busy() {
        assert!(Instant::now() < until, "processing did not go idle");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_fake_enhance_job_makes_a_version_and_leaves_the_original_byte_identical() {
    let f = fx();
    let take = seed_take(&f.rec, "take-a", 3);
    let original = fs::read(take.join("Mix.wav")).unwrap();
    let id = start(&f.service, enhance("take-a"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.version.as_deref(), Some(ENHANCED_VERSION));
    assert_eq!(j.backend.as_deref(), Some("cpu"));
    let version = take.join("enhanced/Mix.enhanced.wav");
    assert_eq!(j.outputs, vec![version.clone()]);
    assert_eq!(fs::read(take.join("Mix.wav")).unwrap(), original);
    let a = hound::WavReader::open(take.join("Mix.wav")).unwrap();
    let b = hound::WavReader::open(&version).unwrap();
    assert_eq!(
        a.duration(),
        b.duration(),
        "the version lines up with the original"
    );
    let v = VersionsFile::load(&take).unwrap();
    assert_eq!(v.tracks.len(), 1);
    assert_eq!(v.tracks[0].file, "Mix.wav");
    assert_eq!(v.tracks[0].selected, "original");
    assert_eq!(v.tracks[0].versions[0].file, "enhanced/Mix.enhanced.wav");
    assert!((v.tracks[0].versions[0].strength - 0.7).abs() < 1e-6);
    assert_eq!(v.tracks[0].versions[0].by, "you");
    // The take still reads the same in the studio; the scratch folder is gone.
    match f.service.handle(Request::StudioGetTake {
        take: "take-a".into(),
    }) {
        Response::StudioTake { take } => {
            assert_eq!(take.summary.tracks.len(), 1);
            assert_eq!(take.summary.tracks[0].file, "Mix.wav");
        }
        other => panic!("{other:?}"),
    }
    assert!(!f.rec.join(SCRATCH_DIR).join(&id).exists());

    // A transcription writes transcript.json next to the take.
    let id = start(
        &f.service,
        ProcessingJobSpec::Transcribe {
            take: "take-a".into(),
            track: None,
            model: None,
            language: Some("en".into()),
        },
        StudioCaller::User,
    )
    .unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert!(take.join("transcript.json").is_file());

    // A preview is a short file, not a version.
    let id = start(
        &f.service,
        ProcessingJobSpec::Enhance {
            take: "take-a".into(),
            track: Some("Mix".into()),
            strength: None,
            preview: Some(PreviewRange {
                from_frame: 48_000,
                to_frame: 96_000,
            }),
            model: None,
        },
        StudioCaller::User,
    )
    .unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert!(j.preview && j.version.is_none());
    let preview = take.join("enhanced/Mix.preview.wav");
    assert_eq!(hound::WavReader::open(preview).unwrap().duration(), 48_000);
    assert_eq!(
        VersionsFile::load(&take).unwrap().tracks[0].versions.len(),
        1
    );
    assert_eq!(fs::read(take.join("Mix.wav")).unwrap(), original);
}

#[test]
fn cancel_mid_job_leaves_no_partial_version() {
    let f = fx();
    let take = seed_take(&f.rec, "long", 90);
    let id = start(&f.service, enhance("long"), StudioCaller::User).unwrap();
    wait_for(&f.service, &id, |j| {
        j.state == ProcessingState::Running && j.progress > 0.0 || j.state.is_final()
    });
    match f
        .service
        .handle(Request::ProcessingCancel(ProcessingCancelRequest {
            job: id.clone(),
            by: StudioCaller::User,
        })) {
        Response::ProcessingJob(_) => {}
        // It finished first on a very fast machine: then there is nothing to test.
        Response::Error { .. } => return,
        other => panic!("{other:?}"),
    }
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    if j.state == ProcessingState::Completed {
        return;
    }
    assert_eq!(j.state, ProcessingState::Cancelled, "{j:?}");
    assert!(!take.join("enhanced").exists());
    assert!(!take.join(VERSIONS_FILE).exists());
    assert!(!f.rec.join(SCRATCH_DIR).join(&id).exists());
}

#[test]
fn the_watchdog_kills_a_worker_that_never_starts() {
    let pid = Arc::new(AtomicU32::new(0));
    let launcher: Launcher = {
        let pid = pid.clone();
        Arc::new(move |_spec: &LaunchSpec| {
            // A stand-in that never says `ready`.
            let (ours, theirs) = UnixStream::pair()?;
            let out = theirs.try_clone()?;
            let child = Command::new("sleep")
                .arg("600")
                .stdin(Stdio::from(OwnedFd::from(theirs)))
                .stdout(Stdio::from(OwnedFd::from(out)))
                .spawn()?;
            pid.store(child.id(), Ordering::SeqCst);
            Ok(WorkerConn {
                stream: ours,
                child: Some(child),
                thread: None,
            })
        })
    };
    let f = fx_with(
        true,
        launcher,
        Duration::from_secs(60),
        Duration::from_millis(400),
    );
    seed_take(&f.rec, "t", 1);
    let id = start(&f.service, enhance("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Failed);
    assert!(
        j.error.as_deref().unwrap().contains("did not start"),
        "{j:?}"
    );
    let pid = pid.load(Ordering::SeqCst);
    assert!(pid > 0);
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "the stuck worker {pid} is still there"
    );
    wait_idle(&f.service);
}

#[test]
fn the_watchdog_kills_a_worker_that_goes_silent_and_the_breaker_counts_it() {
    // A worker that says `ready` and then never answers a job.
    let launcher: Launcher = Arc::new(|_spec: &LaunchSpec| {
        let (ours, theirs) = UnixStream::pair()?;
        let thread = std::thread::Builder::new()
            .name("test-worker".into())
            .spawn(move || {
                let mut w = theirs.try_clone().unwrap();
                let _ = nv_ipc::send(
                    &mut w,
                    &FromWorker::Ready {
                        protocol: worker::PROTOCOL,
                        backend: "cpu".into(),
                        pid: 0,
                        sandbox: "none".into(),
                        devices: Vec::new(),
                        gpu_note: None,
                        device: None,
                    },
                );
                // Read until the service hangs up.
                let mut r = BufReader::new(theirs);
                let mut line = String::new();
                while r.read_line(&mut line).unwrap_or(0) > 0 {
                    line.clear();
                }
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    });
    let f = fx_with(
        true,
        launcher,
        Duration::from_millis(300),
        Duration::from_secs(20),
    );
    seed_take(&f.rec, "t", 1);
    for round in 0..WORKER_CRASHES_FOR_TEST {
        let id = start(&f.service, enhance("t"), StudioCaller::Agent).unwrap();
        let j = wait_for(&f.service, &id, |j| j.state.is_final());
        assert_eq!(j.state, ProcessingState::Failed, "round {round}: {j:?}");
        assert!(
            j.error.as_deref().unwrap().contains("stopped answering"),
            "{j:?}"
        );
    }
    // Three hangs: the worker is switched off for the assistant ...
    let e = start(&f.service, enhance("t"), StudioCaller::Agent).unwrap_err();
    assert!(e.contains("switched off"), "{e}");
    // ... until the person starts a job again.
    let id = start(&f.service, enhance("t"), StudioCaller::User).unwrap();
    let _ = wait_for(&f.service, &id, |j| j.state.is_final());
    wait_idle(&f.service);
}

const WORKER_CRASHES_FOR_TEST: u32 = nv_guard::WORKER_CRASHES;

#[test]
fn nothing_runs_when_idle_and_the_worker_leaves_after_its_idle_time() {
    let f = fx();
    seed_take(&f.rec, "t", 1);
    assert!(!f.service.processing_busy());
    // Listing and status start nothing.
    let _ = f.service.handle(Request::ModelsList);
    let _ = f
        .service
        .handle(Request::ProcessingStatus(ProcessingStatusRequest::default()));
    assert!(!f.service.processing_busy());
    assert!(lock(&f.service.processing().wake).is_none());
    let id = start(&f.service, enhance("t"), StudioCaller::User).unwrap();
    wait_for(&f.service, &id, |j| j.state.is_final());
    // The worker idles for 300 ms, then leaves; the dispatcher goes with it. (Threads are
    // counted in the real service by the nv-it test; tests here share one process.)
    wait_idle(&f.service);
    assert!(lock(&f.service.processing().wake).is_none());
    match f
        .service
        .handle(Request::ProcessingStatus(ProcessingStatusRequest::default()))
    {
        Response::Processing(r) => assert!(!r.status.worker.running, "{:?}", r.status.worker),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_cpu_job_waits_while_recording() {
    let f = fx();
    seed_take(&f.rec, "older", 2);
    f.service.add_simulated(&nv_drivers::models::PODMIC_USB);
    let status = match f.service.handle(Request::StudioStart {
        name: Some("live".into()),
        sources: vec!["sim-podmic-usb".into()],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    }) {
        Response::StudioTransport { status } => status,
        other => panic!("{other:?}"),
    };
    assert_eq!(status.state, StudioTransportState::Recording);
    let id = start(&f.service, enhance("older"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| {
        j.state == ProcessingState::WaitingForRecording
    });
    assert_eq!(
        j.note.as_deref(),
        Some("Waiting for the recording to finish")
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        job(&f.service, &id).state,
        ProcessingState::WaitingForRecording
    );
    // The take being recorded cannot be processed.
    let e = start(
        &f.service,
        enhance(status.take_id.as_deref().unwrap()),
        StudioCaller::User,
    )
    .unwrap_err();
    assert!(e.contains("recorded"), "{e}");
    match f.service.handle(Request::StudioStop {
        by: StudioCaller::User,
    }) {
        Response::StudioTransport { .. } => {}
        other => panic!("{other:?}"),
    }
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    f.service.stop_studio();
}

#[test]
fn refusals_are_actionable() {
    // Real models (not fake), and none downloaded.
    let f = fx_with(
        false,
        thread_launcher(),
        Duration::from_secs(60),
        Duration::from_secs(20),
    );
    seed_take(&f.rec, "t", 1);
    let e = start(&f.service, enhance("no such take"), StudioCaller::Agent).unwrap_err();
    assert!(e.contains("list_takes"), "{e}");
    let e = start(&f.service, enhance("t"), StudioCaller::Agent).unwrap_err();
    assert!(
        e.contains("not downloaded") && e.contains("download_model"),
        "{e}"
    );
    let e = start(
        &f.service,
        ProcessingJobSpec::Transcribe {
            take: "t".into(),
            track: None,
            model: None,
            language: None,
        },
        StudioCaller::Agent,
    )
    .unwrap_err();
    assert!(e.contains("No speech model"), "{e}");
    let e = start(
        &f.service,
        ProcessingJobSpec::Enhance {
            take: "t".into(),
            track: Some("Nope.wav".into()),
            strength: None,
            preview: None,
            model: None,
        },
        StudioCaller::Agent,
    )
    .unwrap_err();
    assert!(e.contains("Mix.wav"), "{e}");
    // Downloads only by id from the list; deleting is the person's.
    match f.service.handle_for_client(
        Request::ModelDownloadStart(ModelIdRequest {
            id: "https://example.invalid/model.bin".into(),
            by: StudioCaller::Agent,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("list_models"), "{message}"),
        other => panic!("{other:?}"),
    }
    match f.service.handle_for_client(
        Request::ModelDelete(ModelIdRequest {
            id: "deepfilternet3".into(),
            by: StudioCaller::User,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("Refused"), "{message}"),
        other => panic!("{other:?}"),
    }
    match f.service.handle_for_client(
        Request::ModelImport(nv_ipc::ModelImportRequest {
            id: None,
            path: f.rec.join("nope.bin"),
            by: StudioCaller::User,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("Refused"), "{message}"),
        other => panic!("{other:?}"),
    }
    match f.service.handle_for_client(
        Request::ModelVerify(ModelIdRequest {
            id: "deepfilternet3".into(),
            by: StudioCaller::User,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("Refused"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(!f.service.processing_busy());
}

#[test]
fn the_assistant_runs_one_job_and_cancels_only_its_own() {
    let f = fx();
    seed_take(&f.rec, "t", 30);
    // A job of the person's first, so the assistant's stays queued behind it.
    let mine = start(&f.service, enhance("t"), StudioCaller::User).unwrap();
    // MCP requests are the assistant's whatever they claim.
    let theirs = match f.service.handle_for_client(
        Request::ProcessingStart(ProcessingStartRequest {
            job: enhance("t"),
            by: StudioCaller::User,
        }),
        "mcp",
    ) {
        Response::ProcessingJob(r) => {
            assert_eq!(r.job.by, StudioCaller::Agent);
            r.job.id
        }
        other => panic!("{other:?}"),
    };
    match f.service.handle_for_client(
        Request::ProcessingStart(ProcessingStartRequest {
            job: enhance("t"),
            by: StudioCaller::Agent,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("one processing job"), "{message}"),
        other => panic!("{other:?}"),
    }
    match f.service.handle_for_client(
        Request::ProcessingCancel(ProcessingCancelRequest {
            job: mine.clone(),
            by: StudioCaller::Agent,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("its own"), "{message}"),
        other => panic!("{other:?}"),
    }
    match f.service.handle_for_client(
        Request::ProcessingCancel(ProcessingCancelRequest {
            job: theirs.clone(),
            by: StudioCaller::Agent,
        }),
        "mcp",
    ) {
        Response::ProcessingJob(_) => {}
        other => panic!("{other:?}"),
    }
    let j = wait_for(&f.service, &theirs, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Cancelled, "{j:?}");
    let j = wait_for(&f.service, &mine, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    wait_idle(&f.service);
}

#[test]
fn versions_file_round_trips_and_replaces_a_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = VersionsFile::load(dir.path()).unwrap();
    assert!(v.tracks.is_empty());
    let entry = |s: f32| VersionEntry {
        id: ENHANCED_VERSION.into(),
        file: "enhanced/Mix.enhanced.wav".into(),
        model: "deepfilternet3".into(),
        strength: s,
        by: "assistant".into(),
        created_unix: 1,
        voice_fx: None,
    };
    v.set("Mix.wav", entry(1.0));
    v.set("Mix.wav", entry(0.5));
    v.save(dir.path()).unwrap();
    let back = VersionsFile::load(dir.path()).unwrap();
    assert_eq!(back, v);
    assert_eq!(back.tracks[0].versions.len(), 1);
    assert!((back.tracks[0].versions[0].strength - 0.5).abs() < 1e-6);
}

// ----- GPU (phase T4) ----------------------------------------------------------------------------

/// A worker on a thread with a made-up GPU (`free_mb` free of 16 GB, its model load failing when
/// `fail_init`). It records the `--backend` each worker was started with.
fn gpu_launcher(
    free_mb: u64,
    fail_init: bool,
    choices: Arc<Mutex<Vec<BackendChoice>>>,
) -> Launcher {
    Arc::new(move |spec: &LaunchSpec| {
        lock(&choices).push(spec.backend);
        let (ours, theirs) = UnixStream::pair()?;
        let cfg = nv_worker::WorkerConfig {
            models: Arc::new(ModelManager::new(&spec.models)),
            idle: spec.idle,
            fake: spec.fake,
            sandbox_jobs: false,
            download_only: spec.download_only,
            sandbox_status: "none: test worker on a thread".into(),
        };
        let gpu = if spec.backend == BackendChoice::Cpu {
            nv_worker::gpu::Gpu::cpu("started with --backend cpu")
        } else {
            nv_worker::gpu::Gpu::fake(
                GpuProbe {
                    backend: "vulkan".into(),
                    devices: vec![nv_ipc::worker::GpuDevice {
                        index: 0,
                        backend: "vulkan".into(),
                        name: "Test GPU".into(),
                        vram_total_mb: 16_384,
                        vram_free_mb: Some(free_mb),
                    }],
                    note: None,
                },
                nv_worker::gpu::FakeGpu { fail_init },
            )
        };
        let thread = std::thread::Builder::new()
            .name("test-gpu-worker".into())
            .spawn(move || {
                let _ = nv_worker::serve_with_gpu(theirs, cfg, gpu);
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    })
}

fn gpu_fx(free_mb: u64, fail_init: bool) -> (Fx, Arc<Mutex<Vec<BackendChoice>>>) {
    let choices = Arc::new(Mutex::new(Vec::new()));
    let f = fx_with(
        true,
        gpu_launcher(free_mb, fail_init, choices.clone()),
        Duration::from_secs(60),
        Duration::from_secs(20),
    );
    (f, choices)
}

fn transcribe(take: &str) -> ProcessingJobSpec {
    ProcessingJobSpec::Transcribe {
        take: take.into(),
        track: None,
        model: None,
        language: Some("en".into()),
    }
}

fn status(svc: &Service) -> ProcessingStatus {
    match svc.handle(Request::ProcessingStatus(ProcessingStatusRequest::default())) {
        Response::Processing(r) => r.status,
        other => panic!("{other:?}"),
    }
}

fn set_gpu(svc: &Service, use_gpu: Option<UseGpu>, retry: bool) -> ProcessingStatus {
    match svc.handle(Request::ProcessingSetGpu(ProcessingGpuRequest {
        use_gpu,
        retry,
        by: StudioCaller::User,
    })) {
        Response::Processing(r) => r.status,
        other => panic!("{other:?}"),
    }
}

fn record(svc: &Service) {
    svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    match svc.handle(Request::StudioStart {
        name: Some("live".into()),
        sources: vec!["sim-podmic-usb".into()],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    }) {
        Response::StudioTransport { status } => {
            assert_eq!(status.state, StudioTransportState::Recording);
        }
        other => panic!("{other:?}"),
    }
}

fn stop_recording(svc: &Service) {
    match svc.handle(Request::StudioStop {
        by: StudioCaller::User,
    }) {
        Response::StudioTransport { .. } => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_transcription_runs_on_the_gpu_and_the_status_names_the_device() {
    let (f, choices) = gpu_fx(15_000, false);
    seed_take(&f.rec, "t", 2);
    let s = status(&f.service);
    assert!(!s.gpu.probed && !s.gpu.available);
    assert!(s.gpu.reason.unwrap().contains("Not looked for yet"));
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("vulkan"));
    assert_eq!(j.device.as_deref(), Some("GPU (Vulkan, Test GPU)"));
    assert_eq!(j.note, None);
    // Enhance stays on the CPU, also with a GPU.
    let id = start(&f.service, enhance("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("cpu"));
    let s = status(&f.service);
    assert!(
        s.gpu.probed && s.gpu.available && !s.gpu.tripped,
        "{:?}",
        s.gpu
    );
    assert_eq!(s.gpu.device.as_deref(), Some("GPU (Vulkan, Test GPU)"));
    assert_eq!(s.gpu.devices.len(), 1);
    assert_eq!(s.gpu.use_gpu, UseGpu::Auto);
    assert_eq!(s.gpu.reason, None);
    assert!(lock(&choices).iter().all(|c| *c == BackendChoice::Auto));
    wait_idle(&f.service);
}

#[test]
fn a_gpu_job_runs_while_recording_and_a_cpu_job_waits() {
    let (f, _) = gpu_fx(15_000, false);
    seed_take(&f.rec, "older", 2);
    record(&f.service);
    let cpu_job = start(&f.service, enhance("older"), StudioCaller::User).unwrap();
    let gpu_job = start(&f.service, transcribe("older"), StudioCaller::User).unwrap();
    // The transcription goes first (a worker is started to look for the GPU) ...
    let j = wait_for(&f.service, &gpu_job, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("vulkan"));
    // ... while Enhance waits for the recording.
    let j = job(&f.service, &cpu_job);
    assert_eq!(j.state, ProcessingState::WaitingForRecording, "{j:?}");
    assert_eq!(
        j.note.as_deref(),
        Some("Waiting for the recording to finish")
    );
    stop_recording(&f.service);
    let j = wait_for(&f.service, &cpu_job, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    f.service.stop_studio();
    wait_idle(&f.service);
}

#[test]
fn a_model_that_does_not_fit_the_gpu_waits_for_the_recording_and_runs_on_the_cpu() {
    // A game holds all but 1 GB.
    let (f, _) = gpu_fx(1_000, false);
    seed_take(&f.rec, "t", 2);
    // A first job outside the recording: the worker finds the GPU, the model does not fit, so
    // it runs on the CPU.
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("cpu"));
    record(&f.service);
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| {
        j.state == ProcessingState::WaitingForRecording
    });
    assert_eq!(
        j.note.as_deref(),
        Some("Waiting for the recording to finish")
    );
    stop_recording(&f.service);
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("cpu"));
    // Not a GPU failure.
    assert!(!status(&f.service).gpu.tripped);
    f.service.stop_studio();
    wait_idle(&f.service);
}

#[test]
fn a_gpu_that_fails_during_a_recording_hands_the_job_to_the_cpu_afterwards() {
    let (f, _) = gpu_fx(15_000, true);
    seed_take(&f.rec, "t", 2);
    record(&f.service);
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| {
        j.state == ProcessingState::WaitingForRecording
            && j.note
                .as_deref()
                .is_some_and(|n| n.contains("when the recording ends"))
    });
    assert!(j.note.unwrap().contains("runs on the CPU"));
    stop_recording(&f.service);
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("cpu"));
    f.service.stop_studio();
    wait_idle(&f.service);
}

#[test]
fn the_gpu_breaker_trips_after_three_failures_and_try_gpu_again_resets_it() {
    let (f, choices) = gpu_fx(15_000, true);
    seed_take(&f.rec, "t", 1);
    // nv-guard trips `gpu.compute` after 3 GPU failures in 10 minutes.
    for round in 0..3 {
        let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
        let j = wait_for(&f.service, &id, |j| j.state.is_final());
        // The job itself is fine: it ran on the CPU and says why.
        assert_eq!(j.state, ProcessingState::Completed, "round {round}: {j:?}");
        assert_eq!(j.backend.as_deref(), Some("cpu"));
        assert!(
            j.note.as_deref().unwrap().contains("ran on the CPU"),
            "round {round}: {j:?}"
        );
    }
    let s = status(&f.service);
    assert!(s.gpu.tripped && !s.gpu.available, "{:?}", s.gpu);
    assert!(s.gpu.reason.unwrap().contains("Try GPU again"));
    // With the GPU off a job goes to the CPU without trying it, and a new worker probes nothing.
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.note, None, "the GPU was not tried");
    wait_idle(&f.service);
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(lock(&choices).last(), Some(&BackendChoice::Cpu));
    wait_idle(&f.service);
    // The assistant cannot reset it ...
    match f.service.handle_for_client(
        Request::ProcessingSetGpu(ProcessingGpuRequest {
            use_gpu: None,
            retry: true,
            by: StudioCaller::User,
        }),
        "mcp",
    ) {
        Response::Error { message } => assert!(message.contains("Refused"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(status(&f.service).gpu.tripped);
    // ... the person can.
    let s = set_gpu(&f.service, None, true);
    assert!(!s.gpu.tripped, "{:?}", s.gpu);
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert!(
        j.note.as_deref().unwrap().contains("ran on the CPU"),
        "{j:?}"
    );
    assert_eq!(lock(&choices).last(), Some(&BackendChoice::Auto));
    wait_idle(&f.service);
}

#[test]
fn use_gpu_off_keeps_every_job_on_the_cpu() {
    let (f, choices) = gpu_fx(15_000, false);
    seed_take(&f.rec, "t", 1);
    let s = set_gpu(&f.service, Some(UseGpu::Off), false);
    assert_eq!(s.gpu.use_gpu, UseGpu::Off);
    assert!(s.gpu.reason.unwrap().contains("Off"));
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.backend.as_deref(), Some("cpu"));
    assert_eq!(lock(&choices).as_slice(), &[BackendChoice::Cpu]);
    // While recording, with the GPU off, a transcription waits like any CPU job.
    record(&f.service);
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    wait_for(&f.service, &id, |j| {
        j.state == ProcessingState::WaitingForRecording
    });
    stop_recording(&f.service);
    wait_for(&f.service, &id, |j| j.state.is_final());
    f.service.stop_studio();
    wait_idle(&f.service);
    // Back to Auto: the next worker may use the GPU.
    let s = set_gpu(&f.service, Some(UseGpu::Auto), false);
    assert_eq!(s.gpu.use_gpu, UseGpu::Auto);
    let id = start(&f.service, transcribe("t"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.backend.as_deref(), Some("vulkan"), "{j:?}");
    wait_idle(&f.service);
}

#[test]
fn use_gpu_is_kept_in_processing_toml() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(GPU_SETTINGS_FILE);
    assert_eq!(load_gpu_setting(&path), UseGpu::Auto);
    save_gpu_setting(&path, UseGpu::Off).unwrap();
    assert_eq!(load_gpu_setting(&path), UseGpu::Off);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("use_gpu = \"off\"")
    );
    fs::write(&path, "nonsense = [").unwrap();
    assert_eq!(
        load_gpu_setting(&path),
        UseGpu::Auto,
        "a broken file means Auto"
    );
    // The service reads it and writes it back.
    let (f, _) = gpu_fx(15_000, false);
    save_gpu_setting(&path, UseGpu::Off).unwrap();
    f.service.configure_processing_settings(Some(path.clone()));
    assert_eq!(status(&f.service).gpu.use_gpu, UseGpu::Off);
    set_gpu(&f.service, Some(UseGpu::Auto), false);
    assert_eq!(load_gpu_setting(&path), UseGpu::Auto);
}

fn sub_events(svc: &Service) -> BufReader<UnixStream> {
    let (ours, theirs) = UnixStream::pair().unwrap();
    svc.subscribe(&ours).unwrap();
    let mut r = BufReader::new(theirs);
    let ack = nv_ipc::recv::<Response>(&mut r).unwrap().unwrap();
    assert_eq!(ack, Response::Subscribed);
    let _ = r
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(50)));
    r
}

fn drain_events(r: &mut BufReader<UnixStream>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(Some(ev)) = nv_ipc::recv::<Event>(r) {
        out.push(ev);
    }
    out
}

#[test]
fn follow_voice_runs_on_cpu_while_recording_emits_word_corrected_and_shuts_down_on_stop() {
    let f = fx();
    let mut events = sub_events(&f.service);
    let Response::StudioScript { prompter, .. } = f.service.handle(Request::StudioLoadScript {
        text: Some("alpha bravo charlie delta echo foxtrot\nsecond line follows right here".into()),
        path: None,
        one_line_per_row: false,
        by: StudioCaller::User,
    }) else {
        panic!("load script failed");
    };
    assert_eq!(prompter.mode, nv_ipc::PrompterMode::Manual);

    let Response::StudioPrompter { state: set_st } = f.service.handle(Request::StudioPrompterSet {
        mode: Some(nv_ipc::PrompterMode::FollowVoice),
        wpm: Some(150),
        line: None,
        visible: Some(true),
        missing_only: None,
        take: None,
        by: StudioCaller::User,
    }) else {
        panic!("set mode failed");
    };
    assert_eq!(set_st.mode, nv_ipc::PrompterMode::FollowVoice);
    assert!(set_st.follow_on_cpu, "fake Follow runs on CPU");
    assert_eq!(set_st.follow_state, nv_ipc::FollowState::VoiceOnly);
    assert!(
        !f.service.processing_busy(),
        "no worker or dispatcher while idle"
    );

    // Start recording: Follow worker starts AND stays active concurrently with recording!
    record(&f.service);
    let until = Instant::now() + Duration::from_secs(10);
    while !status(&f.service).worker.running {
        assert!(
            Instant::now() < until,
            "Follow worker did not start during recording"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = drain_events(&mut events);
    let voice_pcm = vec![0.2f32; 24_000]; // 0.5 s @ 48 kHz
    for _ in 0..4 {
        f.service.studio_write_frames(0, &voice_pcm).unwrap();
        for _ in 0..6 {
            f.service.on_studio_meter_vad(-18.0, 100);
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let mut saw_following = false;
    let mut max_word = 0usize;
    let mut word_events_at_most_4hz = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && (!saw_following || max_word == 0) {
        for ev in drain_events(&mut events) {
            if let Event::StudioPrompterChanged { state } = ev {
                if state.follow_state == nv_ipc::FollowState::Following {
                    saw_following = true;
                }
                max_word = max_word.max(state.word_index);
                word_events_at_most_4hz += 1;
            }
        }
    }
    assert!(
        saw_following,
        "expected FollowState::Following from live Follow worker"
    );
    assert!(max_word > 0, "expected WordCorrected to advance word_index");
    assert!(word_events_at_most_4hz <= 20);

    // Pause -> worker shuts down immediately (even before cfg.idle = 300ms would normally expire,
    // wait_idle finishes cleanly with zero running worker or dispatcher).
    f.service.handle(Request::StudioPause {
        by: StudioCaller::User,
        reason: None,
    });
    wait_idle(&f.service);
    assert!(!status(&f.service).worker.running);

    stop_recording(&f.service);
    wait_idle(&f.service);
    assert!(!status(&f.service).worker.running);
}

#[test]
fn follow_voice_reports_lagging_on_stale_windows_and_tears_down_on_drop() {
    let stale_launcher: Launcher = Arc::new(|_spec: &LaunchSpec| {
        let (ours, theirs) = UnixStream::pair()?;
        let thread = std::thread::Builder::new()
            .name("test-lagging-worker".into())
            .spawn(move || {
                let mut r = BufReader::new(theirs.try_clone().unwrap());
                let mut w = theirs;
                let _ = nv_ipc::send(
                    &mut w,
                    &FromWorker::Ready {
                        protocol: worker::PROTOCOL,
                        backend: "cpu".into(),
                        pid: std::process::id(),
                        sandbox: "none: test".into(),
                        devices: Vec::new(),
                        gpu_note: None,
                        device: Some("CPU (2 threads)".into()),
                    },
                );
                let _ = w.flush();
                let mut line = String::new();
                while let Ok(n) = nv_ipc::read_line_limited(&mut r, &mut line, worker::MAX_LINE) {
                    if n == 0 {
                        break;
                    }
                    match serde_json::from_str::<ToWorker>(line.trim_end()) {
                        Ok(ToWorker::FollowWindow(win)) => {
                            let _ = nv_ipc::send(
                                &mut w,
                                &FromWorker::FollowWords {
                                    job: win.job,
                                    seq: win.seq,
                                    start_s: 0.0,
                                    end_s: 0.2,
                                    words: Vec::new(),
                                },
                            );
                            let _ = w.flush();
                        }
                        Ok(ToWorker::Cancel { job }) => {
                            let _ = nv_ipc::send(
                                &mut w,
                                &FromWorker::Failed {
                                    job,
                                    kind: FailKind::Cancelled,
                                    message: "cancelled".into(),
                                },
                            );
                            let _ = w.flush();
                        }
                        Ok(ToWorker::Shutdown) => break,
                        _ => {}
                    }
                }
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    });

    let f = fx_with(
        true,
        stale_launcher,
        Duration::from_secs(60),
        Duration::from_secs(20),
    );
    let mut events = sub_events(&f.service);
    f.service.handle(Request::StudioLoadScript {
        text: Some(
            "one two three four five six seven eight nine ten eleven twelve thirteen fourteen\n\
             second line has many words as well so recording stays active during lag test\n\
             third line keeps recording open"
                .into(),
        ),
        path: None,
        one_line_per_row: false,
        by: StudioCaller::User,
    });
    f.service.handle(Request::StudioPrompterSet {
        mode: Some(nv_ipc::PrompterMode::FollowVoice),
        wpm: Some(150),
        line: None,
        visible: None,
        missing_only: None,
        take: None,
        by: StudioCaller::User,
    });
    record(&f.service);
    let pcm = vec![0.2f32; 24_000];
    for _ in 0..45 {
        if f.service.studio_write_frames(0, &pcm).is_err() {
            break;
        }
        f.service.on_studio_meter_vad(-18.0, 100);
        std::thread::sleep(Duration::from_millis(10));
    }
    let until = Instant::now() + Duration::from_secs(5);
    let mut saw_lagging = false;
    while Instant::now() < until && !saw_lagging {
        for ev in drain_events(&mut events) {
            if let Event::StudioPrompterChanged { state } = ev
                && state.follow_state == nv_ipc::FollowState::Lagging
            {
                saw_lagging = true;
            }
        }
    }
    assert!(
        saw_lagging,
        "expected FollowState::Lagging when worker falls behind"
    );
    drop(f);
}

#[test]
fn follow_voice_real_model_when_nv_models_dir_is_set() {
    let Some(models_dir) = std::env::var_os("NV_MODELS_DIR").map(PathBuf::from) else {
        eprintln!("skipped: NV_MODELS_DIR is not set");
        return;
    };
    let has_model = ["whisper-tiny", "whisper-base", "whisper-small"]
        .into_iter()
        .any(|id| {
            nv_models::speech::model_by_id(id)
                .is_some_and(|m| models_dir.join(m.file_name).is_file())
        });
    if !has_model {
        eprintln!("skipped: no Whisper model in NV_MODELS_DIR");
        return;
    }
    let clip = models_dir.join("corpus/librispeech-en/000.wav");
    if !clip.is_file() {
        eprintln!("skipped: no corpus/librispeech-en/000.wav in NV_MODELS_DIR");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rec = dir.path().join("recordings");
    fs::create_dir_all(&rec).unwrap();
    let guard = GuardBuilder::new("nv-daemon-follow-real-test")
        .log(LogConfig::off())
        .start_detached();
    let service = Service::new(nv_guard::Sentinel::new(guard), None, None);
    service.configure_studio(StudioConfig {
        recordings_dir: Some(rec),
        voice_presets_dir: None,
        export_dirs_path: None,
        logind: LogindTarget::Disabled,
    });
    service.configure_processing(ProcessingConfig {
        models: Arc::new(ModelManager::new(&models_dir)),
        launcher: thread_launcher(),
        installed: true,
        fake: false,
        idle: Duration::from_secs(5),
        watchdog: Duration::from_secs(30),
        ready_timeout: Duration::from_secs(20),
        threads: 2,
    });

    let mut events = sub_events(&service);
    service.handle(Request::StudioLoadScript {
        text: Some("chapter one the boy who lived".into()),
        path: None,
        one_line_per_row: false,
        by: StudioCaller::User,
    });
    service.handle(Request::StudioPrompterSet {
        mode: Some(nv_ipc::PrompterMode::FollowVoice),
        wpm: Some(150),
        line: None,
        visible: None,
        missing_only: None,
        take: None,
        by: StudioCaller::User,
    });
    let mut reader = hound::WavReader::open(&clip).unwrap();
    let pcm: Vec<f32> = reader
        .samples::<i16>()
        .take(144_000)
        .filter_map(Result::ok)
        .map(|s| f32::from(s) / 32_768.0)
        .collect();
    record(&service);
    for chunk in pcm.chunks(24_000) {
        service.studio_write_frames(0, chunk).unwrap();
        for _ in 0..5 {
            service.on_studio_meter_vad(-18.0, 100);
        }
    }
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        let mut done = false;
        for ev in drain_events(&mut events) {
            if let Event::StudioPrompterChanged { state } = ev
                && state.follow_state != nv_ipc::FollowState::VoiceOnly
            {
                done = true;
            }
        }
        if done {
            break;
        }
    }
    stop_recording(&service);
    wait_idle(&service);
}

#[test]
fn downloads_use_a_separate_short_lived_worker_that_exits_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let rec = dir.path().join("recordings");
    let models = dir.path().join("models");
    fs::create_dir_all(&rec).unwrap();
    let guard = GuardBuilder::new("nv-daemon-download-worker-test")
        .log(LogConfig::off())
        .start_detached();
    let service = Service::new(nv_guard::Sentinel::new(guard), None, None);
    service.configure_studio(StudioConfig {
        recordings_dir: Some(rec.clone()),
        voice_presets_dir: None,
        export_dirs_path: None,
        logind: LogindTarget::Disabled,
    });

    let launches = Arc::new(AtomicU32::new(0));
    let shutdowns = Arc::new(AtomicU32::new(0));
    let specs: Arc<Mutex<Vec<LaunchSpec>>> = Arc::new(Mutex::new(Vec::new()));
    let launches_c = launches.clone();
    let shutdowns_c = shutdowns.clone();
    let specs_c = specs.clone();

    let launcher: Launcher = Arc::new(move |spec: &LaunchSpec| {
        lock(&specs_c).push(spec.clone());
        launches_c.fetch_add(1, Ordering::SeqCst);
        let shutdowns = shutdowns_c.clone();
        let download_only = spec.download_only;
        let (ours, theirs) = UnixStream::pair()?;
        let thread = std::thread::Builder::new()
            .name("test-dl-worker".into())
            .spawn(move || {
                let mut r = BufReader::new(theirs.try_clone().unwrap());
                let mut w = theirs;
                let _ = nv_ipc::send(
                    &mut w,
                    &FromWorker::Ready {
                        protocol: worker::PROTOCOL,
                        backend: "cpu".into(),
                        pid: 0,
                        sandbox: "none: test".into(),
                        devices: Vec::new(),
                        gpu_note: None,
                        device: None,
                    },
                );
                let _ = w.flush();
                let mut line = String::new();
                while let Ok(n) = nv_ipc::read_line_limited(&mut r, &mut line, worker::MAX_LINE) {
                    if n == 0 {
                        break;
                    }
                    match serde_json::from_str::<ToWorker>(line.trim_end()) {
                        Ok(ToWorker::Download(dl)) => {
                            assert!(download_only, "downloads must launch download_only worker");
                            if dl.id == "deepfilternet3" {
                                let _ = nv_ipc::send(
                                    &mut w,
                                    &FromWorker::ModelProgress {
                                        job: dl.job,
                                        bytes: 100,
                                        total: 100,
                                        bytes_per_s: 1000.0,
                                        eta_s: Some(0.0),
                                    },
                                );
                                let _ = nv_ipc::send(
                                    &mut w,
                                    &FromWorker::Done {
                                        job: dl.job,
                                        outputs: Vec::new(),
                                        backend: "cpu".into(),
                                        wall_s: 0.01,
                                        rtf: 0.0,
                                        device: None,
                                        gpu_fallback: None,
                                    },
                                );
                                let _ = w.flush();
                            } else {
                                // Hold second model open until cancelled.
                                loop {
                                    line.clear();
                                    match nv_ipc::read_line_limited(
                                        &mut r,
                                        &mut line,
                                        worker::MAX_LINE,
                                    ) {
                                        Ok(0) | Err(_) => break,
                                        Ok(_) => {
                                            if let Ok(ToWorker::Cancel { job }) =
                                                serde_json::from_str::<ToWorker>(line.trim_end())
                                            {
                                                let _ = nv_ipc::send(
                                                    &mut w,
                                                    &FromWorker::Failed {
                                                        job,
                                                        kind: FailKind::Cancelled,
                                                        message: "cancelled".into(),
                                                    },
                                                );
                                                let _ = w.flush();
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(ToWorker::Enhance(e)) => {
                            assert!(
                                !download_only,
                                "compute jobs must not launch download_only worker"
                            );
                            std::thread::sleep(Duration::from_millis(120));
                            for f in &e.files {
                                let _ = fs::copy(&f.input, &f.output);
                            }
                            let _ = nv_ipc::send(
                                &mut w,
                                &FromWorker::Done {
                                    job: e.job,
                                    outputs: e.files.iter().map(|f| f.output.clone()).collect(),
                                    backend: "cpu".into(),
                                    wall_s: 0.12,
                                    rtf: 0.1,
                                    device: None,
                                    gpu_fallback: None,
                                },
                            );
                            let _ = w.flush();
                        }
                        Ok(ToWorker::Shutdown) => {
                            shutdowns.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                        _ => {}
                    }
                    line.clear();
                }
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    });

    // Long compute idle (10 s) so any worker relying on idle timeout would stay alive for 10 s.
    service.configure_processing(ProcessingConfig {
        models: Arc::new(ModelManager::new(models)),
        launcher,
        installed: true,
        fake: true,
        idle: Duration::from_secs(10),
        watchdog: Duration::from_secs(30),
        ready_timeout: Duration::from_secs(20),
        threads: 2,
    });

    let dl_id = "deepfilternet3".to_owned();
    match service.handle(Request::ModelDownloadStart(ModelIdRequest {
        id: dl_id.clone(),
        by: StudioCaller::User,
    })) {
        Response::ModelDownload(r) => assert_eq!(r.download.state, ModelDownloadState::Running),
        other => panic!("{other:?}"),
    }

    // Wait for download to finish.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = status(&service);
        if st.downloads.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "download did not finish: {st:?}");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Download worker must shut down immediately once downloads are empty, NOT wait 10 s for idle!
    let shut_deadline = Instant::now() + Duration::from_secs(2);
    while service.processing_busy() {
        assert!(
            Instant::now() < shut_deadline,
            "download worker lingered instead of shutting down immediately"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    {
        let recorded = lock(&specs);
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].download_only);
        assert_eq!(recorded[0].idle, Duration::ZERO);
        assert_eq!(recorded[0].backend, BackendChoice::Cpu);
    }

    // Concurrent compute + download must spawn two separate workers (never reuse compute for download).
    seed_take(&rec, "t", 1);
    let compute_job_id = start(&service, enhance("t"), StudioCaller::User).unwrap();
    let _ = service.handle(Request::ModelDownloadStart(ModelIdRequest {
        id: dl_id,
        by: StudioCaller::User,
    }));
    let both_deadline = Instant::now() + Duration::from_secs(5);
    while launches.load(Ordering::SeqCst) < 3 {
        assert!(
            Instant::now() < both_deadline,
            "expected separate download worker alongside compute worker; launches={}",
            launches.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let j = wait_for(&service, &compute_job_id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    let recorded = lock(&specs).clone();
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded
            .iter()
            .any(|s| !s.download_only && s.idle == Duration::from_secs(10))
    );
    assert_eq!(recorded.iter().filter(|s| s.download_only).count(), 2);

    // Cancelling a running download still works and shuts down the download worker immediately.
    let cancel_id = "whisper-tiny".to_owned();
    let _ = service.handle(Request::ModelDownloadStart(ModelIdRequest {
        id: cancel_id.clone(),
        by: StudioCaller::User,
    }));
    let running_deadline = Instant::now() + Duration::from_secs(5);
    while status(&service).downloads.is_empty() {
        assert!(Instant::now() < running_deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    match service.handle(Request::ModelDownloadCancel(ModelIdRequest {
        id: cancel_id,
        by: StudioCaller::User,
    })) {
        Response::ModelDownload(r) => assert_eq!(r.download.state, ModelDownloadState::Running),
        other => panic!("{other:?}"),
    }
    let cancel_deadline = Instant::now() + Duration::from_secs(5);
    while !status(&service).downloads.is_empty() {
        assert!(Instant::now() < cancel_deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    service.stop_processing();
}

// ----- A9 findings 5–7 -------------------------------------------------------------------------

fn seed_two_track_take(rec: &Path, id: &str) -> PathBuf {
    let dir = rec.join(id);
    let mut t = Take::create(TakeOptions::new(
        dir.clone(),
        id,
        48_000,
        CivilTime {
            year: 2026,
            month: 12,
            day: 14,
            hour: 10,
            minute: 0,
            second: 0,
        },
        vec![
            TrackSpec {
                name: "Host".into(),
                file_name: "01 Host.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 1,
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
    let silence = vec![0.05f32; 4_800];
    t.write(0, &silence).unwrap();
    t.write(1, &silence).unwrap();
    t.set_stopped("2026-12-14T10:00:01", None);
    t.finish().unwrap();
    dir
}

#[test]
fn multi_track_enhance_job_transitions_to_failed_and_rolls_back_on_partial_commit() {
    // Worker creates only track 1 in scratch so track 2's rename fails during commit.
    let partial_launcher: Launcher = Arc::new(|spec: &LaunchSpec| {
        let (ours, theirs) = UnixStream::pair()?;
        let idle = spec.idle;
        let thread = std::thread::Builder::new()
            .name("test-partial-commit-worker".into())
            .spawn(move || {
                let _ = theirs.set_read_timeout(Some(idle));
                let mut r = BufReader::new(theirs.try_clone().unwrap());
                let mut w = theirs;
                let _ = nv_ipc::send(
                    &mut w,
                    &FromWorker::Ready {
                        protocol: worker::PROTOCOL,
                        backend: "cpu".into(),
                        pid: std::process::id(),
                        sandbox: "none".into(),
                        devices: Vec::new(),
                        gpu_note: None,
                        device: Some("CPU (2 threads)".into()),
                    },
                );
                let _ = w.flush();
                let mut line = String::new();
                while let Ok(n) = nv_ipc::read_line_limited(&mut r, &mut line, worker::MAX_LINE) {
                    if n == 0 {
                        break;
                    }
                    match serde_json::from_str::<ToWorker>(line.trim_end()) {
                        Ok(ToWorker::Enhance(e)) => {
                            let first_out = e.files[0].output.clone();
                            fs::write(&first_out, b"enhanced-track-1").unwrap();
                            let _ = nv_ipc::send(
                                &mut w,
                                &FromWorker::Done {
                                    job: e.job,
                                    outputs: vec![first_out],
                                    backend: "cpu".into(),
                                    wall_s: 0.01,
                                    rtf: 0.1,
                                    device: Some("CPU (2 threads)".into()),
                                    gpu_fallback: None,
                                },
                            );
                            let _ = w.flush();
                        }
                        Ok(ToWorker::Shutdown) => break,
                        _ => {}
                    }
                }
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    });
    let f = fx_with(
        true,
        partial_launcher,
        Duration::from_secs(60),
        Duration::from_secs(20),
    );
    let take = seed_two_track_take(&f.rec, "multi");
    let id = start(&f.service, enhance("multi"), StudioCaller::User).unwrap();
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Failed, "{j:?}");
    let err = j.error.as_deref().expect("error message");
    assert!(
        err.contains("could not be stored"),
        "expected clear commit error message, got: {err}"
    );
    assert!(
        !take.join("enhanced/01 Host.enhanced.wav").exists(),
        "track 1 must be rolled back from enhanced/"
    );
    assert!(
        !take.join("enhanced").exists(),
        "empty enhanced/ directory created by failed commit should be removed"
    );
    assert!(
        !take.join(VERSIONS_FILE).exists(),
        "versions.toml must remain absent"
    );
    assert!(!f.rec.join(SCRATCH_DIR).join(&id).exists());
    wait_idle(&f.service);
}

#[test]
fn multi_track_enhance_commit_with_rename_rolls_back_tracks_backups_and_save_failures() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("recordings");
    let take_dir = root.join("take-1");
    let scratch = root.join(SCRATCH_DIR).join("job-1");
    fs::create_dir_all(&take_dir).unwrap();
    fs::create_dir_all(&scratch).unwrap();

    let s1 = scratch.join("01 Host.wav");
    let s2 = scratch.join("02 Guest.wav");
    fs::write(&s1, b"new-host-audio").unwrap();
    fs::write(&s2, b"new-guest-audio").unwrap();

    let plan = Plan {
        take_dir: take_dir.clone(),
        root: root.clone(),
        tracks: vec!["01 Host.wav".into(), "02 Guest.wav".into()],
        preview: None,
        model: PlanModel::Enhance(EnhanceModel::Fake),
        language: "auto".into(),
        auto_model: false,
    };
    let status = ProcessingJobStatus {
        id: "job-1".into(),
        kind: ProcessingKind::Enhance,
        take: "take-1".into(),
        tracks: plan.tracks.clone(),
        model: FAKE_MODEL.into(),
        by: StudioCaller::User,
        state: ProcessingState::Running,
        progress: 1.0,
        done_s: 1.0,
        total_s: 1.0,
        eta_s: None,
        backend: Some("cpu".into()),
        device: None,
        preview: false,
        strength: Some(0.8),
        outputs: Vec::new(),
        version: None,
        lufs_pair: None,
        versions: None,
        error: None,
        note: None,
    };

    // 1) Simulated rename failure on track 2 when no prior enhanced files existed.
    let mut calls = 0usize;
    let err = commit_with_rename(
        &plan,
        &status,
        &scratch,
        &[s1.clone(), s2.clone()],
        |a, b| {
            calls += 1;
            if calls == 2 {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated rename failure on track 2",
                ))
            } else {
                fs::rename(a, b)
            }
        },
    )
    .err()
    .expect("track 2 failure must fail commit");
    assert!(
        err.to_string().contains("simulated rename failure"),
        "{err}"
    );
    assert!(!take_dir.join("enhanced").exists());
    assert!(!take_dir.join(VERSIONS_FILE).exists());
    assert_eq!(fs::read(&s1).unwrap(), b"new-host-audio");
    assert_eq!(fs::read(&s2).unwrap(), b"new-guest-audio");

    // 2) Re-enhance when prior enhanced track 1 & versions.toml already exist: failure on track 2
    // restores prior enhanced track 1 and leaves versions.toml untouched.
    let enh_dir = take_dir.join(ENHANCED_DIR);
    fs::create_dir_all(&enh_dir).unwrap();
    let d1 = enh_dir.join("01 Host.enhanced.wav");
    fs::write(&d1, b"old-host-audio").unwrap();
    let mut prior_versions = VersionsFile {
        schema: 1,
        tracks: Vec::new(),
    };
    prior_versions.set(
        "01 Host.wav",
        VersionEntry {
            id: ENHANCED_VERSION.into(),
            file: "enhanced/01 Host.enhanced.wav".into(),
            model: "deepfilternet3".into(),
            strength: 0.5,
            by: "you".into(),
            created_unix: 100,
            voice_fx: None,
        },
    );
    prior_versions.save(&take_dir).unwrap();
    let prior_toml = fs::read(take_dir.join(VERSIONS_FILE)).unwrap();

    let mut calls = 0usize;
    let err = commit_with_rename(
        &plan,
        &status,
        &scratch,
        &[s1.clone(), s2.clone()],
        |a, b| {
            calls += 1;
            if calls == 2 {
                Err(io::Error::other("simulated track 2 failure"))
            } else {
                fs::rename(a, b)
            }
        },
    )
    .err()
    .expect("track 2 failure must roll back");
    assert!(err.to_string().contains("simulated track 2"), "{err}");
    assert_eq!(fs::read(&d1).unwrap(), b"old-host-audio");
    assert!(!enh_dir.join("02 Guest.enhanced.wav").exists());
    assert!(!enh_dir.join(".01 Host.enhanced.wav.rollback-bak").exists());
    assert_eq!(fs::read(take_dir.join(VERSIONS_FILE)).unwrap(), prior_toml);
    assert_eq!(fs::read(&s1).unwrap(), b"new-host-audio");

    // 3) Failure in VersionsFile::save rolls back both moved tracks and restores track 1 backup.
    fs::remove_file(take_dir.join(VERSIONS_FILE)).unwrap();
    fs::create_dir_all(take_dir.join(VERSIONS_FILE)).unwrap();
    let err = commit_with_rename(
        &plan,
        &status,
        &scratch,
        &[s1.clone(), s2.clone()],
        |a, b| fs::rename(a, b),
    )
    .err()
    .expect("save failure must roll back");
    let _ = err;
    assert_eq!(fs::read(&d1).unwrap(), b"old-host-audio");
    assert!(!enh_dir.join("02 Guest.enhanced.wav").exists());
    assert_eq!(fs::read(&s1).unwrap(), b"new-host-audio");
    assert_eq!(fs::read(&s2).unwrap(), b"new-guest-audio");
}

fn seed_verified_speech_models(dir: &Path, ids: &[&str]) {
    fs::create_dir_all(dir).unwrap();
    let mgr = ModelManager::new(dir);
    for id in ids {
        let info = mgr.find(id).expect("known speech model id");
        let path = dir.join(info.file_name());
        let file = fs::File::create(&path).unwrap();
        file.set_len(info.bytes()).unwrap();
        drop(file);
        let meta = fs::metadata(&path).unwrap();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let stamp = dir.join(format!("{}.verified", info.file_name()));
        fs::write(
            &stamp,
            format!("{}\n{}\n{mtime}\n", info.sha256(), info.bytes()),
        )
        .unwrap();
        assert_eq!(
            mgr.verified_path(id).unwrap().as_deref(),
            Some(path.as_path())
        );
    }
}

fn follow_model_capture_launcher(captured: Arc<Mutex<Vec<SpeechModel>>>) -> Launcher {
    Arc::new(move |spec: &LaunchSpec| {
        let (ours, theirs) = UnixStream::pair()?;
        let idle = spec.idle;
        let captured = captured.clone();
        let thread = std::thread::Builder::new()
            .name("test-follow-model-worker".into())
            .spawn(move || {
                let _ = theirs.set_read_timeout(Some(idle));
                let mut r = BufReader::new(theirs.try_clone().unwrap());
                let mut w = theirs;
                let _ = nv_ipc::send(
                    &mut w,
                    &FromWorker::Ready {
                        protocol: worker::PROTOCOL,
                        backend: "cpu".into(),
                        pid: std::process::id(),
                        sandbox: "none".into(),
                        devices: Vec::new(),
                        gpu_note: None,
                        device: Some("CPU (2 threads)".into()),
                    },
                );
                let _ = w.flush();
                let mut line = String::new();
                while let Ok(n) = nv_ipc::read_line_limited(&mut r, &mut line, worker::MAX_LINE) {
                    if n == 0 {
                        break;
                    }
                    match serde_json::from_str::<ToWorker>(line.trim_end()) {
                        Ok(ToWorker::Follow(f)) => {
                            lock(&captured).push(f.model);
                        }
                        Ok(ToWorker::Cancel { job }) => {
                            let _ = nv_ipc::send(
                                &mut w,
                                &FromWorker::Failed {
                                    job,
                                    kind: FailKind::Cancelled,
                                    message: "cancelled".into(),
                                },
                            );
                            let _ = w.flush();
                        }
                        Ok(ToWorker::Shutdown) => break,
                        _ => {}
                    }
                }
            })?;
        Ok(WorkerConn {
            stream: ours,
            child: None,
            thread: Some(thread),
        })
    })
}

fn follow_wanted_model_id(svc: &Service) -> Option<String> {
    lock(&svc.processing().state)
        .follow_wanted
        .as_ref()
        .map(|spec| match &spec.job.model {
            SpeechModel::Whisper { id, .. } => id.clone(),
            SpeechModel::Fake => FAKE_MODEL.into(),
        })
}

#[test]
fn follow_voice_prefers_nb_whisper_for_norwegian_and_auto_norwegian_script() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let f = fx_with(
        false,
        follow_model_capture_launcher(seen.clone()),
        Duration::from_secs(60),
        Duration::from_secs(20),
    );
    let models_dir = f.service.processing_config().models.dir().to_path_buf();
    seed_verified_speech_models(
        &models_dir,
        &[
            "nb-whisper-base",
            "nb-whisper-tiny",
            "whisper-base",
            "whisper-tiny",
        ],
    );

    // Explicit Norwegian codes ("nb", "nn", "no") must all pick nb-whisper-*.
    for code in ["nb", "nn", "no"] {
        f.service.set_follow_active(true, code);
        let picked = follow_wanted_model_id(&f.service).expect("model selected");
        assert!(
            picked.starts_with("nb-whisper-"),
            "expected nb-whisper-* for language {code:?}, got {picked}"
        );
    }

    // Explicit English must pick whisper-*.
    f.service.set_follow_active(true, "en");
    let picked_en = follow_wanted_model_id(&f.service).expect("en model selected");
    assert!(
        picked_en.starts_with("whisper-"),
        "expected whisper-* for language \"en\", got {picked_en}"
    );
    let _ = f.service.set_follow_active(false, "en");
    wait_idle(&f.service);
    lock(&seen).clear();

    // End-to-end with FollowVoice + "auto" + Norwegian script text -> picks nb-whisper-*.
    f.service.handle(Request::StudioLoadScript {
        text: Some("Først snakker vi norsk i mikrofonen og tar opp en prøve.".into()),
        path: None,
        one_line_per_row: false,
        by: StudioCaller::User,
    });
    f.service.handle(Request::StudioPrompterSet {
        mode: Some(nv_ipc::PrompterMode::FollowVoice),
        wpm: Some(150),
        line: None,
        visible: Some(true),
        missing_only: None,
        take: None,
        by: StudioCaller::User,
    });
    record(&f.service);
    let until = Instant::now() + Duration::from_secs(10);
    while lock(&seen).is_empty() {
        assert!(Instant::now() < until, "Follow job was not launched");
        std::thread::sleep(Duration::from_millis(20));
    }
    let first_model = match lock(&seen).first().cloned().unwrap() {
        SpeechModel::Whisper { id, .. } => id,
        SpeechModel::Fake => FAKE_MODEL.into(),
    };
    assert!(
        first_model.starts_with("nb-whisper-"),
        "expected nb-whisper-* for auto + Norwegian script, got {first_model}"
    );
    stop_recording(&f.service);
    wait_idle(&f.service);
    lock(&seen).clear();

    // English script with "auto" -> picks whisper-*.
    f.service.handle(Request::StudioLoadScript {
        text: Some("Hello everyone, today we are recording in the studio.".into()),
        path: None,
        one_line_per_row: false,
        by: StudioCaller::User,
    });
    record(&f.service);
    let until = Instant::now() + Duration::from_secs(10);
    while lock(&seen).is_empty() {
        assert!(Instant::now() < until, "Follow job was not launched");
        std::thread::sleep(Duration::from_millis(20));
    }
    let second_model = match lock(&seen).first().cloned().unwrap() {
        SpeechModel::Whisper { id, .. } => id,
        SpeechModel::Fake => FAKE_MODEL.into(),
    };
    assert!(
        second_model.starts_with("whisper-"),
        "expected whisper-* for auto + English script, got {second_model}"
    );
    stop_recording(&f.service);
    wait_idle(&f.service);

    // With nb-whisper-base absent, Norwegian must still fall back to nb-whisper-tiny before
    // whisper-base.
    fs::remove_file(models_dir.join("nb-whisper-base.bin")).unwrap();
    f.service.set_follow_active(true, "nb");
    assert_eq!(
        follow_wanted_model_id(&f.service).as_deref(),
        Some("nb-whisper-tiny")
    );
    let _ = f.service.set_follow_active(false, "nb");
    wait_idle(&f.service);
}

#[test]
fn follow_voice_model_matrix_covers_cpu_cores_gpu_and_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let models_dir = dir.path().join("models");
    seed_verified_speech_models(
        &models_dir,
        &[
            "nb-whisper-base",
            "nb-whisper-tiny",
            "whisper-base",
            "whisper-tiny",
        ],
    );
    let mgr = ModelManager::new(&models_dir);
    let pick_id = |machine: Machine, lang: &str, script: Option<&str>| {
        select_follow_model_for(&mgr, &machine, u64::from(machine.vram_mb), lang, script).map(
            |(m, on_cpu, threads, dev)| {
                let id = match m {
                    SpeechModel::Whisper { id, .. } => id,
                    SpeechModel::Fake => FAKE_MODEL.into(),
                };
                (id, on_cpu, threads, dev)
            },
        )
    };
    let cpu8 = Machine {
        gpu: false,
        vram_mb: 0,
        ram_mb: 8 * 1024,
        cores: 8,
    };
    let cpu6 = Machine {
        gpu: false,
        vram_mb: 0,
        ram_mb: 8 * 1024,
        cores: 6,
    };
    let cpu4 = Machine {
        gpu: false,
        vram_mb: 0,
        ram_mb: 8 * 1024,
        cores: 4,
    };
    let gpu4g = Machine {
        gpu: true,
        vram_mb: 4_000,
        ram_mb: 8 * 1024,
        cores: 8,
    };

    // 8+ cores: Norwegian / auto+Norwegian script pick nb-whisper-base; English picks whisper-base.
    assert_eq!(
        pick_id(cpu8, "nb", None),
        Some(("nb-whisper-base".into(), true, 2, JobDevice::Cpu))
    );
    assert_eq!(
        pick_id(
            cpu8,
            "auto",
            Some("Hei alle sammen og velkommen til sending")
        ),
        Some(("nb-whisper-base".into(), true, 2, JobDevice::Cpu))
    );
    assert_eq!(
        pick_id(cpu8, "en", Some("Først snakker vi norsk.")),
        Some(("whisper-base".into(), true, 2, JobDevice::Cpu))
    );
    assert_eq!(
        pick_id(cpu8, "auto", Some("Hello everyone, welcome back.")),
        Some(("whisper-base".into(), true, 2, JobDevice::Cpu))
    );

    // 6-7 cores: D17.32 #11 prefers tiny over base.
    assert_eq!(
        pick_id(cpu6, "nn", None),
        Some(("nb-whisper-tiny".into(), true, 2, JobDevice::Cpu))
    );
    assert_eq!(
        pick_id(cpu6, "en", None),
        Some(("whisper-tiny".into(), true, 2, JobDevice::Cpu))
    );

    // Below 6 cores without GPU: no speech model (VAD-only fallback).
    assert_eq!(pick_id(cpu4, "nb", None), None);

    // GPU when *-small is not installed falls back to nb-whisper-base for Norwegian before
    // whisper-base.
    assert_eq!(
        pick_id(gpu4g, "no", None),
        Some(("nb-whisper-base".into(), true, 2, JobDevice::Cpu))
    );
    assert_eq!(
        pick_id(gpu4g, "en", None),
        Some(("whisper-base".into(), true, 2, JobDevice::Cpu))
    );

    // Removing all nb-whisper-* models falls back cleanly to whisper-*.
    fs::remove_file(models_dir.join("nb-whisper-base.bin")).unwrap();
    fs::remove_file(models_dir.join("nb-whisper-tiny.bin")).unwrap();
    assert_eq!(
        pick_id(cpu8, "nb", None),
        Some(("whisper-base".into(), true, 2, JobDevice::Cpu))
    );
}

#[test]
fn listen_enhanced_streams_to_scratch_pauses_on_record_refuses_agent_and_keeps_on_explicit_save() {
    let f = fx_engine(
        true,
        thread_launcher(),
        Duration::from_secs(60),
        Duration::from_secs(20),
        false,
        fake_engine(),
    );
    let take_dir = seed_take(&f.rec, "listen-take", 5);
    let orig_wav = fs::read(take_dir.join("Mix.wav")).unwrap();
    let orig_toml = fs::read(take_dir.join("take.toml")).unwrap();

    // 1. Assistant cannot toggle ListenEnhanced (zero assistant power).
    let agent_err = start(
        &f.service,
        ProcessingJobSpec::ListenEnhanced {
            take: "listen-take".into(),
            enabled: true,
            strength: Some(0.75),
        },
        StudioCaller::Agent,
    )
    .unwrap_err();
    assert!(
        agent_err.to_lowercase().contains("assistant"),
        "{agent_err}"
    );

    // 2. User enables ListenEnhanced: status flips on, nothing written into take_dir.
    let _ = start(
        &f.service,
        ProcessingJobSpec::ListenEnhanced {
            take: "listen-take".into(),
            enabled: true,
            strength: Some(0.75),
        },
        StudioCaller::User,
    )
    .unwrap();
    let st_on = status(&f.service);
    assert!(st_on.listen_enhanced);
    assert_eq!(st_on.listen_enhanced_take.as_deref(), Some("listen-take"));
    assert!((st_on.listen_enhanced_strength.unwrap() - 0.75).abs() < 1e-4);
    assert!(!take_dir.join("versions.toml").exists());
    assert!(!take_dir.join("enhanced").exists());

    // 3. Start playback -> daemon schedules lookahead chunks in .nv-processing/listen/ ONLY.
    match f.service.handle(Request::StudioPlay {
        take: "listen-take".into(),
        from_frame: Some(0),
        to_frame: Some(240_000),
        speed: None,
        raw: false,
    }) {
        Response::PlaybackState { state } => assert_eq!(state.state, PlaybackStatus::Playing),
        other => panic!("expected PlaybackState, got {other:?}"),
    }

    let listen_root = f
        .rec
        .join(nv_ipc::worker::SCRATCH_DIR)
        .join(nv_ipc::worker::LISTEN_DIR);
    let chunk0 = listen_root.join("listen-take/chunks/c0_t0.wav");
    let until = Instant::now() + Duration::from_secs(10);
    while !chunk0.is_file() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        chunk0.is_file(),
        "expected lookahead chunk written to scratch at {}",
        chunk0.display()
    );
    // Original take still completely untouched.
    assert!(!take_dir.join("versions.toml").exists());
    assert!(!take_dir.join("enhanced").exists());
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_wav);
    assert_eq!(fs::read(take_dir.join("take.toml")).unwrap(), orig_toml);

    // 4. D17.32: starting recording pauses/stops ListenEnhanced contention immediately & cleans temp.
    let _ = f.service.handle(Request::StudioPlayStop);
    let until_clean = Instant::now() + Duration::from_secs(5);
    while listen_root.join("listen-take").exists() && Instant::now() < until_clean {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !listen_root.join("listen-take").exists(),
        ".nv-processing/listen/listen-take must be deleted on stop"
    );

    record(&f.service);
    let rec_start = Instant::now();
    while f.service.processing_busy() && rec_start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !f.service.processing_busy(),
        "worker must stay stopped/idle while recording (D17.32)"
    );
    stop_recording(&f.service);
    f.service.remove_all();

    // Turn ListenEnhanced Off and confirm full cleanup + zero idle worker.
    let _ = start(
        &f.service,
        ProcessingJobSpec::ListenEnhanced {
            take: "listen-take".into(),
            enabled: false,
            strength: None,
        },
        StudioCaller::User,
    )
    .unwrap();
    let st_off = status(&f.service);
    assert!(!st_off.listen_enhanced);
    wait_idle(&f.service);
    let leftovers: Vec<_> = fs::read_dir(&listen_root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect();
    assert!(
        leftovers.is_empty(),
        "expected zero .nv-processing/listen leftovers, found {leftovers:?}"
    );

    // 5. Explicit "Keep enhanced version" runs regular non-destructive Enhance leaving originals intact.
    let keep_id = start(&f.service, enhance("listen-take"), StudioCaller::User).unwrap();
    let done = wait_for(&f.service, &keep_id, |j| {
        j.state == ProcessingState::Completed
    });
    assert_eq!(done.version.as_deref(), Some("enhanced"));
    assert!(take_dir.join("versions.toml").is_file());
    assert!(take_dir.join("enhanced/Mix.enhanced.wav").is_file());
    assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_wav);
    assert_eq!(fs::read(take_dir.join("take.toml")).unwrap(), orig_toml);
    wait_idle(&f.service);
}
