//! Worker model SHA-256 verification tests (Finding 2): catalog lookup, `.verified` stamp
//! freshness / recomputation, and imported-model verification before Whisper loading.

use nv_ipc::worker::{
    FailKind, FollowJob, FromWorker, JobDevice, SpeechModel, ToWorker, TranscribeJob,
};
use nv_models::{ModelManager, test_entry};
use nv_worker::{WorkerConfig, serve};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};

struct Peer {
    w: UnixStream,
    r: BufReader<UnixStream>,
    worker: Option<JoinHandle<std::io::Result<()>>>,
}

impl Peer {
    fn start(models: ModelManager) -> Peer {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let cfg = WorkerConfig {
            models: Arc::new(models),
            idle: Duration::from_secs(30),
            fake: false,
            sandbox_jobs: false,
            sandbox_status: "none: in-process test".into(),
            download_only: false,
        };
        let worker = thread::spawn(move || serve(theirs, cfg));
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

    fn until_end(&mut self, job: u64) -> FromWorker {
        loop {
            let m = self.recv().expect("the worker hung up");
            match &m {
                FromWorker::Done { job: j, .. } | FromWorker::Failed { job: j, .. }
                    if *j == job =>
                {
                    return m;
                }
                _ => {}
            }
        }
    }

    fn shutdown(&mut self) {
        self.send(&ToWorker::Shutdown);
        self.worker.take().unwrap().join().unwrap().unwrap();
    }
}

fn write_wav(path: &Path) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..48_000u32 {
        w.write_sample(0.1 * (i as f32 * 0.02).sin()).unwrap();
    }
    w.finalize().unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    take: PathBuf,
    scratch: PathBuf,
    models: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let take = dir.path().join("rec/take-1");
    let scratch = dir.path().join("rec/.nv-processing/job-1");
    let models = dir.path().join("models");
    for d in [&take, &scratch, &models] {
        fs::create_dir_all(d).unwrap();
    }
    write_wav(&take.join("Mix.wav"));
    Fixture {
        _dir: dir,
        take,
        scratch,
        models,
    }
}

fn transcribe_job(f: &Fixture, job: u64, path: PathBuf, id: &str, sha256: &str) -> ToWorker {
    ToWorker::Transcribe(TranscribeJob {
        job,
        take_dir: f.take.clone(),
        scratch: f.scratch.clone(),
        input: f.take.join("Mix.wav"),
        output: f.scratch.join("transcript.json"),
        take: "take-1".into(),
        model: SpeechModel::Whisper {
            path,
            id: id.into(),
            sha256: sha256.into(),
        },
        language: "en".into(),
        threads: 1,
        device: JobDevice::Cpu,
    })
}

fn write_stamp(model_path: &Path, sha256: &str) {
    let meta = fs::metadata(model_path).unwrap();
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let stamp = PathBuf::from(format!("{}.verified", model_path.display()));
    fs::write(stamp, format!("{sha256}\n{}\n{mtime}\n", meta.len())).unwrap();
}

#[test]
fn transcribe_refuses_caller_sha256_mismatch_with_catalog() {
    let f = fixture();
    let model_path = f.models.join("ggml-tiny.bin");
    let dummy_bytes = b"not a real ggml model, but hashed";
    fs::write(&model_path, dummy_bytes).unwrap();
    let dummy_sha = nv_enhance::sha256_hex(dummy_bytes);
    write_stamp(&model_path, &dummy_sha);

    let mut p = Peer::start(ModelManager::new(&f.models));
    assert!(matches!(p.recv(), Some(FromWorker::Ready { .. })));

    p.send(&transcribe_job(
        &f,
        1,
        model_path,
        "whisper-tiny",
        &dummy_sha,
    ));
    match p.until_end(1) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Invalid, "{message}");
            assert!(message.contains("SHA-256"), "{message}");
            assert!(message.contains("catalog"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    p.shutdown();
}

#[test]
fn follow_refuses_caller_sha256_mismatch_with_catalog() {
    let f = fixture();
    let model_path = f.models.join("ggml-tiny.bin");
    fs::write(&model_path, b"dummy").unwrap();

    let mut p = Peer::start(ModelManager::new(&f.models));
    assert!(matches!(p.recv(), Some(FromWorker::Ready { .. })));

    p.send(&ToWorker::Follow(FollowJob {
        job: 2,
        model: SpeechModel::Whisper {
            path: model_path,
            id: "whisper-tiny".into(),
            sha256: "not-checked-here".into(),
        },
        language: "en".into(),
        threads: 1,
        device: JobDevice::Cpu,
    }));
    match p.until_end(2) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Invalid, "{message}");
            assert!(message.contains("SHA-256"), "{message}");
            assert!(message.contains("catalog"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    p.shutdown();
}

#[test]
fn transcribe_recomputes_sha256_when_stamp_is_missing_or_stale() {
    let f = fixture();
    let good_data = vec![0x42u8; 16_384];
    let expected_sha: &'static str = Box::leak(nv_enhance::sha256_hex(&good_data).into_boxed_str());
    let entry = test_entry(
        "test-whisper",
        "test-whisper.bin",
        "http://127.0.0.1:9/test-whisper.bin".into(),
        expected_sha,
        good_data.len() as u64,
    );
    let mgr = ModelManager::for_tests(&f.models, vec![entry]);
    let model_path = f.models.join("test-whisper.bin");

    // 1. Missing `.verified` stamp with tampered bytes of the same length: recomputes and refuses.
    let mut bad_data = good_data.clone();
    bad_data[123] ^= 0xff;
    fs::write(&model_path, &bad_data).unwrap();

    let mut p = Peer::start(mgr);
    assert!(matches!(p.recv(), Some(FromWorker::Ready { .. })));

    p.send(&transcribe_job(
        &f,
        1,
        model_path.clone(),
        "test-whisper",
        expected_sha,
    ));
    match p.until_end(1) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Model, "{message}");
            assert!(message.contains("SHA-256"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }

    // 2. Import valid file (writes `.verified` stamp), then replace bytes so mtime is stale:
    //    worker must detect the stale stamp, recompute SHA-256, and refuse.
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("source.bin");
    fs::write(&src, &good_data).unwrap();
    let mgr2 = ModelManager::for_tests(
        &f.models,
        vec![test_entry(
            "test-whisper",
            "test-whisper.bin",
            "http://127.0.0.1:9/test-whisper.bin".into(),
            expected_sha,
            good_data.len() as u64,
        )],
    );
    mgr2.import_file(&src).unwrap();
    assert!(f.models.join("test-whisper.bin.verified").is_file());
    thread::sleep(Duration::from_millis(20));
    fs::write(&model_path, &bad_data).unwrap();

    p.send(&transcribe_job(
        &f,
        2,
        model_path,
        "test-whisper",
        expected_sha,
    ));
    match p.until_end(2) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Model, "{message}");
            assert!(message.contains("SHA-256"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    p.shutdown();
}

#[test]
fn imported_model_outside_catalog_verifies_against_import_stamp() {
    let f = fixture();
    let model_path = f.models.join("custom-whisper.bin");
    let good_data = vec![0x11u8; 8192];
    fs::write(&model_path, &good_data).unwrap();
    let good_sha = nv_enhance::sha256_hex(&good_data);

    let mut p = Peer::start(ModelManager::new(&f.models));
    assert!(matches!(p.recv(), Some(FromWorker::Ready { .. })));

    // 1. Uncataloged model without an import `.verified` stamp is refused.
    p.send(&transcribe_job(
        &f,
        1,
        model_path.clone(),
        "custom-whisper",
        &good_sha,
    ));
    match p.until_end(1) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Invalid, "{message}");
            assert!(message.contains("stamp"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }

    // 2. With import stamp written, caller supplying a wrong SHA-256 is refused.
    write_stamp(&model_path, &good_sha);
    let wrong_sha = "0".repeat(64);
    p.send(&transcribe_job(
        &f,
        2,
        model_path.clone(),
        "custom-whisper",
        &wrong_sha,
    ));
    match p.until_end(2) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Invalid, "{message}");
            assert!(message.contains("SHA-256"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }

    // 3. Tamper file bytes after import (stale mtime): worker recomputes and detects mismatch.
    thread::sleep(Duration::from_millis(20));
    let mut bad_data = good_data;
    bad_data[0] ^= 0xff;
    fs::write(&model_path, &bad_data).unwrap();
    p.send(&transcribe_job(
        &f,
        3,
        model_path,
        "custom-whisper",
        &good_sha,
    ));
    match p.until_end(3) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Model, "{message}");
            assert!(message.contains("SHA-256"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    p.shutdown();
}

#[test]
fn transcribe_rejects_catalog_filename_with_wrong_model_id() {
    let f = fixture();
    let model_path = f.models.join("ggml-tiny.bin");
    let data = vec![0x55u8; 4096];
    fs::write(&model_path, &data).unwrap();
    let sha = nv_enhance::sha256_hex(&data);
    write_stamp(&model_path, &sha);

    let mut p = Peer::start(ModelManager::new(&f.models));
    assert!(matches!(p.recv(), Some(FromWorker::Ready { .. })));

    p.send(&transcribe_job(&f, 1, model_path, "custom-alias", &sha));
    match p.until_end(1) {
        FromWorker::Failed { kind, message, .. } => {
            assert_eq!(kind, FailKind::Invalid, "{message}");
            assert!(message.contains("whisper-tiny"), "{message}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    p.shutdown();
}
