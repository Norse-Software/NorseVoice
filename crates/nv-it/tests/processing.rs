//! Processing with the real programs (E1): `norse-voiced` starts `norse-voice-enhance` only for a
//! job (fake models, `NV_PROCESSING_FAKE=1`), the result is a new version beside an untouched
//! original, and once the worker's idle time is over there is no worker process and no
//! processing thread left. Plus the lean catalogue: the service's dependency tree has no model
//! code and no HTTP client.

mod common;

use common::{Temp, binary};
use nv_ipc::{
    Client, ProcessingJobSpec, ProcessingStartRequest, ProcessingState, ProcessingStatusRequest,
    Request, Response, StudioCaller,
};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The worker's name as `/proc/<pid>/stat` shows it (15 characters).
const WORKER_COMM: &str = "norse-voice-enh";

/// Child processes of `pid` with their names (zombies included).
fn children(pid: u32) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let comm = head.split_once('(').map(|x| x.1).unwrap_or("").to_owned();
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(pid) {
            found.push((child, comm));
        }
    }
    found
}

fn processing_threads(pid: u32) -> Vec<String> {
    fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .filter(|c| c.starts_with("nv-processing"))
        .collect()
}

fn workers(pid: u32) -> usize {
    children(pid)
        .iter()
        .filter(|(_, c)| c == WORKER_COMM)
        .count()
}

struct Service {
    child: Child,
    socket: PathBuf,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_service(temp: &Temp, music: &Path, models: &Path, worker: &Path) -> Option<Service> {
    let bin = binary("norse-voiced")?;
    let mut c = Command::new(bin);
    c.args(["--no-hardware", "--socket"])
        .arg(temp.socket())
        .arg("--usb-root")
        .arg(temp.0.join("usb"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    temp.apply_env(&mut c);
    c.env("XDG_DATA_HOME", temp.0.join("data"))
        .env("XDG_MUSIC_DIR", music)
        .env("NV_LOGIND_BUS", "off")
        .env("NV_PROCESSING_FAKE", "1")
        .env("NV_PROCESSING_IDLE_SECS", "1")
        .env("NV_MODELS_DIR", models)
        .env("NV_ENHANCE_BIN", worker);
    let child = c.spawn().expect("start norse-voiced");
    let mut s = Service {
        child,
        socket: temp.socket(),
    };
    let until = Instant::now() + Duration::from_secs(20);
    while UnixStream::connect(&s.socket).is_err() {
        if let Some(status) = s.child.try_wait().unwrap() {
            panic!("norse-voiced exited early: {status}");
        }
        assert!(Instant::now() < until, "norse-voiced did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(s)
}

fn seed_take(dir: &Path, secs: u32) {
    let mut t = Take::create(TakeOptions::new(
        dir.to_path_buf(),
        "Processing",
        48_000,
        CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 12,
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
            .map(|i| 0.2 * ((i / 2) as f32 * 0.02).sin())
            .collect();
        t.write(0, &block).unwrap();
    }
    t.set_stopped("2026-12-13T12:01:00", None);
    t.finish().unwrap();
}

#[test]
fn a_job_runs_in_a_worker_process_and_nothing_is_left_when_idle() {
    let Some(worker) = binary("norse-voice-enhance") else {
        return;
    };
    let temp = Temp::new();
    let music = temp.0.join("music");
    let rec = music.join("Norse Voice");
    let models = temp.0.join("models");
    fs::create_dir_all(&rec).unwrap();
    let take_id = "2026-12-13 1200 Processing";
    let take = rec.join(take_id);
    seed_take(&take, 3);
    let original = fs::read(take.join("Mix.wav")).unwrap();
    let Some(svc) = start_service(&temp, &music, &models, &worker) else {
        return;
    };
    let pid = svc.child.id();

    // Idle: no worker process, no processing thread.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(workers(pid), 0, "{:?}", children(pid));
    assert!(processing_threads(pid).is_empty());

    // The assistant starts a job (no confirmation), as MCP does.
    let mut mcp = Client::connect_to(&svc.socket, "mcp").unwrap();
    let job = match mcp
        .call(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::Enhance {
                take: take_id.into(),
                track: None,
                strength: None,
                preview: None,
                model: None,
            },
            by: StudioCaller::User,
        }))
        .unwrap()
    {
        Response::ProcessingJob(r) => {
            assert_eq!(r.job.by, StudioCaller::Agent);
            r.job.id
        }
        other => panic!("{other:?}"),
    };
    let mut saw_worker = false;
    let until = Instant::now() + Duration::from_secs(60);
    let done = loop {
        saw_worker |= workers(pid) > 0;
        match mcp
            .call(&Request::ProcessingStatus(ProcessingStatusRequest {
                job: Some(job.clone()),
            }))
            .unwrap()
        {
            Response::Processing(r) => {
                let j = r.status.jobs[0].clone();
                if j.state.is_final() {
                    if r.status.worker.running {
                        assert_eq!(r.status.worker.backend.as_deref(), Some("cpu"));
                        // The real worker looked for a GPU (in a child process) and says why
                        // none is used in this build.
                        let gpu = &r.status.gpu;
                        assert!(gpu.probed && !gpu.available, "{gpu:?}");
                        assert!(
                            gpu.reason.as_deref().is_some_and(|w| !w.is_empty()),
                            "{gpu:?}"
                        );
                    }
                    break j;
                }
            }
            other => panic!("{other:?}"),
        }
        assert!(Instant::now() < until, "the job did not end");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(done.state, ProcessingState::Completed, "{done:?}");
    // The worker idles for 1 s after the job, so it is still there now.
    saw_worker |= workers(pid) > 0;
    assert!(saw_worker, "no worker process was seen");
    assert!(take.join("enhanced/Mix.enhanced.wav").is_file());
    assert!(take.join("versions.toml").is_file());
    assert_eq!(fs::read(take.join("Mix.wav")).unwrap(), original);

    // After its idle time the worker is gone (and reaped), and so is the dispatcher.
    let until = Instant::now() + Duration::from_secs(15);
    while workers(pid) > 0 || !processing_threads(pid).is_empty() {
        assert!(
            Instant::now() < until,
            "left over: {:?} {:?}",
            children(pid),
            processing_threads(pid)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The scratch folder holds nothing.
    let scratch = rec.join(".nv-processing");
    assert!(
        fs::read_dir(&scratch).map_or(true, |mut d| d.next().is_none()),
        "scratch left"
    );
}

/// The lean catalogue (D17.32): the service lists and checks models with `nv-models` alone; the
/// model code (tract, whisper) and the HTTP client live only in the worker.
#[test]
fn the_service_depends_on_no_model_code_and_no_http_client() {
    let Some(cargo) = std::env::var_os("CARGO") else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "CARGO is not set: run this test with cargo test"
        );
        eprintln!("SKIPPED: CARGO is not set");
        return;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new(cargo)
        .current_dir(&root)
        .args([
            "tree",
            "--offline",
            "-p",
            "nv-daemon",
            "-e",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(tree.lines().any(|l| l.starts_with("nv-models ")), "{tree}");
    for banned in [
        "tract-",
        "whisper-rs",
        "ureq",
        "rustls",
        "nv-enhance",
        "nv-speech",
        "nv-worker",
        "landlock",
    ] {
        assert!(
            !tree.lines().any(|l| l.starts_with(banned)),
            "norse-voiced depends on {banned}:\n{tree}"
        );
    }
}
