//! `norse-voice-enhance`: the processing worker. Started by `norse-voiced` only, with one end of
//! a socketpair as stdin and stdout:
//!
//! ```text
//! norse-voice-enhance --recordings <dir> --models <dir> --parent <pid> [--idle-secs N]
//!                     [--backend auto|cpu|vulkan] [--fake]
//! norse-voice-enhance --download-only --models <dir> --parent <pid> [--idle-secs N]
//! norse-voice-enhance --probe
//! ```
//!
//! `--backend` (default `auto`) says which backends the worker may use; with `auto` or `vulkan`
//! it runs itself as `--probe` in a child process first (see `nv_worker::gpu`). `--probe` prints
//! one line of JSON with the GPUs found and exits; the worker uses it, nobody else needs to.
//!
//! Nothing may be printed to stdout (it is the socket); messages for people go to stderr, which
//! the service passes on to its log.

use nv_ipc::worker::BackendChoice;
use nv_models::ModelManager;
use nv_worker::gpu::{self, Gpu};
use nv_worker::sandbox::{self, Roots};
use nv_worker::{WorkerConfig, serve_with_gpu};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

struct Args {
    recordings: Option<PathBuf>,
    models: PathBuf,
    parent: Option<i32>,
    idle: Duration,
    fake: bool,
    download_only: bool,
    backend: BackendChoice,
}

fn parse() -> Result<Args, String> {
    let mut recordings = None;
    let mut models = None;
    let mut parent = None;
    let mut idle = Duration::from_secs(nv_ipc::worker::IDLE_EXIT_SECS);
    let mut fake = false;
    let mut download_only = false;
    let mut backend = BackendChoice::Auto;
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match a.to_str() {
            Some("--recordings") => recordings = Some(PathBuf::from(value("--recordings")?)),
            Some("--models") => models = Some(PathBuf::from(value("--models")?)),
            Some("--parent") => {
                let v = value("--parent")?;
                parent = Some(
                    v.to_str()
                        .and_then(|s| s.parse().ok())
                        .ok_or("--parent needs a process id")?,
                );
            }
            Some("--idle-secs") => {
                let v = value("--idle-secs")?;
                let secs: f64 = v
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .filter(|s: &f64| s.is_finite() && *s >= 0.0)
                    .ok_or("--idle-secs needs a number of seconds")?;
                idle = Duration::from_secs_f64(secs);
            }
            Some("--fake") => fake = true,
            Some("--download-only") => download_only = true,
            Some("--backend") => {
                let v = value("--backend")?;
                backend = v
                    .to_str()
                    .and_then(BackendChoice::parse)
                    .ok_or("--backend needs auto, cpu or vulkan")?;
            }
            Some("--probe") => {
                // The GPU probe in its own process (see nv_worker::gpu). Dies with the worker.
                let _ = rustix::process::set_parent_process_death_signal(Some(
                    rustix::process::Signal::KILL,
                ));
                // Without a Vulkan driver ggml aborts here (an uncaught C++ exception); the
                // worker then reports the CPU. No core dump for that.
                let _ = rustix::process::setrlimit(
                    rustix::process::Resource::Core,
                    rustix::process::Rlimit {
                        current: Some(0),
                        maximum: Some(0),
                    },
                );
                let line = serde_json::to_string(&gpu::probe_here()).unwrap_or_default();
                println!("{line}");
                std::process::exit(0);
            }
            Some("--version") => {
                eprintln!(
                    "norse-voice-enhance {} (protocol {})",
                    env!("CARGO_PKG_VERSION"),
                    nv_ipc::worker::PROTOCOL
                );
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {}", a.to_string_lossy())),
        }
    }
    let recordings = if download_only {
        recordings
    } else {
        Some(recordings.ok_or("--recordings is required")?)
    };
    Ok(Args {
        recordings,
        models: models.ok_or("--models is required")?,
        parent,
        idle,
        fake,
        download_only,
        backend,
    })
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!(
                "norse-voice-enhance: {e}. This program is started by norse-voiced; it is not \
                 meant to be run by hand."
            );
            return ExitCode::from(2);
        }
    };
    // Die with the service. If the service is already gone (we were orphaned before the call),
    // leave at once.
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    if let Some(parent) = args.parent {
        let ppid = rustix::process::getppid().map_or(0, |p| p.as_raw_nonzero().get());
        if ppid != parent {
            return ExitCode::from(3);
        }
    }
    // stdin is our end of the socketpair (stdout is the same socket).
    let stream = match std::io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => UnixStream::from(fd),
        Err(e) => {
            eprintln!("norse-voice-enhance: no socket on stdin: {e}");
            return ExitCode::from(2);
        }
    };
    // The process layer of the sandbox, before any thread (`nv-worker-read` or job threads)
    // starts. Compute workers lock network to `Net::Nothing`; `--download-only` skips GPU probing
    // and locks network to `Net::Https` (TCP port 443 only) with write access to models only.
    let roots = Roots {
        recordings: args.recordings.unwrap_or_default(),
        models: args.models.clone(),
    };
    let (gpu, sandbox_status) = if args.download_only {
        let gpu = Gpu::cpu("download-only worker does not use a GPU");
        let status = sandbox::apply(&roots.download_process_policy());
        (gpu, status)
    } else {
        // The GPU probe in a child process, before the sandbox (which would not let us start it).
        let gpu = match std::env::current_exe() {
            Ok(exe) => Gpu::probe(args.backend, &exe),
            Err(e) => Gpu::cpu(format!("the GPU probe could not find this program: {e}")),
        };
        let status = sandbox::apply(&roots.process_policy(&gpu.device_paths));
        (gpu, status)
    };
    let cfg = WorkerConfig {
        models: Arc::new(ModelManager::new(args.models)),
        idle: args.idle,
        fake: args.fake,
        sandbox_jobs: true,
        download_only: args.download_only,
        sandbox_status,
    };
    match serve_with_gpu(stream, cfg, gpu) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("norse-voice-enhance: {e}");
            ExitCode::FAILURE
        }
    }
}
