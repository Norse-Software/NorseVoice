//! Processing: Enhance and transcription jobs and model downloads, run by the worker process
//! `norse-voice-enhance` (research 06 §5–§6, phase E1; D17.28, D17.32).
//!
//! * **One job at a time** in a queue. Model downloads run beside it (they wait on the network).
//! * **No threads and no worker while idle.** The dispatcher thread starts with the first job or
//!   download and ends when the queue is empty and the worker is gone; the worker leaves by
//!   itself [`IDLE_EXIT_SECS`](nv_ipc::worker::IDLE_EXIT_SECS) after its last job.
//! * **Watchdog.** A worker that does not say `ready` in time, or goes silent while a job runs, is
//!   killed (`SIGKILL`) and the job fails; each such failure counts against the RustGuard breaker
//!   `enhance.worker` (3 in 10 minutes switch it off until the person starts a job again).
//!   A worker that does not stop within 2 s of a cancel is killed too.
//! * **CPU jobs wait while a recording runs** (count-in, recording or paused): a running Enhance
//!   job is suspended and resumes from its partial file afterwards; a transcription restarts.
//!   **GPU jobs may run while a recording runs** (D17.32): a transcription the worker's GPU can
//!   take (its probe found one, "Use GPU" is Auto, RustGuard `gpu.compute` is on and the model
//!   fits the free memory budget) is sent with `device: gpu`, so the worker never falls back to
//!   the CPU on its own (the service always knows where a job runs, and suspends a CPU job when
//!   a recording starts); if the GPU cannot take it after all, it runs again on the CPU, after
//!   the recording when one runs. Still one compute job at a time.
//! * **GPU** (phase T4). The worker probes (never the service) and says what it found in
//!   `ready`; the service keeps the last probe for the status and the decisions above. A job
//!   the GPU cannot take is sent with `device: cpu`.
//!   A transcription whose model was not named gets, on a GPU, the best installed model that
//!   fits the budget ([`nv_models::speech::pick_installed_for_gpu`]). GPU failures (a job that
//!   fell back from a failing GPU, a worker that died or hung during a GPU job) count against
//!   `gpu.compute`: 3 in 10 minutes switch the GPU off until "Try GPU again"
//!   (`processing-set-gpu`, the person only); the job itself runs again on the CPU. "Use GPU"
//!   (Auto or Off) is kept in `processing.toml` next to `config.toml`.
//! * **Results.** The worker writes into `<recordings>/.nv-processing/job-N/`; the service moves
//!   the files into the take: Enhance becomes a new **version** of the track,
//!   `<take>/enhanced/<track>.enhanced.wav`, listed in `<take>/versions.toml` (the original is never
//!   changed and stays the selected version until the person chooses another, so the cut list and
//!   exports keep working); a preview becomes `<take>/enhanced/<track>.preview.wav`; a
//!   transcription becomes `<take>/transcript.json`; "Apply voice effect…" (VX7) becomes the
//!   version `voice-fx` of the voice tracks and the mix, under `<take>/voice-fx/` (see
//!   `studio/voice_fx_apply.rs`). A cancelled or failed job leaves nothing.
//! * **Roles.** Jobs work only on existing, finished takes and installed models. The assistant
//!   (MCP) may have one job at a time, may download only models on the fixed list, by id, and may
//!   cancel only its own jobs and downloads. Deleting a model is the person's (app or CLI); MCP is
//!   refused at the socket (see `enforce_client_role`).
//!
//! The service itself never links the models' code or an HTTP client: it uses the lean
//! `nv-models` catalogue to list, check and delete models, and the worker does the rest.

use crate::service::{Service, lock};
use crate::studio::voice_fx_apply::{ApplyPlan, VOICE_FX_DIR};
use norse_rustguard::Source;
use nv_guard::ProcessingCapability;
use nv_ipc::worker::{
    self, BackendChoice, DownloadJob, EnhanceFile, EnhanceJob, EnhanceModel, FailKind, FollowJob,
    FollowWindow, FromWorker, GpuFallback, GpuProbe, JobDevice, LISTEN_CHUNK_SECS,
    LISTEN_CHUNKS_DIR, LISTEN_DIR, LISTEN_LAG_WARNING, LISTEN_MANIFEST_FILE, ListenEnhanceChunkReq,
    ListenEnhanceJob, ListenEnhanceTrack, ListenManifest, SCRATCH_DIR, SpeechModel, ToWorker,
    TranscribeJob,
};
use nv_ipc::{
    Event, ModelDeletedResponse, ModelDownloadResponse, ModelDownloadState, ModelDownloadStatus,
    ModelIdRequest, ModelImportRequest, ModelImportedResponse, ModelInstallState,
    ModelProgressEvent, ModelSummary, ModelVerifiedResponse, ModelsResponse, PlaybackState,
    PlaybackStatus, PreviewRange, ProcessingCancelRequest, ProcessingGpuRequest,
    ProcessingGpuStatus, ProcessingJobEvent, ProcessingJobResponse, ProcessingJobSpec,
    ProcessingJobStatus, ProcessingKind, ProcessingStartRequest, ProcessingState, ProcessingStatus,
    ProcessingStatusRequest, ProcessingStatusResponse, ProcessingWorkerStatus, Request, Response,
    StudioCaller, StudioTakeState, StudioTransportState, TakeVersions, TrackVersionInfo, UseGpu,
    VOICE_FX_VERSION, VersionInfo,
};
use nv_models::speech::{
    Language, Machine, fits_gpu, gpu_budget_mb, gpu_need_mb, pick_follow_model,
    pick_installed_for_gpu,
};
use nv_models::{ModelKind, ModelManager, ModelState, ModelStatus};
use nv_record::{EditList, Piece};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The Enhance model used when a job names none.
pub const DEFAULT_ENHANCE_MODEL: &str = "deepfilternet3";
/// The model id written for jobs run with the fake models (`NV_PROCESSING_FAKE`).
pub const FAKE_MODEL: &str = "fake";
/// The folder in a take for Enhance versions and previews.
pub const ENHANCED_DIR: &str = "enhanced";
/// The list of versions in a take.
pub const VERSIONS_FILE: &str = "versions.toml";
/// The version id an Enhance job makes.
pub const ENHANCED_VERSION: &str = "enhanced";
/// Finished jobs kept for `processing-status`.
pub const FINISHED_KEPT: usize = 20;
/// Default: how long a running job may go without a word from the worker.
pub const DEFAULT_WATCHDOG: Duration = Duration::from_secs(300);
/// Default: how long the worker may take to say `ready`.
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a worker has to stop after `cancel` before it is killed.
pub const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// The file next to `config.toml` that keeps "Use GPU".
pub const GPU_SETTINGS_FILE: &str = "processing.toml";

/// What the launcher needs to start a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    /// The recordings folder (the worker reads takes there and writes only its scratch folder).
    pub recordings: PathBuf,
    /// The models folder.
    pub models: PathBuf,
    /// Run the fake models (`--fake`).
    pub fake: bool,
    /// The worker's idle time before it exits.
    pub idle: Duration,
    /// Which backends the worker may use (`--backend`): `cpu` when "Use GPU" is Off or the GPU
    /// was switched off, else `auto` (the worker probes).
    pub backend: BackendChoice,
    /// Start as a dedicated short-lived download worker (`--download-only`): skips GPU probing,
    /// locks Landlock to `Net::Https` (port 443) + models write only, and accepts only downloads.
    pub download_only: bool,
}

/// A started worker: our end of the socketpair, and the process (or, in tests, the thread).
pub struct WorkerConn {
    /// Our end of the socketpair.
    pub stream: UnixStream,
    /// The worker process.
    pub child: Option<Child>,
    /// A worker on a thread (tests).
    pub thread: Option<JoinHandle<()>>,
}

/// Starts a worker.
pub type Launcher = Arc<dyn Fn(&LaunchSpec) -> io::Result<WorkerConn> + Send + Sync>;

/// How processing runs.
pub struct ProcessingConfig {
    /// The models folder and the list (lean: no HTTP in the service).
    pub models: Arc<ModelManager>,
    /// Starts the worker.
    pub launcher: Launcher,
    /// The worker binary was found (RustGuard fact `enhance.installed`).
    pub installed: bool,
    /// Use the fake models instead of the real ones (`NV_PROCESSING_FAKE=1`; tests and demos).
    pub fake: bool,
    /// The worker's idle time (`NV_PROCESSING_IDLE_SECS`, default 60 s).
    pub idle: Duration,
    /// How long a running job may go without a word from the worker.
    pub watchdog: Duration,
    /// How long the worker may take to say `ready`.
    pub ready_timeout: Duration,
    /// CPU threads per job; 0 is cores minus 2.
    pub threads: u32,
}

impl ProcessingConfig {
    /// From the environment: `NV_MODELS_DIR` (else `$XDG_DATA_HOME/norse-voice/models`),
    /// `NV_ENHANCE_BIN` (else next to this program, then `/usr/libexec/norse-voice`, then
    /// `/usr/lib/norse-voice`), `NV_PROCESSING_FAKE`, `NV_PROCESSING_IDLE_SECS`.
    pub fn from_env() -> Self {
        let dir = std::env::var_os("NV_MODELS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(nv_models::speech::models_dir)
            .unwrap_or_else(|| PathBuf::from("norse-voice-models"));
        let program = find_worker();
        let idle = std::env::var("NV_PROCESSING_IDLE_SECS")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map_or(
                Duration::from_secs(worker::IDLE_EXIT_SECS),
                Duration::from_secs_f64,
            );
        ProcessingConfig {
            models: Arc::new(ModelManager::new(dir)),
            installed: program.is_some(),
            launcher: process_launcher(
                program.unwrap_or_else(|| PathBuf::from(worker::WORKER_BINARY)),
            ),
            fake: std::env::var("NV_PROCESSING_FAKE").is_ok_and(|v| v == "1"),
            idle,
            watchdog: DEFAULT_WATCHDOG,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            threads: 0,
        }
    }
}

/// Where the worker binary is: `NV_ENHANCE_BIN`, next to this program, or in the package folders.
pub fn find_worker() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("NV_ENHANCE_BIN").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p)).filter(|p| p.is_file());
    }
    let next_to_us = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(worker::WORKER_BINARY)));
    next_to_us
        .into_iter()
        .chain(
            ["/usr/libexec/norse-voice", "/usr/lib/norse-voice"]
                .iter()
                .map(|d| Path::new(d).join(worker::WORKER_BINARY)),
        )
        .find(|p| p.is_file())
}

/// Starts `program` as the worker with one end of a socketpair as its stdin and stdout.
///
/// The parent-death signal the worker sets fires when the *thread* that started it ends; the
/// dispatcher thread that calls this outlives the worker (it ends only once the worker is gone).
pub fn process_launcher(program: PathBuf) -> Launcher {
    Arc::new(move |spec: &LaunchSpec| {
        let (ours, theirs) = UnixStream::pair()?;
        let theirs_out = theirs.try_clone()?;
        let mut cmd = Command::new(&program);
        if !spec.download_only {
            cmd.arg("--recordings").arg(&spec.recordings);
        }
        cmd.arg("--models")
            .arg(&spec.models)
            .arg("--parent")
            .arg(std::process::id().to_string())
            .arg("--idle-secs")
            .arg(spec.idle.as_secs_f64().to_string())
            .arg("--backend")
            .arg(spec.backend.as_str())
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::from(OwnedFd::from(theirs_out)))
            .stderr(Stdio::inherit());
        if spec.download_only {
            cmd.arg("--download-only");
        }
        if spec.fake {
            cmd.arg("--fake");
        }
        if spec.backend == BackendChoice::Cpu {
            // A CPU-only worker loads no Vulkan driver at all: ggml sees no device, and the
            // Vulkan loader (1.3.234 and later) loads no driver.
            cmd.env("GGML_VK_VISIBLE_DEVICES", "")
                .env("VK_LOADER_DRIVERS_DISABLE", "*");
        }
        let child = cmd.spawn()?;
        Ok(WorkerConn {
            stream: ours,
            child: Some(child),
            thread: None,
        })
    })
}

// ----- the manifest of versions -----------------------------------------------------------------

/// `<take>/versions.toml`: the versions of each track besides the original.
///
/// Kept separate from `take.toml` so the hardware recording journal remains an immutable record
/// of captured tracks while derived non-destructive enhanced files, active track selections, and
/// blend strengths can be created, updated, and switched independently without touching original
/// recordings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VersionsFile {
    /// Format version (1).
    pub schema: u32,
    /// One entry per track that has versions.
    #[serde(default, rename = "track")]
    pub tracks: Vec<TrackVersions>,
}

/// The versions of one track.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackVersions {
    /// The track file (`Mix.wav`).
    pub file: String,
    /// The version playback and export use: `original` until the person chooses (C4).
    pub selected: String,
    /// The versions.
    #[serde(default, rename = "version")]
    pub versions: Vec<VersionEntry>,
}

/// One version of a track.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VersionEntry {
    /// `enhanced`, or `voice-fx` for a voice effect applied afterwards.
    pub id: String,
    /// The file, relative to the take (`enhanced/Mix.enhanced.wav`).
    pub file: String,
    /// The model id.
    pub model: String,
    /// Strength 0..=1: a blend of original and this file at playback and export.
    pub strength: f32,
    /// Who made it: `you` or `assistant`.
    pub by: String,
    /// When, in seconds since 1970.
    pub created_unix: u64,
    /// The voice effect, for a `voice-fx` version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_fx: Option<nv_ipc::VoiceFxApplied>,
}

impl VersionsFile {
    /// Reads `<take>/versions.toml`; an empty list when there is none.
    pub fn load(take_dir: &Path) -> io::Result<VersionsFile> {
        match fs::read_to_string(take_dir.join(VERSIONS_FILE)) {
            Ok(text) => toml::from_str(&text).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(VersionsFile {
                schema: 1,
                tracks: Vec::new(),
            }),
            Err(e) => Err(e),
        }
    }

    /// Writes it atomically.
    pub fn save(&self, take_dir: &Path) -> io::Result<()> {
        let text = toml::to_string(self).map_err(io::Error::other)?;
        let tmp = take_dir.join(format!("{VERSIONS_FILE}.tmp"));
        let res = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_data()?;
            fs::rename(&tmp, take_dir.join(VERSIONS_FILE))
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    fn set(&mut self, track: &str, entry: VersionEntry) {
        self.schema = 1;
        let t = match self.tracks.iter_mut().position(|t| t.file == track) {
            Some(i) => &mut self.tracks[i],
            None => {
                self.tracks.push(TrackVersions {
                    file: track.to_owned(),
                    selected: "original".into(),
                    versions: Vec::new(),
                });
                self.tracks.last_mut().expect("just pushed")
            }
        };
        t.versions.retain(|v| v.id != entry.id);
        t.versions.push(entry);
    }

    /// Converts this manifest into IPC [`TakeVersions`], including every voice track in
    /// `voice_tracks` (defaulting tracks without an entry to `"original"`).
    pub fn to_ipc(&self, take_id: &str, voice_tracks: &[String]) -> TakeVersions {
        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        let map_entry = |t: &TrackVersions| TrackVersionInfo {
            file: t.file.clone(),
            selected: t.selected.clone(),
            versions: t
                .versions
                .iter()
                .map(|v| VersionInfo {
                    id: v.id.clone(),
                    file: v.file.clone(),
                    model: v.model.clone(),
                    strength: v.strength,
                    by: v.by.clone(),
                    created_unix: v.created_unix,
                    voice_fx: v.voice_fx.clone(),
                })
                .collect(),
        };
        for file in voice_tracks {
            seen.insert(file.as_str());
            if let Some(t) = self.tracks.iter().find(|t| t.file == *file) {
                tracks.push(map_entry(t));
            } else {
                tracks.push(TrackVersionInfo {
                    file: file.clone(),
                    selected: "original".into(),
                    versions: Vec::new(),
                });
            }
        }
        for t in &self.tracks {
            if !seen.contains(t.file.as_str()) {
                tracks.push(map_entry(t));
            }
        }
        TakeVersions {
            take: take_id.to_owned(),
            tracks,
        }
    }

    /// Returns the active selection (`"original"` or `"enhanced"`) and optional enhanced entry for
    /// `track_file`.
    pub fn selected_for(&self, track_file: &str) -> (&str, Option<&VersionEntry>) {
        let Some(t) = self.tracks.iter().find(|t| t.file == track_file) else {
            return ("original", None);
        };
        let enh = t.versions.iter().find(|v| v.id == ENHANCED_VERSION);
        (t.selected.as_str(), enh)
    }
}

/// The stem of a track file (`02 TX1.wav` gives `02 TX1`).
fn stem(file: &str) -> &str {
    Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file)
}

// ----- state -------------------------------------------------------------------------------------

/// What a job runs.
#[derive(Clone, Debug)]
enum PlanModel {
    Enhance(EnhanceModel),
    Speech(SpeechModel),
    /// No model: a voice effect on the raw tracks.
    VoiceFx(Box<ApplyPlan>),
}

#[derive(Clone, Debug)]
struct Plan {
    take_dir: PathBuf,
    root: PathBuf,
    tracks: Vec<String>,
    preview: Option<PreviewRange>,
    model: PlanModel,
    language: String,
    /// The speech model was not named: on a GPU the best installed one that fits is used.
    auto_model: bool,
}

struct Job {
    num: u64,
    status: ProcessingJobStatus,
    plan: Plan,
    cancel: bool,
    resume: bool,
    started: Option<Instant>,
    /// The GPU failed this job (or could not take it during a recording): it runs on the CPU.
    force_cpu: bool,
    /// Why it runs on the CPU after the GPU could not take it (kept for the finished job).
    gpu_note: Option<String>,
}

/// What the service knows about the GPU.
#[derive(Default)]
struct GpuState {
    /// "Use GPU".
    use_gpu: UseGpu,
    /// The last probe a worker made (`None` until a worker started with `--backend auto`).
    probe: Option<GpuProbe>,
    /// The worker's label for the device it would use.
    label: Option<String>,
}

/// Whether a job may use the GPU now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpuNow {
    Yes,
    No,
    /// No worker has probed yet.
    Unknown,
}

struct Dl {
    num: u64,
    status: ModelDownloadStatus,
    sent: bool,
    cancel: bool,
    cancel_sent: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct FollowSpec {
    job: FollowJob,
    root: PathBuf,
    on_cpu: bool,
}

/// Active in-memory audition state for `"Preview 10 s"` and `"Loudness-matched A/B"`.
#[derive(Clone, Debug)]
pub(crate) struct PreviewAuditionState {
    pub take: String,
    pub range: PreviewRange,
    pub enhanced: bool,
    pub strength: f32,
    pub loudness_matched: bool,
    /// It previews a voice effect, not Enhance.
    pub voice_fx: bool,
    pub orig_lufs: Option<f64>,
    pub enh_lufs: Option<f64>,
}

/// Configured live "Listen enhanced" auditioning state for a take (D17.37).
#[derive(Clone, Debug)]
struct ListenEnhancedConfig {
    take: String,
    take_dir: PathBuf,
    root: PathBuf,
    tracks: Vec<String>,
    model: EnhanceModel,
    strength: f32,
    rate: u32,
    total_frames: u64,
    chunk_frames: u64,
    generation: u64,
    warning: Option<String>,
}

/// Ephemeral streaming session while playback runs with "Listen enhanced" active.
#[derive(Clone, Debug)]
struct ListenSession {
    take: String,
    job_num: u64,
    started_at: Instant,
    saw_playing: bool,
    dispatched_chunks: HashSet<u64>,
    ready_chunks: HashSet<u64>,
    seq: u64,
    in_flight: usize,
    in_flight_since: Option<Instant>,
    last_wall_s: Option<f64>,
    last_audio_s: Option<f64>,
}

#[derive(Default)]
struct State {
    next: u64,
    jobs: Vec<Job>,
    downloads: Vec<Dl>,
    worker: ProcessingWorkerStatus,
    dispatcher: Option<JoinHandle<()>>,
    cleaned: HashSet<PathBuf>,
    shutting_down: bool,
    gpu: GpuState,
    follow_wanted: Option<FollowSpec>,
    follow_pending_window: Option<FollowWindow>,
    preview_audition: Option<PreviewAuditionState>,
    listen_enhanced: Option<ListenEnhancedConfig>,
    listen_session: Option<ListenSession>,
}

impl State {
    fn job(&mut self, num: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.num == num)
    }

    fn has_work(&self) -> bool {
        self.follow_wanted.is_some()
            || self.listen_session.is_some()
            || self.jobs.iter().any(|j| !j.status.state.is_final())
            || self
                .downloads
                .iter()
                .any(|d| d.status.state == ModelDownloadState::Running)
    }

    fn trim(&mut self) {
        let finished = self
            .jobs
            .iter()
            .filter(|j| j.status.state.is_final())
            .count();
        let mut drop = finished.saturating_sub(FINISHED_KEPT);
        self.jobs.retain(|j| {
            if drop > 0 && j.status.state.is_final() {
                drop -= 1;
                false
            } else {
                true
            }
        });
        self.downloads
            .retain(|d| d.status.state == ModelDownloadState::Running);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerSlot {
    Compute,
    Download,
}

enum Wake {
    Kick,
    Worker(WorkerSlot, u64, Box<FromWorker>),
    WorkerGone(WorkerSlot, u64),
}

/// The processing part of the service.
#[derive(Default)]
pub struct Processing {
    config: Mutex<Option<Arc<ProcessingConfig>>>,
    state: Mutex<State>,
    /// Wakes the dispatcher; `None` while it does not run. Locked after `state`, never before.
    wake: Mutex<Option<mpsc::Sender<Wake>>>,
    /// Last transport state seen (0 idle, 1 recording), so position updates do not wake anyone.
    recording: AtomicU8,
    /// Where "Use GPU" is kept (`processing.toml`); `None` keeps it in memory (tests).
    settings: Mutex<Option<PathBuf>>,
}

/// `processing.toml`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct GpuSettingsFile {
    #[serde(default)]
    use_gpu: UseGpu,
}

fn load_gpu_setting(path: &Path) -> UseGpu {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| toml::from_str::<GpuSettingsFile>(&t).ok())
        .map(|f| f.use_gpu)
        .unwrap_or_default()
}

fn save_gpu_setting(path: &Path, use_gpu: UseGpu) -> io::Result<()> {
    let text = toml::to_string(&GpuSettingsFile { use_gpu }).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

fn err(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

fn job_id(num: u64) -> String {
    format!("job-{num}")
}

fn parse_job_id(id: &str) -> Option<u64> {
    id.trim().strip_prefix("job-").unwrap_or(id).parse().ok()
}

fn caller_name(by: StudioCaller) -> &'static str {
    match by {
        StudioCaller::User => "you",
        StudioCaller::Agent => "assistant",
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Service {
    /// Sets how processing runs (models folder, worker launcher; tests and start-up). Without it
    /// the first request reads [`ProcessingConfig::from_env`].
    pub fn configure_processing(&self, config: ProcessingConfig) {
        let cfg = Arc::new(config);
        self.sentinel()
            .processing_installed(cfg.installed, Source::Probe);
        *lock(&self.processing().config) = Some(cfg);
    }

    /// Where "Use GPU" is kept, and reads it from there (`None`: in memory only). The service
    /// uses `processing.toml` next to `config.toml` when it configures itself from the
    /// environment.
    pub fn configure_processing_settings(&self, path: Option<PathBuf>) {
        let use_gpu = path.as_deref().map(load_gpu_setting).unwrap_or_default();
        *lock(&self.processing().settings) = path;
        lock(&self.processing().state).gpu.use_gpu = use_gpu;
    }

    fn processing_config(&self) -> Arc<ProcessingConfig> {
        if let Some(c) = lock(&self.processing().config).as_ref() {
            return c.clone();
        }
        self.configure_processing_settings(
            crate::config::default_path().map(|p| p.with_file_name(GPU_SETTINGS_FILE)),
        );
        self.configure_processing(ProcessingConfig::from_env());
        lock(&self.processing().config)
            .clone()
            .expect("just configured")
    }

    /// Stops the worker and the dispatcher (at shutdown); queued jobs are dropped.
    pub fn stop_processing(&self) {
        let (handle, listen_root) = {
            let mut st = lock(&self.processing().state);
            st.shutting_down = true;
            let root = st.listen_enhanced.as_ref().map(|c| c.root.clone());
            st.listen_session = None;
            (st.dispatcher.take(), root)
        };
        if let Some(tx) = lock(&self.processing().wake).as_ref() {
            let _ = tx.send(Wake::Kick);
        }
        if let Some(h) = handle {
            let _ = h.join();
        }
        if let Some(root) = listen_root {
            let _ = fs::remove_dir_all(root.join(SCRATCH_DIR).join(LISTEN_DIR));
        }
    }

    /// The broadcast hook: wakes the dispatcher when a recording starts or ends. Takes no lock
    /// but the wake sender's (the studio may hold its own locks while broadcasting).
    pub(crate) fn processing_transport_changed(&self, state: StudioTransportState) {
        let now = u8::from(recording_state(state));
        let p = self.processing();
        if p.recording.swap(now, Ordering::SeqCst) != now
            && let Some(tx) = lock(&p.wake).as_ref()
        {
            let _ = tx.send(Wake::Kick);
        }
    }

    /// Whether processing jobs are running or queued, or the worker runs (for tests).
    pub fn processing_busy(&self) -> bool {
        let st = lock(&self.processing().state);
        st.dispatcher.is_some() || st.has_work()
    }

    /// Answers the processing and model requests (see [`nv_ipc::ProcessingStartRequest`] and the
    /// rest of `jobs.rs`). The client's role is already applied: MCP requests carry
    /// [`StudioCaller::Agent`], and `model-delete` never comes from MCP.
    pub(crate) fn handle_processing(&self, req: Request) -> Response {
        match req {
            Request::ProcessingStart(r) => self.processing_start(r),
            Request::ProcessingCancel(r) => self.processing_cancel(&r),
            Request::ProcessingStatus(r) => self.processing_status(&r),
            Request::ModelsList => self.models_list(),
            Request::ModelDownloadStart(r) => self.model_download_start(&r),
            Request::ModelDownloadCancel(r) => self.model_download_cancel(&r),
            Request::ModelDelete(r) => self.model_delete(&r),
            Request::ModelImport(r) => self.model_import(&r),
            Request::ModelVerify(r) => self.model_verify(&r),
            Request::ProcessingSetGpu(r) => self.processing_set_gpu(&r),
            other => err(format!("{other:?} is not a processing request")),
        }
    }

    fn worker_status(&self, st: &State) -> ProcessingWorkerStatus {
        let f = &self.sentinel().processing().worker;
        ProcessingWorkerStatus {
            available: f.is_enabled(),
            reason: (!f.is_enabled()).then(|| f.reason()).flatten(),
            ..st.worker.clone()
        }
    }

    /// Returns the active in-memory preview audition state if it belongs to `take`.
    pub(crate) fn preview_audition_for(&self, take: &str) -> Option<PreviewAuditionState> {
        lock(&self.processing().state)
            .preview_audition
            .as_ref()
            .filter(|p| p.take == take)
            .cloned()
    }

    fn processing_status(&self, r: &ProcessingStatusRequest) -> Response {
        let _ = self.processing_config();
        let versions = if r.job.is_none() {
            self.collect_all_take_versions()
        } else {
            Vec::new()
        };
        let st = lock(&self.processing().state);
        let mut jobs: Vec<ProcessingJobStatus> = st
            .jobs
            .iter()
            .filter(|j| {
                r.job
                    .as_deref()
                    .is_none_or(|id| parse_job_id(id) == Some(j.num))
            })
            .map(|j| j.status.clone())
            .collect();
        if let Some(id) = &r.job
            && jobs.is_empty()
        {
            return err(format!(
                "There is no job \"{id}\". Call processing_status without a job for the list."
            ));
        }
        // Running and queued first, then the newest finished.
        jobs.sort_by_key(|j| (j.state.is_final(), std::cmp::Reverse(parse_job_id(&j.id))));
        let listen_enhanced = st.listen_enhanced.is_some();
        let listen_enhanced_take = st.listen_enhanced.as_ref().map(|c| c.take.clone());
        let listen_enhanced_strength = st.listen_enhanced.as_ref().map(|c| c.strength);
        let listen_enhanced_warning = st.listen_enhanced.as_ref().and_then(|c| c.warning.clone());
        Response::Processing(ProcessingStatusResponse {
            status: ProcessingStatus {
                jobs,
                worker: self.worker_status(&st),
                downloads: st.downloads.iter().map(|d| d.status.clone()).collect(),
                gpu: self.gpu_status(&st),
                versions,
                listen_enhanced,
                listen_enhanced_take,
                listen_enhanced_strength,
                listen_enhanced_warning,
            },
        })
    }

    fn collect_all_take_versions(&self) -> Vec<TakeVersions> {
        let Response::StudioTakes { takes } = self.handle(Request::StudioListTakes) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for take in takes {
            if !take.path.join(VERSIONS_FILE).is_file() {
                continue;
            }
            let Ok(v) = VersionsFile::load(&take.path) else {
                continue;
            };
            let voice: Vec<String> = take
                .tracks
                .iter()
                .filter(|t| t.file != nv_record::SOUNDBOARD_TRACK_FILE && t.name != "Soundboard")
                .map(|t| t.file.clone())
                .collect();
            out.push(v.to_ipc(&take.id, &voice));
        }
        out
    }

    /// Whether jobs may use the GPU now (before a job's own model is looked at).
    fn gpu_now(&self, st: &State) -> GpuNow {
        if st.gpu.use_gpu == UseGpu::Off {
            return GpuNow::No;
        }
        match &st.gpu.probe {
            None if self.sentinel().gpu_tripped() => GpuNow::No,
            None => GpuNow::Unknown,
            Some(p) if !p.has_gpu() => GpuNow::No,
            Some(_) if self.sentinel().check_gpu().is_ok() => GpuNow::Yes,
            Some(_) => GpuNow::No,
        }
    }

    /// Whether this job would run on the GPU now: a transcription, not sent back to the CPU,
    /// with a model that fits the budget of the free memory the last probe saw.
    fn job_gpu(&self, st: &State, j: &Job, cfg: &ProcessingConfig) -> GpuNow {
        if j.force_cpu || !matches!(j.plan.model, PlanModel::Speech(_)) {
            return GpuNow::No;
        }
        match self.gpu_now(st) {
            GpuNow::Yes => {
                let free = st
                    .gpu
                    .probe
                    .as_ref()
                    .and_then(GpuProbe::best_device)
                    .map_or(0, |d| d.vram_free_mb.unwrap_or(d.vram_total_mb));
                if fits_gpu(plan_need_mb(&j.plan, &cfg.models), free) {
                    GpuNow::Yes
                } else {
                    GpuNow::No
                }
            }
            other => other,
        }
    }

    /// The backends a new worker may use.
    fn launch_choice(&self, st: &State) -> BackendChoice {
        if st.gpu.use_gpu == UseGpu::Off || self.sentinel().gpu_tripped() {
            BackendChoice::Cpu
        } else {
            BackendChoice::Auto
        }
    }

    fn gpu_status(&self, st: &State) -> ProcessingGpuStatus {
        let probe = st.gpu.probe.as_ref();
        let tripped = self.sentinel().gpu_tripped();
        let now = self.gpu_now(st);
        let reason = match (st.gpu.use_gpu, probe) {
            (UseGpu::Off, _) => Some("Use GPU is Off in Settings › Processing.".to_owned()),
            _ if tripped => Some(format!(
                "The GPU was switched off after repeated GPU failures ({}). Jobs run on the CPU; \
                 use Try GPU again in Settings › Processing.",
                self.sentinel()
                    .check_gpu()
                    .err()
                    .unwrap_or_else(|| "no reason given".into())
            )),
            (_, None) => Some(
                "Not looked for yet: the processing worker looks for a GPU when it starts for a \
                 job."
                    .to_owned(),
            ),
            (_, Some(p)) if !p.has_gpu() => Some(format!(
                "No GPU is used: {}.",
                p.note.as_deref().unwrap_or("none was found")
            )),
            _ => self.sentinel().check_gpu().err(),
        };
        ProcessingGpuStatus {
            use_gpu: st.gpu.use_gpu,
            available: now == GpuNow::Yes,
            probed: probe.is_some(),
            devices: probe.map(|p| p.devices.clone()).unwrap_or_default(),
            device: (now == GpuNow::Yes).then(|| st.gpu.label.clone()).flatten(),
            reason: (now != GpuNow::Yes).then_some(reason).flatten(),
            tripped,
        }
    }

    /// "Use GPU" and "Try GPU again" (the person only).
    fn processing_set_gpu(&self, r: &ProcessingGpuRequest) -> Response {
        if r.by == StudioCaller::Agent {
            return err(
                "Refused: the assistant cannot change Use GPU or reset the GPU safety breaker; \
                 the person does that in Settings › Processing. processing_status shows what \
                 is used.",
            );
        }
        let _ = self.processing_config();
        if let Some(use_gpu) = r.use_gpu {
            lock(&self.processing().state).gpu.use_gpu = use_gpu;
            let path = lock(&self.processing().settings).clone();
            if let Some(path) = path
                && let Err(e) = save_gpu_setting(&path, use_gpu)
            {
                self.guard().warn(
                    "processing.settings",
                    format!("Use GPU could not be saved to {}: {e}", path.display()),
                );
            }
        }
        if r.retry {
            self.sentinel().gpu_retry();
            self.guard()
                .note("processing.gpu", "Try GPU again: the GPU breaker was reset");
        }
        // Waiting jobs may run now (or must wait): let the dispatcher look again.
        self.kick();
        self.processing_status(&ProcessingStatusRequest::default())
    }

    fn processing_start(&self, r: ProcessingStartRequest) -> Response {
        match &r.job {
            ProcessingJobSpec::ChooseVersion {
                take,
                track,
                version,
                strength,
            } => {
                return self.choose_version(
                    take,
                    track.as_deref(),
                    version.as_deref(),
                    *strength,
                    r.by,
                );
            }
            ProcessingJobSpec::PreviewAudition {
                take,
                enhanced,
                strength,
                loudness_matched,
            } => {
                return self.set_preview_audition(
                    take,
                    *enhanced,
                    *strength,
                    *loudness_matched,
                    r.by,
                );
            }
            ProcessingJobSpec::ListenEnhanced {
                take,
                enabled,
                strength,
            } => {
                return self.set_listen_enhanced(take, *enabled, *strength, r.by);
            }
            ProcessingJobSpec::Enhance { .. }
            | ProcessingJobSpec::Transcribe { .. }
            | ProcessingJobSpec::VoiceFx(_) => {}
        }
        let cfg = self.processing_config();
        let kind = r.job.kind();
        let cap = match kind {
            ProcessingKind::Enhance => ProcessingCapability::Enhance,
            ProcessingKind::Transcribe => ProcessingCapability::Transcribe,
            ProcessingKind::VoiceFx => ProcessingCapability::VoiceFx,
            ProcessingKind::ChooseVersion
            | ProcessingKind::PreviewAudition
            | ProcessingKind::ListenEnhanced => {
                unreachable!("handled above")
            }
        };
        if r.by == StudioCaller::User {
            // "Until the next click": the person starting a job resets a tripped breaker.
            self.sentinel().processing_retry();
        }
        if let Err(why) = self.sentinel().check_processing(cap) {
            return err(format!(
                "{why}. Install norse-voice-enhance next to norse-voiced."
            ));
        }
        if r.by == StudioCaller::Agent {
            let st = lock(&self.processing().state);
            if let Some(j) = st
                .jobs
                .iter()
                .find(|j| j.status.by == StudioCaller::Agent && !j.status.state.is_final())
            {
                return err(format!(
                    "Refused: the assistant may run one processing job at a time, and {} is \
                     still {}. Wait for it (processing_status) or cancel it \
                     (cancel_processing).",
                    j.status.id,
                    state_word(j.status.state)
                ));
            }
        }
        let plan = match self.plan_job(&cfg, &r.job) {
            Ok(p) => p,
            Err(e) => return err(e),
        };
        let (tracks, model, strength, preview) = match &r.job {
            ProcessingJobSpec::Enhance {
                strength, preview, ..
            } => (
                plan.tracks.clone(),
                model_id(&plan.model),
                Some(strength.unwrap_or(1.0)),
                preview.is_some(),
            ),
            ProcessingJobSpec::Transcribe { .. } => {
                (plan.tracks.clone(), model_id(&plan.model), None, false)
            }
            ProcessingJobSpec::VoiceFx(a) => (
                plan.tracks.clone(),
                model_id(&plan.model),
                None,
                a.preview.is_some(),
            ),
            ProcessingJobSpec::ChooseVersion { .. }
            | ProcessingJobSpec::PreviewAudition { .. }
            | ProcessingJobSpec::ListenEnhanced { .. } => {
                unreachable!("handled above")
            }
        };
        let (status, event) = {
            let mut st = lock(&self.processing().state);
            st.next += 1;
            let num = st.next;
            let status = ProcessingJobStatus {
                id: job_id(num),
                kind,
                take: r.job.take().to_owned(),
                tracks,
                model,
                by: r.by,
                state: ProcessingState::Queued,
                progress: 0.0,
                done_s: 0.0,
                total_s: 0.0,
                eta_s: None,
                backend: None,
                device: None,
                preview,
                strength,
                outputs: Vec::new(),
                version: None,
                versions: None,
                lufs_pair: None,
                error: None,
                note: None,
            };
            st.jobs.push(Job {
                num,
                status: status.clone(),
                plan,
                cancel: false,
                resume: false,
                started: None,
                force_cpu: false,
                gpu_note: None,
            });
            self.ensure_dispatcher(&mut st, &cfg);
            (status.clone(), progress_event(&status))
        };
        self.broadcast(&event);
        Response::ProcessingJob(ProcessingJobResponse { job: status })
    }

    /// Checks the take, the tracks and the model, and makes the job's plan.
    fn plan_job(&self, cfg: &ProcessingConfig, spec: &ProcessingJobSpec) -> Result<Plan, String> {
        let take_id = spec.take();
        let take = match self.handle(Request::StudioGetTake {
            take: take_id.to_owned(),
        }) {
            Response::StudioTake { take } => take.summary,
            Response::Error { message } => {
                return Err(format!(
                    "Take \"{take_id}\" cannot be processed: {message}. Call list_takes for the \
                     take ids."
                ));
            }
            other => return Err(format!("unexpected answer from the studio: {other:?}")),
        };
        if take.state == StudioTakeState::Recording {
            return Err(format!(
                "Take \"{take_id}\" is still being recorded (or was interrupted); stop the \
                 recording, or recover the take first."
            ));
        }
        if let Response::StudioStatus { status } = self.handle(Request::StudioStatus)
            && status.take_id.as_deref() == Some(take_id)
            && recording_state(status.state)
        {
            return Err(format!(
                "Take \"{take_id}\" is being recorded now; process it after the recording stops."
            ));
        }
        let root = take
            .path
            .parent()
            .map(Path::to_path_buf)
            .ok_or("the take has no recordings folder")?;
        let checked_preview = |p: &PreviewRange| -> Result<PreviewRange, String> {
            let max = (nv_ipc::MAX_PREVIEW_SECS * f64::from(take.rate.max(1))) as u64;
            if p.to_frame <= p.from_frame || p.from_frame >= take.frames {
                return Err(format!(
                    "The preview range {}..{} holds no audio; the take has {} frames.",
                    p.from_frame, p.to_frame, take.frames
                ));
            }
            if p.to_frame - p.from_frame > max {
                return Err(format!(
                    "A preview is at most {} s long.",
                    nv_ipc::MAX_PREVIEW_SECS
                ));
            }
            Ok(PreviewRange {
                from_frame: p.from_frame,
                to_frame: p.to_frame.min(take.frames),
            })
        };
        if let ProcessingJobSpec::VoiceFx(a) = spec {
            let plan = self.plan_voice_fx(a, &take)?;
            return Ok(Plan {
                auto_model: false,
                take_dir: take.path.clone(),
                root,
                tracks: plan.tracks.clone(),
                preview: a.preview.as_ref().map(checked_preview).transpose()?,
                model: PlanModel::VoiceFx(Box::new(plan)),
                language: String::new(),
            });
        }
        let voice: Vec<_> = take
            .tracks
            .iter()
            .filter(|t| t.file != nv_record::SOUNDBOARD_TRACK_FILE && t.name != "Soundboard")
            .collect();
        let find_track = |want: &str| {
            take.tracks
                .iter()
                .find(|t| t.file == want || t.name.eq_ignore_ascii_case(want))
                .ok_or_else(|| {
                    let names: Vec<_> = take.tracks.iter().map(|t| t.file.as_str()).collect();
                    format!(
                        "Take \"{take_id}\" has no track \"{want}\"; its tracks are: {}.",
                        names.join(", ")
                    )
                })
        };
        let (track, model_req) = match spec {
            ProcessingJobSpec::Enhance { track, model, .. }
            | ProcessingJobSpec::Transcribe { track, model, .. } => (track, model),
            ProcessingJobSpec::ChooseVersion { .. }
            | ProcessingJobSpec::PreviewAudition { .. }
            | ProcessingJobSpec::ListenEnhanced { .. }
            | ProcessingJobSpec::VoiceFx(_) => {
                return Err("choose_version does not plan a worker job".into());
            }
        };
        let tracks: Vec<String> = match (spec.kind(), track) {
            (_, Some(want)) => vec![find_track(want)?.file.clone()],
            (ProcessingKind::Enhance, None) => voice.iter().map(|t| t.file.clone()).collect(),
            (ProcessingKind::Transcribe, None) => {
                voice.iter().take(1).map(|t| t.file.clone()).collect()
            }
            (
                ProcessingKind::ChooseVersion
                | ProcessingKind::PreviewAudition
                | ProcessingKind::ListenEnhanced
                | ProcessingKind::VoiceFx,
                None,
            ) => Vec::new(),
        };
        if tracks.is_empty() {
            return Err(format!("Take \"{take_id}\" has no voice track to process."));
        }
        for t in &tracks {
            if !take.path.join(t).is_file() {
                return Err(format!(
                    "The track file {t} of take \"{take_id}\" is missing on disk."
                ));
            }
        }
        let mut preview_range = None;
        let mut language = String::new();
        if let ProcessingJobSpec::Enhance {
            strength, preview, ..
        } = spec
        {
            if let Some(s) = strength
                && !(s.is_finite() && (0.0..=1.0).contains(s))
            {
                return Err("strength must be between 0 and 1.".into());
            }
            if let Some(p) = preview {
                preview_range = Some(checked_preview(p)?);
            }
        }
        if let ProcessingJobSpec::Transcribe { language: l, .. } = spec {
            language = l.clone().unwrap_or_else(|| "auto".into());
            if !matches!(language.as_str(), "auto" | "nb" | "en") {
                return Err(format!(
                    "Unknown language \"{language}\"; use auto, nb or en."
                ));
            }
        }
        let model = self.resolve_model(cfg, spec.kind(), model_req.as_deref(), &language)?;
        let auto_model =
            model_req.is_none() && matches!(model, PlanModel::Speech(SpeechModel::Whisper { .. }));
        Ok(Plan {
            auto_model,
            take_dir: take.path.clone(),
            root,
            tracks,
            preview: preview_range,
            model,
            language,
        })
    }

    /// The model for a job: named, or the default; it must be installed and checked.
    fn resolve_model(
        &self,
        cfg: &ProcessingConfig,
        kind: ProcessingKind,
        want: Option<&str>,
        language: &str,
    ) -> Result<PlanModel, String> {
        if cfg.fake {
            return match kind {
                ProcessingKind::Enhance => Ok(PlanModel::Enhance(EnhanceModel::Fake)),
                ProcessingKind::Transcribe => Ok(PlanModel::Speech(SpeechModel::Fake)),
                ProcessingKind::ChooseVersion
                | ProcessingKind::PreviewAudition
                | ProcessingKind::ListenEnhanced
                | ProcessingKind::VoiceFx => Err("choose_version uses no model".into()),
            };
        }
        let models = &cfg.models;
        let want_kind = match kind {
            ProcessingKind::Enhance => ModelKind::Enhance,
            ProcessingKind::Transcribe => ModelKind::Speech,
            ProcessingKind::ChooseVersion
            | ProcessingKind::PreviewAudition
            | ProcessingKind::ListenEnhanced
            | ProcessingKind::VoiceFx => {
                return Err("choose_version uses no model".into());
            }
        };
        let id = match (kind, want) {
            (_, Some(id)) => id.to_owned(),
            (ProcessingKind::Enhance, None) => DEFAULT_ENHANCE_MODEL.to_owned(),
            (ProcessingKind::Transcribe, None) => {
                best_speech_model(models, language).ok_or_else(|| {
                    "No speech model is downloaded. Call list_models, then download_model with \
                     a speech model id (for example nb-whisper-small for Norwegian), or download \
                     one in Settings › Models."
                        .to_string()
                })?
            }
            (
                ProcessingKind::ChooseVersion
                | ProcessingKind::PreviewAudition
                | ProcessingKind::ListenEnhanced
                | ProcessingKind::VoiceFx,
                None,
            ) => {
                return Err("choose_version uses no model".into());
            }
        };
        let Some(info) = models.find(&id) else {
            return Err(format!(
                "\"{id}\" is not on the list of models. Call list_models for the ids."
            ));
        };
        if info.kind() != want_kind {
            return Err(format!(
                "{} is not a{} model.",
                info.title(),
                match kind {
                    ProcessingKind::Enhance => "n Enhance",
                    ProcessingKind::Transcribe => " speech",
                    ProcessingKind::ChooseVersion
                    | ProcessingKind::PreviewAudition
                    | ProcessingKind::ListenEnhanced
                    | ProcessingKind::VoiceFx => "",
                }
            ));
        }
        let mut path = models.verified_path(&id).map_err(|e| e.to_string())?;
        if path.is_none()
            && matches!(
                models.status(&id).map(|s| s.state),
                Ok(ModelState::Installed { verified: false })
            )
        {
            // On disk with the right size but not checked yet: check it now.
            let _ = models.verify(&id);
            path = models.verified_path(&id).map_err(|e| e.to_string())?;
        }
        let Some(path) = path else {
            return Err(format!(
                "The model {} ({id}) is not downloaded. Call download_model with id \"{id}\" \
                 (or download it in Settings › Models), then try again.",
                info.title()
            ));
        };
        Ok(match kind {
            ProcessingKind::Enhance => {
                PlanModel::Enhance(EnhanceModel::Deepfilternet3 { archive: path })
            }
            ProcessingKind::Transcribe => PlanModel::Speech(SpeechModel::Whisper {
                path,
                id: id.clone(),
                sha256: info.sha256().to_owned(),
            }),
            ProcessingKind::ChooseVersion
            | ProcessingKind::PreviewAudition
            | ProcessingKind::ListenEnhanced
            | ProcessingKind::VoiceFx => {
                return Err("choose_version uses no model".into());
            }
        })
    }

    fn choose_version(
        &self,
        take_id: &str,
        track: Option<&str>,
        version: Option<&str>,
        strength: Option<f32>,
        by: StudioCaller,
    ) -> Response {
        let take = match self.handle(Request::StudioGetTake {
            take: take_id.to_owned(),
        }) {
            Response::StudioTake { take } => take.summary,
            Response::Error { message } => {
                return err(format!(
                    "Take \"{take_id}\" cannot be read: {message}. Call list_takes for the take ids."
                ));
            }
            other => return err(format!("unexpected answer from the studio: {other:?}")),
        };
        let voice: Vec<String> = take
            .tracks
            .iter()
            .filter(|t| t.file != nv_record::SOUNDBOARD_TRACK_FILE && t.name != "Soundboard")
            .map(|t| t.file.clone())
            .collect();

        // Read-only query when neither version nor strength is requested.
        if version.is_none() && strength.is_none() {
            let versions = match VersionsFile::load(&take.path) {
                Ok(v) => v.to_ipc(take_id, &voice),
                Err(e) => return err(format!("Could not read {VERSIONS_FILE}: {e}")),
            };
            return Response::ProcessingJob(ProcessingJobResponse {
                job: ProcessingJobStatus {
                    id: "versions".into(),
                    kind: ProcessingKind::ChooseVersion,
                    take: take_id.to_owned(),
                    tracks: voice,
                    model: String::new(),
                    by,
                    state: ProcessingState::Completed,
                    progress: 1.0,
                    done_s: 0.0,
                    total_s: 0.0,
                    eta_s: None,
                    backend: None,
                    device: None,
                    preview: false,
                    strength: None,
                    outputs: Vec::new(),
                    version: None,
                    versions: Some(versions),
                    lufs_pair: None,
                    error: None,
                    note: None,
                },
            });
        }

        if take.state == StudioTakeState::Recording {
            return err(format!(
                "Take \"{take_id}\" is still being recorded; stop the recording before choosing a version."
            ));
        }
        if let Response::StudioStatus { status } = self.handle(Request::StudioStatus)
            && recording_state(status.state)
        {
            return err(
                "A recording is active or paused; stop the recording before choosing a version.",
            );
        }

        if let Some(s) = strength
            && !(s.is_finite() && (0.0..=1.0).contains(&s))
        {
            return err("strength must be between 0 and 1.");
        }
        if let Some(v) = version
            && !matches!(v, "original" | ENHANCED_VERSION | VOICE_FX_VERSION)
        {
            return err(format!(
                "Unknown version \"{v}\"; choose \"original\", \"enhanced\" or \"voice-fx\"."
            ));
        }

        let target_tracks: Vec<String> = if let Some(want) = track {
            let Some(found) = take
                .tracks
                .iter()
                .find(|t| t.file == want || t.name.eq_ignore_ascii_case(want))
            else {
                let names: Vec<_> = take.tracks.iter().map(|t| t.file.as_str()).collect();
                return err(format!(
                    "Take \"{take_id}\" has no track \"{want}\"; its tracks are: {}.",
                    names.join(", ")
                ));
            };
            if found.file == nv_record::SOUNDBOARD_TRACK_FILE || found.name == "Soundboard" {
                return err("The soundboard track has no enhanced version; pick a voice track.");
            }
            vec![found.file.clone()]
        } else {
            if voice.is_empty() {
                return err(format!("Take \"{take_id}\" has no voice track."));
            }
            voice.clone()
        };

        let mut vf = match VersionsFile::load(&take.path) {
            Ok(v) => v,
            Err(e) => return err(format!("Could not read {VERSIONS_FILE}: {e}")),
        };
        vf.schema = 1;

        // The version whose file is asked for: strength alone is about the Enhance version.
        let (wanted, made_by) = if version == Some(VOICE_FX_VERSION) {
            (
                VOICE_FX_VERSION,
                if self.experimental().voice_fx {
                    "voice effect version yet. Run voice_fx_apply first."
                } else {
                    "version with a voice effect. Choose \"original\" or \"enhanced\"."
                },
            )
        } else {
            (
                ENHANCED_VERSION,
                "enhanced version yet. Run enhance_take first.",
            )
        };
        let has_wanted_file = |vf: &VersionsFile, file: &str| -> bool {
            vf.tracks
                .iter()
                .find(|t| t.file == file)
                .and_then(|t| t.versions.iter().find(|e| e.id == wanted))
                .is_some_and(|e| take.path.join(&e.file).is_file())
        };

        if version == Some(wanted) {
            if let Some(want) = track {
                if !has_wanted_file(&vf, &target_tracks[0]) {
                    return err(format!(
                        "Track \"{want}\" of take \"{take_id}\" has no {made_by}"
                    ));
                }
            } else if !target_tracks.iter().any(|t| has_wanted_file(&vf, t)) {
                return err(format!("Take \"{take_id}\" has no {made_by}"));
            }
        }

        let mut changed_tracks = Vec::new();
        for file in &target_tracks {
            let has_file = has_wanted_file(&vf, file);
            if version == Some(wanted) && !has_file {
                continue;
            }
            if version.is_none() && strength.is_some() && !has_file {
                continue;
            }
            let entry = match vf.tracks.iter_mut().find(|t| t.file == *file) {
                Some(t) => t,
                None => {
                    vf.tracks.push(TrackVersions {
                        file: file.clone(),
                        selected: "original".into(),
                        versions: Vec::new(),
                    });
                    vf.tracks.last_mut().expect("just pushed")
                }
            };
            if let Some(v) = version {
                entry.selected = v.to_owned();
            }
            if let Some(s) = strength
                && let Some(enh) = entry.versions.iter_mut().find(|e| e.id == ENHANCED_VERSION)
            {
                enh.strength = s;
            }
            changed_tracks.push(file.clone());
        }

        if changed_tracks.is_empty() {
            return err(format!(
                "Take \"{take_id}\" has no enhanced version to update yet. Run enhance_take first."
            ));
        }
        if let Err(e) = vf.save(&take.path) {
            return err(format!("Could not save {VERSIONS_FILE}: {e}"));
        }

        if version == Some(VOICE_FX_VERSION) {
            self.stop_listen_enhanced(take_id);
        }
        // Choosing a persisted full version supersedes an active 10 s preview audition on that take.
        {
            let mut st = lock(&self.processing().state);
            if st
                .preview_audition
                .as_ref()
                .is_some_and(|p| p.take == take_id)
            {
                st.preview_audition = None;
            }
        }

        let take_versions = vf.to_ipc(take_id, &voice);
        let status = ProcessingJobStatus {
            id: "versions".into(),
            kind: ProcessingKind::ChooseVersion,
            take: take_id.to_owned(),
            tracks: changed_tracks,
            model: String::new(),
            by,
            state: ProcessingState::Completed,
            progress: 1.0,
            done_s: 0.0,
            total_s: 0.0,
            eta_s: None,
            backend: None,
            device: None,
            preview: false,
            strength,
            outputs: Vec::new(),
            version: version.map(str::to_owned),
            versions: Some(take_versions),
            lufs_pair: None,
            error: None,
            note: None,
        };
        let event = progress_event(&status);
        self.broadcast(&event);
        Response::ProcessingJob(ProcessingJobResponse { job: status })
    }

    fn set_preview_audition(
        &self,
        take_id: &str,
        enhanced: bool,
        strength: f32,
        loudness_matched: bool,
        by: StudioCaller,
    ) -> Response {
        if !(strength.is_finite() && (0.0..=1.0).contains(&strength)) {
            return err("strength must be between 0 and 1.");
        }
        let mut st = lock(&self.processing().state);
        // The preview of a voice effect has no A and B: off is what is chosen for the take.
        st.preview_audition
            .take_if(|p| p.take == take_id && p.voice_fx && !enhanced);
        if let Some(p) = st.preview_audition.as_mut()
            && p.take == take_id
        {
            p.enhanced = enhanced;
            p.strength = strength;
            p.loudness_matched = loudness_matched;
        }
        Response::ProcessingJob(ProcessingJobResponse {
            job: ProcessingJobStatus {
                id: "preview-audition".into(),
                kind: ProcessingKind::PreviewAudition,
                take: take_id.to_owned(),
                tracks: Vec::new(),
                model: String::new(),
                by,
                state: ProcessingState::Completed,
                progress: 1.0,
                done_s: 0.0,
                total_s: 0.0,
                eta_s: None,
                backend: None,
                device: None,
                preview: true,
                strength: Some(strength),
                outputs: Vec::new(),
                version: Some(if enhanced { "enhanced" } else { "original" }.into()),
                versions: None,
                lufs_pair: None,
                error: None,
                note: None,
            },
        })
    }

    /// "Listen enhanced" plays the original with live Enhance; it is switched off when a version
    /// with a voice effect is chosen, so that is what is heard.
    fn stop_listen_enhanced(&self, take_id: &str) {
        let on = lock(&self.processing().state)
            .listen_enhanced
            .as_ref()
            .is_some_and(|c| c.take == take_id);
        if on {
            self.set_listen_enhanced(take_id, false, None, StudioCaller::User);
        }
    }

    fn playback_tracks_for_listen(&self, take: &nv_ipc::StudioTakeSummary) -> Vec<String> {
        let (selected_names, _muted) = self.studio_playback_tracks_for_mixer(&take.path);
        if !selected_names.is_empty() {
            let mut files = Vec::new();
            for name in &selected_names {
                if let Some(t) = take.tracks.iter().find(|t| {
                    t.name == *name
                        && t.file != nv_record::SOUNDBOARD_TRACK_FILE
                        && t.name != "Soundboard"
                        && take.path.join(&t.file).is_file()
                }) {
                    files.push(t.file.clone());
                }
            }
            if !files.is_empty() {
                return files;
            }
        }
        if let Some(mix) = take
            .tracks
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case("mix") && take.path.join(&t.file).is_file())
        {
            return vec![mix.file.clone()];
        }
        take.tracks
            .iter()
            .filter(|t| {
                t.file != nv_record::SOUNDBOARD_TRACK_FILE
                    && t.name != "Soundboard"
                    && take.path.join(&t.file).is_file()
            })
            .map(|t| t.file.clone())
            .collect()
    }

    fn set_listen_enhanced(
        &self,
        take_id: &str,
        enabled: bool,
        strength: Option<f32>,
        by: StudioCaller,
    ) -> Response {
        if by == StudioCaller::Agent {
            return err(
                "Refused: the assistant cannot toggle live Listen enhanced; use enhance_take \
                 and choose_version instead.",
            );
        }
        if let Some(s) = strength
            && !(s.is_finite() && (0.0..=1.0).contains(&s))
        {
            return err("strength must be between 0 and 1.");
        }
        let cfg = self.processing_config();

        if !enabled {
            let (prev_root, prev_take, eff_strength) = {
                let mut st = lock(&self.processing().state);
                let prev = st.listen_enhanced.take();
                st.listen_session = None;
                let s = strength.unwrap_or_else(|| prev.as_ref().map_or(0.7, |p| p.strength));
                (
                    prev.as_ref().map(|p| p.root.clone()),
                    prev.map(|p| p.take),
                    s,
                )
            };
            if let Some(root) = prev_root {
                let _ = fs::remove_dir_all(root.join(SCRATCH_DIR).join(LISTEN_DIR));
            }
            self.kick();
            let status = listen_job_status(
                prev_take.as_deref().unwrap_or(take_id),
                false,
                eff_strength,
                None,
                Vec::new(),
            );
            let ev = ProcessingJobEvent {
                job: Box::new(status.clone()),
            };
            self.broadcast(&Event::ProcessingDone(ev));
            return Response::ProcessingJob(ProcessingJobResponse { job: status });
        }

        if let Err(why) = self
            .sentinel()
            .check_processing(ProcessingCapability::Enhance)
        {
            return err(format!(
                "{why}. Install norse-voice-enhance next to norse-voiced."
            ));
        }

        let take = match self.handle(Request::StudioGetTake {
            take: take_id.to_owned(),
        }) {
            Response::StudioTake { take } => take.summary,
            Response::Error { message } => {
                return err(format!("Take \"{take_id}\" cannot be enhanced: {message}."));
            }
            other => return err(format!("unexpected answer from the studio: {other:?}")),
        };
        if take.state == StudioTakeState::Recording {
            return err(format!(
                "Take \"{take_id}\" is still being recorded; stop the recording first."
            ));
        }
        let tracks = self.playback_tracks_for_listen(&take);
        if tracks.is_empty() {
            return err(format!("Take \"{take_id}\" has no voice track to enhance."));
        }
        let root = take
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| take.path.clone());
        let PlanModel::Enhance(model) =
            (match self.resolve_model(&cfg, ProcessingKind::Enhance, None, "") {
                Ok(m) => m,
                Err(e) => return err(e),
            })
        else {
            return err("no Enhance model available");
        };

        let pb_now = self.playback_now();
        let recording = self.recording_now();
        let playing_this = pb_now.as_ref().is_some_and(|pb| {
            matches!(pb.state, PlaybackStatus::Playing | PlaybackStatus::Paused)
                && playback_matches_take(pb, take_id, &take.path)
        });

        let (eff_strength, warning, status_tracks) = {
            let mut st = lock(&self.processing().state);
            let same_take = st
                .listen_enhanced
                .as_ref()
                .is_some_and(|c| c.take == take_id);
            let prev_gen = st.listen_enhanced.as_ref().map_or(0, |c| c.generation);
            let prev_strength = st.listen_enhanced.as_ref().map_or(0.7, |c| c.strength);
            let eff_strength = strength.unwrap_or(prev_strength).clamp(0.0, 1.0);
            let rate = take.rate.max(1);
            let chunk_frames = (u64::from(rate) * LISTEN_CHUNK_SECS).max(1);
            let total_frames = take
                .frames
                .max(take.tracks.iter().map(|t| t.frames).max().unwrap_or(0));

            let same_tracks = st
                .listen_enhanced
                .as_ref()
                .is_some_and(|c| c.tracks == tracks);
            let generation = if same_take && same_tracks {
                prev_gen.max(1)
            } else {
                prev_gen + 1
            };
            let warn = if recording {
                Some("Waiting for the recording to finish".to_owned())
            } else if same_take {
                st.listen_enhanced.as_ref().and_then(|c| c.warning.clone())
            } else {
                None
            };
            let new_cfg = ListenEnhancedConfig {
                take: take_id.to_owned(),
                take_dir: take.path.clone(),
                root: root.clone(),
                tracks: tracks.clone(),
                model,
                strength: eff_strength,
                rate,
                total_frames,
                chunk_frames,
                generation,
                warning: warn.clone(),
            };
            if !same_take || !same_tracks {
                st.listen_session = None;
                let _ = fs::remove_dir_all(root.join(SCRATCH_DIR).join(LISTEN_DIR));
            }
            if playing_this && !recording {
                let _ = prepare_listen_dir(&new_cfg);
                let _ = write_listen_manifest(&new_cfg, true);
                let need_session = st.listen_session.as_ref().is_none_or(|s| s.take != take_id);
                if need_session {
                    st.next += 1;
                    let job_num = st.next;
                    st.listen_session = Some(ListenSession::new(take_id, job_num, true));
                }
                self.ensure_dispatcher(&mut st, &cfg);
            }
            st.listen_enhanced = Some(new_cfg);
            (eff_strength, warn, tracks)
        };
        if playing_this && !recording {
            self.kick();
        }
        let status = listen_job_status(take_id, true, eff_strength, warning, status_tracks);
        self.broadcast(&Event::ProcessingProgress(ProcessingJobEvent {
            job: Box::new(status.clone()),
        }));
        Response::ProcessingJob(ProcessingJobResponse { job: status })
    }

    /// Called by `studio_resolve_take_for_playback` just before audio playback starts.
    /// Returns `true` when live "Listen enhanced" is enabled for `take_id` (so playback uses
    /// the original take WAVs and blends live-enhanced chunks in `playback.rs`).
    pub(crate) fn processing_on_playback_starting(&self, take_id: &str) -> bool {
        let cfg_env = self.processing_config();
        let take = match self.handle(Request::StudioGetTake {
            take: take_id.to_owned(),
        }) {
            Response::StudioTake { take } => Some(take.summary),
            _ => None,
        };
        let tracks = take
            .as_ref()
            .map(|t| self.playback_tracks_for_listen(t))
            .unwrap_or_default();
        let recording = self.recording_now();

        let started = {
            let mut st = lock(&self.processing().state);
            let Some(mut cfg) = st.listen_enhanced.take() else {
                return false;
            };
            if cfg.take != take_id {
                st.listen_enhanced = Some(cfg);
                return false;
            }
            if !tracks.is_empty() && cfg.tracks != tracks {
                cfg.tracks = tracks;
                cfg.generation += 1;
                let _ = fs::remove_dir_all(listen_dir(&cfg.root, &cfg.take));
            }
            cfg.warning = if recording {
                Some("Waiting for the recording to finish".to_owned())
            } else {
                None
            };
            if !recording {
                let _ = prepare_listen_dir(&cfg);
                let _ = write_listen_manifest(&cfg, true);
                st.next += 1;
                let job_num = st.next;
                st.listen_session = Some(ListenSession::new(take_id, job_num, false));
                self.ensure_dispatcher(&mut st, &cfg_env);
            }
            st.listen_enhanced = Some(cfg);
            true
        };
        if started && !recording {
            self.kick();
        }
        started
    }

    fn playback_now(&self) -> Option<PlaybackState> {
        match self.audio_status() {
            Response::AudioStatus { status } => status.playback.map(|p| *p),
            _ => None,
        }
    }

    fn processing_cancel(&self, r: &ProcessingCancelRequest) -> Response {
        let mut st = lock(&self.processing().state);
        let Some(num) = parse_job_id(&r.job) else {
            return err(format!("\"{}\" is not a job id (job-1, job-2, …).", r.job));
        };
        let Some(job) = st.job(num) else {
            return err(format!(
                "There is no job \"{}\". Call processing_status for the list.",
                r.job
            ));
        };
        if r.by == StudioCaller::Agent && job.status.by != StudioCaller::Agent {
            return err(
                "Refused: the assistant can only cancel its own jobs; this one was started in \
                 the app.",
            );
        }
        if job.status.state.is_final() {
            return err(format!(
                "{} has already {}.",
                job.status.id,
                state_word(job.status.state)
            ));
        }
        job.cancel = true;
        let status = job.status.clone();
        drop(st);
        self.kick();
        Response::ProcessingJob(ProcessingJobResponse { job: status })
    }

    fn models_list(&self) -> Response {
        let cfg = self.processing_config();
        let st = lock(&self.processing().state);
        let models = cfg
            .models
            .list()
            .into_iter()
            .map(|s| model_summary(s, &st))
            .collect();
        Response::Models(ModelsResponse {
            dir: cfg.models.dir().to_path_buf(),
            free_bytes: cfg.models.free_space().ok(),
            models,
        })
    }

    fn model_download_start(&self, r: &ModelIdRequest) -> Response {
        let cfg = self.processing_config();
        let Some(info) = cfg.models.find(&r.id) else {
            return err(format!(
                "\"{}\" is not on the list of models. Call list_models for the ids; only models \
                 on that list can be downloaded.",
                r.id
            ));
        };
        if r.by == StudioCaller::User {
            self.sentinel().processing_retry();
        }
        if let Err(why) = self
            .sentinel()
            .check_processing(ProcessingCapability::Download)
        {
            return err(why);
        }
        let mut status = ModelDownloadStatus {
            id: info.id().to_owned(),
            title: info.title().to_owned(),
            by: r.by,
            state: ModelDownloadState::Running,
            bytes: 0,
            total: info.bytes(),
            bytes_per_s: 0.0,
            eta_s: None,
            error: None,
        };
        if matches!(cfg.models.verified_path(info.id()), Ok(Some(_))) {
            status.state = ModelDownloadState::Completed;
            status.bytes = info.bytes();
            return Response::ModelDownload(ModelDownloadResponse { download: status });
        }
        let event =
            {
                let mut st = lock(&self.processing().state);
                if let Some(d) = st.downloads.iter().find(|d| {
                    d.status.id == info.id() && d.status.state == ModelDownloadState::Running
                }) {
                    return Response::ModelDownload(ModelDownloadResponse {
                        download: d.status.clone(),
                    });
                }
                if r.by == StudioCaller::Agent
                    && let Some(d) = st
                        .downloads
                        .iter()
                        .find(|d| d.status.state == ModelDownloadState::Running)
                {
                    return err(format!(
                        "Refused: a model download is already running (\"{}\"). The assistant \
                         can start the next one when it has finished or been cancelled.",
                        d.status.id
                    ));
                }
                st.next += 1;
                let num = st.next;
                st.downloads.push(Dl {
                    num,
                    status: status.clone(),
                    sent: false,
                    cancel: false,
                    cancel_sent: false,
                });
                self.ensure_dispatcher(&mut st, &cfg);
                model_event(&status)
            };
        self.broadcast(&event);
        Response::ModelDownload(ModelDownloadResponse { download: status })
    }

    fn model_download_cancel(&self, r: &ModelIdRequest) -> Response {
        let mut st = lock(&self.processing().state);
        let Some(d) = st
            .downloads
            .iter_mut()
            .find(|d| d.status.id == r.id && d.status.state == ModelDownloadState::Running)
        else {
            return err(format!("No download of \"{}\" is running.", r.id));
        };
        if r.by == StudioCaller::Agent && d.status.by != StudioCaller::Agent {
            return err(
                "Refused: the assistant can only cancel downloads it started; this one was \
                 started in the app.",
            );
        }
        d.cancel = true;
        let status = d.status.clone();
        drop(st);
        self.kick();
        Response::ModelDownload(ModelDownloadResponse { download: status })
    }

    fn model_delete(&self, r: &ModelIdRequest) -> Response {
        let cfg = self.processing_config();
        if cfg.models.find(&r.id).is_none() {
            return err(format!(
                "\"{}\" is not on the list of models. Call models-list for the ids.",
                r.id
            ));
        }
        {
            let st = lock(&self.processing().state);
            let in_use =
                st.jobs
                    .iter()
                    .any(|j| !j.status.state.is_final() && j.status.model == r.id)
                    || st.downloads.iter().any(|d| {
                        d.status.id == r.id && d.status.state == ModelDownloadState::Running
                    });
            if in_use {
                return err(format!(
                    "The model {} is in use by a job or a download; cancel it first.",
                    r.id
                ));
            }
        }
        match cfg.models.delete(&r.id) {
            Ok(freed) => Response::ModelDeleted(ModelDeletedResponse {
                id: r.id.clone(),
                freed_bytes: freed,
            }),
            Err(e) => err(format!("The model {} could not be deleted: {e}.", r.id)),
        }
    }

    fn model_import(&self, r: &ModelImportRequest) -> Response {
        if r.by == StudioCaller::Agent {
            return err(
                "Refused: the assistant cannot import local model files; do that in Settings › \
                 Models.",
            );
        }
        let cfg = self.processing_config();
        if let Some(id) = r.id.as_deref() {
            if cfg.models.find(id).is_none() {
                return err(format!(
                    "\"{id}\" is not on the list of models. Call models-list for the ids."
                ));
            }
            if model_in_use(&lock(&self.processing().state), id) {
                return err(format!(
                    "The model {id} is in use by a job or a download; cancel it first."
                ));
            }
        }
        let report = match r.id.as_deref() {
            Some(id) => cfg.models.import_file_as(id, &r.path),
            None => cfg.models.import_file(&r.path),
        };
        let report = match report {
            Ok(rep) => rep,
            Err(e) => return err(format!("Could not import the model file: {e}.")),
        };
        let status = match cfg.models.status(report.id) {
            Ok(s) => s,
            Err(e) => {
                return err(format!(
                    "Imported the model, but could not read its state: {e}."
                ));
            }
        };
        let st = lock(&self.processing().state);
        Response::ModelImported(ModelImportedResponse {
            model: model_summary(status, &st),
            replaced: report.replaced,
        })
    }

    fn model_verify(&self, r: &ModelIdRequest) -> Response {
        if r.by == StudioCaller::Agent {
            return err(
                "Refused: the assistant cannot verify local model files; do that in Settings › \
                 Models.",
            );
        }
        let cfg = self.processing_config();
        if cfg.models.find(&r.id).is_none() {
            return err(format!(
                "\"{}\" is not on the list of models. Call models-list for the ids.",
                r.id
            ));
        }
        let status = match cfg.models.verify(&r.id) {
            Ok(s) => s,
            Err(e) => return err(format!("Could not verify {}: {e}.", r.id)),
        };
        let verified = matches!(status.state, ModelState::Installed { verified: true });
        let st = lock(&self.processing().state);
        Response::ModelVerified(ModelVerifiedResponse {
            model: model_summary(status, &st),
            verified,
        })
    }

    fn kick(&self) {
        if let Some(tx) = lock(&self.processing().wake).as_ref() {
            let _ = tx.send(Wake::Kick);
        }
    }

    /// Starts the dispatcher if it does not run (called with the state locked), or wakes it.
    fn ensure_dispatcher(&self, st: &mut State, cfg: &Arc<ProcessingConfig>) {
        if st.dispatcher.is_some() && !st.shutting_down {
            self.kick();
            return;
        }
        if st.shutting_down {
            return;
        }
        let (tx, rx) = mpsc::channel();
        *lock(&self.processing().wake) = Some(tx.clone());
        let weak = self.me();
        let cfg = cfg.clone();
        match std::thread::Builder::new()
            .name("nv-processing".into())
            .spawn(move || dispatch(&weak, &rx, &tx, &cfg))
        {
            Ok(h) => st.dispatcher = Some(h),
            Err(e) => {
                *lock(&self.processing().wake) = None;
                self.guard().warn("processing.dispatcher", e.to_string());
            }
        }
    }

    fn loaded_script_text(&self) -> Option<String> {
        let Response::StudioScript {
            script: Some(script),
            ..
        } = self.handle(Request::StudioGetScript)
        else {
            return None;
        };
        let mut out = String::new();
        for line in script.lines {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&line.text);
        }
        (!out.is_empty()).then_some(out)
    }

    /// True when the Follow-voice speech aligner would run on the CPU with the current settings.
    pub(crate) fn follow_would_run_on_cpu(&self) -> bool {
        let script_text = self.loaded_script_text();
        let cfg = self.processing_config();
        let st = lock(&self.processing().state);
        self.select_follow_spec(&st, &cfg, "auto", script_text.as_deref())
            .is_none_or(|(_, on_cpu, _, _)| on_cpu)
    }

    /// Starts or stops the internal live Follow-voice session. Follow is the ONLY CPU compute
    /// job allowed concurrently with recording (`D17.32` #11). Returns whether Follow runs on CPU.
    pub(crate) fn set_follow_active(&self, active: bool, language: &str) -> bool {
        let script_text = self.loaded_script_text();
        let cfg = self.processing_config();
        let mut st = lock(&self.processing().state);
        if !active {
            let had = st.follow_wanted.take().is_some();
            st.follow_pending_window = None;
            let on_cpu = self
                .select_follow_spec(&st, &cfg, language, script_text.as_deref())
                .is_none_or(|(_, cpu, _, _)| cpu);
            let need_kick =
                had && (st.dispatcher.is_some() || lock(&self.processing().wake).is_some());
            drop(st);
            if need_kick {
                self.kick();
            }
            return on_cpu;
        }

        let Some((model, on_cpu, threads, device)) =
            self.select_follow_spec(&st, &cfg, language, script_text.as_deref())
        else {
            st.follow_wanted = None;
            st.follow_pending_window = None;
            return true;
        };

        if let Some(cur) = &st.follow_wanted
            && cur.job.model == model
            && cur.job.language == language
            && cur.job.device == device
            && cur.job.threads == threads
        {
            return cur.on_cpu;
        }

        st.next += 1;
        let num = st.next;
        st.follow_wanted = Some(FollowSpec {
            job: FollowJob {
                job: num,
                model,
                language: language.to_owned(),
                threads,
                device,
            },
            root: cfg.models.dir().to_path_buf(),
            on_cpu,
        });
        st.follow_pending_window = None;
        self.ensure_dispatcher(&mut st, &cfg);
        drop(st);
        self.kick();
        on_cpu
    }

    /// Queues the latest rolling 3 s 16 kHz mono window for the running Follow worker.
    pub(crate) fn push_follow_window(&self, win: FollowWindow) {
        let should_kick = {
            let mut st = lock(&self.processing().state);
            if st.follow_wanted.is_none() {
                false
            } else {
                st.follow_pending_window = Some(win);
                true
            }
        };
        if should_kick {
            self.kick();
        }
    }

    fn select_follow_spec(
        &self,
        st: &State,
        cfg: &ProcessingConfig,
        language: &str,
        script_text: Option<&str>,
    ) -> Option<(SpeechModel, bool, u32, JobDevice)> {
        if !cfg.installed || !self.sentinel().processing().worker.is_enabled() {
            return None;
        }
        if cfg.fake {
            return Some((SpeechModel::Fake, true, 2, JobDevice::Cpu));
        }
        if self
            .sentinel()
            .check_processing(ProcessingCapability::Transcribe)
            .is_err()
        {
            return None;
        }
        let cpu_cores =
            std::thread::available_parallelism().map_or(4, |n| u32::try_from(n.get()).unwrap_or(4));
        // Too few processors means no speech model, so the tests always see eight. The choice by
        // number of processors is tested on its own (`select_follow_model_for`).
        #[cfg(test)]
        let cpu_cores = cpu_cores.max(8);
        let (has_gpu, vram_free_mb) = if self.gpu_now(st) == GpuNow::Yes {
            let free = st
                .gpu
                .probe
                .as_ref()
                .and_then(GpuProbe::best_device)
                .map_or(0, |d| d.vram_free_mb.unwrap_or(d.vram_total_mb));
            (true, free)
        } else {
            (false, 0)
        };
        let machine = Machine {
            gpu: has_gpu,
            vram_mb: u32::try_from(vram_free_mb).unwrap_or(u32::MAX),
            ram_mb: 8 * 1024,
            cores: cpu_cores,
        };
        select_follow_model_for(&cfg.models, &machine, vram_free_mb, language, script_text)
    }
}

fn select_follow_model_for(
    models: &ModelManager,
    machine: &Machine,
    vram_free_mb: u64,
    language: &str,
    script_text: Option<&str>,
) -> Option<(SpeechModel, bool, u32, JobDevice)> {
    let lang = follow_language(language, script_text);
    let picked = pick_follow_model(machine, lang)?;
    if let Some((path, sha)) = models
        .verified_path(picked.model.id)
        .ok()
        .flatten()
        .zip(models.find(picked.model.id))
    {
        return Some((
            SpeechModel::Whisper {
                path,
                id: picked.model.id.to_owned(),
                sha256: sha.sha256().to_owned(),
            },
            !picked.gpu,
            picked.threads,
            if picked.gpu {
                JobDevice::Gpu
            } else {
                JobDevice::Cpu
            },
        ));
    }
    let candidates: &[(&str, bool)] = match (lang == Language::Nb, picked.gpu, machine.cores >= 8) {
        (true, true, _) => &[
            ("nb-whisper-small", true),
            ("nb-whisper-base", false),
            ("nb-whisper-tiny", false),
            ("whisper-small", true),
            ("whisper-base", false),
            ("whisper-tiny", false),
        ],
        (true, false, true) => &[
            ("nb-whisper-base", false),
            ("nb-whisper-tiny", false),
            ("whisper-base", false),
            ("whisper-tiny", false),
        ],
        (true, false, false) => &[
            ("nb-whisper-tiny", false),
            ("nb-whisper-base", false),
            ("whisper-tiny", false),
            ("whisper-base", false),
        ],
        (false, true, _) => &[
            ("whisper-small", true),
            ("whisper-base", false),
            ("whisper-tiny", false),
        ],
        (false, false, true) => &[("whisper-base", false), ("whisper-tiny", false)],
        (false, false, false) => &[("whisper-tiny", false), ("whisper-base", false)],
    };
    let budget_mb = if machine.gpu {
        gpu_budget_mb(vram_free_mb)
    } else {
        0
    };
    for &(id, use_gpu) in candidates {
        if !use_gpu && machine.cores < 6 {
            continue;
        }
        if let Some(info) = models.find(id)
            && let Ok(Some(path)) = models.verified_path(id)
        {
            let fits = !use_gpu
                || (budget_mb > 0 && fits_gpu(gpu_need_mb(id, info.bytes()), vram_free_mb));
            if use_gpu && !fits {
                continue;
            }
            return Some((
                SpeechModel::Whisper {
                    path,
                    id: id.to_owned(),
                    sha256: info.sha256().to_owned(),
                },
                !use_gpu,
                2,
                if use_gpu {
                    JobDevice::Gpu
                } else {
                    JobDevice::Cpu
                },
            ));
        }
    }
    None
}

fn state_word(s: ProcessingState) -> &'static str {
    match s {
        ProcessingState::Queued => "queued",
        ProcessingState::WaitingForRecording => "waiting for the recording to finish",
        ProcessingState::Running => "running",
        ProcessingState::Completed => "finished",
        ProcessingState::Failed => "failed",
        ProcessingState::Cancelled => "been cancelled",
    }
}

fn model_id(m: &PlanModel) -> String {
    match m {
        PlanModel::Enhance(EnhanceModel::Fake) | PlanModel::Speech(SpeechModel::Fake) => {
            FAKE_MODEL.into()
        }
        PlanModel::Enhance(EnhanceModel::Deepfilternet3 { .. }) => DEFAULT_ENHANCE_MODEL.into(),
        PlanModel::Speech(SpeechModel::Whisper { id, .. }) => id.clone(),
        PlanModel::VoiceFx(_) => VOICE_FX_VERSION.into(),
    }
}

/// The best installed speech model for `language`: NB-Whisper for Norwegian, the others for the
/// rest; the biggest of those.
fn best_speech_model(models: &ModelManager, language: &str) -> Option<String> {
    let mut installed: Vec<_> = models
        .list()
        .into_iter()
        .filter(|s| {
            s.model.kind() == ModelKind::Speech && matches!(s.state, ModelState::Installed { .. })
        })
        .collect();
    let norwegian = |id: &str| id.starts_with("nb-");
    installed.sort_by_key(|s| {
        let preferred = if language == "nb" {
            norwegian(s.model.id())
        } else {
            !norwegian(s.model.id())
        };
        (preferred, s.model.bytes())
    });
    installed.last().map(|s| s.model.id().to_owned())
}

/// The installed speech models (ids and file sizes).
fn installed_speech(models: &ModelManager) -> Vec<(String, u64)> {
    models
        .list()
        .into_iter()
        .filter(|s| {
            s.model.kind() == ModelKind::Speech && matches!(s.state, ModelState::Installed { .. })
        })
        .map(|s| (s.model.id().to_owned(), s.model.bytes()))
        .collect()
}

/// The GPU memory a job's model needs, in MB (for a model not named: the smallest installed).
fn plan_need_mb(plan: &Plan, models: &ModelManager) -> u64 {
    match &plan.model {
        PlanModel::Speech(SpeechModel::Fake) => gpu_need_mb(FAKE_MODEL, 0),
        PlanModel::Speech(SpeechModel::Whisper { id, path, .. }) => {
            let named = gpu_need_mb(id, fs::metadata(path).map_or(0, |m| m.len()));
            if plan.auto_model {
                installed_speech(models)
                    .iter()
                    .map(|(id, bytes)| gpu_need_mb(id, *bytes))
                    .min()
                    .map_or(named, |m| m.min(named))
            } else {
                named
            }
        }
        PlanModel::Enhance(_) | PlanModel::VoiceFx(_) => u64::MAX,
    }
}

fn speech_language(code: &str) -> Language {
    match code.trim().to_ascii_lowercase().as_str() {
        "nb" | "nn" | "no" => Language::Nb,
        "en" => Language::En,
        _ => Language::Auto,
    }
}

fn looks_norwegian_script(text: &str) -> bool {
    if text
        .chars()
        .any(|c| matches!(c, 'æ' | 'ø' | 'å' | 'Æ' | 'Ø' | 'Å'))
    {
        return true;
    }
    const STRONG: &[&str] = &[
        "ikke",
        "eller",
        "dette",
        "denne",
        "disse",
        "velkommen",
        "hvordan",
        "norsk",
        "norge",
        "bokmal",
        "nynorsk",
        "opptak",
        "stemmen",
        "mikrofonen",
        "sammen",
        "snakker",
    ];
    const COMMON: &[&str] = &[
        "og", "det", "til", "jeg", "som", "har", "skal", "fra", "hun", "han", "deg", "seg", "oss",
        "dere", "hva", "hvor", "etter", "blir", "mye", "litt", "alle", "hei", "takk", "god",
        "morgen", "dag", "kan", "vil", "med",
    ];
    let mut common_hits = 0usize;
    for raw in text.split(|c: char| !c.is_alphabetic()) {
        if raw.is_empty() {
            continue;
        }
        let w = raw.to_ascii_lowercase();
        if STRONG.contains(&w.as_str()) {
            return true;
        }
        if COMMON.contains(&w.as_str()) {
            common_hits += 1;
            if common_hits >= 2 {
                return true;
            }
        }
    }
    false
}

fn follow_language(language: &str, script_text: Option<&str>) -> Language {
    match speech_language(language) {
        Language::Nb => Language::Nb,
        Language::En => Language::En,
        Language::Auto => {
            if script_text.is_some_and(looks_norwegian_script) {
                Language::Nb
            } else {
                Language::Auto
            }
        }
    }
}

/// A note for people when a job asked for the GPU ran on the CPU.
fn fallback_note(fb: &GpuFallback) -> String {
    match fb.kind {
        FailKind::GpuMemory => format!("Ran on the CPU: {}.", fb.message),
        _ => format!(
            "The GPU stopped responding, so this ran on the CPU ({}).",
            fb.message
        ),
    }
}

fn recording_state(s: StudioTransportState) -> bool {
    matches!(
        s,
        StudioTransportState::CountIn
            | StudioTransportState::Recording
            | StudioTransportState::Paused
    )
}

fn progress_event(s: &ProcessingJobStatus) -> Event {
    let body = ProcessingJobEvent {
        job: Box::new(s.clone()),
    };
    match s.state {
        ProcessingState::Completed => Event::ProcessingDone(body),
        ProcessingState::Failed | ProcessingState::Cancelled => Event::ProcessingFailed(body),
        _ => Event::ProcessingProgress(body),
    }
}

fn model_in_use(st: &State, id: &str) -> bool {
    st.jobs
        .iter()
        .any(|j| !j.status.state.is_final() && j.status.model == id)
        || st
            .downloads
            .iter()
            .any(|d| d.status.id == id && d.status.state == ModelDownloadState::Running)
}

fn model_summary(s: ModelStatus, st: &State) -> ModelSummary {
    ModelSummary {
        id: s.model.id().to_owned(),
        title: s.model.title().to_owned(),
        kind: match s.model.kind() {
            ModelKind::Enhance => "enhance",
            ModelKind::Speech => "speech",
        }
        .to_owned(),
        file_name: s.model.file_name().to_owned(),
        bytes: s.model.bytes(),
        sha256: s.model.sha256().to_owned(),
        licence: s.model.licence().to_owned(),
        host: s.model.host().to_owned(),
        page: s.model.page().to_owned(),
        consent: s.model.consent_text(),
        state: match s.state {
            ModelState::Missing => ModelInstallState::Missing,
            ModelState::Partial { bytes } => ModelInstallState::Partial { part_bytes: bytes },
            ModelState::Installed { verified } => ModelInstallState::Installed { verified },
            ModelState::Corrupt { reason } => ModelInstallState::Corrupt { reason },
        },
        disk_bytes: s.disk_bytes,
        download: st
            .downloads
            .iter()
            .find(|d| d.status.id == s.model.id())
            .map(|d| d.status.clone()),
    }
}

fn model_event(s: &ModelDownloadStatus) -> Event {
    Event::ModelProgress(ModelProgressEvent {
        download: Box::new(s.clone()),
    })
}

// ----- the dispatcher ----------------------------------------------------------------------------

/// The live worker, owned by the dispatcher thread.
struct Live {
    id: u64,
    conn: WorkerConn,
    reader: Option<JoinHandle<()>>,
    root: PathBuf,
    ready: bool,
    backend: String,
    reported_pid: Option<u32>,
    reported_device: Option<String>,
    reported_sandbox: Option<String>,
    /// What it was started with (`--backend`).
    choice: BackendChoice,
    /// The running compute job was sent to the GPU.
    compute_gpu: bool,
    /// True when the active compute job is a live Follow-voice session.
    compute_is_follow: bool,
    /// True if this worker ever ran a Follow session (exits promptly once Follow stops).
    had_follow: bool,
    /// When the oldest unanswered `FollowWindow` was dispatched.
    follow_awaiting: Option<Instant>,
    /// True when the active compute job is a live ListenEnhance session.
    compute_is_listen: bool,
    /// True if this worker ever ran a ListenEnhance session (exits promptly when done).
    had_listen: bool,
    started: Instant,
    last_msg: Instant,
    compute: Option<u64>,
    downloads: HashSet<u64>,
    cancel_deadline: Option<(u64, Instant)>,
    suspended: Option<u64>,
    shutdown_sent: bool,
}

impl Live {
    fn send(&mut self, msg: &ToWorker) -> io::Result<()> {
        nv_ipc::send(&mut self.conn.stream, msg)?;
        self.conn.stream.flush()
    }

    fn busy(&self) -> bool {
        self.compute.is_some() || !self.downloads.is_empty()
    }

    /// Kills the worker (or ends a test worker's thread) and reaps it.
    fn kill(mut self) {
        let _ = self.conn.stream.shutdown(std::net::Shutdown::Both);
        if let Some(mut c) = self.conn.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.conn.thread.take() {
            let _ = t.join();
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }

    /// The worker went away by itself: reap it.
    fn reap(mut self) {
        if let Some(mut c) = self.conn.child.take() {
            let _ = c.wait();
        }
        if let Some(t) = self.conn.thread.take() {
            let _ = t.join();
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

fn read_worker(stream: UnixStream, tx: &mpsc::Sender<Wake>, slot: WorkerSlot, id: u64) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        match nv_ipc::read_line_limited(&mut reader, &mut line, worker::MAX_LINE) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<FromWorker>(line.trim_end()) {
            Ok(m) => {
                if tx.send(Wake::Worker(slot, id, Box::new(m))).is_err() {
                    return;
                }
            }
            // A line we cannot read is a broken worker: treat it as gone.
            Err(_) => break,
        }
    }
    let _ = tx.send(Wake::WorkerGone(slot, id));
}

fn sync_worker_status(st: &mut State, live: Option<&Live>, download_live: Option<&Live>) {
    st.worker = match live.or(download_live) {
        Some(w) => ProcessingWorkerStatus {
            running: true,
            pid: w
                .reported_pid
                .or_else(|| w.conn.child.as_ref().map(Child::id)),
            backend: (!w.backend.is_empty()).then(|| w.backend.clone()),
            device: w.reported_device.clone(),
            sandbox: w.reported_sandbox.clone(),
            available: true,
            reason: None,
        },
        None => ProcessingWorkerStatus::default(),
    };
}

/// What one pass of the dispatcher decided.
enum Next {
    Wait(Option<Duration>),
    Exit,
}

fn dispatch(
    weak: &Weak<Service>,
    rx: &mpsc::Receiver<Wake>,
    tx: &mpsc::Sender<Wake>,
    cfg: &Arc<ProcessingConfig>,
) {
    let mut live: Option<Live> = None;
    let mut download_live: Option<Live> = None;
    let mut next_id: u64 = 0;
    let mut wake = Some(Wake::Kick);
    loop {
        let Some(svc) = weak.upgrade() else {
            if let Some(l) = live.take() {
                l.kill();
            }
            if let Some(dl) = download_live.take() {
                dl.kill();
            }
            return;
        };
        if let Some(w) = wake.take() {
            svc.on_wake(w, &mut live, &mut download_live);
        }
        // Drain what is already there before deciding.
        while let Ok(w) = rx.try_recv() {
            svc.on_wake(w, &mut live, &mut download_live);
        }
        let next = svc.step(&mut live, &mut download_live, &mut next_id, cfg, tx);
        drop(svc);
        match next {
            Next::Exit => return,
            Next::Wait(timeout) => {
                wake = match timeout {
                    Some(t) => match rx.recv_timeout(t) {
                        Ok(w) => Some(w),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => Some(Wake::Kick),
                    },
                    None => rx.recv().ok(),
                };
            }
        }
    }
}

impl Service {
    fn on_wake(&self, w: Wake, live: &mut Option<Live>, download_live: &mut Option<Live>) {
        match w {
            Wake::Kick => {}
            Wake::Worker(slot, id, msg) => {
                let matches = match slot {
                    WorkerSlot::Compute => live.as_mut(),
                    WorkerSlot::Download => download_live.as_mut(),
                };
                let Some(l) = matches.filter(|l| l.id == id) else {
                    return;
                };
                l.last_msg = Instant::now();
                self.on_worker_message(slot, *msg, live, download_live);
            }
            Wake::WorkerGone(slot, id) => match slot {
                WorkerSlot::Compute => {
                    if !live.as_ref().is_some_and(|l| l.id == id) {
                        return;
                    }
                    let l = live.take().expect("checked");
                    let expected = !l.busy();
                    let was_follow = l.compute_is_follow;
                    let follow_job = l.compute.filter(|_| was_follow);
                    let started = l.ready;
                    // A worker that dies during a GPU job: most likely the GPU driver. The GPU
                    // breaker counts it, and the job runs again on the CPU.
                    let gpu_job = l.compute.filter(|_| l.compute_gpu && !was_follow);
                    let jobs: Vec<u64> = l
                        .compute
                        .filter(|_| gpu_job.is_none() && !was_follow)
                        .into_iter()
                        .collect();
                    l.reap();
                    if let Some(job) = follow_job {
                        let mut st = lock(&self.processing().state);
                        if st.follow_wanted.as_ref().map(|f| f.job.job) == Some(job) {
                            st.follow_wanted = None;
                            st.follow_pending_window = None;
                        }
                    }
                    if let Some(num) = gpu_job {
                        let why = "The processing worker stopped during a GPU job (the GPU \
                                   driver may have failed)";
                        self.guard().warn("processing.gpu", why);
                        self.sentinel().gpu_failed(why);
                        self.requeue_on_cpu(num, "The GPU stopped responding");
                    }
                    self.worker_gone(
                        &jobs,
                        "The processing worker stopped unexpectedly",
                        !expected && gpu_job.is_none(),
                    );
                    sync_worker_status(
                        &mut lock(&self.processing().state),
                        live.as_ref(),
                        download_live.as_ref(),
                    );
                    if !started {
                        // It died before it said `ready`: starting it again would fail again.
                        let why = "The processing worker stopped while starting";
                        self.sentinel().processing_worker_failed(why);
                        let mut events = Vec::new();
                        self.fail_waiting_jobs(why, &mut events);
                        for e in &events {
                            self.broadcast(e);
                        }
                    }
                }
                WorkerSlot::Download => {
                    if !download_live.as_ref().is_some_and(|l| l.id == id) {
                        return;
                    }
                    let dl = download_live.take().expect("checked");
                    let expected = !dl.busy();
                    let started = dl.ready;
                    let jobs: Vec<u64> = dl.downloads.iter().copied().collect();
                    dl.reap();
                    self.worker_gone(
                        &jobs,
                        "The processing worker stopped unexpectedly",
                        !expected,
                    );
                    sync_worker_status(
                        &mut lock(&self.processing().state),
                        live.as_ref(),
                        download_live.as_ref(),
                    );
                    if !started {
                        let why = "The processing worker stopped while starting";
                        self.sentinel().processing_worker_failed(why);
                        let mut events = Vec::new();
                        self.fail_waiting_downloads(why, &mut events);
                        for e in &events {
                            self.broadcast(e);
                        }
                    }
                }
            },
        }
    }

    /// A job the GPU failed: back in the queue for the CPU (from the start).
    fn requeue_on_cpu(&self, num: u64, why: &str) {
        let event = {
            let mut st = lock(&self.processing().state);
            let Some(j) = st.job(num) else { return };
            remove_scratch(&j.plan.root, num);
            if j.cancel {
                j.status.state = ProcessingState::Cancelled;
                j.status.note = None;
            } else {
                j.force_cpu = true;
                j.gpu_note = Some(fallback_note(&GpuFallback {
                    kind: FailKind::GpuFailed,
                    message: why.to_owned(),
                }));
                j.resume = false;
                j.status.state = ProcessingState::Queued;
                j.status.progress = 0.0;
                j.status.done_s = 0.0;
                j.status.backend = None;
                j.status.device = None;
                j.status.note = Some(format!("{why}. It runs again on the CPU."));
            }
            j.status.eta_s = None;
            progress_event(&j.status)
        };
        self.broadcast(&event);
    }

    /// Marks the worker's jobs failed after it went away or was killed.
    fn worker_gone(&self, jobs: &[u64], why: &str, count: bool) {
        let mut events = Vec::new();
        {
            let mut st = lock(&self.processing().state);
            for &num in jobs {
                if let Some(j) = st.job(num) {
                    let cancelled = j.cancel;
                    j.status.state = if cancelled {
                        ProcessingState::Cancelled
                    } else {
                        ProcessingState::Failed
                    };
                    j.status.error = (!cancelled).then(|| {
                        format!("{why}. Try again; if it keeps happening, check the service log.")
                    });
                    j.status.eta_s = None;
                    remove_scratch(&j.plan.root, num);
                    events.push(progress_event(&j.status));
                }
                if let Some(d) = st.downloads.iter_mut().find(|d| d.num == num) {
                    d.status.state = if d.cancel {
                        ModelDownloadState::Cancelled
                    } else {
                        ModelDownloadState::Failed
                    };
                    d.status.error = (!d.cancel).then(|| format!("{why}."));
                    events.push(model_event(&d.status));
                }
            }
            st.trim();
        }
        if count && !jobs.is_empty() {
            self.sentinel().processing_worker_failed(why);
        }
        for e in &events {
            self.broadcast(e);
        }
    }

    fn on_worker_message(
        &self,
        slot: WorkerSlot,
        msg: FromWorker,
        live: &mut Option<Live>,
        download_live: &mut Option<Live>,
    ) {
        let is_compute_slot = slot == WorkerSlot::Compute;
        let has_slot = if is_compute_slot {
            live.is_some()
        } else {
            download_live.is_some()
        };
        if !has_slot {
            return;
        }
        match msg {
            FromWorker::Ready {
                protocol,
                backend,
                pid,
                sandbox,
                devices,
                gpu_note,
                device,
            } => {
                if protocol != worker::PROTOCOL {
                    let l = if is_compute_slot {
                        live.take().expect("live")
                    } else {
                        download_live.take().expect("download_live")
                    };
                    l.kill();
                    self.worker_gone(&[], "", false);
                    sync_worker_status(
                        &mut lock(&self.processing().state),
                        live.as_ref(),
                        download_live.as_ref(),
                    );
                    self.guard().warn(
                        "processing.worker",
                        format!(
                            "the worker speaks protocol {protocol}, the service {}; reinstall \
                             Norse Voice",
                            worker::PROTOCOL
                        ),
                    );
                    self.sentinel()
                        .processing_worker_failed("the worker has another protocol version");
                    return;
                }
                if !sandbox.starts_with("landlock") || sandbox.contains("partial") {
                    self.guard().note(
                        "processing.sandbox",
                        format!("The processing worker runs with sandbox: {sandbox}"),
                    );
                }
                {
                    let l = if is_compute_slot {
                        live.as_mut().expect("live")
                    } else {
                        download_live.as_mut().expect("download_live")
                    };
                    l.ready = true;
                    l.backend.clone_from(&backend);
                    l.reported_pid = Some(pid);
                    l.reported_device.clone_from(&device);
                    l.reported_sandbox = Some(sandbox);
                }
                let mut st = lock(&self.processing().state);
                if is_compute_slot
                    && live
                        .as_ref()
                        .is_some_and(|l| l.choice != BackendChoice::Cpu)
                {
                    // The worker probed: keep what it found (a CPU-only worker probes nothing,
                    // so the last probe stays).
                    let probe = GpuProbe {
                        backend,
                        devices,
                        note: gpu_note,
                    };
                    self.sentinel().gpu_probed(probe.has_gpu(), &probe.backend);
                    st.gpu.label = device;
                    st.gpu.probe = Some(probe);
                }
                sync_worker_status(&mut st, live.as_ref(), download_live.as_ref());
            }
            FromWorker::Progress {
                job,
                fraction,
                done_s,
                total_s,
            } => {
                let event = {
                    let mut st = lock(&self.processing().state);
                    let Some(j) = st.job(job) else { return };
                    if j.status.state != ProcessingState::Running {
                        return;
                    }
                    j.status.progress = fraction.clamp(0.0, 1.0);
                    j.status.done_s = done_s;
                    j.status.total_s = total_s;
                    j.status.eta_s = j.started.and_then(|t| {
                        let f = f64::from(j.status.progress);
                        (f > 0.02).then(|| t.elapsed().as_secs_f64() * (1.0 - f) / f)
                    });
                    progress_event(&j.status)
                };
                self.broadcast(&event);
            }
            FromWorker::ModelProgress {
                job,
                bytes,
                total,
                bytes_per_s,
                eta_s,
            } => {
                let event = {
                    let mut st = lock(&self.processing().state);
                    let Some(d) = st.downloads.iter_mut().find(|d| d.num == job) else {
                        return;
                    };
                    d.status.bytes = bytes;
                    d.status.total = total;
                    d.status.bytes_per_s = bytes_per_s;
                    d.status.eta_s = eta_s;
                    model_event(&d.status)
                };
                self.broadcast(&event);
            }
            FromWorker::FollowWords {
                job,
                seq,
                start_s,
                end_s,
                words,
            } => {
                if let Some(l) = live.as_mut().filter(|_| is_compute_slot)
                    && l.compute == Some(job)
                    && l.compute_is_follow
                {
                    l.follow_awaiting = None;
                    self.on_follow_words(job, seq, start_s, end_s, words);
                }
            }
            FromWorker::ListenEnhanceChunkReady {
                job,
                chunk_index,
                wall_s,
                audio_s,
                ..
            } => {
                if let Some(l) = live.as_mut().filter(|_| is_compute_slot)
                    && l.compute == Some(job)
                    && l.compute_is_listen
                {
                    let mut st = lock(&self.processing().state);
                    if let Some(sess) = st.listen_session.as_mut()
                        && sess.job_num == job
                    {
                        sess.in_flight = sess.in_flight.saturating_sub(1);
                        if sess.in_flight == 0 {
                            sess.in_flight_since = None;
                        }
                        sess.ready_chunks.insert(chunk_index);
                        sess.last_wall_s = Some(wall_s);
                        sess.last_audio_s = Some(audio_s);
                    }
                }
            }
            FromWorker::Done {
                job,
                outputs,
                backend,
                device,
                gpu_fallback,
                ..
            } => {
                if is_compute_slot
                    && let Some(l) = live.as_mut()
                    && l.compute == Some(job)
                {
                    let was_follow = l.compute_is_follow;
                    let was_listen = l.compute_is_listen;
                    l.compute = None;
                    l.compute_gpu = false;
                    l.compute_is_follow = false;
                    l.compute_is_listen = false;
                    l.follow_awaiting = None;
                    if l.cancel_deadline.is_some_and(|(j, _)| j == job) {
                        l.cancel_deadline = None;
                    }
                    if was_follow {
                        if let Some(fb) = &gpu_fallback
                            && fb.kind == FailKind::GpuFailed
                        {
                            self.guard().warn(
                                "processing.gpu",
                                format!("follow-{job} fell back to the CPU: {}", fb.message),
                            );
                            self.sentinel().gpu_failed(&fb.message);
                        }
                        return;
                    }
                    if was_listen {
                        return;
                    }
                    if let Some(fb) = &gpu_fallback
                        && fb.kind == FailKind::GpuFailed
                    {
                        self.guard().warn(
                            "processing.gpu",
                            format!("job-{job} fell back to the CPU: {}", fb.message),
                        );
                        self.sentinel().gpu_failed(&fb.message);
                    }
                    {
                        let mut st = lock(&self.processing().state);
                        if let Some(j) = st.job(job) {
                            j.status.backend = Some(backend);
                            j.status.device = device;
                        }
                    }
                    self.job_done(job, &outputs, gpu_fallback.as_ref().map(fallback_note));
                } else if !is_compute_slot
                    && let Some(dl) = download_live.as_mut()
                    && dl.downloads.remove(&job)
                {
                    self.download_ended(job, ModelDownloadState::Completed, None);
                }
            }
            FromWorker::Failed { job, kind, message } => {
                if is_compute_slot
                    && let Some(l) = live.as_mut()
                    && l.compute == Some(job)
                {
                    let was_follow = l.compute_is_follow;
                    let was_listen = l.compute_is_listen;
                    l.compute = None;
                    l.compute_gpu = false;
                    l.compute_is_follow = false;
                    l.compute_is_listen = false;
                    l.follow_awaiting = None;
                    if kind == FailKind::GpuFailed {
                        self.guard().warn(
                            "processing.gpu",
                            format!("job-{job} failed on the GPU: {message}"),
                        );
                        self.sentinel().gpu_failed(&message);
                    }
                    if l.cancel_deadline.is_some_and(|(j, _)| j == job) {
                        l.cancel_deadline = None;
                    }
                    if l.suspended == Some(job) {
                        l.suspended = None;
                    }
                    if was_follow {
                        if !matches!(kind, FailKind::Cancelled | FailKind::Suspended) {
                            self.guard().warn(
                                "studio.follow",
                                format!("Follow voice fallback to voice-only: {message}"),
                            );
                            let mut st = lock(&self.processing().state);
                            if st.follow_wanted.as_ref().map(|f| f.job.job) == Some(job) {
                                st.follow_wanted = None;
                                st.follow_pending_window = None;
                            }
                        }
                        return;
                    }
                    if was_listen {
                        if !matches!(kind, FailKind::Cancelled | FailKind::Suspended) {
                            self.guard().warn(
                                "studio.listen_enhanced",
                                format!("Listen enhanced stopped: {message}"),
                            );
                            let ev = {
                                let mut st = lock(&self.processing().state);
                                if st.listen_session.as_ref().is_some_and(|s| s.job_num == job) {
                                    st.listen_session = None;
                                }
                                if let Some(cfg) = st.listen_enhanced.as_mut() {
                                    cfg.warning = Some(message.clone());
                                    let _ = fs::remove_dir_all(
                                        cfg.root.join(SCRATCH_DIR).join(LISTEN_DIR),
                                    );
                                    Some(Event::ProcessingProgress(ProcessingJobEvent {
                                        job: Box::new(listen_job_status(
                                            &cfg.take,
                                            true,
                                            cfg.strength,
                                            cfg.warning.clone(),
                                            cfg.tracks.clone(),
                                        )),
                                    }))
                                } else {
                                    None
                                }
                            };
                            if let Some(ev) = ev {
                                self.broadcast(&ev);
                            }
                        }
                        return;
                    }
                    self.job_failed(job, kind, &message);
                } else if !is_compute_slot
                    && let Some(dl) = download_live.as_mut()
                    && dl.downloads.remove(&job)
                {
                    let state = if kind == FailKind::Cancelled {
                        ModelDownloadState::Cancelled
                    } else {
                        ModelDownloadState::Failed
                    };
                    self.download_ended(job, state, Some(message));
                } else if job == 0 {
                    self.guard().warn("processing.worker", message);
                }
            }
        }
    }

    fn download_ended(&self, num: u64, state: ModelDownloadState, error: Option<String>) {
        let event = {
            let mut st = lock(&self.processing().state);
            let Some(d) = st.downloads.iter_mut().find(|d| d.num == num) else {
                return;
            };
            d.status.state = state;
            if state == ModelDownloadState::Completed {
                d.status.bytes = d.status.total;
                d.status.eta_s = None;
            }
            d.status.error = error.filter(|_| state == ModelDownloadState::Failed);
            let e = model_event(&d.status);
            st.trim();
            e
        };
        self.broadcast(&event);
    }

    /// Moves a finished job's files into the take. `note` says, for example, that a GPU job ran
    /// on the CPU.
    fn job_done(&self, num: u64, outputs: &[PathBuf], note: Option<String>) {
        let (plan, status) = {
            let mut st = lock(&self.processing().state);
            let Some(j) = st.job(num) else { return };
            (j.plan.clone(), j.status.clone())
        };
        let scratch = scratch_dir(&plan.root, num);
        let result = commit(&plan, &status, &scratch, outputs);
        remove_scratch(&plan.root, num);
        let event = {
            let mut st = lock(&self.processing().state);
            let mut new_preview = None;
            let mut chosen = false;
            let e = {
                let Some(j) = st.job(num) else { return };
                match result {
                    Ok(out) => {
                        j.status.state = ProcessingState::Completed;
                        j.status.progress = 1.0;
                        j.status.done_s = j.status.total_s;
                        j.status.outputs = out.files;
                        j.status.version = out.version;
                        j.status.versions = out.versions;
                        j.status.lufs_pair = out.lufs_pair;
                        if let Some(range) = plan.preview {
                            new_preview = Some(PreviewAuditionState {
                                take: j.status.take.clone(),
                                range,
                                enhanced: true,
                                strength: j.status.strength.unwrap_or(1.0),
                                // A voice effect is heard as loud as its version will be.
                                loudness_matched: !matches!(plan.model, PlanModel::VoiceFx(_)),
                                voice_fx: matches!(plan.model, PlanModel::VoiceFx(_)),
                                orig_lufs: out.lufs_pair.map(|(a, _)| a),
                                enh_lufs: out.lufs_pair.map(|(_, b)| b),
                            });
                        }
                    }
                    Err(e) => {
                        j.status.state = ProcessingState::Failed;
                        j.status.error = Some(format!(
                            "The result could not be stored in the take: {e}. Check that the \
                             recordings folder can be written."
                        ));
                    }
                }
                j.status.eta_s = None;
                j.status.note = note.or_else(|| j.gpu_note.take());
                if let PlanModel::VoiceFx(p) = &plan.model
                    && j.status.state == ProcessingState::Completed
                {
                    j.status.note.clone_from(&p.note);
                    chosen = p.select;
                }
                progress_event(&j.status)
            };
            if let Some(p) = new_preview {
                st.preview_audition = Some(p);
            }
            if chosen {
                st.preview_audition.take_if(|p| p.take == status.take);
            }
            st.trim();
            (e, chosen)
        };
        if event.1 {
            self.stop_listen_enhanced(&status.take);
        }
        self.broadcast(&event.0);
    }

    fn job_failed(&self, num: u64, kind: FailKind, message: &str) {
        let event = {
            let mut st = lock(&self.processing().state);
            let Some(j) = st.job(num) else { return };
            match kind {
                FailKind::Suspended if !j.cancel => {
                    // A recording started: back in the queue. Enhance continues from its partial
                    // files; a transcription starts over.
                    j.status.state = ProcessingState::WaitingForRecording;
                    j.status.note = Some("Waiting for the recording to finish".into());
                    j.status.eta_s = None;
                    if matches!(j.plan.model, PlanModel::Enhance(_)) {
                        j.resume = true;
                    } else {
                        remove_scratch(&j.plan.root, num);
                    }
                }
                FailKind::GpuFailed | FailKind::GpuMemory if !j.cancel => {
                    // A GPU-only job (sent during a recording) the GPU could not take: it waits
                    // for the recording to end and then runs on the CPU.
                    j.force_cpu = true;
                    j.gpu_note = Some(fallback_note(&GpuFallback {
                        kind,
                        message: message.trim_end_matches('.').to_owned(),
                    }));
                    j.resume = false;
                    // The next step makes it queued again when no recording runs.
                    j.status.state = ProcessingState::WaitingForRecording;
                    j.status.progress = 0.0;
                    j.status.done_s = 0.0;
                    j.status.eta_s = None;
                    j.status.backend = None;
                    j.status.device = None;
                    j.status.note = Some(format!(
                        "{}. It runs on the CPU when the recording ends.",
                        message.trim_end_matches('.')
                    ));
                    remove_scratch(&j.plan.root, num);
                }
                FailKind::Cancelled | FailKind::Suspended => {
                    j.status.state = ProcessingState::Cancelled;
                    j.status.eta_s = None;
                    remove_scratch(&j.plan.root, num);
                }
                _ => {
                    j.status.state = ProcessingState::Failed;
                    j.status.error = Some(fail_text(kind, message));
                    j.status.eta_s = None;
                    remove_scratch(&j.plan.root, num);
                }
            }
            let e = progress_event(&j.status);
            st.trim();
            e
        };
        self.broadcast(&event);
    }

    /// One pass: deadlines, cancels, the recording, the next job and downloads. Returns how long
    /// to wait, or that the dispatcher may end.
    fn step(
        &self,
        live: &mut Option<Live>,
        download_live: &mut Option<Live>,
        next_id: &mut u64,
        cfg: &Arc<ProcessingConfig>,
        tx: &mpsc::Sender<Wake>,
    ) -> Next {
        // Shutting down: stop everything.
        if lock(&self.processing().state).shutting_down {
            if let Some(l) = live.take() {
                l.kill();
            }
            if let Some(dl) = download_live.take() {
                dl.kill();
            }
            let mut st = lock(&self.processing().state);
            st.worker = ProcessingWorkerStatus::default();
            *lock(&self.processing().wake) = None;
            return Next::Exit;
        }

        let mut events = Vec::new();
        let mut status_dirty = false;

        // Deadlines for the compute worker.
        if let Some(l) = live.as_ref() {
            let silent = l.last_msg.elapsed();
            let follow_hung = l.compute_is_follow
                && l.follow_awaiting
                    .is_some_and(|t| t.elapsed() >= cfg.watchdog);
            let listen_in_flight = l.compute_is_listen
                && lock(&self.processing().state)
                    .listen_session
                    .as_ref()
                    .and_then(|s| s.in_flight_since)
                    .is_some_and(|t| t.elapsed() >= cfg.watchdog);
            let non_follow_hung =
                !l.compute_is_follow && !l.compute_is_listen && l.busy() && silent >= cfg.watchdog;
            let why = if !l.ready && l.started.elapsed() >= cfg.ready_timeout {
                Some("The processing worker did not start in time")
            } else if follow_hung || listen_in_flight || non_follow_hung {
                Some("The processing worker stopped answering and was stopped")
            } else if l.cancel_deadline.is_some_and(|(_, t)| Instant::now() >= t) {
                Some("The processing worker did not stop when asked and was stopped")
            } else {
                None
            };
            if let Some(why) = why {
                let l = live.take().expect("live");
                let cancelling = l.cancel_deadline.is_some();
                let was_follow = l.compute_is_follow;
                let was_listen = l.compute_is_listen;
                let follow_job = l.compute.filter(|_| was_follow);
                // A hang during a GPU job: the GPU breaker counts it, and the job runs again on
                // the CPU.
                let gpu_job = l.compute.filter(|_| {
                    l.compute_gpu && !cancelling && l.ready && !was_follow && !was_listen
                });
                let jobs: Vec<u64> = l
                    .compute
                    .filter(|_| gpu_job.is_none() && !was_follow && !was_listen)
                    .into_iter()
                    .collect();
                let never_ready = !l.ready;
                let pid = l.conn.child.as_ref().map(Child::id);
                l.kill();
                if let Some(job) = follow_job {
                    let mut st = lock(&self.processing().state);
                    if st.follow_wanted.as_ref().map(|f| f.job.job) == Some(job) {
                        st.follow_wanted = None;
                        st.follow_pending_window = None;
                    }
                }
                if was_listen {
                    let mut st = lock(&self.processing().state);
                    st.listen_session = None;
                    if let Some(c) = st.listen_enhanced.as_ref() {
                        let _ = fs::remove_dir_all(c.root.join(SCRATCH_DIR).join(LISTEN_DIR));
                    }
                }
                self.guard()
                    .warn("processing.watchdog", format!("{why} (pid {pid:?})"));
                if let Some(num) = gpu_job {
                    self.sentinel().gpu_failed(why);
                    self.requeue_on_cpu(num, "The GPU stopped answering");
                }
                // A hang counts against the breaker; a slow cancel does not.
                let count = !cancelling
                    && gpu_job.is_none()
                    && ((!was_follow && !was_listen) || !jobs.is_empty());
                self.worker_gone(&jobs, why, count);
                if jobs.is_empty() && count {
                    self.sentinel().processing_worker_failed(why);
                }
                if never_ready {
                    // Starting it again would hang again: fail what waits for it.
                    self.fail_waiting_jobs(why, &mut events);
                }
                status_dirty = true;
            }
        }

        // Deadlines for the short-lived download worker.
        if let Some(dl) = download_live.as_ref() {
            let silent = dl.last_msg.elapsed();
            let why = if !dl.ready && dl.started.elapsed() >= cfg.ready_timeout {
                Some("The processing worker did not start in time")
            } else if dl.busy() && silent >= cfg.watchdog {
                Some("The processing worker stopped answering and was stopped")
            } else {
                None
            };
            if let Some(why) = why {
                let dl = download_live.take().expect("download_live");
                let jobs: Vec<u64> = dl.downloads.iter().copied().collect();
                let never_ready = !dl.ready;
                let pid = dl.conn.child.as_ref().map(Child::id);
                dl.kill();
                self.guard()
                    .warn("processing.watchdog", format!("{why} (pid {pid:?})"));
                self.worker_gone(&jobs, why, true);
                if jobs.is_empty() {
                    self.sentinel().processing_worker_failed(why);
                }
                if never_ready {
                    self.fail_waiting_downloads(why, &mut events);
                }
                status_dirty = true;
            }
        }
        if status_dirty {
            sync_worker_status(
                &mut lock(&self.processing().state),
                live.as_ref(),
                download_live.as_ref(),
            );
        }

        // Cancels of queued jobs, Follow session stops, and downloads not sent yet.
        let mut to_compute: Vec<ToWorker> = Vec::new();
        let mut to_download: Vec<ToWorker> = Vec::new();
        {
            let mut st = lock(&self.processing().state);
            let running_compute = live.as_ref().and_then(|l| l.compute);
            if let Some(l) = live.as_mut()
                && l.compute_is_follow
                && let Some(job) = l.compute
                && st.follow_wanted.as_ref().map(|f| f.job.job) != Some(job)
                && l.cancel_deadline.is_none()
            {
                l.cancel_deadline = Some((job, Instant::now() + CANCEL_GRACE));
                to_compute.push(ToWorker::Cancel { job });
            }
            for j in st
                .jobs
                .iter_mut()
                .filter(|j| j.cancel && !j.status.state.is_final())
            {
                if running_compute == Some(j.num) {
                    if let Some(l) = live.as_mut()
                        && l.cancel_deadline.is_none()
                    {
                        l.cancel_deadline = Some((j.num, Instant::now() + CANCEL_GRACE));
                        to_compute.push(ToWorker::Cancel { job: j.num });
                    }
                } else if j.status.state != ProcessingState::Running {
                    j.status.state = ProcessingState::Cancelled;
                    j.status.note = None;
                    remove_scratch(&j.plan.root, j.num);
                    events.push(progress_event(&j.status));
                }
            }
            for d in st
                .downloads
                .iter_mut()
                .filter(|d| d.cancel && d.status.state == ModelDownloadState::Running)
            {
                if d.sent {
                    if !d.cancel_sent {
                        d.cancel_sent = true;
                        to_download.push(ToWorker::Cancel { job: d.num });
                    }
                } else {
                    d.status.state = ModelDownloadState::Cancelled;
                    events.push(model_event(&d.status));
                }
            }
            st.trim();
        }
        if let Some(l) = live.as_mut() {
            for m in &to_compute {
                let _ = l.send(m);
            }
        }
        if let Some(dl) = download_live.as_mut() {
            for m in &to_download {
                let _ = dl.send(m);
            }
        }

        // The recording: CPU jobs wait, GPU jobs may run (asked without our locks: the studio
        // takes its own).
        let recording = self.recording_now();
        let pb_now = self.playback_now();
        self.processing()
            .recording
            .store(u8::from(recording), Ordering::SeqCst);
        if recording
            && let Some(l) = live.as_mut()
            && let Some(job) = l.compute
            && !l.compute_gpu
            && !l.compute_is_follow
            && !l.compute_is_listen
            && l.suspended != Some(job)
            && l.cancel_deadline.is_none()
        {
            l.suspended = Some(job);
            let _ = l.send(&ToWorker::Suspend { job });
        }

        // Reconcile active live "Listen enhanced" session with recording and playback state.
        {
            let mut st = lock(&self.processing().state);
            let mut cleanup_root: Option<PathBuf> = None;
            let mut stop_listen_job: Option<u64> = None;
            let mut warn_changed = false;

            let take_matches = pb_now.as_ref().is_some_and(|pb| {
                st.listen_enhanced
                    .as_ref()
                    .is_some_and(|c| playback_matches_take(pb, &c.take, &c.take_dir))
            });
            let listen_cfg_missing = st.listen_enhanced.is_none();
            if let Some(sess) = st.listen_session.as_mut() {
                if recording {
                    stop_listen_job = Some(sess.job_num);
                    if let Some(cfg_l) = st.listen_enhanced.as_mut() {
                        cleanup_root = Some(cfg_l.root.clone());
                        if cfg_l.warning.as_deref() != Some("Waiting for the recording to finish") {
                            cfg_l.warning = Some("Waiting for the recording to finish".into());
                            warn_changed = true;
                        }
                    }
                    st.listen_session = None;
                } else {
                    let playing_or_paused = take_matches
                        && pb_now.as_ref().is_some_and(|pb| {
                            matches!(pb.state, PlaybackStatus::Playing | PlaybackStatus::Paused)
                        });
                    if playing_or_paused {
                        sess.saw_playing = true;
                        let lag = pb_now
                            .as_ref()
                            .is_some_and(|pb| pb.warnings.iter().any(|w| w == LISTEN_LAG_WARNING));
                        if let Some(cfg_l) = st.listen_enhanced.as_mut() {
                            let want = lag.then(|| LISTEN_LAG_WARNING.to_owned());
                            if cfg_l.warning != want {
                                cfg_l.warning = want;
                                warn_changed = true;
                            }
                        }
                    } else if sess.saw_playing
                        || sess.started_at.elapsed() >= Duration::from_millis(500)
                        || listen_cfg_missing
                    {
                        stop_listen_job = Some(sess.job_num);
                        if let Some(cfg_l) = st.listen_enhanced.as_mut() {
                            cleanup_root = Some(cfg_l.root.clone());
                            if cfg_l.warning.take().is_some() {
                                warn_changed = true;
                            }
                        }
                        st.listen_session = None;
                    }
                }
            } else if !recording
                && let Some(cfg_l) = st.listen_enhanced.as_mut()
                && cfg_l.warning.as_deref() == Some("Waiting for the recording to finish")
            {
                cfg_l.warning = None;
                warn_changed = true;
            }

            if let Some(job) = stop_listen_job
                && let Some(l) = live.as_mut()
                && l.compute_is_listen
                && l.compute == Some(job)
                && l.cancel_deadline.is_none()
            {
                l.cancel_deadline = Some((job, Instant::now() + CANCEL_GRACE));
                let _ = l.send(&ToWorker::Cancel { job });
            }
            if let Some(root) = cleanup_root {
                let _ = fs::remove_dir_all(root.join(SCRATCH_DIR).join(LISTEN_DIR));
            }
            if warn_changed && let Some(cfg_l) = st.listen_enhanced.as_ref() {
                events.push(Event::ProcessingProgress(ProcessingJobEvent {
                    job: Box::new(listen_job_status(
                        &cfg_l.take,
                        true,
                        cfg_l.strength,
                        cfg_l.warning.clone(),
                        cfg_l.tracks.clone(),
                    )),
                }));
            }
        }

        // Queued jobs: waiting or queued; and the next one to run, with where it may run. During
        // a recording only a job the GPU can take may run (and then only on the GPU); a
        // transcription waits for a probe when no worker has looked for a GPU yet.
        let mut next_job: Option<(u64, Plan, bool, JobDevice)> = None;
        let mut probe_root: Option<PathBuf> = None;
        let choice;
        {
            let mut st = lock(&self.processing().state);
            choice = self.launch_choice(&st);
            let busy = live.as_ref().is_some_and(|l| l.compute.is_some());
            let waiting: Vec<(u64, GpuNow)> = st
                .jobs
                .iter()
                .filter(|j| {
                    matches!(
                        j.status.state,
                        ProcessingState::Queued | ProcessingState::WaitingForRecording
                    )
                })
                .map(|j| (j.num, self.job_gpu(&st, j, cfg)))
                .collect();
            for (num, gpu) in waiting {
                let Some(j) = st.job(num) else { continue };
                let may_run = !recording || gpu == GpuNow::Yes;
                let want = if may_run {
                    ProcessingState::Queued
                } else {
                    ProcessingState::WaitingForRecording
                };
                if j.status.state != want {
                    j.status.state = want;
                    j.status.note =
                        (!may_run).then(|| "Waiting for the recording to finish".into());
                    events.push(progress_event(&j.status));
                }
                if may_run && !busy && next_job.is_none() {
                    let device = match gpu {
                        GpuNow::Yes => JobDevice::Gpu,
                        GpuNow::No => JobDevice::Cpu,
                        // Not probed yet (no worker is ready, so nothing is sent this round).
                        GpuNow::Unknown => JobDevice::Auto,
                    };
                    next_job = Some((j.num, j.plan.clone(), j.resume, device));
                }
                if recording && gpu == GpuNow::Unknown && probe_root.is_none() {
                    probe_root = Some(j.plan.root.clone());
                }
            }
        }

        let pending_downloads: Vec<(u64, String, StudioCaller)>;
        let follow_wanted: Option<FollowSpec>;
        let follow_win: Option<FollowWindow>;
        let listen_spec: Option<(u64, ListenEnhancedConfig, bool)>;
        {
            let mut st = lock(&self.processing().state);
            pending_downloads = st
                .downloads
                .iter()
                .filter(|d| !d.sent && !d.cancel && d.status.state == ModelDownloadState::Running)
                .map(|d| (d.num, d.status.id.clone(), d.status.by))
                .collect();
            follow_wanted = st.follow_wanted.clone();
            let active_follow_matches = live.as_ref().is_some_and(|l| {
                l.ready
                    && !l.shutdown_sent
                    && l.compute_is_follow
                    && l.compute == follow_wanted.as_ref().map(|f| f.job.job)
            });
            follow_win = if active_follow_matches {
                st.follow_pending_window.take()
            } else {
                None
            };
            listen_spec = match (st.listen_session.as_ref(), st.listen_enhanced.as_ref()) {
                (Some(sess), Some(cfg_l)) if sess.take == cfg_l.take && !recording => {
                    Some((sess.job_num, cfg_l.clone(), sess.saw_playing))
                }
                _ => None,
            };
            // Cancel an active ListenEnhance worker job if a standard compute job or Follow needs the worker.
            if let Some(l) = live.as_mut()
                && l.compute_is_listen
                && let Some(job) = l.compute
                && (next_job.is_some()
                    || follow_wanted.is_some()
                    || listen_spec.as_ref().map(|(j, _, _)| *j) != Some(job))
                && l.cancel_deadline.is_none()
            {
                l.cancel_deadline = Some((job, Instant::now() + CANCEL_GRACE));
                let _ = l.send(&ToWorker::Cancel { job });
            }
        }

        // Compute worker: start one for queued compute jobs, Follow, ListenEnhance, or GPU probing.
        let want_root = next_job
            .as_ref()
            .map(|(_, p, _, _)| p.root.clone())
            .or_else(|| follow_wanted.as_ref().map(|f| f.root.clone()))
            .or_else(|| listen_spec.as_ref().map(|(_, c, _)| c.root.clone()))
            .or_else(|| live.is_none().then(|| probe_root.clone()).flatten());
        let wants_gpu = next_job
            .as_ref()
            .is_some_and(|(_, _, _, d)| *d != JobDevice::Cpu)
            || (next_job.is_none()
                && follow_wanted
                    .as_ref()
                    .is_some_and(|f| f.job.device != JobDevice::Cpu));
        if let Some(root) = &want_root {
            if let Some(l) = live.as_mut()
                && (next_job.is_some() || follow_wanted.is_some() || listen_spec.is_some())
                && !l.busy()
                && (l.root != *root
                    || (l.choice == BackendChoice::Cpu
                        && choice != BackendChoice::Cpu
                        && wants_gpu))
            {
                // Another recordings folder (rare): the worker's sandbox is per folder. Or a
                // CPU-only worker while the GPU may be used again ("Try GPU again").
                if !l.shutdown_sent {
                    l.shutdown_sent = true;
                    let _ = l.send(&ToWorker::Shutdown);
                }
            } else if live.is_none() && !self.sentinel().processing().worker.is_enabled() {
                // The breaker tripped while these waited.
                let why = self
                    .sentinel()
                    .check_processing(ProcessingCapability::Enhance)
                    .err()
                    .unwrap_or_else(|| "The processing worker is switched off".into());
                self.fail_waiting_jobs(&why, &mut events);
            } else if live.is_none() {
                match self.launch_compute(cfg, root, tx, choice, next_id) {
                    Ok(l) => {
                        *live = Some(l);
                        sync_worker_status(
                            &mut lock(&self.processing().state),
                            live.as_ref(),
                            download_live.as_ref(),
                        );
                    }
                    Err(e) => {
                        let why = format!("The processing worker could not be started: {e}");
                        self.guard().warn("processing.launch", why.clone());
                        self.sentinel().processing_worker_failed(&why);
                        self.fail_waiting_jobs(&why, &mut events);
                    }
                }
            }
        }

        // Dedicated short-lived download worker (`--download-only`): started only when pending
        // downloads exist.
        if !pending_downloads.is_empty() && download_live.is_none() {
            if !self.sentinel().processing().worker.is_enabled() {
                let why = self
                    .sentinel()
                    .check_processing(ProcessingCapability::Download)
                    .err()
                    .unwrap_or_else(|| "The processing worker is switched off".into());
                self.fail_waiting_downloads(&why, &mut events);
            } else {
                match self.launch_download(cfg, tx, next_id) {
                    Ok(dl) => {
                        *download_live = Some(dl);
                        sync_worker_status(
                            &mut lock(&self.processing().state),
                            live.as_ref(),
                            download_live.as_ref(),
                        );
                    }
                    Err(e) => {
                        let why = format!("The processing worker could not be started: {e}");
                        self.guard().warn("processing.launch", why.clone());
                        self.sentinel().processing_worker_failed(&why);
                        self.fail_waiting_downloads(&why, &mut events);
                    }
                }
            }
        }

        // Send the next compute job to a ready compute worker.
        if let Some(l) = live.as_mut()
            && l.ready
            && !l.shutdown_sent
        {
            let has_next_job = next_job.is_some();
            if let Some((num, plan, resume, device)) = next_job
                && l.root == plan.root
                && l.compute.is_none()
            {
                let on_gpu = device != JobDevice::Cpu
                    && l.backend != "cpu"
                    && !l.backend.is_empty()
                    && matches!(plan.model, PlanModel::Speech(_));
                let plan = if on_gpu {
                    self.gpu_plan(cfg, num, plan)
                } else {
                    plan
                };
                match self.send_job(l, cfg, num, &plan, resume, device) {
                    Ok(()) => {
                        l.compute = Some(num);
                        l.compute_gpu = on_gpu;
                        l.last_msg = Instant::now();
                        let mut st = lock(&self.processing().state);
                        let label = st.gpu.label.clone();
                        if let Some(j) = st.job(num) {
                            j.status.state = ProcessingState::Running;
                            j.status.note = None;
                            j.status.backend = Some(if on_gpu {
                                l.backend.clone()
                            } else {
                                "cpu".into()
                            });
                            j.status.device = if on_gpu { label } else { None };
                            j.started = Some(Instant::now());
                            events.push(progress_event(&j.status));
                        }
                    }
                    Err(e) => {
                        let mut st = lock(&self.processing().state);
                        if let Some(j) = st.job(num) {
                            j.status.state = ProcessingState::Failed;
                            j.status.error = Some(format!("The job could not be started: {e}."));
                            remove_scratch(&j.plan.root, num);
                            events.push(progress_event(&j.status));
                        }
                    }
                }
            } else if let Some(spec) = &follow_wanted
                && l.root == spec.root
                && l.compute.is_none()
            {
                let mut job_req = spec.job.clone();
                if job_req.device == JobDevice::Gpu && l.backend == "cpu" {
                    job_req.device = JobDevice::Cpu;
                }
                if l.send(&ToWorker::Follow(job_req.clone())).is_ok() {
                    l.compute = Some(job_req.job);
                    l.compute_gpu = job_req.device == JobDevice::Gpu && l.backend != "cpu";
                    l.compute_is_follow = true;
                    l.had_follow = true;
                    l.follow_awaiting = None;
                    l.last_msg = Instant::now();
                } else {
                    let mut st = lock(&self.processing().state);
                    if st.follow_wanted.as_ref().map(|f| f.job.job) == Some(job_req.job) {
                        st.follow_wanted = None;
                    }
                }
            }
            if let Some(mut win) = follow_win
                && l.compute_is_follow
                && let Some(job) = l.compute
            {
                win.job = job;
                if l.send(&ToWorker::FollowWindow(win)).is_ok() && l.follow_awaiting.is_none() {
                    l.follow_awaiting = Some(Instant::now());
                }
            } else if let Some((listen_job, cfg_l, _)) = &listen_spec
                && !has_next_job
                && follow_wanted.is_none()
                && l.root == cfg_l.root
            {
                if l.compute.is_none() {
                    let scratch = listen_chunks_dir(&cfg_l.root, &cfg_l.take);
                    let _ = fs::create_dir_all(&scratch);
                    let job_req = ListenEnhanceJob {
                        job: *listen_job,
                        take_dir: cfg_l.take_dir.clone(),
                        scratch,
                        tracks: cfg_l
                            .tracks
                            .iter()
                            .map(|f| ListenEnhanceTrack {
                                file: f.clone(),
                                input: cfg_l.take_dir.join(f),
                            })
                            .collect(),
                        model: cfg_l.model.clone(),
                        threads: cfg.threads,
                    };
                    if l.send(&ToWorker::ListenEnhance(job_req)).is_ok() {
                        l.compute = Some(*listen_job);
                        l.compute_gpu = false;
                        l.compute_is_listen = true;
                        l.had_listen = true;
                        l.last_msg = Instant::now();
                    }
                }
                if l.compute_is_listen
                    && l.compute == Some(*listen_job)
                    && let Some(pb) = pb_now.as_ref()
                    && playback_matches_take(pb, &cfg_l.take, &cfg_l.take_dir)
                    && matches!(pb.state, PlaybackStatus::Playing | PlaybackStatus::Paused)
                {
                    let wanted_chunks = lookahead_chunk_indices(cfg_l, pb);
                    let mut to_send = Vec::new();
                    {
                        let mut st = lock(&self.processing().state);
                        if let Some(sess) = st.listen_session.as_mut()
                            && sess.job_num == *listen_job
                        {
                            for chunk_index in wanted_chunks {
                                if sess.in_flight >= 3 {
                                    break;
                                }
                                if sess.dispatched_chunks.contains(&chunk_index) {
                                    continue;
                                }
                                let from_frame = chunk_index * cfg_l.chunk_frames;
                                let to_frame = ((chunk_index + 1) * cfg_l.chunk_frames)
                                    .min(cfg_l.total_frames);
                                if to_frame <= from_frame {
                                    continue;
                                }
                                sess.seq += 1;
                                sess.dispatched_chunks.insert(chunk_index);
                                sess.in_flight += 1;
                                if sess.in_flight_since.is_none() {
                                    sess.in_flight_since = Some(Instant::now());
                                }
                                to_send.push(ListenEnhanceChunkReq {
                                    job: *listen_job,
                                    seq: sess.seq,
                                    chunk_index,
                                    from_frame,
                                    to_frame,
                                });
                            }
                        }
                    }
                    for req in to_send {
                        if l.send(&ToWorker::ListenEnhanceChunk(req)).is_err() {
                            break;
                        }
                    }
                }
            }
        }

        // Send pending downloads to the ready `--download-only` worker.
        if let Some(dl) = download_live.as_mut()
            && dl.ready
            && !dl.shutdown_sent
        {
            for (num, id, by) in pending_downloads {
                if dl
                    .send(&ToWorker::Download(DownloadJob { job: num, id, by }))
                    .is_ok()
                {
                    dl.downloads.insert(num);
                    dl.last_msg = Instant::now();
                    let mut st = lock(&self.processing().state);
                    if let Some(d) = st.downloads.iter_mut().find(|d| d.num == num) {
                        d.sent = true;
                    }
                }
            }
        }

        for e in &events {
            self.broadcast(e);
        }

        // Shut down compute worker right away when Follow or ListenEnhance stops and no other
        // jobs remain; shut down the short-lived download worker immediately once empty.
        let mut st = lock(&self.processing().state);
        if let Some(l) = live.as_mut()
            && (l.had_follow || l.had_listen)
            && !l.busy()
            && !st.has_work()
            && !l.shutdown_sent
        {
            l.shutdown_sent = true;
            let _ = l.send(&ToWorker::Shutdown);
        }
        let has_pending_downloads = st
            .downloads
            .iter()
            .any(|d| !d.sent && !d.cancel && d.status.state == ModelDownloadState::Running);
        let has_running_downloads = st
            .downloads
            .iter()
            .any(|d| d.status.state == ModelDownloadState::Running);
        if let Some(dl) = download_live.as_mut()
            && dl.ready
            && dl.downloads.is_empty()
            && !has_pending_downloads
            && !dl.shutdown_sent
        {
            dl.shutdown_sent = true;
            let _ = dl.send(&ToWorker::Shutdown);
        }

        // End, or wait for the next thing.
        if live.is_none() && download_live.is_none() && !st.has_work() {
            st.dispatcher = None;
            st.worker = ProcessingWorkerStatus::default();
            *lock(&self.processing().wake) = None;
            return Next::Exit;
        }
        if live.is_none()
            && download_live.is_none()
            && st.has_work()
            && recording
            && st.follow_wanted.is_none()
            && !has_running_downloads
        {
            // Nothing can run before the recording ends; the broadcast hook wakes us.
            return Next::Wait(None);
        }
        let listen_wait = st.listen_session.as_ref().map(|s| {
            if s.saw_playing {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(15)
            }
        });
        drop(st);
        if live.is_none() && download_live.is_none() {
            // A job or download could not start a worker: try again shortly (the breaker limits this).
            return Next::Wait(Some(Duration::from_secs(1)));
        }
        let mut deadline: Option<Instant> = listen_wait.map(|d| Instant::now() + d);
        let mut at = |t: Instant| {
            deadline = Some(deadline.map_or(t, |d: Instant| d.min(t)));
        };
        if let Some(l) = live.as_ref() {
            if !l.ready {
                at(l.started + cfg.ready_timeout);
            }
            if l.busy()
                && (!l.compute_is_follow && !l.compute_is_listen || l.follow_awaiting.is_some())
            {
                at(l.last_msg + cfg.watchdog);
            }
            if let Some((_, t)) = l.cancel_deadline {
                at(t);
            }
        }
        if let Some(dl) = download_live.as_ref() {
            if !dl.ready {
                at(dl.started + cfg.ready_timeout);
            }
            if dl.busy() {
                at(dl.last_msg + cfg.watchdog);
            }
        }
        if (want_root.is_some() && live.is_none())
            || (has_pending_downloads && download_live.is_none())
        {
            at(Instant::now() + Duration::from_secs(1));
        }
        Next::Wait(deadline.map(|d| d.saturating_duration_since(Instant::now())))
    }

    fn recording_now(&self) -> bool {
        match self.handle(Request::StudioStatus) {
            Response::StudioStatus { status } => recording_state(status.state),
            _ => false,
        }
    }

    /// Compute jobs that cannot run because no worker starts: fail them.
    fn fail_waiting_jobs(&self, why: &str, events: &mut Vec<Event>) {
        let mut st = lock(&self.processing().state);
        for j in st.jobs.iter_mut().filter(|j| !j.status.state.is_final()) {
            j.status.state = ProcessingState::Failed;
            j.status.error = Some(format!(
                "{why}. Check that norse-voice-enhance is installed next to norse-voiced."
            ));
            remove_scratch(&j.plan.root, j.num);
            events.push(progress_event(&j.status));
        }
        st.trim();
    }

    /// Downloads that cannot run because no download worker starts: fail them.
    fn fail_waiting_downloads(&self, why: &str, events: &mut Vec<Event>) {
        let mut st = lock(&self.processing().state);
        for d in st
            .downloads
            .iter_mut()
            .filter(|d| d.status.state == ModelDownloadState::Running)
        {
            d.status.state = ModelDownloadState::Failed;
            d.status.error = Some(why.to_owned());
            events.push(model_event(&d.status));
        }
        st.trim();
    }

    fn launch_compute(
        &self,
        cfg: &ProcessingConfig,
        root: &Path,
        tx: &mpsc::Sender<Wake>,
        choice: BackendChoice,
        next_id: &mut u64,
    ) -> io::Result<Live> {
        // The scratch folder must exist before the worker's sandbox names it (not when `root` is
        // the models folder itself for Follow).
        let scratch_root = root.join(SCRATCH_DIR);
        if root != cfg.models.dir() {
            let mut st = lock(&self.processing().state);
            if st.cleaned.insert(root.to_path_buf()) {
                // Left from an earlier run (a crash): nothing in it belongs to this run yet,
                // except suspended jobs of this run (which have `resume`).
                let mut keep: HashSet<PathBuf> = st
                    .jobs
                    .iter()
                    .filter(|j| j.resume)
                    .map(|j| scratch_dir(&j.plan.root, j.num))
                    .collect();
                if st.listen_session.is_some() {
                    keep.insert(scratch_root.join(LISTEN_DIR));
                }
                if let Ok(entries) = fs::read_dir(&scratch_root) {
                    for e in entries.flatten() {
                        if !keep.contains(&e.path()) {
                            let _ = fs::remove_dir_all(e.path());
                        }
                    }
                }
            }
            drop(st);
            fs::create_dir_all(&scratch_root)?;
        }
        fs::create_dir_all(cfg.models.dir())?;
        self.spawn_live(
            cfg,
            &LaunchSpec {
                recordings: root.to_path_buf(),
                models: cfg.models.dir().to_path_buf(),
                fake: cfg.fake,
                idle: cfg.idle,
                backend: choice,
                download_only: false,
            },
            WorkerSlot::Compute,
            next_id,
            tx,
        )
    }

    fn launch_download(
        &self,
        cfg: &ProcessingConfig,
        tx: &mpsc::Sender<Wake>,
        next_id: &mut u64,
    ) -> io::Result<Live> {
        fs::create_dir_all(cfg.models.dir())?;
        self.spawn_live(
            cfg,
            &LaunchSpec {
                recordings: cfg.models.dir().to_path_buf(),
                models: cfg.models.dir().to_path_buf(),
                fake: cfg.fake,
                idle: Duration::ZERO,
                backend: BackendChoice::Cpu,
                download_only: true,
            },
            WorkerSlot::Download,
            next_id,
            tx,
        )
    }

    fn spawn_live(
        &self,
        cfg: &ProcessingConfig,
        spec: &LaunchSpec,
        slot: WorkerSlot,
        next_id: &mut u64,
        tx: &mpsc::Sender<Wake>,
    ) -> io::Result<Live> {
        let conn = (cfg.launcher)(spec)?;
        let reader_stream = conn.stream.try_clone()?;
        *next_id += 1;
        let id = *next_id;
        let tx = tx.clone();
        let reader = std::thread::Builder::new()
            .name("nv-processing-read".into())
            .spawn(move || read_worker(reader_stream, &tx, slot, id))?;
        let now = Instant::now();
        Ok(Live {
            id,
            conn,
            reader: Some(reader),
            root: spec.recordings.clone(),
            ready: false,
            backend: String::new(),
            reported_pid: None,
            reported_device: None,
            reported_sandbox: None,
            choice: spec.backend,
            compute_gpu: false,
            compute_is_follow: false,
            had_follow: false,
            follow_awaiting: None,
            compute_is_listen: false,
            had_listen: false,
            started: now,
            last_msg: now,
            compute: None,
            downloads: HashSet::new(),
            cancel_deadline: None,
            suspended: None,
            shutdown_sent: false,
        })
    }

    /// On a GPU, a transcription whose model was not named gets the best installed model that
    /// fits the free memory budget (research 06 §6.4); the job's plan and status follow.
    fn gpu_plan(&self, cfg: &ProcessingConfig, num: u64, plan: Plan) -> Plan {
        if !plan.auto_model {
            return plan;
        }
        let PlanModel::Speech(SpeechModel::Whisper { id: current, .. }) = &plan.model else {
            return plan;
        };
        let free = {
            let st = lock(&self.processing().state);
            st.gpu
                .probe
                .as_ref()
                .and_then(GpuProbe::best_device)
                .map_or(0, |d| d.vram_free_mb.unwrap_or(d.vram_total_mb))
        };
        let ids: Vec<String> = installed_speech(&cfg.models)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let Some(best) = pick_installed_for_gpu(&ids, speech_language(&plan.language), free) else {
            return plan;
        };
        if best.id == current {
            return plan;
        }
        let Some(info) = cfg.models.find(best.id) else {
            return plan;
        };
        let Ok(Some(path)) = cfg.models.verified_path(best.id) else {
            return plan;
        };
        let mut plan = plan;
        plan.model = PlanModel::Speech(SpeechModel::Whisper {
            path,
            id: best.id.to_owned(),
            sha256: info.sha256().to_owned(),
        });
        let mut st = lock(&self.processing().state);
        if let Some(j) = st.job(num) {
            j.plan.model = plan.model.clone();
            j.status.model = best.id.to_owned();
        }
        plan
    }

    fn send_job(
        &self,
        l: &mut Live,
        cfg: &ProcessingConfig,
        num: u64,
        plan: &Plan,
        resume: bool,
        device: JobDevice,
    ) -> io::Result<()> {
        let scratch = scratch_dir(&plan.root, num);
        if !resume {
            let _ = fs::remove_dir_all(&scratch);
        }
        fs::create_dir_all(&scratch)?;
        let msg = match &plan.model {
            PlanModel::VoiceFx(p) => p.job(num, &plan.take_dir, &scratch, plan.preview, |t| {
                scratch_name(t, plan.preview.is_some())
            }),
            PlanModel::Enhance(model) => ToWorker::Enhance(EnhanceJob {
                job: num,
                take_dir: plan.take_dir.clone(),
                scratch: scratch.clone(),
                files: plan
                    .tracks
                    .iter()
                    .map(|t| EnhanceFile {
                        input: plan.take_dir.join(t),
                        output: scratch.join(scratch_name(t, plan.preview.is_some())),
                    })
                    .collect(),
                model: model.clone(),
                preview: plan.preview,
                threads: cfg.threads,
                resume,
            }),
            PlanModel::Speech(model) => ToWorker::Transcribe(TranscribeJob {
                job: num,
                take_dir: plan.take_dir.clone(),
                scratch: scratch.clone(),
                input: plan.take_dir.join(&plan.tracks[0]),
                output: scratch.join(nv_ipc::worker::TRANSCRIPT_FILE),
                take: plan
                    .take_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                model: model.clone(),
                language: plan.language.clone(),
                threads: cfg.threads,
                device,
            }),
        };
        l.suspended = None;
        l.send(&msg)
    }
}

fn scratch_dir(root: &Path, num: u64) -> PathBuf {
    root.join(SCRATCH_DIR).join(job_id(num))
}

fn remove_scratch(root: &Path, num: u64) {
    let _ = fs::remove_dir_all(scratch_dir(root, num));
}

fn scratch_name(track: &str, preview: bool) -> String {
    if preview {
        format!("{}.preview.wav", stem(track))
    } else {
        track.to_owned()
    }
}

struct CommitOut {
    files: Vec<PathBuf>,
    version: Option<String>,
    versions: Option<TakeVersions>,
    lufs_pair: Option<(f64, f64)>,
}

struct MovedTrack {
    src: PathBuf,
    dest: PathBuf,
    backup: Option<PathBuf>,
}

fn rollback_enhanced_commit(dir: &Path, dir_existed: bool, moved: Vec<MovedTrack>) {
    for entry in moved.into_iter().rev() {
        if fs::symlink_metadata(&entry.dest).is_ok() && fs::rename(&entry.dest, &entry.src).is_err()
        {
            let _ = fs::remove_file(&entry.dest);
        }
        if let Some(backup) = entry.backup
            && fs::symlink_metadata(&backup).is_ok()
        {
            let _ = fs::rename(&backup, &entry.dest);
        }
    }
    if !dir_existed {
        let _ = fs::remove_dir(dir);
    }
}

/// Moves the worker's files into the take. Returns the files, version made, updated take versions,
/// and measured preview LUFS pair when available.
fn commit(
    plan: &Plan,
    status: &ProcessingJobStatus,
    scratch: &Path,
    outputs: &[PathBuf],
) -> io::Result<CommitOut> {
    commit_with_rename(plan, status, scratch, outputs, |src, dest| {
        fs::rename(src, dest)
    })
}

/// Moves the worker's files into the take using `rename`, rolling back partial multi-track
/// Enhance moves and restoring prior destination backups if any track rename or `versions.toml`
/// save fails.
fn commit_with_rename(
    plan: &Plan,
    status: &ProcessingJobStatus,
    scratch: &Path,
    outputs: &[PathBuf],
    mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<CommitOut> {
    // Only files inside the job's scratch folder are taken.
    let mine = |p: &PathBuf| p.parent() == Some(scratch) && p.is_file();
    if !outputs.iter().all(mine) {
        return Err(io::Error::other(
            "the worker named a file outside its folder",
        ));
    }
    match &plan.model {
        PlanModel::Speech(_) => {
            let src = scratch.join(nv_ipc::worker::TRANSCRIPT_FILE);
            let dest = plan.take_dir.join(nv_ipc::worker::TRANSCRIPT_FILE);
            rename(&src, &dest)?;
            Ok(CommitOut {
                files: vec![dest],
                version: None,
                versions: None,
                lufs_pair: None,
            })
        }
        PlanModel::Enhance(_) | PlanModel::VoiceFx(_) => {
            let fx = match &plan.model {
                PlanModel::VoiceFx(p) => Some(p),
                _ => None,
            };
            // Previews share one folder: playback looks for them there.
            let (dir_name, id) = match fx {
                Some(_) if plan.preview.is_none() => (VOICE_FX_DIR, VOICE_FX_VERSION),
                _ => (ENHANCED_DIR, ENHANCED_VERSION),
            };
            let dir = plan.take_dir.join(dir_name);
            let dir_existed = dir.exists();
            fs::create_dir_all(&dir)?;
            let preview = plan.preview.is_some();
            let mut files = Vec::with_capacity(plan.tracks.len());
            let mut moved = Vec::with_capacity(plan.tracks.len());
            let mut versions = match (!preview)
                .then(|| VersionsFile::load(&plan.take_dir))
                .transpose()
            {
                Ok(v) => v,
                Err(e) => {
                    if !dir_existed {
                        let _ = fs::remove_dir(&dir);
                    }
                    return Err(e);
                }
            };
            if let Some(p) = fx.filter(|_| preview) {
                // Previews of the other voices are of something else.
                for t in p.others() {
                    let _ = fs::remove_file(dir.join(format!("{}.preview.wav", stem(&t))));
                }
            }
            for t in &plan.tracks {
                let src = scratch.join(scratch_name(t, preview));
                let name = if preview {
                    format!("{}.preview.wav", stem(t))
                } else {
                    format!("{}.{id}.wav", stem(t))
                };
                let dest = dir.join(&name);
                let backup = if fs::symlink_metadata(&dest).is_ok() {
                    let bak = dir.join(format!(".{name}.rollback-bak"));
                    if let Err(e) = fs::rename(&dest, &bak) {
                        rollback_enhanced_commit(&dir, dir_existed, moved);
                        return Err(e);
                    }
                    Some(bak)
                } else {
                    None
                };
                if let Err(e) = rename(&src, &dest) {
                    if let Some(bak) = backup
                        && fs::symlink_metadata(&bak).is_ok()
                    {
                        let _ = fs::rename(&bak, &dest);
                    }
                    rollback_enhanced_commit(&dir, dir_existed, moved);
                    return Err(e);
                }
                moved.push(MovedTrack {
                    src,
                    dest: dest.clone(),
                    backup,
                });
                if let Some(v) = versions.as_mut() {
                    v.set(
                        t,
                        VersionEntry {
                            id: id.into(),
                            file: format!("{dir_name}/{name}"),
                            model: status.model.clone(),
                            strength: status.strength.unwrap_or(1.0),
                            by: caller_name(status.by).into(),
                            created_unix: now_unix(),
                            voice_fx: fx.map(|p| p.applied(t)),
                        },
                    );
                    if fx.is_some_and(|p| p.select)
                        && let Some(entry) = v.tracks.iter_mut().find(|e| e.file == *t)
                    {
                        entry.selected = id.into();
                    }
                }
                files.push(dest);
            }
            let take_versions = if let Some(v) = versions {
                if let Err(e) = v.save(&plan.take_dir) {
                    rollback_enhanced_commit(&dir, dir_existed, moved);
                    return Err(e);
                }
                Some(v.to_ipc(&status.take, &plan.tracks))
            } else {
                None
            };
            for entry in &moved {
                if let Some(bak) = &entry.backup {
                    let _ = fs::remove_file(bak);
                }
            }
            // What is heard: the mix, which a voice effect's plan has last.
            let heard = if fx.is_some() {
                (plan.tracks.last(), files.last())
            } else {
                (plan.tracks.first(), files.first())
            };
            let lufs_pair = match (plan.preview, heard.0, heard.1) {
                (Some(range), Some(orig_name), Some(preview_path)) => {
                    measure_preview_lufs(&plan.take_dir.join(orig_name), preview_path, range)
                }
                _ => None,
            };
            Ok(CommitOut {
                files,
                version: (!preview).then(|| id.to_owned()),
                versions: take_versions,
                lufs_pair,
            })
        }
    }
}

fn measure_preview_lufs(
    orig_path: &Path,
    preview_path: &Path,
    range: PreviewRange,
) -> Option<(f64, f64)> {
    let mut orig_reader = nv_export::WavReader::open(orig_path).ok()?;
    let mut enh_reader = nv_export::WavReader::open(preview_path).ok()?;
    let frames = range
        .to_frame
        .saturating_sub(range.from_frame)
        .min(orig_reader.frames().saturating_sub(range.from_frame))
        .min(enh_reader.frames());
    if frames == 0 {
        return None;
    }
    let orig = orig_reader
        .read_frames(range.from_frame, frames, &mut |_| Ok(()))
        .ok()?;
    let enh = enh_reader.read_frames(0, frames, &mut |_| Ok(())).ok()?;
    let orig_m = nv_clean::measure_loudness(&orig.samples, orig.channels, orig.sample_rate).ok()?;
    let enh_m = nv_clean::measure_loudness(&enh.samples, enh.channels, enh.sample_rate).ok()?;
    Some((orig_m.integrated_lufs, enh_m.integrated_lufs))
}

fn fail_text(kind: FailKind, message: &str) -> String {
    let next = match kind {
        FailKind::Model => {
            "Download the model again in Settings › Models (or with download_model)."
        }
        FailKind::Audio => "The track cannot be read; check the take in the Studio.",
        FailKind::Io => "Check that the recordings folder can be written and has free space.",
        FailKind::Space => "Free some disk space and try again.",
        FailKind::Busy => "Wait for the other job to finish and try again.",
        _ => "Try again.",
    };
    format!("{message}. {next}")
}

fn listen_dir(root: &Path, take: &str) -> PathBuf {
    root.join(SCRATCH_DIR).join(LISTEN_DIR).join(take)
}

fn listen_chunks_dir(root: &Path, take: &str) -> PathBuf {
    listen_dir(root, take).join(LISTEN_CHUNKS_DIR)
}

fn prepare_listen_dir(cfg: &ListenEnhancedConfig) -> io::Result<()> {
    fs::create_dir_all(listen_chunks_dir(&cfg.root, &cfg.take))
}

fn write_listen_manifest(cfg: &ListenEnhancedConfig, enabled: bool) -> io::Result<()> {
    let dir = listen_dir(&cfg.root, &cfg.take);
    fs::create_dir_all(&dir)?;
    let manifest = ListenManifest {
        enabled,
        strength: cfg.strength,
        chunk_frames: cfg.chunk_frames,
        rate: cfg.rate,
        generation: cfg.generation,
        tracks: cfg.tracks.clone(),
    };
    let json = serde_json::to_vec(&manifest).map_err(io::Error::other)?;
    let tmp = dir.join(format!("{LISTEN_MANIFEST_FILE}.tmp"));
    let dst = dir.join(LISTEN_MANIFEST_FILE);
    fs::write(&tmp, &json)?;
    fs::rename(&tmp, &dst)
}

impl ListenSession {
    fn new(take: &str, job_num: u64, saw_playing: bool) -> Self {
        Self {
            take: take.to_owned(),
            job_num,
            started_at: Instant::now(),
            saw_playing,
            dispatched_chunks: HashSet::new(),
            ready_chunks: HashSet::new(),
            seq: 0,
            in_flight: 0,
            in_flight_since: None,
            last_wall_s: None,
            last_audio_s: None,
        }
    }
}

fn listen_job_status(
    take: &str,
    enabled: bool,
    strength: f32,
    warning: Option<String>,
    tracks: Vec<String>,
) -> ProcessingJobStatus {
    ProcessingJobStatus {
        id: "listen-enhanced".into(),
        kind: ProcessingKind::ListenEnhanced,
        take: take.to_owned(),
        tracks,
        model: DEFAULT_ENHANCE_MODEL.into(),
        by: StudioCaller::User,
        state: ProcessingState::Completed,
        progress: if enabled { 1.0 } else { 0.0 },
        done_s: 0.0,
        total_s: 0.0,
        eta_s: None,
        backend: Some("cpu".into()),
        device: None,
        preview: false,
        strength: Some(strength),
        outputs: Vec::new(),
        version: Some(if enabled { "enhanced" } else { "original" }.into()),
        versions: None,
        lufs_pair: None,
        error: None,
        note: warning,
    }
}

fn playback_matches_take(pb: &PlaybackState, take_id: &str, take_dir: &Path) -> bool {
    let Some(pb_dir) = pb.dir.as_deref() else {
        return false;
    };
    pb_dir == take_dir || pb_dir.file_name().and_then(|n| n.to_str()) == Some(take_id)
}

fn lookahead_chunk_indices(cfg: &ListenEnhancedConfig, pb: &PlaybackState) -> Vec<u64> {
    let cf = cfg.chunk_frames.max(1);
    let total = cfg.total_frames;
    if total == 0 {
        return Vec::new();
    }
    let lookahead = (u64::from(cfg.rate.max(1)) * 5) / 2; // 2.5 s lookahead
    let mut chunks = Vec::new();
    let mut push_raw_span = |raw_lo: u64, raw_hi: u64| {
        let lo = raw_lo.min(total);
        let hi = raw_hi.min(total);
        if hi <= lo {
            return;
        }
        let first_c = lo / cf;
        let last_c = (hi - 1) / cf;
        for c in first_c..=last_c {
            if !chunks.contains(&c) {
                chunks.push(c);
            }
        }
    };

    if pb.raw {
        let end = pb
            .frame
            .saturating_add(lookahead)
            .min(pb.range_to.unwrap_or(total));
        push_raw_span(pb.frame, end);
        return chunks;
    }

    let Ok(edits) = EditList::open(&cfg.take_dir, cfg.rate.max(1)) else {
        let end = pb.frame.saturating_add(lookahead);
        push_raw_span(pb.frame, end);
        return chunks;
    };
    let track_names: Vec<&str> = cfg
        .tracks
        .iter()
        .map(|f| {
            Path::new(f)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(f)
        })
        .collect();
    let plan = edits.state().plan_take(total, &track_names);
    let ed_lo = pb.frame;
    let ed_hi = pb
        .frame
        .saturating_add(lookahead)
        .min(pb.range_to.unwrap_or(plan.frames))
        .min(plan.frames);
    if ed_hi <= ed_lo {
        return chunks;
    }
    if let Some(tp) = plan.tracks.first() {
        for piece in &tp.pieces {
            let p_start = piece.out_at();
            let p_end = p_start + piece.frames();
            if p_start >= ed_hi {
                break;
            }
            if p_end <= ed_lo {
                continue;
            }
            if let Piece::Source { out_at, from, .. } = *piece {
                let o_lo = ed_lo.max(p_start);
                let o_hi = ed_hi.min(p_end);
                if o_hi > o_lo {
                    let raw_lo = from + (o_lo - out_at);
                    let raw_hi = from + (o_hi - out_at);
                    push_raw_span(raw_lo, raw_hi);
                }
            }
        }
    }
    chunks
}

#[cfg(test)]
#[path = "processing_tests.rs"]
pub(crate) mod tests;
