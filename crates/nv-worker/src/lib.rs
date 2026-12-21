//! `norse-voice-enhance`: the processing worker of Norse Voice (research 06 §6, phase E1;
//! D17.28, D17.32).
//!
//! The service `norse-voiced` starts this program when there is work: an Enhance job
//! (DeepFilterNet3, `nv-enhance`), a transcription (whisper.cpp, `nv-speech`) or a model download
//! from the fixed list (`nv-models`). It is a separate process, so a crash, a hang or a model that
//! eats all memory takes only the worker with it; the service and the live audio engine notice
//! nothing but an end of file.
//!
//! * **Socketpair, not a socket file.** The service gives the worker one end of a socketpair as
//!   its stdin and stdout and speaks [`nv_ipc::worker`] over it: one JSON object per line, the
//!   worker first with `ready`. Nothing else can connect.
//! * **One job at a time.** One Enhance or transcription job at a time (model downloads may run
//!   beside it: they wait on the network, not the CPU). Progress at most 4 times a second;
//!   `cancel` and `suspend` are checked between blocks.
//! * **Leaves when not needed:** [`WorkerConfig::idle`] (60 s) after the last job, at once when
//!   the service closes the socket, and, as a process, by the parent-death signal.
//! * **Sandboxed** ([`sandbox`]): reads the take and the models, writes only its scratch folder
//!   (or the models folder for a download), and has no network except port 443 for a download.
//! * Results are written into the job's scratch folder; the service moves them into the take
//!   (a new version under `enhanced/`, or `transcript.json`). The raw take is never written.
//! * **Voice effects** (VX7): "Apply voice effect…" on a finished take, rendered from the raw
//!   tracks with the same signal processing as the live path (`nv-dsp`). No model is needed.
//! * **GPU** ([`gpu`], phase T4): transcriptions run on a GPU (Vulkan) when the probe found one,
//!   the model fits the free memory budget and the job allows it; otherwise, or when the GPU
//!   fails, on the CPU. `ready` says what was found; `done` says where the job ran.
//!
//! [`serve`] and [`serve_with_gpu`] are the whole worker over any connected stream, so tests can
//! run it on a thread.

pub mod gpu;
pub mod sandbox;

mod jobs;
mod voice_fx;

use gpu::Gpu;
use nv_ipc::worker::{FailKind, FromWorker, PROTOCOL, ToWorker};
use nv_models::ModelManager;
use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The CPU backend's name (Enhance, downloads, and transcriptions without a GPU).
pub const BACKEND: &str = "cpu";

/// How the worker runs.
pub struct WorkerConfig {
    /// The models folder and the list (the real list in the program; tests may give their own).
    pub models: Arc<ModelManager>,
    /// How long to wait for the next job before exiting (D17.32: 60 s).
    pub idle: Duration,
    /// Accept the fake models (`--fake`; tests and demos). Without it a fake model is refused,
    /// so a real installation never makes a made-up version or transcript.
    pub fake: bool,
    /// Sandbox each job thread with Landlock (the program does; tests on a thread do not).
    pub sandbox_jobs: bool,
    /// Dedicated short-lived download mode (`--download-only`): rejects compute jobs, while the
    /// default compute mode (`false`) rejects downloads.
    pub download_only: bool,
    /// What the process layer of the sandbox reported, for `ready`.
    pub sandbox_status: String,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The writing half of the connection, shared by the job threads and the main loop.
#[derive(Clone)]
pub(crate) struct Out(Arc<Mutex<UnixStream>>);

impl Out {
    pub(crate) fn send(&self, msg: &FromWorker) {
        let mut w = lock(&self.0);
        // A broken connection shows up as the end of the reader; nothing to do here.
        let _ = nv_ipc::send(&mut *w, msg);
        let _ = w.flush();
    }
}

/// What the main loop is told.
enum Msg {
    Req(Box<ToWorker>),
    /// A line that could not be read as a request.
    Bad(String),
    /// The service closed the connection (or it broke).
    Eof,
    /// A job thread finished. The main loop sends its answer once the job is off the books, so
    /// the service may send the next job as soon as it reads the answer.
    JobEnded(u64, Box<FromWorker>),
}

/// Latest rolling audio window mailbox for an active Follow job (1-slot: drops stale queued
/// windows rather than building a backlog).
#[derive(Default)]
pub(crate) struct FollowMailbox {
    next: Mutex<Option<nv_ipc::worker::FollowWindow>>,
    cv: Condvar,
}

impl FollowMailbox {
    pub(crate) fn push(&self, win: nv_ipc::worker::FollowWindow) {
        *lock(&self.next) = Some(win);
        self.cv.notify_all();
    }

    pub(crate) fn notify(&self) {
        self.cv.notify_all();
    }

    pub(crate) fn wait_next(&self, control: &Control) -> Option<nv_ipc::worker::FollowWindow> {
        let mut guard = lock(&self.next);
        while guard.is_none() && control.get() == GO {
            guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
        if control.get() != GO {
            return None;
        }
        guard.take()
    }
}

/// Bounded FIFO queue of lookahead chunks for an active ListenEnhance job.
#[derive(Default)]
pub(crate) struct ListenMailbox {
    queue: Mutex<std::collections::VecDeque<nv_ipc::worker::ListenEnhanceChunkReq>>,
    cv: Condvar,
}

impl ListenMailbox {
    pub(crate) fn push(&self, req: nv_ipc::worker::ListenEnhanceChunkReq) {
        let mut guard = lock(&self.queue);
        if !guard.iter().any(|c| c.chunk_index == req.chunk_index) {
            while guard.len() >= 8 {
                guard.pop_front();
            }
            guard.push_back(req);
            self.cv.notify_all();
        }
    }

    pub(crate) fn notify(&self) {
        self.cv.notify_all();
    }

    pub(crate) fn wait_next(
        &self,
        control: &Control,
    ) -> Option<nv_ipc::worker::ListenEnhanceChunkReq> {
        let mut guard = lock(&self.queue);
        while guard.is_empty() && control.get() == GO {
            guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
        if control.get() != GO {
            return None;
        }
        guard.pop_front()
    }
}

/// A running job's control flag: go on, cancel (delete), suspend (keep for a resume).
#[derive(Default)]
pub(crate) struct Control {
    state: AtomicU8,
    pub(crate) speech: nv_speech::CancelToken,
    pub(crate) model: nv_models::CancelToken,
    pub(crate) follow: FollowMailbox,
    pub(crate) listen: ListenMailbox,
}

pub(crate) const GO: u8 = 0;
pub(crate) const CANCEL: u8 = 1;
pub(crate) const SUSPEND: u8 = 2;

impl Control {
    pub(crate) fn get(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    fn stop(&self, how: u8) {
        // Cancel wins over suspend.
        if how == CANCEL {
            self.state.store(CANCEL, Ordering::SeqCst);
        } else {
            let _ = self
                .state
                .compare_exchange(GO, how, Ordering::SeqCst, Ordering::SeqCst);
        }
        self.speech.cancel();
        self.model.cancel();
        self.follow.notify();
        self.listen.notify();
    }
}

struct Running {
    compute: bool,
    control: Arc<Control>,
    handle: JoinHandle<()>,
}

/// The worker on the CPU only (no probe, no GPU driver): [`serve_with_gpu`] without a GPU.
pub fn serve(stream: UnixStream, cfg: WorkerConfig) -> io::Result<()> {
    serve_with_gpu(stream, cfg, Gpu::cpu("this worker runs on the CPU only"))
}

/// The worker: speaks [`nv_ipc::worker`] on `stream` until the service hangs up, says `shutdown`,
/// or no job came for [`WorkerConfig::idle`]. Running jobs are cancelled before it returns.
/// `gpu` is what the probe found (the program probes in a child process; tests give a made-up
/// GPU).
pub fn serve_with_gpu(stream: UnixStream, cfg: WorkerConfig, gpu: Gpu) -> io::Result<()> {
    let out = Out(Arc::new(Mutex::new(stream.try_clone()?)));
    let (tx, rx) = mpsc::channel::<Msg>();
    let reader = {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("nv-worker-read".into())
            .spawn(move || read_requests(stream, &tx))?
    };
    out.send(&FromWorker::Ready {
        protocol: PROTOCOL,
        backend: if gpu.has_gpu() {
            gpu.probe.backend.clone()
        } else {
            BACKEND.into()
        },
        pid: std::process::id(),
        sandbox: cfg.sandbox_status.clone(),
        devices: gpu.probe.devices.clone(),
        gpu_note: gpu.probe.note.clone(),
        device: gpu.label(),
    });
    let result = main_loop(&out, &tx, &rx, &cfg, gpu);
    // Close the connection (the service sees the end at once) and stop the reader.
    let _ = lock(&out.0).shutdown(std::net::Shutdown::Both);
    let _ = reader.join();
    result
}

fn main_loop(
    out: &Out,
    tx: &mpsc::Sender<Msg>,
    rx: &mpsc::Receiver<Msg>,
    cfg: &WorkerConfig,
    gpu: Gpu,
) -> io::Result<()> {
    let state = Arc::new(jobs::State::new(
        cfg.models.clone(),
        cfg.fake,
        cfg.sandbox_jobs,
        gpu,
    ));
    let mut running: HashMap<u64, Running> = HashMap::new();
    let mut last_end = Instant::now();
    let mut had_job = false;
    loop {
        let msg = if running.is_empty() {
            let left = if cfg.idle.is_zero() {
                if had_job {
                    // Let `nv-worker-read` deliver any pipelined request already in the socketpair
                    // before exiting when no explicit `Shutdown` has arrived yet.
                    Duration::from_millis(50).saturating_sub(last_end.elapsed())
                } else {
                    Duration::from_secs(nv_ipc::worker::IDLE_EXIT_SECS)
                }
            } else {
                cfg.idle.saturating_sub(last_end.elapsed())
            };
            match rx.recv_timeout(left) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => return Ok(()),
                Err(RecvTimeoutError::Disconnected) => Msg::Eof,
            }
        } else {
            rx.recv().unwrap_or(Msg::Eof)
        };
        match msg {
            Msg::Req(req) => match *req {
                // An unknown job already ended; its answer is on the way.
                ToWorker::Cancel { job } => {
                    if let Some(r) = running.get(&job) {
                        r.control.stop(CANCEL);
                    }
                }
                ToWorker::Suspend { job } => {
                    if let Some(r) = running.get(&job) {
                        r.control.stop(SUSPEND);
                    }
                }
                ToWorker::Shutdown => {
                    finish(running);
                    return Ok(());
                }
                ToWorker::FollowWindow(win) => {
                    if let Some(r) = running.get(&win.job) {
                        r.control.follow.push(win);
                    }
                }
                ToWorker::ListenEnhanceChunk(chunk) => {
                    if let Some(r) = running.get(&chunk.job) {
                        r.control.listen.push(chunk);
                    }
                }
                job_req => {
                    let job = jobs::job_number(&job_req);
                    let compute = jobs::is_compute(&job_req);
                    let mode_err = if cfg.download_only && compute {
                        Some("this worker runs with --download-only and refuses compute jobs")
                    } else if !cfg.download_only && matches!(job_req, ToWorker::Download(_)) {
                        Some(
                            "this compute worker refuses model downloads; start with --download-only",
                        )
                    } else {
                        None
                    };
                    if let Some(why) = mode_err {
                        out.send(&FromWorker::Failed {
                            job,
                            kind: FailKind::Invalid,
                            message: why.into(),
                        });
                        continue;
                    }
                    let busy = if running.contains_key(&job) {
                        Some("a job with this number is running")
                    } else if compute && running.values().any(|r| r.compute) {
                        Some("the worker is already running a job")
                    } else {
                        None
                    };
                    if let Some(why) = busy {
                        out.send(&FromWorker::Failed {
                            job,
                            kind: FailKind::Busy,
                            message: why.into(),
                        });
                        continue;
                    }
                    let control = Arc::new(Control::default());
                    let handle = {
                        let (state, out, control, tx) =
                            (state.clone(), out.clone(), control.clone(), tx.clone());
                        std::thread::Builder::new()
                            .name("nv-worker-job".into())
                            .spawn(move || {
                                let reply = jobs::run(&state, job_req, &control, &out);
                                let _ = tx.send(Msg::JobEnded(job, Box::new(reply)));
                            })?
                    };
                    had_job = true;
                    running.insert(
                        job,
                        Running {
                            compute,
                            control,
                            handle,
                        },
                    );
                }
            },
            Msg::Bad(why) => {
                // Answer with job 0 so the service can log it; keep going.
                out.send(&FromWorker::Failed {
                    job: 0,
                    kind: FailKind::Invalid,
                    message: why,
                });
            }
            Msg::JobEnded(job, reply) => {
                if let Some(r) = running.remove(&job) {
                    let _ = r.handle.join();
                }
                out.send(&reply);
                last_end = Instant::now();
            }
            Msg::Eof => {
                finish(running);
                return Ok(());
            }
        }
    }
}

/// Cancels the running jobs and waits for them.
fn finish(running: HashMap<u64, Running>) {
    for r in running.values() {
        r.control.stop(CANCEL);
    }
    for (_, r) in running {
        let _ = r.handle.join();
    }
}

fn read_requests(stream: UnixStream, tx: &mpsc::Sender<Msg>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        match nv_ipc::read_line_limited(&mut reader, &mut line, nv_ipc::worker::MAX_LINE) {
            Ok(0) | Err(_) => {
                let _ = tx.send(Msg::Eof);
                return;
            }
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<ToWorker>(line.trim_end()) {
            Ok(req) => Msg::Req(Box::new(req)),
            Err(e) => Msg::Bad(format!("the request could not be read: {e}")),
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}
