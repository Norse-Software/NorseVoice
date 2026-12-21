//! The worker over a socketpair, in this process: protocol, fake jobs, cancel, idle exit and a
//! model download from a server on 127.0.0.1 (never a real address).

use nv_ipc::StudioCaller;
use nv_ipc::worker::{
    BackendChoice, DownloadJob, EnhanceFile, EnhanceJob, EnhanceModel, FailKind, FromWorker,
    GpuDevice, GpuProbe, JobDevice, PROTOCOL, PreviewRange, SpeechModel, ToWorker, TranscribeJob,
};
use nv_models::ModelManager;
use nv_models::test_server::Server;
use nv_worker::gpu::{FakeGpu, Gpu};
use nv_worker::{WorkerConfig, serve, serve_with_gpu};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct Peer {
    w: UnixStream,
    r: BufReader<UnixStream>,
    worker: Option<JoinHandle<std::io::Result<()>>>,
}

impl Peer {
    fn start(models: ModelManager, idle: Duration, fake: bool) -> Peer {
        Self::start_mode(models, idle, fake, false)
    }

    fn start_download_only(models: ModelManager, idle: Duration, fake: bool) -> Peer {
        Self::start_mode(models, idle, fake, true)
    }

    fn start_mode(models: ModelManager, idle: Duration, fake: bool, download_only: bool) -> Peer {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let cfg = WorkerConfig {
            models: Arc::new(models),
            idle,
            fake,
            sandbox_jobs: false,
            download_only,
            sandbox_status: "none: in-process test".into(),
        };
        let worker = std::thread::spawn(move || serve(theirs, cfg));
        ours.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        Peer {
            w: ours.try_clone().unwrap(),
            r: BufReader::new(ours),
            worker: Some(worker),
        }
    }

    fn send(&mut self, m: &ToWorker) {
        let mut line = serde_json::to_string(m).unwrap();
        line.push('\n');
        self.w.write_all(line.as_bytes()).unwrap();
    }

    fn recv(&mut self) -> Option<FromWorker> {
        let mut line = String::new();
        match self.r.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(&line).expect("a worker message")),
        }
    }

    /// Messages until the job's last one; returns the progress messages and the last.
    fn until_end(&mut self, job: u64) -> (Vec<FromWorker>, FromWorker) {
        let mut progress = Vec::new();
        loop {
            let m = self.recv().expect("the worker hung up");
            match &m {
                FromWorker::Done { job: j, .. } | FromWorker::Failed { job: j, .. }
                    if *j == job =>
                {
                    return (progress, m);
                }
                _ => progress.push(m),
            }
        }
    }

    fn join(&mut self) -> std::io::Result<()> {
        self.worker.take().unwrap().join().unwrap()
    }
}

fn ready(p: &mut Peer) {
    match p.recv() {
        Some(FromWorker::Ready {
            protocol, backend, ..
        }) => {
            assert_eq!(protocol, PROTOCOL);
            assert_eq!(backend, "cpu");
        }
        other => panic!("expected ready, got {other:?}"),
    }
}

fn write_wav(path: &Path, secs: u32, channels: u16) {
    let spec = hound::WavSpec {
        channels,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    let mut seed = 1u32;
    for i in 0..secs * 48_000 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = (seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
        let tone = 0.3 * (i as f32 * 0.03).sin();
        for _ in 0..channels {
            w.write_sample(tone + 0.02 * noise).unwrap();
        }
    }
    w.finalize().unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    take: PathBuf,
    scratch: PathBuf,
    models: PathBuf,
}

fn fixture(secs: u32) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let take = dir.path().join("rec/take-1");
    let scratch = dir.path().join("rec/.nv-processing/job-1");
    let models = dir.path().join("models");
    for d in [&take, &scratch, &models] {
        std::fs::create_dir_all(d).unwrap();
    }
    write_wav(&take.join("Mix.wav"), secs, 2);
    Fixture {
        _dir: dir,
        take,
        scratch,
        models,
    }
}

fn enhance_job(f: &Fixture, job: u64, model: EnhanceModel) -> EnhanceJob {
    EnhanceJob {
        job,
        take_dir: f.take.clone(),
        scratch: f.scratch.clone(),
        files: vec![EnhanceFile {
            input: f.take.join("Mix.wav"),
            output: f.scratch.join("Mix.wav"),
        }],
        model,
        preview: None,
        threads: 2,
        resume: false,
    }
}

#[test]
fn a_fake_enhance_job_writes_a_full_length_copy_and_leaves_the_original_alone() {
    let f = fixture(4);
    let original = std::fs::read(f.take.join("Mix.wav")).unwrap();
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), true);
    ready(&mut p);
    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let (progress, end) = p.until_end(1);
    let FromWorker::Done {
        outputs, backend, ..
    } = end
    else {
        panic!("{end:?}")
    };
    assert_eq!(backend, "cpu");
    assert_eq!(outputs, vec![f.scratch.join("Mix.wav")]);
    assert!(!progress.is_empty());
    // At most 4 per second, plus the final 100 %.
    assert!(
        progress
            .iter()
            .all(|m| matches!(m, FromWorker::Progress { job: 1, .. }))
    );
    let out = hound::WavReader::open(&outputs[0]).unwrap();
    let inp = hound::WavReader::open(f.take.join("Mix.wav")).unwrap();
    assert_eq!(out.duration(), inp.duration());
    assert_eq!(out.spec().channels, 2);
    assert_eq!(std::fs::read(f.take.join("Mix.wav")).unwrap(), original);

    // A preview range comes out as long as the range.
    let mut j = enhance_job(&f, 2, EnhanceModel::Fake);
    j.files[0].output = f.scratch.join("preview.wav");
    j.preview = Some(PreviewRange {
        from_frame: 48_000,
        to_frame: 96_000,
    });
    p.send(&ToWorker::Enhance(j));
    let (_, end) = p.until_end(2);
    assert!(matches!(end, FromWorker::Done { .. }), "{end:?}");
    assert_eq!(
        hound::WavReader::open(f.scratch.join("preview.wav"))
            .unwrap()
            .duration(),
        48_000
    );
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

#[test]
fn progress_is_sent_at_most_four_times_a_second() {
    let f = fixture(60);
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), true);
    ready(&mut p);
    let started = Instant::now();
    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let (progress, end) = p.until_end(1);
    let secs = started.elapsed().as_secs_f64();
    assert!(matches!(end, FromWorker::Done { .. }), "{end:?}");
    // One at the start, one at the end, and at most 4 per second in between.
    assert!(
        progress.len() as f64 <= 4.0 * secs + 3.0,
        "{} progress messages in {secs:.2} s",
        progress.len()
    );
    drop(p.w.shutdown(std::net::Shutdown::Both));
    p.join().unwrap();
}

#[test]
fn cancel_mid_job_leaves_no_output() {
    let f = fixture(60);
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), true);
    ready(&mut p);
    p.send(&ToWorker::Enhance(enhance_job(&f, 5, EnhanceModel::Fake)));
    // Wait for the job to run, then cancel.
    match p.recv() {
        Some(FromWorker::Progress { job: 5, .. }) => {}
        other => panic!("{other:?}"),
    }
    p.send(&ToWorker::Cancel { job: 5 });
    let (_, end) = p.until_end(5);
    match end {
        FromWorker::Failed { kind, .. } => assert_eq!(kind, FailKind::Cancelled),
        other => panic!("the job was not cancelled: {other:?}"),
    }
    let left: Vec<_> = std::fs::read_dir(&f.scratch).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    // A cancel for a job that is gone is ignored.
    p.send(&ToWorker::Cancel { job: 5 });
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

#[test]
fn a_suspended_job_keeps_its_part_and_resumes() {
    let f = fixture(60);
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), true);
    ready(&mut p);
    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let _ = p.recv();
    p.send(&ToWorker::Suspend { job: 1 });
    let (_, end) = p.until_end(1);
    match end {
        FromWorker::Failed { kind, .. } => assert_eq!(kind, FailKind::Suspended),
        // A very fast machine may have finished first.
        FromWorker::Done { .. } => return,
        other => panic!("{other:?}"),
    }
    let mut j = enhance_job(&f, 2, EnhanceModel::Fake);
    j.resume = true;
    p.send(&ToWorker::Enhance(j));
    let (_, end) = p.until_end(2);
    assert!(matches!(end, FromWorker::Done { .. }), "{end:?}");
    assert_eq!(
        hound::WavReader::open(f.scratch.join("Mix.wav"))
            .unwrap()
            .duration(),
        60 * 48_000
    );
}

#[test]
fn a_fake_transcript_is_written_into_the_scratch_folder() {
    let f = fixture(5);
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), true);
    ready(&mut p);
    p.send(&ToWorker::Transcribe(TranscribeJob {
        job: 3,
        take_dir: f.take.clone(),
        scratch: f.scratch.clone(),
        input: f.take.join("Mix.wav"),
        output: f.scratch.join("transcript.json"),
        take: "take-1".into(),
        model: SpeechModel::Fake,
        language: "en".into(),
        threads: 1,
        device: JobDevice::Auto,
    }));
    let (_, end) = p.until_end(3);
    assert!(matches!(end, FromWorker::Done { .. }), "{end:?}");
    let t = nv_speech::Transcript::from_json(
        &std::fs::read_to_string(f.scratch.join("transcript.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(t.take, "take-1");
    assert_eq!(t.track, "Mix.wav");
    assert!(t.words.len() >= 6, "{} words", t.words.len());
    assert!(!f.take.join("transcript.json").exists());
}

#[test]
fn fake_models_are_refused_without_the_fake_flag_and_paths_must_stay_inside() {
    let f = fixture(1);
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), false);
    ready(&mut p);
    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let (_, end) = p.until_end(1);
    assert!(
        matches!(
            end,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "{end:?}"
    );
    let mut j = enhance_job(&f, 2, EnhanceModel::Fake);
    j.files[0].output = f.take.join("Mix.enhanced.wav");
    p.send(&ToWorker::Enhance(j));
    let (_, end) = p.until_end(2);
    assert!(matches!(end, FromWorker::Failed { .. }), "{end:?}");
    assert!(!f.take.join("Mix.enhanced.wav").exists());
    // A line that is not a request is answered, and the worker goes on.
    p.w.write_all(b"{\"op\":\"format-disk\"}\n").unwrap();
    assert!(matches!(
        p.recv(),
        Some(FromWorker::Failed {
            job: 0,
            kind: FailKind::Invalid,
            ..
        })
    ));
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

#[test]
fn the_worker_exits_after_the_idle_time_and_when_the_service_hangs_up() {
    let f = fixture(1);
    let mut p = Peer::start(
        ModelManager::new(&f.models),
        Duration::from_millis(300),
        true,
    );
    ready(&mut p);
    let started = Instant::now();
    // The worker closes its end: the read sees the end of the stream.
    assert!(p.recv().is_none());
    assert!(started.elapsed() < Duration::from_secs(10));
    p.join().unwrap();

    // The idle time counts from the end of the last job.
    let mut p = Peer::start(
        ModelManager::new(&f.models),
        Duration::from_millis(500),
        true,
    );
    ready(&mut p);
    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let (_, end) = p.until_end(1);
    assert!(matches!(end, FromWorker::Done { .. }));
    let after_job = Instant::now();
    assert!(p.recv().is_none());
    assert!(after_job.elapsed() >= Duration::from_millis(400));
    p.join().unwrap();

    // The service hangs up.
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(60), true);
    ready(&mut p);
    p.w.shutdown(std::net::Shutdown::Both).unwrap();
    let started = Instant::now();
    p.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_download_by_id_comes_from_the_list_and_is_checked() {
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let sum = nv_enhance::sha256_hex(&data);
    let server = Server::start(data.clone());
    let f = fixture(1);
    let entry = nv_models::test_entry(
        "test-model",
        "test-model.bin",
        server.url("/test-model.bin"),
        Box::leak(sum.into_boxed_str()),
        data.len() as u64,
    );
    let models = ModelManager::for_tests(&f.models, vec![entry]);
    let mut p = Peer::start_download_only(models, Duration::from_secs(30), false);
    ready(&mut p);
    p.send(&ToWorker::Download(DownloadJob {
        job: 9,
        id: "test-model".into(),
        by: StudioCaller::Agent,
    }));
    let (progress, end) = p.until_end(9);
    let FromWorker::Done { outputs, .. } = end else {
        panic!("{end:?}")
    };
    assert_eq!(std::fs::read(&outputs[0]).unwrap(), data);
    assert!(
        progress
            .iter()
            .any(|m| matches!(m, FromWorker::ModelProgress { job: 9, .. }))
    );
    // An id that is not on the list is refused without a connection.
    let hits = server.hits();
    p.send(&ToWorker::Download(DownloadJob {
        job: 10,
        id: "whatever-i-like".into(),
        by: StudioCaller::Agent,
    }));
    let (_, end) = p.until_end(10);
    assert!(
        matches!(
            end,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "{end:?}"
    );
    assert_eq!(server.hits(), hits);
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

/// The real program over a socketpair: sandboxed, and a job still works inside the sandbox.
#[test]
fn the_program_runs_sandboxed_on_a_socketpair() {
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};
    let f = fixture(2);
    let recordings = f.take.parent().unwrap().to_path_buf();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let theirs_out = theirs.try_clone().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_norse-voice-enhance"))
        .arg("--recordings")
        .arg(&recordings)
        .arg("--models")
        .arg(&f.models)
        .arg("--parent")
        .arg(std::process::id().to_string())
        .arg("--idle-secs")
        .arg("30")
        .arg("--fake")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(OwnedFd::from(theirs_out)))
        .spawn()
        .unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut p = Peer {
        w: ours.try_clone().unwrap(),
        r: BufReader::new(ours),
        worker: None,
    };
    let sandbox = match p.recv() {
        Some(FromWorker::Ready { sandbox, pid, .. }) => {
            assert_eq!(pid, child.id());
            sandbox
        }
        other => panic!("{other:?}"),
    };
    eprintln!("sandbox: {sandbox}");
    if std::fs::read_to_string("/sys/kernel/security/lsm").is_ok_and(|l| l.contains("landlock")) {
        assert!(sandbox.starts_with("landlock"), "{sandbox}");
    }
    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let (_, end) = p.until_end(1);
    assert!(matches!(end, FromWorker::Done { .. }), "{end:?}");
    p.send(&ToWorker::Shutdown);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}");
}

/// The job layer of the sandbox, on a thread of its own (Landlock restricts only that thread):
/// the take is read-only, only the scratch folder is writable, other folders are closed, and no
/// TCP connection can be made.
#[test]
fn the_job_sandbox_allows_only_the_scratch_folder_and_no_network() {
    use nv_worker::sandbox::{Net, Policy, apply};
    if !std::fs::read_to_string("/sys/kernel/security/lsm").is_ok_and(|l| l.contains("landlock")) {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    let f = fixture(1);
    let other = f.models.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("secret.txt"), b"x").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (take, scratch) = (f.take.clone(), f.scratch.clone());
    let (status, tcp_refused) = std::thread::spawn(move || {
        let status = apply(&Policy {
            read: vec![take.clone()],
            write: vec![scratch.clone()],
            gpu: Vec::new(),
            net: Net::Nothing,
        });
        assert!(std::fs::read(take.join("Mix.wav")).is_ok());
        assert!(std::fs::write(take.join("evil.wav"), b"x").is_err());
        assert!(std::fs::write(scratch.join("ok.wav"), b"x").is_ok());
        assert!(std::fs::read(other.join("secret.txt")).is_err());
        let tcp = std::net::TcpStream::connect(addr);
        (status, tcp.is_err())
    })
    .join()
    .unwrap();
    eprintln!("sandbox: {status}");
    assert!(status.starts_with("landlock"), "{status}");
    if status == "landlock" {
        assert!(tcp_refused, "a TCP connection was allowed");
    }
    assert!(!f.take.join("evil.wav").exists());
}

// ----- GPU (phase T4) ----------------------------------------------------------------------------

fn landlock_here() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm").is_ok_and(|l| l.contains("landlock"))
}

/// The job layer of a GPU job opens the GPU's device nodes and nothing more: the take stays
/// read-only, nothing can be created next to the device nodes, other folders stay closed and no
/// TCP connection can be made. The real `/dev/dri` and `/dev/nvidia*` (whatever this machine has)
/// are in the rules, plus a stand-in folder the test can look into.
#[test]
fn the_gpu_sandbox_still_blocks_writes_to_the_take_and_tcp() {
    use nv_worker::sandbox::{Net, Policy, apply};
    if !landlock_here() {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    let f = fixture(1);
    let fake_dri = f.models.parent().unwrap().join("dri");
    std::fs::create_dir_all(&fake_dri).unwrap();
    std::fs::write(fake_dri.join("renderD128"), b"").unwrap();
    let home_like = f.models.parent().unwrap().join("home");
    std::fs::create_dir_all(&home_like).unwrap();
    let mut gpu = nv_worker::gpu::device_paths();
    eprintln!("GPU device nodes here: {gpu:?}");
    gpu.push(fake_dri.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (take, scratch) = (f.take.clone(), f.scratch.clone());
    let (status, tcp_refused) = std::thread::spawn(move || {
        let status = apply(&Policy {
            read: vec![take.clone()],
            write: vec![scratch.clone()],
            gpu,
            net: Net::Nothing,
        });
        // The device node itself may be opened for writing (an ioctl needs that) ...
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(fake_dri.join("renderD128"))
                .is_ok()
        );
        // ... but nothing can be made there, the take is read-only, and the rest is closed.
        assert!(std::fs::write(fake_dri.join("new-file"), b"x").is_err());
        assert!(std::fs::create_dir(fake_dri.join("dir")).is_err());
        assert!(std::fs::read(take.join("Mix.wav")).is_ok());
        assert!(std::fs::write(take.join("evil.wav"), b"x").is_err());
        assert!(std::fs::remove_file(take.join("Mix.wav")).is_err());
        assert!(std::fs::write(home_like.join("shader-cache"), b"x").is_err());
        assert!(std::fs::write(scratch.join("ok.wav"), b"x").is_ok());
        // Nothing else in /dev becomes writable.
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .is_err()
        );
        let tcp = std::net::TcpStream::connect(addr);
        (status, tcp.is_err())
    })
    .join()
    .unwrap();
    eprintln!("sandbox: {status}");
    assert!(status.starts_with("landlock"), "{status}");
    if status == "landlock" {
        assert!(tcp_refused, "a TCP connection was allowed");
    }
    assert!(!f.take.join("evil.wav").exists());
    assert!(f.take.join("Mix.wav").exists());
}

fn fake_probe(total_mb: u64, free_mb: u64) -> GpuProbe {
    GpuProbe {
        backend: "vulkan".into(),
        devices: vec![GpuDevice {
            index: 0,
            backend: "vulkan".into(),
            name: "Test GPU".into(),
            vram_total_mb: total_mb,
            vram_free_mb: Some(free_mb),
        }],
        note: None,
    }
}

fn start_gpu(f: &Fixture, gpu: Gpu) -> Peer {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let cfg = WorkerConfig {
        models: Arc::new(ModelManager::new(&f.models)),
        idle: Duration::from_secs(30),
        fake: true,
        sandbox_jobs: false,
        download_only: false,
        sandbox_status: "none: in-process test".into(),
    };
    let worker = std::thread::spawn(move || serve_with_gpu(theirs, cfg, gpu));
    ours.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    Peer {
        w: ours.try_clone().unwrap(),
        r: BufReader::new(ours),
        worker: Some(worker),
    }
}

fn transcribe_job(f: &Fixture, job: u64, device: JobDevice) -> ToWorker {
    ToWorker::Transcribe(TranscribeJob {
        job,
        take_dir: f.take.clone(),
        scratch: f.scratch.clone(),
        input: f.take.join("Mix.wav"),
        output: f.scratch.join("transcript.json"),
        take: "take-1".into(),
        model: SpeechModel::Fake,
        language: "en".into(),
        threads: 1,
        device,
    })
}

/// What a job's end says about where it ran.
fn ran_on(end: &FromWorker) -> (String, Option<String>, Option<FailKind>) {
    match end {
        FromWorker::Done {
            backend,
            device,
            gpu_fallback,
            ..
        } => (
            backend.clone(),
            device.clone(),
            gpu_fallback.as_ref().map(|g| g.kind),
        ),
        other => panic!("expected done, got {other:?}"),
    }
}

/// No GPU: `ready` says cpu with the reason; a job runs on the CPU and reports nothing about a
/// GPU; a job that may only use the GPU is refused, not run on the CPU.
#[test]
fn without_a_gpu_jobs_run_on_the_cpu_and_gpu_only_jobs_are_refused() {
    let f = fixture(3);
    let mut p = start_gpu(&f, Gpu::cpu("no Vulkan device was found"));
    match p.recv() {
        Some(FromWorker::Ready {
            backend,
            devices,
            gpu_note,
            device,
            ..
        }) => {
            assert_eq!(backend, "cpu");
            assert!(devices.is_empty());
            assert_eq!(gpu_note.as_deref(), Some("no Vulkan device was found"));
            assert_eq!(device, None);
        }
        other => panic!("{other:?}"),
    }
    p.send(&transcribe_job(&f, 1, JobDevice::Auto));
    let (_, end) = p.until_end(1);
    let (backend, device, fallback) = ran_on(&end);
    assert_eq!(backend, "cpu");
    assert_eq!(device.as_deref(), Some("CPU (1 threads)"));
    assert_eq!(fallback, None);
    p.send(&transcribe_job(&f, 2, JobDevice::Gpu));
    let (_, end) = p.until_end(2);
    assert!(
        matches!(&end, FromWorker::Failed { kind: FailKind::GpuMemory, message, .. }
            if message.contains("no Vulkan device")),
        "{end:?}"
    );
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

/// A 16 GB GPU that is free: `ready` lists it; a transcription runs on it (also when only the
/// GPU is allowed) and says so in `done` and `transcript.json`; Enhance and a CPU-only job stay
/// on the CPU.
#[test]
fn a_free_16_gb_gpu_takes_the_transcription() {
    let f = fixture(3);
    let mut p = start_gpu(
        &f,
        Gpu::fake(fake_probe(16_384, 15_000), FakeGpu::default()),
    );
    match p.recv() {
        Some(FromWorker::Ready {
            backend,
            devices,
            device,
            ..
        }) => {
            assert_eq!(backend, "vulkan");
            assert_eq!(devices.len(), 1);
            assert_eq!(device.as_deref(), Some("GPU (Vulkan, Test GPU)"));
        }
        other => panic!("{other:?}"),
    }
    for (job, dev) in [(1, JobDevice::Auto), (2, JobDevice::Gpu)] {
        p.send(&transcribe_job(&f, job, dev));
        let (_, end) = p.until_end(job);
        let (backend, device, fallback) = ran_on(&end);
        assert_eq!(backend, "vulkan");
        assert_eq!(device.as_deref(), Some("GPU (Vulkan, Test GPU)"));
        assert_eq!(fallback, None);
        let t = nv_speech::Transcript::from_json(
            &std::fs::read_to_string(f.scratch.join("transcript.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(t.device, "vulkan");
    }
    p.send(&transcribe_job(&f, 3, JobDevice::Cpu));
    let (_, end) = p.until_end(3);
    assert_eq!(ran_on(&end).0, "cpu");
    p.send(&ToWorker::Enhance(enhance_job(&f, 4, EnhanceModel::Fake)));
    let (_, end) = p.until_end(4);
    let (backend, device, _) = ran_on(&end);
    assert_eq!(backend, "cpu", "Enhance stays on the CPU");
    assert!(device.unwrap().starts_with("CPU ("));
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

/// A GPU with 1 GB free (a game holds the rest): the model does not fit the budget, so it is
/// never loaded there. With the CPU allowed the job runs on the CPU and says why (not counted as
/// a GPU failure); with only the GPU allowed it is refused with a clear reason.
#[test]
fn a_gpu_with_1_gb_free_is_not_used_and_says_why() {
    let f = fixture(3);
    let mut p = start_gpu(&f, Gpu::fake(fake_probe(8_192, 1_000), FakeGpu::default()));
    let _ready = p.recv();
    p.send(&transcribe_job(&f, 1, JobDevice::Auto));
    let (_, end) = p.until_end(1);
    let (backend, _, fallback) = ran_on(&end);
    assert_eq!(backend, "cpu");
    assert_eq!(fallback, Some(FailKind::GpuMemory));
    let FromWorker::Done {
        gpu_fallback: Some(g),
        ..
    } = &end
    else {
        unreachable!()
    };
    assert!(g.message.contains("1000 MB free"), "{}", g.message);
    p.send(&transcribe_job(&f, 2, JobDevice::Gpu));
    let (_, end) = p.until_end(2);
    match &end {
        FromWorker::Failed {
            kind: FailKind::GpuMemory,
            message,
            ..
        } => {
            assert!(message.contains("MB of GPU memory"), "{message}");
            assert!(message.contains("other programs"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

/// A GPU whose driver fails to load the model: the job finishes on the CPU and reports a GPU
/// failure (which the service counts); a GPU-only job fails with `gpu-failed`.
#[test]
fn a_gpu_that_fails_to_load_falls_back_to_the_cpu() {
    let f = fixture(3);
    let mut p = start_gpu(
        &f,
        Gpu::fake(fake_probe(16_384, 15_000), FakeGpu { fail_init: true }),
    );
    let _ready = p.recv();
    p.send(&transcribe_job(&f, 1, JobDevice::Auto));
    let (_, end) = p.until_end(1);
    let (backend, device, fallback) = ran_on(&end);
    assert_eq!(backend, "cpu");
    assert_eq!(device.as_deref(), Some("CPU (1 threads)"));
    assert_eq!(fallback, Some(FailKind::GpuFailed));
    let t = nv_speech::Transcript::from_json(
        &std::fs::read_to_string(f.scratch.join("transcript.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(t.device, "cpu");
    p.send(&transcribe_job(&f, 2, JobDevice::Gpu));
    let (_, end) = p.until_end(2);
    assert!(
        matches!(
            end,
            FromWorker::Failed {
                kind: FailKind::GpuFailed,
                ..
            }
        ),
        "{end:?}"
    );
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

/// The real program's probe: one line of JSON. Without the `vulkan` feature it says why there is
/// no GPU; with it, `NV_GPU_REQUIRE=1` demands a device (the machine's GPU).
#[test]
fn the_program_probes_in_a_child_process() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_norse-voice-enhance"))
        .arg("--probe")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let probe: GpuProbe = serde_json::from_slice(&out.stdout).unwrap();
    eprintln!("probe: {probe:?}");
    if !nv_speech::gpu::HAS_GPU_BACKEND {
        assert_eq!(probe.backend, "cpu");
        assert!(probe.note.unwrap().contains("without Vulkan"));
        return;
    }
    if std::env::var("NV_GPU_REQUIRE").is_ok_and(|v| v == "1") {
        assert_eq!(probe.backend, "vulkan", "{probe:?}");
        let d = probe.best_device().expect("a GPU");
        assert!(!d.name.is_empty());
        assert!(d.vram_total_mb > 0);
    }
    // The worker reports the same in `ready`, with --backend cpu it probes nothing.
    let g = Gpu::probe(
        BackendChoice::Auto,
        std::path::Path::new(env!("CARGO_BIN_EXE_norse-voice-enhance")),
    );
    assert_eq!(g.probe.backend, probe.backend);
    if g.has_gpu() {
        assert!(!g.device_paths.is_empty(), "a GPU without device nodes");
    }
    assert!(!Gpu::probe(BackendChoice::Cpu, std::path::Path::new("/nonexistent")).has_gpu());
}

/// The real program on the real GPU, inside its sandbox (Landlock with the GPU device nodes):
/// only with `NV_GPU_REQUIRE=1` and `NV_MODELS_DIR` (a ggml model and `corpus/` as in nv-speech's
/// model tests), in a build with `--features vulkan`.
#[test]
fn the_sandboxed_program_transcribes_on_the_real_gpu() {
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};
    if !std::env::var("NV_GPU_REQUIRE").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set NV_GPU_REQUIRE=1 (and NV_MODELS_DIR) to use the real GPU");
        return;
    }
    let Some(models) = std::env::var_os("NV_MODELS_DIR").map(std::path::PathBuf::from) else {
        eprintln!("skipped: NV_MODELS_DIR is not set");
        return;
    };
    if !nv_speech::gpu::HAS_GPU_BACKEND {
        panic!(
            "NV_GPU_REQUIRE=1, but this build has no GPU backend (build with --features vulkan)"
        );
    }
    let (id, file) = ["whisper-base", "whisper-tiny", "whisper-small"]
        .into_iter()
        .find_map(|id| {
            let m = nv_models::speech::model_by_id(id)?;
            models
                .join(m.file_name)
                .is_file()
                .then_some((id, m.file_name))
        })
        .expect("a Whisper model in NV_MODELS_DIR");
    let clip = models.join("corpus/librispeech-en/000.wav");
    assert!(
        clip.is_file(),
        "no corpus/librispeech-en/000.wav in NV_MODELS_DIR"
    );
    // The GPU worker, and a CPU-only worker of the same build with every Vulkan driver hidden
    // (as the service starts it when Use GPU is Off): it must not crash in ggml's Vulkan setup.
    /// `--backend`, the job's device, the environment and the backend it must run on.
    type Run<'a> = (&'a str, JobDevice, &'a [(&'a str, &'a str)], &'a str);
    let runs: [Run; 2] = [
        ("auto", JobDevice::Gpu, &[], "vulkan"),
        (
            "cpu",
            JobDevice::Cpu,
            &[
                ("GGML_VK_VISIBLE_DEVICES", ""),
                ("VK_LOADER_DRIVERS_DISABLE", "*"),
            ],
            "cpu",
        ),
    ];
    for (backend_arg, job_device, env, want) in runs {
        let f = fixture(1);
        std::fs::copy(&clip, f.take.join("Mix.wav")).unwrap();
        let recordings = f.take.parent().unwrap().to_path_buf();
        let (ours, theirs) = UnixStream::pair().unwrap();
        let theirs_out = theirs.try_clone().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_norse-voice-enhance"));
        cmd.arg("--recordings")
            .arg(&recordings)
            .arg("--models")
            .arg(&models)
            .arg("--parent")
            .arg(std::process::id().to_string())
            .arg("--idle-secs")
            .arg("30")
            .arg("--backend")
            .arg(backend_arg)
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::from(OwnedFd::from(theirs_out)));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut p = Peer {
            w: ours.try_clone().unwrap(),
            r: BufReader::new(ours),
            worker: None,
        };
        let label = match p.recv() {
            Some(FromWorker::Ready {
                backend,
                sandbox,
                devices,
                device,
                gpu_note,
                ..
            }) => {
                eprintln!(
                    "ready: backend={backend} sandbox={sandbox} devices={devices:?} \
                     note={gpu_note:?}"
                );
                assert_eq!(backend, want);
                assert!(sandbox.starts_with("landlock"), "{sandbox}");
                device
            }
            other => panic!("{other:?}"),
        };
        p.send(&ToWorker::Transcribe(TranscribeJob {
            job: 1,
            take_dir: f.take.clone(),
            scratch: f.scratch.clone(),
            input: f.take.join("Mix.wav"),
            output: f.scratch.join("transcript.json"),
            take: "take-1".into(),
            model: SpeechModel::Whisper {
                path: models.join(file),
                id: id.into(),
                sha256: nv_models::find(id).expect("catalog model").sha256().into(),
            },
            language: "en".into(),
            threads: 4,
            device: job_device,
        }));
        let (_, end) = p.until_end(1);
        let device = match &end {
            FromWorker::Done {
                backend, device, ..
            } => {
                assert_eq!(backend, want);
                if want == "vulkan" {
                    assert_eq!(device, &label);
                }
                device.clone().unwrap_or_default()
            }
            other => panic!("{other:?}"),
        };
        let t = nv_speech::Transcript::from_json(
            &std::fs::read_to_string(f.scratch.join("transcript.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(t.device, want);
        assert!(!t.words.is_empty());
        eprintln!("{device}: {}", t.text());
        p.send(&ToWorker::Shutdown);
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn follow_fake_emits_words_for_speech_silence_is_empty_and_cancels_cleanly() {
    use nv_ipc::worker::{FollowJob, FollowWindow};
    let f = fixture(1);
    let mut p = Peer::start(
        ModelManager::new(f.models.clone()),
        Duration::from_secs(10),
        true,
    );
    let _ready = p.recv();

    p.send(&ToWorker::Follow(FollowJob {
        job: 42,
        model: SpeechModel::Fake,
        language: "en".into(),
        threads: 2,
        device: JobDevice::Cpu,
    }));

    // Silent window yields empty recognized words.
    p.send(&ToWorker::FollowWindow(FollowWindow {
        job: 42,
        seq: 1,
        start_s: 0.0,
        end_s: 3.0,
        initial_prompt: Some("alpha beta gamma".into()),
        samples_i16: vec![0; 48_000],
    }));
    match p.recv() {
        Some(FromWorker::FollowWords {
            job: 42,
            seq: 1,
            words,
            ..
        }) => {
            assert!(
                words.is_empty(),
                "silence must yield empty words: {words:?}"
            );
        }
        other => panic!("expected FollowWords, got {other:?}"),
    }

    // Voiced window yields prompt words timestamped near the end of the window.
    let voiced: Vec<i16> = (0..48_000)
        .map(|i| if (i / 40) % 2 == 0 { 4_000 } else { -4_000 })
        .collect();
    p.send(&ToWorker::FollowWindow(FollowWindow {
        job: 42,
        seq: 2,
        start_s: 1.0,
        end_s: 4.0,
        initial_prompt: Some("alpha beta gamma delta".into()),
        samples_i16: voiced,
    }));
    match p.recv() {
        Some(FromWorker::FollowWords {
            job: 42,
            seq: 2,
            start_s,
            end_s,
            words,
        }) => {
            assert_eq!(start_s, 1.0);
            assert_eq!(end_s, 4.0);
            let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(texts, ["alpha", "beta", "gamma"]);
            assert!(
                words
                    .iter()
                    .all(|w| w.start_s >= start_s && w.end_s <= end_s)
            );
        }
        other => panic!("expected FollowWords, got {other:?}"),
    }

    p.send(&ToWorker::Cancel { job: 42 });
    let (_, end) = p.until_end(42);
    assert!(
        matches!(
            end,
            FromWorker::Failed {
                job: 42,
                kind: FailKind::Cancelled,
                ..
            }
        ),
        "expected cancelled end for Follow, got {end:?}"
    );
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

#[test]
fn follow_sandbox_blocks_writes_to_takes_and_blocks_network() {
    let f = fixture(1);
    let take_file = f.take.join("Mix.wav");
    std::fs::write(&take_file, b"take-bytes").unwrap();
    let probe_model = f.models.join("dummy.bin");
    std::fs::write(&probe_model, b"model-bytes").unwrap();
    let scratch_out = f.scratch.join("forbidden.txt");

    // Start a real loopback listener outside the sandboxed thread to confirm TCP connects are blocked.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let models_dir = f.models.clone();
    let take_file_c = take_file.clone();
    let scratch_out_c = scratch_out.clone();
    let probe_model_c = probe_model.clone();
    let handle = std::thread::spawn(move || {
        let policy = nv_worker::sandbox::follow_policy(Some(&models_dir), &[]);
        let status = nv_worker::sandbox::apply(&policy);
        if !status.starts_with("landlock") {
            return (status, None, None, None);
        }
        let model_read = std::fs::read(&probe_model_c).ok();
        let take_write = std::fs::OpenOptions::new()
            .append(true)
            .open(&take_file_c)
            .err();
        let scratch_write = std::fs::write(&scratch_out_c, b"nope").err();
        let tcp_err = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)).err();
        (
            status,
            model_read,
            take_write,
            Some((scratch_write, tcp_err)),
        )
    });

    let (status, model_read, take_write, rest) = handle.join().unwrap();
    drop(listener);
    if !status.starts_with("landlock") {
        eprintln!("skipped Landlock enforcement assertions: {status}");
        return;
    }
    assert_eq!(model_read.as_deref(), Some(b"model-bytes".as_slice()));
    assert!(
        take_write.is_some(),
        "Follow sandbox must forbid writing to take files"
    );
    let (scratch_write, tcp_err) = rest.unwrap();
    assert!(
        scratch_write.is_some(),
        "Follow sandbox must forbid writing to scratch"
    );
    assert!(
        tcp_err.is_some(),
        "Follow sandbox must forbid network connections"
    );
}

/// Optional real-model Follow test inside the sandboxed worker binary (runs only when
/// `NV_MODELS_DIR` contains a Whisper model and `corpus/librispeech-en/000.wav`).
#[test]
fn follow_real_model_in_sandboxed_worker() {
    use nv_ipc::worker::{FollowJob, FollowWindow};
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    let Some(models) = std::env::var_os("NV_MODELS_DIR").map(PathBuf::from) else {
        eprintln!("skipped: NV_MODELS_DIR is not set");
        return;
    };
    let Some((id, file)) = ["whisper-tiny", "whisper-base", "whisper-small"]
        .into_iter()
        .find_map(|id| {
            let m = nv_models::speech::model_by_id(id)?;
            models
                .join(m.file_name)
                .is_file()
                .then_some((id, m.file_name))
        })
    else {
        eprintln!("skipped: no Whisper model in NV_MODELS_DIR");
        return;
    };
    let clip = models.join("corpus/librispeech-en/000.wav");
    if !clip.is_file() {
        eprintln!("skipped: no corpus/librispeech-en/000.wav in NV_MODELS_DIR");
        return;
    }
    let cancel = nv_speech::CancelToken::default();
    let (pcm, _) = nv_speech::read_mono_16k(&clip, &mut |_| {}, &cancel).unwrap();
    let win_len = pcm.len().min(48_000);
    let samples_i16: Vec<i16> = pcm[..win_len]
        .iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
        .collect();

    let f = fixture(1);
    let recordings = f.take.parent().unwrap().to_path_buf();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let theirs_out = theirs.try_clone().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_norse-voice-enhance"))
        .arg("--recordings")
        .arg(&recordings)
        .arg("--models")
        .arg(&models)
        .arg("--parent")
        .arg(std::process::id().to_string())
        .arg("--idle-secs")
        .arg("30")
        .arg("--backend")
        .arg("cpu")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(OwnedFd::from(theirs_out)))
        .spawn()
        .unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let mut p = Peer {
        w: ours.try_clone().unwrap(),
        r: BufReader::new(ours),
        worker: None,
    };
    match p.recv() {
        Some(FromWorker::Ready { sandbox, .. }) => {
            assert!(sandbox.starts_with("landlock"), "{sandbox}");
        }
        other => panic!("{other:?}"),
    }
    p.send(&ToWorker::Follow(FollowJob {
        job: 9,
        model: SpeechModel::Whisper {
            path: models.join(file),
            id: id.into(),
            sha256: nv_models::find(id).expect("catalog model").sha256().into(),
        },
        language: "en".into(),
        threads: 2,
        device: JobDevice::Cpu,
    }));
    p.send(&ToWorker::FollowWindow(FollowWindow {
        job: 9,
        seq: 1,
        start_s: 0.0,
        end_s: win_len as f64 / 16_000.0,
        initial_prompt: None,
        samples_i16,
    }));
    match p.recv() {
        Some(FromWorker::FollowWords {
            job: 9,
            seq: 1,
            words,
            ..
        }) => {
            assert!(
                !words.is_empty(),
                "expected recognized words from real model"
            );
        }
        other => panic!("expected FollowWords, got {other:?}"),
    }
    p.send(&ToWorker::Cancel { job: 9 });
    let (_, _) = p.until_end(9);
    p.send(&ToWorker::Shutdown);
    assert!(child.wait().unwrap().success());
}

#[test]
fn model_paths_outside_models_dir_or_with_parent_dir_are_refused() {
    let f = fixture(1);
    let outside = f.take.join("not-a-model.bin");
    std::fs::write(&outside, b"bad").unwrap();
    let traversal = f.models.join("../rec/take-1/Mix.wav");

    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), false);
    ready(&mut p);

    for (job, model) in [(1, outside.clone()), (2, traversal.clone())] {
        p.send(&ToWorker::Enhance(enhance_job(
            &f,
            job,
            EnhanceModel::Deepfilternet3 { archive: model },
        )));
        let (_, end) = p.until_end(job);
        assert!(
            matches!(
                &end,
                FromWorker::Failed {
                    kind: FailKind::Invalid,
                    message,
                    ..
                } if message.contains("not inside")
            ),
            "{end:?}"
        );
    }

    for (job, model) in [(3, outside), (4, traversal)] {
        p.send(&ToWorker::Transcribe(TranscribeJob {
            job,
            take_dir: f.take.clone(),
            scratch: f.scratch.clone(),
            input: f.take.join("Mix.wav"),
            output: f.scratch.join("transcript.json"),
            take: "take-1".into(),
            model: SpeechModel::Whisper {
                path: model,
                id: "whisper-tiny".into(),
                sha256: "0".repeat(64),
            },
            language: "en".into(),
            threads: 1,
            device: JobDevice::Cpu,
        }));
        let (_, end) = p.until_end(job);
        assert!(
            matches!(
                &end,
                FromWorker::Failed {
                    kind: FailKind::Invalid,
                    message,
                    ..
                } if message.contains("not inside")
            ),
            "{end:?}"
        );
    }

    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

#[test]
fn process_policy_blocks_all_tcp_on_main_reader_and_job_threads() {
    use nv_worker::sandbox::{Roots, apply};
    use std::io::ErrorKind;
    use std::net::{TcpListener, TcpStream};

    if !landlock_here() {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    let f = fixture(1);
    let recordings = f.take.parent().unwrap().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let port443: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let (
        status,
        main_check,
        reader_check,
        job_check,
        models_write_err,
        scratch_write_ok,
        take_write_err,
    ) = std::thread::Builder::new()
        .name("worker-main".into())
        .spawn(move || {
            let roots = Roots {
                recordings: recordings.clone(),
                models: f.models.clone(),
            };
            let status = apply(&roots.process_policy(&[]));

            let probe_tcp = move || {
                let loopback = TcpStream::connect_timeout(&addr, Duration::from_millis(250));
                let https = TcpStream::connect_timeout(&port443, Duration::from_millis(250));
                let bind = TcpListener::bind("127.0.0.1:0");
                (
                    loopback.err().map(|e| e.kind()),
                    https.err().map(|e| e.kind()),
                    bind.err().map(|e| e.kind()),
                )
            };

            let main_res = probe_tcp();
            let reader_res = std::thread::Builder::new()
                .name("nv-worker-read".into())
                .spawn(probe_tcp)
                .unwrap()
                .join()
                .unwrap();
            let job_res = std::thread::Builder::new()
                .name("nv-worker-job".into())
                .spawn(probe_tcp)
                .unwrap()
                .join()
                .unwrap();

            let models_write_err = std::fs::write(f.models.join("forbidden.bin"), b"x").err();
            let scratch_write_ok = std::fs::write(f.scratch.join("ok.wav"), b"x").is_ok();
            let take_write_err = std::fs::write(f.take.join("evil.wav"), b"x").err();
            (
                status,
                main_res,
                reader_res,
                job_res,
                models_write_err,
                scratch_write_ok,
                take_write_err,
            )
        })
        .unwrap()
        .join()
        .unwrap();
    drop(listener);

    assert!(status.starts_with("landlock"), "{status}");
    assert!(scratch_write_ok, "scratch must stay writable");
    assert!(take_write_err.is_some(), "take must be read-only");
    assert!(
        models_write_err.is_some(),
        "compute process policy must keep models read-only"
    );
    if nv_worker::sandbox::tcp_supported() {
        for (who, (loopback, https, bind)) in [
            ("main", main_check),
            ("nv-worker-read", reader_check),
            ("nv-worker-job", job_check),
        ] {
            assert_eq!(
                loopback,
                Some(ErrorKind::PermissionDenied),
                "{who} loopback TCP must be blocked by Landlock"
            );
            assert_eq!(
                https,
                Some(ErrorKind::PermissionDenied),
                "{who} port 443 TCP must be blocked by Landlock"
            );
            assert_eq!(
                bind,
                Some(ErrorKind::PermissionDenied),
                "{who} TCP bind must be blocked by Landlock"
            );
        }
    }
}

#[test]
fn download_process_policy_allows_only_port_443_and_models_write() {
    use nv_worker::sandbox::{Roots, apply, tcp_supported};
    use std::io::ErrorKind;
    use std::net::{TcpListener, TcpStream};

    if !landlock_here() {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    let f = fixture(1);
    let recordings = f.take.parent().unwrap().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let port443: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();

    let (
        status,
        main_check,
        reader_check,
        job_check,
        take_read_err,
        take_write_err,
        scratch_write_err,
        models_write_ok,
    ) = std::thread::Builder::new()
        .name("download-main".into())
        .spawn(move || {
            let roots = Roots {
                recordings: recordings.clone(),
                models: f.models.clone(),
            };
            let status = apply(&roots.download_process_policy());

            let probe_tcp = move || {
                let loopback = TcpStream::connect_timeout(&addr, Duration::from_millis(250));
                let https = TcpStream::connect_timeout(&port443, Duration::from_millis(250));
                let bind = TcpListener::bind("127.0.0.1:0");
                (
                    loopback.err().map(|e| e.kind()),
                    https.err().map(|e| e.kind()),
                    bind.err().map(|e| e.kind()),
                )
            };

            let main_res = probe_tcp();
            let reader_res = std::thread::Builder::new()
                .name("nv-worker-read".into())
                .spawn(probe_tcp)
                .unwrap()
                .join()
                .unwrap();
            let job_res = std::thread::Builder::new()
                .name("nv-worker-job".into())
                .spawn(probe_tcp)
                .unwrap()
                .join()
                .unwrap();

            let take_read_err = std::fs::read(f.take.join("Mix.wav")).err();
            let take_write_err = std::fs::write(f.take.join("evil.wav"), b"x").err();
            let scratch_write_err = std::fs::write(f.scratch.join("nope.wav"), b"x").err();
            let models_write_ok = std::fs::write(f.models.join("ok.part"), b"x").is_ok();
            (
                status,
                main_res,
                reader_res,
                job_res,
                take_read_err,
                take_write_err,
                scratch_write_err,
                models_write_ok,
            )
        })
        .unwrap()
        .join()
        .unwrap();
    drop(listener);

    assert!(status.starts_with("landlock"), "{status}");
    assert!(
        take_read_err.is_some(),
        "download policy must not read takes"
    );
    assert!(
        take_write_err.is_some(),
        "download policy must not write takes"
    );
    assert!(
        scratch_write_err.is_some(),
        "download policy must not write scratch"
    );
    assert!(models_write_ok, "download policy must allow writing models");
    if tcp_supported() {
        for (who, (loopback, https, bind)) in [
            ("main", main_check),
            ("nv-worker-read", reader_check),
            ("nv-worker-job", job_check),
        ] {
            assert_eq!(
                loopback,
                Some(ErrorKind::PermissionDenied),
                "{who} non-443 loopback TCP must be blocked by Landlock"
            );
            assert_eq!(
                bind,
                Some(ErrorKind::PermissionDenied),
                "{who} TCP bind must be blocked by Landlock"
            );
            assert_ne!(
                https,
                Some(ErrorKind::PermissionDenied),
                "{who} TCP port 443 must not be blocked by Landlock"
            );
        }
    }
}

#[test]
fn compute_worker_rejects_download_without_touching_network() {
    let data: Vec<u8> = (0..16_384u32).map(|i| (i * 5 % 251) as u8).collect();
    let sum = nv_enhance::sha256_hex(&data);
    let server = Server::start(data.clone());
    let f = fixture(1);
    let entry = nv_models::test_entry(
        "test-model",
        "test-model.bin",
        server.url("/test-model.bin"),
        Box::leak(sum.into_boxed_str()),
        data.len() as u64,
    );
    let models = ModelManager::for_tests(&f.models, vec![entry]);
    let mut p = Peer::start(models, Duration::from_secs(30), false);
    ready(&mut p);

    p.send(&ToWorker::Download(DownloadJob {
        job: 1,
        id: "test-model".into(),
        by: StudioCaller::Agent,
    }));
    let (_, end) = p.until_end(1);
    assert!(
        matches!(
            end,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "compute worker must reject Download with Invalid: {end:?}"
    );
    assert_eq!(server.hits(), 0, "compute worker must not hit network");

    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}

#[test]
fn compute_worker_binary_applies_landlock_and_rejects_download() {
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    let f = fixture(1);
    let recordings = f.take.parent().unwrap().to_path_buf();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let theirs_out = theirs.try_clone().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_norse-voice-enhance"))
        .arg("--recordings")
        .arg(&recordings)
        .arg("--models")
        .arg(&f.models)
        .arg("--parent")
        .arg(std::process::id().to_string())
        .arg("--idle-secs")
        .arg("30")
        .arg("--backend")
        .arg("cpu")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(OwnedFd::from(theirs_out)))
        .spawn()
        .unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut p = Peer {
        w: ours.try_clone().unwrap(),
        r: BufReader::new(ours),
        worker: None,
    };
    match p.recv() {
        Some(FromWorker::Ready { sandbox, .. }) => {
            if landlock_here() {
                assert!(sandbox.starts_with("landlock"), "{sandbox}");
            }
        }
        other => panic!("{other:?}"),
    }
    p.send(&ToWorker::Download(DownloadJob {
        job: 1,
        id: "whisper-tiny".into(),
        by: StudioCaller::User,
    }));
    let (_, end) = p.until_end(1);
    assert!(
        matches!(
            end,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "compute binary must refuse Download without networking: {end:?}"
    );
    p.send(&ToWorker::Shutdown);
    assert!(child.wait().unwrap().success());
}

#[test]
fn download_only_worker_binary_skips_gpu_applies_landlock_and_rejects_compute_jobs() {
    use nv_ipc::worker::FollowJob;
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    let f = fixture(1);
    let (ours, theirs) = UnixStream::pair().unwrap();
    let theirs_out = theirs.try_clone().unwrap();
    // Deliberately omit `--recordings` and pass `--backend auto`: `--download-only` skips GPU
    // probing and locks Landlock to `models` write + port 443 only.
    let mut child = Command::new(env!("CARGO_BIN_EXE_norse-voice-enhance"))
        .arg("--download-only")
        .arg("--models")
        .arg(&f.models)
        .arg("--parent")
        .arg(std::process::id().to_string())
        .arg("--idle-secs")
        .arg("0")
        .arg("--backend")
        .arg("auto")
        .arg("--fake")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(OwnedFd::from(theirs_out)))
        .spawn()
        .unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut p = Peer {
        w: ours.try_clone().unwrap(),
        r: BufReader::new(ours),
        worker: None,
    };
    match p.recv() {
        Some(FromWorker::Ready {
            backend,
            devices,
            sandbox,
            device,
            ..
        }) => {
            assert_eq!(backend, "cpu");
            assert!(devices.is_empty(), "{devices:?}");
            assert_eq!(device, None);
            if landlock_here() {
                assert!(sandbox.starts_with("landlock"), "{sandbox}");
            }
        }
        other => panic!("{other:?}"),
    }

    p.send(&ToWorker::Enhance(enhance_job(&f, 1, EnhanceModel::Fake)));
    let (_, end1) = p.until_end(1);
    assert!(
        matches!(
            end1,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "download-only binary must reject Enhance: {end1:?}"
    );

    p.send(&transcribe_job(&f, 2, JobDevice::Cpu));
    let (_, end2) = p.until_end(2);
    assert!(
        matches!(
            end2,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "download-only binary must reject Transcribe: {end2:?}"
    );

    p.send(&ToWorker::Follow(FollowJob {
        job: 3,
        model: SpeechModel::Fake,
        language: "en".into(),
        threads: 1,
        device: JobDevice::Cpu,
    }));
    let (_, end3) = p.until_end(3);
    assert!(
        matches!(
            end3,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "download-only binary must reject Follow: {end3:?}"
    );

    p.send(&ToWorker::Shutdown);
    assert!(child.wait().unwrap().success());
}

#[test]
fn listen_enhance_fake_aligns_samples_across_chunks_and_cleans_on_cancel() {
    let f = fixture(5);
    let original = std::fs::read(f.take.join("Mix.wav")).unwrap();
    let full_scratch = f
        .models
        .parent()
        .unwrap()
        .join("rec/.nv-processing/full-job");
    std::fs::create_dir_all(&full_scratch).unwrap();

    // 1. Reference full-file FakeModel enhance output.
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), true);
    ready(&mut p);
    let full_out = full_scratch.join("Mix.wav");
    p.send(&ToWorker::Enhance(EnhanceJob {
        job: 1,
        take_dir: f.take.clone(),
        scratch: full_scratch.clone(),
        files: vec![EnhanceFile {
            input: f.take.join("Mix.wav"),
            output: full_out.clone(),
        }],
        model: EnhanceModel::Fake,
        preview: None,
        threads: 2,
        resume: false,
    }));
    let (_, end) = p.until_end(1);
    assert!(matches!(end, FromWorker::Done { .. }), "{end:?}");
    let full_samples: Vec<f32> = hound::WavReader::open(&full_out)
        .unwrap()
        .into_samples::<f32>()
        .map(Result::unwrap)
        .collect();

    // 2. Chunked ListenEnhance across contiguous + final partial chunk.
    let listen_scratch = f.scratch.join("listen/take-1/chunks");
    p.send(&ToWorker::ListenEnhance(nv_ipc::worker::ListenEnhanceJob {
        job: 2,
        take_dir: f.take.clone(),
        scratch: listen_scratch.clone(),
        tracks: vec![nv_ipc::worker::ListenEnhanceTrack {
            file: "Mix.wav".into(),
            input: f.take.join("Mix.wav"),
        }],
        model: EnhanceModel::Fake,
        threads: 2,
    }));

    let mut chunk_samples = Vec::new();
    for (seq, (idx, from, to)) in [
        (0u64, 0u64, 96_000u64),
        (1, 96_000, 192_000),
        (2, 192_000, 240_000),
    ]
    .into_iter()
    .enumerate()
    {
        p.send(&ToWorker::ListenEnhanceChunk(
            nv_ipc::worker::ListenEnhanceChunkReq {
                job: 2,
                seq: seq as u64 + 1,
                chunk_index: idx,
                from_frame: from,
                to_frame: to,
            },
        ));
        let msg = p.recv();
        match msg {
            Some(FromWorker::ListenEnhanceChunkReady {
                job: 2,
                chunk_index,
                outputs,
                wall_s,
                audio_s,
                ..
            }) => {
                assert_eq!(chunk_index, idx);
                assert_eq!(outputs.len(), 1);
                assert!(outputs[0].starts_with(&listen_scratch));
                assert!(wall_s >= 0.0 && audio_s > 0.0);
                let part: Vec<f32> = hound::WavReader::open(&outputs[0])
                    .unwrap()
                    .into_samples::<f32>()
                    .map(Result::unwrap)
                    .collect();
                assert_eq!(part.len(), (to - from) as usize * 2);
                chunk_samples.extend_from_slice(&part);
            }
            other => panic!("unexpected worker reply for chunk {idx}: {other:?}"),
        }
    }

    assert_eq!(chunk_samples.len(), full_samples.len());
    let max_diff = chunk_samples
        .iter()
        .zip(full_samples.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_diff < 1e-5,
        "chunked ListenEnhance drifted from full enhance: max_diff={max_diff}"
    );
    assert_eq!(std::fs::read(f.take.join("Mix.wav")).unwrap(), original);

    // 3. Cancellation cleans temp files and completes cleanly.
    p.send(&ToWorker::Cancel { job: 2 });
    let (_, end2) = p.until_end(2);
    assert!(
        matches!(
            end2,
            FromWorker::Failed {
                job: 2,
                kind: FailKind::Cancelled,
                ..
            }
        ),
        "{end2:?}"
    );
    let tmp_count = std::fs::read_dir(&listen_scratch)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "tmp"))
        .count();
    assert_eq!(tmp_count, 0);

    p.send(&ToWorker::Shutdown);
    p.join().unwrap();

    // 4. FakeModel is rejected when --fake is false.
    let mut p_real = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), false);
    ready(&mut p_real);
    p_real.send(&ToWorker::ListenEnhance(nv_ipc::worker::ListenEnhanceJob {
        job: 3,
        take_dir: f.take.clone(),
        scratch: listen_scratch,
        tracks: vec![nv_ipc::worker::ListenEnhanceTrack {
            file: "Mix.wav".into(),
            input: f.take.join("Mix.wav"),
        }],
        model: EnhanceModel::Fake,
        threads: 1,
    }));
    let (_, end3) = p_real.until_end(3);
    assert!(
        matches!(
            end3,
            FromWorker::Failed {
                kind: FailKind::Invalid,
                ..
            }
        ),
        "ListenEnhance Fake must fail without --fake: {end3:?}"
    );
    p_real.send(&ToWorker::Shutdown);
    p_real.join().unwrap();
}

#[test]
fn listen_enhance_sandbox_blocks_take_writes_and_network() {
    if !landlock_here() {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    let f = fixture(1);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (take, scratch, models) = (f.take.clone(), f.scratch.clone(), f.models.clone());
    let (status, take_read, take_write, scratch_write, model_write, tcp_err) =
        std::thread::spawn(move || {
            let policy = nv_worker::sandbox::listen_enhance_policy(&take, &scratch, Some(&models));
            let status = nv_worker::sandbox::apply(&policy);
            (
                status,
                std::fs::read(take.join("Mix.wav")).is_ok(),
                std::fs::write(take.join("take.toml"), b"evil").err(),
                std::fs::write(scratch.join("c0_t0.wav"), b"ok").is_ok(),
                std::fs::write(models.join("poison.tar.gz"), b"evil").err(),
                std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).err(),
            )
        })
        .join()
        .unwrap();
    drop(listener);
    assert!(status.starts_with("landlock"), "{status}");
    if status == "landlock" {
        assert!(take_read);
        assert!(take_write.is_some(), "take_dir must be read-only");
        assert!(
            scratch_write,
            "scratch inside .nv-processing must be writable"
        );
        assert!(model_write.is_some(), "models_dir must be read-only");
        assert!(tcp_err.is_some(), "network must remain Net::Nothing");
    }
    assert!(!f.take.join("take.toml").exists());
}

#[test]
fn listen_enhance_real_df3_latency_and_rtf_when_model_present() {
    let Some(models) = std::env::var_os("NV_MODELS_DIR").map(PathBuf::from) else {
        eprintln!("skipped real DF3 measurement: NV_MODELS_DIR is not set");
        return;
    };
    let src_model = models.join("DeepFilterNet3_onnx.tar.gz");
    if !src_model.is_file() {
        eprintln!(
            "skipped real DF3 measurement: model not present at {}",
            src_model.display()
        );
        return;
    }
    let f = fixture(5);
    let model_archive = f.models.join("DeepFilterNet3_onnx.tar.gz");
    std::fs::copy(&src_model, &model_archive).unwrap();

    let listen_scratch = f.scratch.join("listen/take-1/chunks");
    let mut p = Peer::start(ModelManager::new(&f.models), Duration::from_secs(30), false);
    ready(&mut p);

    let start_t0 = Instant::now();
    p.send(&ToWorker::ListenEnhance(nv_ipc::worker::ListenEnhanceJob {
        job: 10,
        take_dir: f.take.clone(),
        scratch: listen_scratch,
        tracks: vec![nv_ipc::worker::ListenEnhanceTrack {
            file: "Mix.wav".into(),
            input: f.take.join("Mix.wav"),
        }],
        model: EnhanceModel::Deepfilternet3 {
            archive: model_archive,
        },
        threads: 4,
    }));
    p.send(&ToWorker::ListenEnhanceChunk(
        nv_ipc::worker::ListenEnhanceChunkReq {
            job: 10,
            seq: 1,
            chunk_index: 0,
            from_frame: 0,
            to_frame: 96_000,
        },
    ));
    let (wall0_s, audio0_s, out0) = match p.recv() {
        Some(FromWorker::ListenEnhanceChunkReady {
            job: 10,
            chunk_index: 0,
            outputs,
            wall_s,
            audio_s,
            ..
        }) => (wall_s, audio_s, outputs),
        other => panic!("expected first DF3 chunk ready, got {other:?}"),
    };
    let first_chunk_latency_ms = start_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(out0.len(), 1);
    let s0: Vec<f32> = hound::WavReader::open(&out0[0])
        .unwrap()
        .into_samples::<f32>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(s0.len(), 96_000 * 2);
    assert!(s0.iter().all(|v| v.is_finite()));

    p.send(&ToWorker::ListenEnhanceChunk(
        nv_ipc::worker::ListenEnhanceChunkReq {
            job: 10,
            seq: 2,
            chunk_index: 1,
            from_frame: 96_000,
            to_frame: 192_000,
        },
    ));
    let (wall1_s, audio1_s) = match p.recv() {
        Some(FromWorker::ListenEnhanceChunkReady {
            job: 10,
            chunk_index: 1,
            wall_s,
            audio_s,
            ..
        }) => (wall_s, audio_s),
        other => panic!("expected second DF3 chunk ready, got {other:?}"),
    };
    eprintln!(
        "REAL_DF3_METRIC profile={} first_chunk_latency_ms={:.2} chunk0_wall_ms={:.2} chunk0_rtf={:.3} chunk1_wall_ms={:.2} chunk1_rtf={:.3}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        first_chunk_latency_ms,
        wall0_s * 1000.0,
        wall0_s / audio0_s,
        wall1_s * 1000.0,
        wall1_s / audio1_s,
    );

    p.send(&ToWorker::Cancel { job: 10 });
    let _ = p.until_end(10);
    p.send(&ToWorker::Shutdown);
    p.join().unwrap();
}
