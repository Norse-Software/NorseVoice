//! Processing over IPC: Enhance and transcription jobs and the model manager (research 06 §5.4,
//! §6.2, phase E1; D17.28, D17.32).
//!
//! The service runs every job in its worker process `norse-voice-enhance`, one job at a time. A
//! client starts a job with `processing-start`, follows it with [`Event::ProcessingProgress`]
//! (at most [`MAX_PROGRESS_RATE`] per second), and sees the end as [`Event::ProcessingDone`] or
//! [`Event::ProcessingFailed`] (also for a cancelled job). An Enhance result is a new **version**
//! of the track: a file under `<take>/enhanced/`, the same length and lined up sample for sample
//! with the original, which is never changed (so the cut list keeps working). A transcription is
//! `transcript.json` next to the take (`nv-speech` schema 1).
//!
//! Models are listed with `models-list` and downloaded **only by their id on the fixed list**
//! (`model-download-start`); there is no address anywhere in this protocol (D17.32 point 9).
//! Downloads report [`Event::ModelProgress`] with who started them.
//!
//! [`worker`] is the protocol between the service and the worker process (a socketpair, never a
//! file in the file system).
//!
//! **GPU (phase T4, D17.28, D17.32).** The worker probes the GPU itself (Vulkan through ggml) and
//! reports the devices in `ready`. Transcription may run on the GPU; Enhance (DeepFilterNet3 on
//! tract) runs on the CPU. A GPU job may run while a recording runs, a CPU job waits. "Use GPU"
//! (Auto or Off) and "Try GPU again" are `processing-set-gpu` ([`ProcessingGpuRequest`], the
//! person only); [`ProcessingStatus::gpu`] says what was found and what is used.
//!
//! [`Event::ProcessingProgress`]: crate::Event::ProcessingProgress
//! [`Event::ProcessingDone`]: crate::Event::ProcessingDone
//! [`Event::ProcessingFailed`]: crate::Event::ProcessingFailed
//! [`Event::ModelProgress`]: crate::Event::ModelProgress

use crate::{StudioCaller, StudioCut, StudioEditOp};
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;
use std::path::PathBuf;

/// The most progress events per job and per second (research 06 §6.2 says 5; we send 4).
pub const MAX_PROGRESS_RATE: u32 = 4;

/// The longest Enhance preview, in seconds ("Preview 10 s", with room for a selection).
pub const MAX_PREVIEW_SECS: f64 = 30.0;

/// What a job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessingKind {
    /// Enhance (DeepFilterNet3) into a new version of the track.
    Enhance,
    /// Speech recognition into `transcript.json`.
    Transcribe,
    /// Select `"original"` or `"enhanced"` (and/or blend strength) for a take's tracks.
    ChooseVersion,
    /// Update in-memory 10 s preview audition state (Original/Enhanced, strength, loudness match).
    PreviewAudition,
    /// Enable, disable, or update strength for live "Listen enhanced" auditioning during playback.
    ListenEnhanced,
    /// "Apply voice effect…" into a new version of the voice tracks and the mix (VX7).
    VoiceFx,
}

/// A range of a track for "Preview", in frames of the take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewRange {
    /// First frame.
    pub from_frame: u64,
    /// One past the last frame (at most [`MAX_PREVIEW_SECS`] after `from_frame`).
    pub to_frame: u64,
}

/// The job to start.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ProcessingJobSpec {
    /// Enhance one track, or every voice track of the take.
    Enhance {
        /// Take id (folder name) from `studio-list-takes`.
        take: String,
        /// Track file or name; `None` enhances every track except the soundboard track.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track: Option<String>,
        /// Strength 0..=1 stored with the new version (a blend at playback and export; the
        /// file itself is fully enhanced). Default 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strength: Option<f32>,
        /// Only this range, as a preview file (not a version).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<PreviewRange>,
        /// Model id from `models-list`; default `deepfilternet3`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Transcribe one track of a take into `transcript.json`.
    Transcribe {
        /// Take id (folder name).
        take: String,
        /// Track file or name; `None` takes the first track that is not the soundboard track.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track: Option<String>,
        /// Speech model id from `models-list`; default: the best downloaded one for the language.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// `auto`, `nb` or `en`; default `auto`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// Choose the active version (`"original"`, `"enhanced"` or `"voice-fx"`) and/or blend `strength` for
    /// one track or every voice track of a take in `<take>/versions.toml`, or read the current
    /// version map when both `version` and `strength` are `None`.
    ChooseVersion {
        /// Take id (folder name) from `studio-list-takes`.
        take: String,
        /// Track file or name; `None` applies to all voice tracks (not Soundboard).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track: Option<String>,
        /// Target version (`"original"`, `"enhanced"` or `"voice-fx"`); `None` keeps selection (or reads).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// Optional blend strength `0..=1` between original (0) and enhanced (1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strength: Option<f32>,
    },
    /// Configure in-memory preview audition (Original vs Enhanced, strength, loudness match)
    /// for `"Preview 10 s"` and `"Loudness-matched A/B"` playback.
    PreviewAudition {
        /// Take id.
        take: String,
        /// Whether enhanced preview audio is heard (`true`) or original (`false`).
        enhanced: bool,
        /// Blend strength `0..=1`.
        strength: f32,
        /// Whether playback attenuates the louder side so Original and Enhanced match in LUFS.
        #[serde(default)]
        loudness_matched: bool,
    },
    /// Enable, disable, or update blend strength for live "Listen enhanced" auditioning during
    /// playback (D17.37). Writes only temporary lookahead chunks inside `.nv-processing`.
    ListenEnhanced {
        /// Take id.
        take: String,
        /// Whether live enhanced listening is enabled.
        enabled: bool,
        /// Blend strength `0..=1` between original (0) and enhanced (1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strength: Option<f32>,
    },
    /// "Apply voice effect…" on a finished take, from the raw tracks (VX7).
    VoiceFx(crate::VoiceFxApply),
}

impl ProcessingJobSpec {
    /// What the job does.
    pub fn kind(&self) -> ProcessingKind {
        match self {
            ProcessingJobSpec::Enhance { .. } => ProcessingKind::Enhance,
            ProcessingJobSpec::Transcribe { .. } => ProcessingKind::Transcribe,
            ProcessingJobSpec::ChooseVersion { .. } => ProcessingKind::ChooseVersion,
            ProcessingJobSpec::PreviewAudition { .. } => ProcessingKind::PreviewAudition,
            ProcessingJobSpec::ListenEnhanced { .. } => ProcessingKind::ListenEnhanced,
            ProcessingJobSpec::VoiceFx(_) => ProcessingKind::VoiceFx,
        }
    }

    /// The take the job works on.
    pub fn take(&self) -> &str {
        match self {
            ProcessingJobSpec::Enhance { take, .. }
            | ProcessingJobSpec::Transcribe { take, .. }
            | ProcessingJobSpec::ChooseVersion { take, .. }
            | ProcessingJobSpec::PreviewAudition { take, .. }
            | ProcessingJobSpec::ListenEnhanced { take, .. } => take,
            ProcessingJobSpec::VoiceFx(a) => &a.take,
        }
    }
}

/// "Use GPU" in Settings › Processing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UseGpu {
    /// Use a GPU when the worker finds one that works and the job fits its free memory.
    #[default]
    Auto,
    /// Never use a GPU; every job runs on the CPU.
    Off,
}

/// One GPU the worker's probe found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDevice {
    /// Device index in the backend (ggml's order: discrete GPUs first).
    pub index: u32,
    /// `vulkan` (later perhaps `cuda`).
    pub backend: String,
    /// The driver's name for it ("NVIDIA GeForce RTX 5080"); never a serial number.
    pub name: String,
    /// Device memory in MB.
    pub vram_total_mb: u64,
    /// Free device memory in MB when the probe ran, where the driver says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_free_mb: Option<u64>,
}

/// `processing-set-gpu`: "Use GPU" (Auto or Off) and "Try GPU again" in Settings › Processing.
/// The person's (app or CLI) only: MCP clients are refused. Answered with
/// [`Response::Processing`](crate::Response::Processing).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessingGpuRequest {
    /// The new "Use GPU" setting; `None` keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_gpu: Option<UseGpu>,
    /// "Try GPU again": reset the `gpu.compute` breaker; the next worker probes again.
    #[serde(default)]
    pub retry: bool,
    /// Who asks; the service sets [`StudioCaller::Agent`] for MCP clients whatever is sent.
    #[serde(default)]
    pub by: StudioCaller,
}

/// The GPU as clients see it (Settings › Processing: the device, "Use GPU", "Try GPU again").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessingGpuStatus {
    /// The "Use GPU" setting.
    #[serde(default)]
    pub use_gpu: UseGpu,
    /// Jobs may use a GPU now: "Use GPU" is Auto, the probe found one and RustGuard
    /// `gpu.compute` is on.
    #[serde(default)]
    pub available: bool,
    /// A worker has probed the GPU since the service started (it probes when it starts for a
    /// job, never while idle).
    #[serde(default)]
    pub probed: bool,
    /// The GPUs the last probe found.
    #[serde(default)]
    pub devices: Vec<GpuDevice>,
    /// The device jobs use, for people: "GPU (Vulkan, NVIDIA GeForce RTX 5080)".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Why no GPU is used, in plain English, when none is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `gpu.compute` was switched off after GPU failures: show "Try GPU again".
    #[serde(default)]
    pub tripped: bool,
}

/// `processing-start`: queue a job. Answered with [`ProcessingJobResponse`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingStartRequest {
    /// The job.
    pub job: ProcessingJobSpec,
    /// Who asks; the service sets [`StudioCaller::Agent`] for MCP clients whatever is sent.
    #[serde(default)]
    pub by: StudioCaller,
}

/// `processing-cancel`: cancel a queued or running job. Answered with [`ProcessingJobResponse`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessingCancelRequest {
    /// Job id.
    pub job: String,
    /// Who asks; an MCP client may only cancel the assistant's own jobs.
    #[serde(default)]
    pub by: StudioCaller,
}

/// `processing-status`: all jobs, or one. Answered with [`ProcessingStatusResponse`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessingStatusRequest {
    /// Only this job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
}

/// `model-download-start`, `model-download-cancel`, `model-delete` and `model-verify`: a model
/// by its id on the fixed list. There is no address field, on purpose (D17.32 point 9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelIdRequest {
    /// Model id from `models-list`.
    pub id: String,
    /// Who asks; the service sets [`StudioCaller::Agent`] for MCP clients whatever is sent.
    #[serde(default)]
    pub by: StudioCaller,
}

/// `model-import`: copy a local model file into the models folder if its size and SHA-256 match
/// a model on the fixed list (the person only). Answered with [`Response::ModelImported`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelImportRequest {
    /// Model id from `models-list`, or `None` to match any model on the fixed list by size and
    /// SHA-256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Local model file path.
    pub path: PathBuf,
    /// Who asks; the service refuses MCP clients.
    #[serde(default)]
    pub by: StudioCaller,
}

/// Where a job stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessingState {
    /// Waiting for the job in front of it.
    Queued,
    /// A CPU job waits while a recording runs (D17.32): "Waiting for the recording to finish".
    WaitingForRecording,
    /// Running in the worker.
    Running,
    /// Finished; `outputs` holds the result.
    Completed,
    /// Failed; `error` says why.
    Failed,
    /// Cancelled; nothing was kept.
    Cancelled,
}

impl ProcessingState {
    /// Completed, failed or cancelled.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            ProcessingState::Completed | ProcessingState::Failed | ProcessingState::Cancelled
        )
    }
}

/// One available non-original version of a track (from `<take>/versions.toml`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VersionInfo {
    /// Version id (`"enhanced"` or `"voice-fx"`).
    pub id: String,
    /// File path relative to the take folder (`"enhanced/Mix.enhanced.wav"`).
    pub file: String,
    /// Model id that created this version.
    pub model: String,
    /// Blend strength `0..=1` applied at playback and export.
    pub strength: f32,
    /// Who created it (`"you"` or `"assistant"`).
    pub by: String,
    /// Creation timestamp in seconds since 1970.
    pub created_unix: u64,
    /// The voice effect, for a `voice-fx` version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_fx: Option<crate::VoiceFxApplied>,
}

/// Version state of one track in a take.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackVersionInfo {
    /// Track file name (`"Mix.wav"`).
    pub file: String,
    /// Active version for playback and export (`"original"`, `"enhanced"` or `"voice-fx"`).
    pub selected: String,
    /// Available derived versions for this track.
    #[serde(default)]
    pub versions: Vec<VersionInfo>,
}

/// Per-take version choices and available derived files (`<take>/versions.toml`).
///
/// Kept separate from `take.toml` so the hardware recording journal remains an immutable record
/// of captured tracks while derived non-destructive enhanced files and blend strengths can be
/// created, updated, and switched independently without touching original recordings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TakeVersions {
    /// Take id.
    pub take: String,
    /// Per-track version choices and available derived files.
    #[serde(default)]
    pub tracks: Vec<TrackVersionInfo>,
}

/// One job as clients see it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingJobStatus {
    /// Job id (`job-1`, ...).
    pub id: String,
    /// What it does.
    pub kind: ProcessingKind,
    /// Take id.
    pub take: String,
    /// The track files it works on.
    #[serde(default)]
    pub tracks: Vec<String>,
    /// Model id.
    pub model: String,
    /// Who started it.
    pub by: StudioCaller,
    /// Where it stands.
    pub state: ProcessingState,
    /// Done, 0..=1.
    pub progress: f32,
    /// Seconds of audio done.
    pub done_s: f64,
    /// Seconds of audio in the job.
    pub total_s: f64,
    /// Seconds left, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_s: Option<f64>,
    /// Where it runs (`cpu` or `vulkan`), once the worker said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Where it runs, for people: "GPU (Vulkan, NVIDIA GeForce RTX 5080)" or "CPU (6 threads)",
    /// as the worker words it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// An Enhance preview (a short file, not a version).
    #[serde(default)]
    pub preview: bool,
    /// Strength stored with an Enhance version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strength: Option<f32>,
    /// The files written: Enhance versions under `<take>/enhanced/`, a preview, or
    /// `<take>/transcript.json`.
    #[serde(default)]
    pub outputs: Vec<PathBuf>,
    /// The version id the job made (`enhanced` or `voice-fx`), as listed in `<take>/versions.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Updated version state for the take (set on `ChooseVersion` and completed `Enhance` jobs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions: Option<TakeVersions>,
    /// Measured integrated loudness `(original_lufs, enhanced_lufs)` for loudness-matched A/B.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_pair: Option<(f64, f64)>,
    /// Why it failed, in plain English with what to do next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A note for people, for example "Waiting for the recording to finish".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The worker process as clients see it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessingWorkerStatus {
    /// The worker process runs now (it exists only while there is work, and up to 60 s after).
    pub running: bool,
    /// Its process id, when it runs as a process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The backend it reported: `vulkan` when its probe found a GPU it may use, else `cpu`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The device a GPU job would use, for people ("GPU (Vulkan, NVIDIA GeForce RTX 5080)").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The sandbox it reported (`landlock`, `landlock (partial)` or `none`, with the reason).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Jobs may run (RustGuard `enhance.worker` is on).
    pub available: bool,
    /// Why not, when not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Every job and download.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessingStatus {
    /// Jobs: running and queued first, then the last finished ones.
    #[serde(default)]
    pub jobs: Vec<ProcessingJobStatus>,
    /// The worker.
    pub worker: ProcessingWorkerStatus,
    /// Model downloads running now.
    #[serde(default)]
    pub downloads: Vec<ModelDownloadStatus>,
    /// The GPU: what was found, the "Use GPU" setting and the breaker.
    #[serde(default)]
    pub gpu: ProcessingGpuStatus,
    /// Per-take version choices and available derived files (from `<take>/versions.toml`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<TakeVersions>,
    /// Whether live "Listen enhanced" auditioning is enabled for playback (D17.37).
    #[serde(default)]
    pub listen_enhanced: bool,
    /// Take id configured for live "Listen enhanced", when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_enhanced_take: Option<String>,
    /// Current blend strength `0..=1` for live "Listen enhanced".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_enhanced_strength: Option<f32>,
    /// Short warning when live "Listen enhanced" falls back to original audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_enhanced_warning: Option<String>,
}

/// How a model stands on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ModelInstallState {
    /// Not on disk.
    Missing,
    /// A download stopped part-way; the next one resumes.
    Partial {
        /// Bytes so far (named apart from the model's `bytes`, which sits beside it).
        part_bytes: u64,
    },
    /// On disk with the right size; `verified` says the SHA-256 was checked.
    Installed {
        /// SHA-256 checked against the list.
        verified: bool,
    },
    /// Wrong size or sum: delete it or download it again.
    Corrupt {
        /// Why.
        reason: String,
    },
}

/// One model on the fixed list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelSummary {
    /// Stable id.
    pub id: String,
    /// Name for people.
    pub title: String,
    /// `enhance` or `speech`.
    pub kind: String,
    /// File name in the models folder.
    pub file_name: String,
    /// Pinned size in bytes.
    pub bytes: u64,
    /// Pinned SHA-256.
    pub sha256: String,
    /// Licence (SPDX).
    pub licence: String,
    /// The host it is downloaded from (the address itself is fixed in the program).
    pub host: String,
    /// The model's page, for the licence link.
    pub page: String,
    /// "Download NB-Whisper small (488 MB, Apache-2.0) from huggingface.co?"
    pub consent: String,
    /// How it stands here.
    #[serde(flatten)]
    pub state: ModelInstallState,
    /// Bytes on disk now.
    pub disk_bytes: u64,
    /// The download running now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<ModelDownloadStatus>,
}

/// Where a model download stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelDownloadState {
    /// Fetching.
    Running,
    /// Installed with the right SHA-256.
    Completed,
    /// Failed; the part file is kept unless the sum was wrong.
    Failed,
    /// Cancelled; the part file is kept so the next download resumes.
    Cancelled,
}

/// One model download, for the app's progress bar and Cancel button.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelDownloadStatus {
    /// Model id.
    pub id: String,
    /// Name for people.
    pub title: String,
    /// Who started it: `you` or `assistant` ("The assistant is downloading NB-Whisper small").
    pub by: StudioCaller,
    /// Where it stands.
    pub state: ModelDownloadState,
    /// Bytes on disk.
    pub bytes: u64,
    /// The model's size.
    pub total: u64,
    /// Average speed, bytes per second.
    pub bytes_per_s: f64,
    /// Seconds left at that speed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_s: Option<f64>,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Answer with one job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingJobResponse {
    /// The job.
    pub job: ProcessingJobStatus,
}

/// Answer to `processing-status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingStatusResponse {
    /// Jobs, worker and downloads.
    pub status: ProcessingStatus,
}

/// Answer to `models-list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelsResponse {
    /// The models folder.
    pub dir: PathBuf,
    /// Free bytes there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    /// Every model on the fixed list.
    pub models: Vec<ModelSummary>,
}

/// Answer to `model-download-start` and `model-download-cancel`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelDownloadResponse {
    /// The download.
    pub download: ModelDownloadStatus,
}

/// Answer to `model-delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDeletedResponse {
    /// Model id.
    pub id: String,
    /// Bytes freed.
    pub freed_bytes: u64,
}

/// Answer to `model-import`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelImportedResponse {
    /// Updated model summary.
    pub model: ModelSummary,
    /// True if an earlier file was replaced.
    #[serde(default)]
    pub replaced: bool,
}

/// Answer to `model-verify`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelVerifiedResponse {
    /// Updated model summary.
    pub model: ModelSummary,
    /// True when the file is on disk and its SHA-256 matches the fixed list.
    #[serde(default)]
    pub verified: bool,
}

/// A job changed (event body).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessingJobEvent {
    /// The job as it is now.
    pub job: Box<ProcessingJobStatus>,
}

/// A download changed (event body).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelProgressEvent {
    /// The download as it is now.
    pub download: Box<ModelDownloadStatus>,
}

/// The protocol between `norse-voiced` and its worker `norse-voice-enhance`.
///
/// * The service makes a socketpair and starts the worker with one end as its stdin and stdout:
///   no socket file, nothing another program can connect to.
/// * One JSON object per line, at most [`MAX_LINE`](worker::MAX_LINE) bytes. The worker speaks
///   first with [`FromWorker::Ready`](worker::FromWorker::Ready) and its
///   [`PROTOCOL`](worker::PROTOCOL) version; the service stops a worker with another version.
/// * Audio never goes over the socket, only paths and numbers. The worker writes its results
///   into a scratch folder the service made; the service moves them into place.
/// * Later additions (the teleprompter's "Follow voice" word stream, GPU probes) are new
///   variants: an old peer answers an unknown request with `failed`/`invalid`.
pub mod worker {
    use crate::StudioCaller;
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;

    pub use super::{GpuDevice, PreviewRange};
    pub use crate::voice_fx_apply::worker::{VoiceFxJob, VoiceFxMix, VoiceFxVoice};

    /// The worker protocol version.
    pub const PROTOCOL: u32 = 1;

    /// The longest line either side reads.
    pub const MAX_LINE: usize = 1024 * 1024;

    /// The worker binary's name.
    pub const WORKER_BINARY: &str = "norse-voice-enhance";

    /// The scratch folder in the recordings folder: one sub-folder per job, the only place an
    /// Enhance or transcription job may write. The service moves results into the take.
    pub const SCRATCH_DIR: &str = ".nv-processing";

    /// Subfolder inside `SCRATCH_DIR` for live "Listen enhanced" auditioning (`listen/<take>/`).
    pub const LISTEN_DIR: &str = "listen";

    /// Subfolder inside `listen/<take>/` holding enhanced 2 s chunk WAVs.
    pub const LISTEN_CHUNKS_DIR: &str = "chunks";

    /// Atomic control manifest inside `listen/<take>/`.
    pub const LISTEN_MANIFEST_FILE: &str = "manifest.json";

    /// Default lookahead chunk duration in seconds for live "Listen enhanced".
    pub const LISTEN_CHUNK_SECS: u64 = 2;

    /// Short user-facing warning shown when live "Listen enhanced" falls back to original audio.
    pub const LISTEN_LAG_WARNING: &str =
        "Enhanced preview couldn't keep up \u{2014} playing original";

    /// Shared live-listen state written atomically by `norse-voiced` and read by `playback.rs`.
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct ListenManifest {
        /// Whether live enhanced listening is currently enabled.
        pub enabled: bool,
        /// Blend strength `0..=1` between original (`0.0`) and enhanced (`1.0`).
        pub strength: f32,
        /// Fixed grid chunk length in raw frames (e.g. `2 * rate` = 96,000 at 48 kHz).
        pub chunk_frames: u64,
        /// Take sample rate in Hz.
        pub rate: u32,
        /// Monotonic generation bumped when chunks are reset.
        pub generation: u64,
        /// Voice track filenames that have enhanced chunks (`c<idx>_t<t_idx>.wav`).
        #[serde(default)]
        pub tracks: Vec<String>,
    }

    /// The transcript's file name, in the scratch folder and in the take (`nv-speech` schema 1).
    pub const TRANSCRIPT_FILE: &str = "transcript.json";

    /// How long an idle worker waits for the next job before it exits (D17.32).
    pub const IDLE_EXIT_SECS: u64 = 60;

    /// `--backend`: which backends the worker may use. The service passes `cpu` when "Use GPU"
    /// is Off or RustGuard `gpu.compute` is off, else `auto`.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum BackendChoice {
        /// The best backend the probe finds (Vulkan), else the CPU.
        #[default]
        Auto,
        /// The CPU only: no probe, no GPU driver is touched.
        Cpu,
        /// Vulkan, else the CPU.
        Vulkan,
    }

    impl BackendChoice {
        /// The word on the command line.
        pub fn as_str(self) -> &'static str {
            match self {
                BackendChoice::Auto => "auto",
                BackendChoice::Cpu => "cpu",
                BackendChoice::Vulkan => "vulkan",
            }
        }

        /// From the command line.
        pub fn parse(s: &str) -> Option<Self> {
            match s {
                "auto" => Some(BackendChoice::Auto),
                "cpu" => Some(BackendChoice::Cpu),
                "vulkan" => Some(BackendChoice::Vulkan),
                _ => None,
            }
        }
    }

    /// What the worker's GPU probe found (also the one line `norse-voice-enhance --probe`
    /// prints). The probe runs in a child process, so a driver that crashes takes only the probe
    /// with it.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GpuProbe {
        /// `vulkan` when a device was found that jobs may use, else `cpu`.
        pub backend: String,
        /// The devices found.
        #[serde(default)]
        pub devices: Vec<GpuDevice>,
        /// Why the CPU, when it is ("this build has no GPU backend", "no Vulkan device").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub note: Option<String>,
    }

    impl GpuProbe {
        /// The CPU, and why.
        pub fn cpu(note: impl Into<String>) -> Self {
            GpuProbe {
                backend: "cpu".into(),
                devices: Vec::new(),
                note: Some(note.into()),
            }
        }

        /// A GPU backend was found.
        pub fn has_gpu(&self) -> bool {
            self.backend != "cpu" && !self.devices.is_empty()
        }

        /// The device a GPU job uses: the one with the most free memory (discrete GPUs come
        /// first in ggml's order, so a tie keeps the discrete one).
        pub fn best_device(&self) -> Option<&GpuDevice> {
            if !self.has_gpu() {
                return None;
            }
            self.devices.iter().reduce(|best, d| {
                let free = |d: &GpuDevice| d.vram_free_mb.unwrap_or(d.vram_total_mb);
                if free(d) > free(best) { d } else { best }
            })
        }
    }

    /// Where a transcription may run.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum JobDevice {
        /// The GPU when there is one and the model fits its free memory, else the CPU; a GPU
        /// that fails part-way is replaced by the CPU for this job.
        #[default]
        Auto,
        /// The CPU only.
        Cpu,
        /// The GPU only, never the CPU (a recording runs, D17.32): when the GPU cannot take the
        /// job the worker refuses it with [`FailKind::GpuMemory`] or [`FailKind::GpuFailed`].
        Gpu,
    }

    /// The job finished on the CPU although a GPU was asked for.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct GpuFallback {
        /// [`FailKind::GpuMemory`] (not enough free memory; does not count against the breaker)
        /// or [`FailKind::GpuFailed`] (the GPU failed; counts).
        pub kind: FailKind,
        /// Why, in plain English.
        pub message: String,
    }

    /// A backend and device for people: "GPU (Vulkan, NVIDIA GeForce RTX 5080)" or
    /// "CPU (6 threads)". The device name is the driver's, never made up here.
    pub fn device_label(backend: &str, device: Option<&str>, threads: u32) -> String {
        let api = match backend {
            "cpu" | "" => {
                return if threads > 0 {
                    format!("CPU ({threads} threads)")
                } else {
                    "CPU".into()
                };
            }
            "vulkan" => "Vulkan",
            "cuda" => "CUDA",
            other => other,
        };
        match device {
            Some(d) if !d.trim().is_empty() => format!("GPU ({api}, {})", d.trim()),
            _ => format!("GPU ({api})"),
        }
    }

    /// The Enhance model to run.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "model", rename_all = "kebab-case")]
    pub enum EnhanceModel {
        /// DeepFilterNet3 from the pinned archive.
        Deepfilternet3 {
            /// The archive in the models folder.
            archive: PathBuf,
        },
        /// The fake spectral gate (`NV_PROCESSING_FAKE`, tests and demos).
        Fake,
    }

    /// One file to enhance.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct EnhanceFile {
        /// The original track (read only).
        pub input: PathBuf,
        /// The result, inside the job's scratch folder.
        pub output: PathBuf,
    }

    /// Enhance one or more files.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct EnhanceJob {
        /// Job number (the service's).
        pub job: u64,
        /// The take folder (read only).
        pub take_dir: PathBuf,
        /// The job's scratch folder: the only place the job may write.
        pub scratch: PathBuf,
        /// The files, in order.
        pub files: Vec<EnhanceFile>,
        /// The model.
        pub model: EnhanceModel,
        /// Only this range of each file (a preview).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub preview: Option<PreviewRange>,
        /// CPU threads; 0 is cores minus 2.
        #[serde(default)]
        pub threads: u32,
        /// Continue a suspended job from its partial files.
        #[serde(default)]
        pub resume: bool,
    }

    /// The speech model to run.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "model", rename_all = "kebab-case")]
    pub enum SpeechModel {
        /// A whisper.cpp model file from the list.
        Whisper {
            /// The model file.
            path: PathBuf,
            /// Its id on the list.
            id: String,
            /// Its pinned SHA-256.
            sha256: String,
        },
        /// A made-up word stream (`NV_PROCESSING_FAKE`, tests and demos).
        Fake,
    }

    /// Transcribe one file.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct TranscribeJob {
        /// Job number.
        pub job: u64,
        /// The take folder (read only).
        pub take_dir: PathBuf,
        /// The job's scratch folder.
        pub scratch: PathBuf,
        /// The track (read only).
        pub input: PathBuf,
        /// `transcript.json` inside the scratch folder.
        pub output: PathBuf,
        /// Take id, written into the transcript.
        pub take: String,
        /// The model.
        pub model: SpeechModel,
        /// `auto`, `nb` or `en`.
        pub language: String,
        /// CPU threads; 0 is cores minus 2.
        #[serde(default)]
        pub threads: u32,
        /// Where it may run (GPU, CPU or either).
        #[serde(default)]
        pub device: JobDevice,
    }

    /// Download one model from the list.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DownloadJob {
        /// Job number.
        pub job: u64,
        /// Model id on the list (never an address).
        pub id: String,
        /// Who started it.
        pub by: StudioCaller,
    }

    /// Live Follow-voice speech recognition job (runs concurrently with recording).
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct FollowJob {
        /// Job number.
        pub job: u64,
        /// The speech model to run (`Whisper` or `Fake`).
        pub model: SpeechModel,
        /// `auto`, `nb`, or `en`.
        pub language: String,
        /// CPU threads (`<= 2` when concurrent with recording; 0 defaults to 2).
        #[serde(default)]
        pub threads: u32,
        /// Where it may run (CPU or GPU).
        #[serde(default)]
        pub device: JobDevice,
    }

    /// One rolling 3-second 16 kHz mono audio window sent to a running `Follow` job.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct FollowWindow {
        /// Job number.
        pub job: u64,
        /// Window sequence number (monotonic per Follow session).
        pub seq: u64,
        /// Window start time on the prompter clock, in seconds.
        pub start_s: f64,
        /// Window end time on the prompter clock, in seconds.
        pub end_s: f64,
        /// Optional prompt text built from surrounding script lines (`Prompter::initial_prompt`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub initial_prompt: Option<String>,
        /// 16 kHz mono PCM samples encoded as signed 16-bit integers (~48,000 samples max).
        pub samples_i16: Vec<i16>,
    }

    /// One recognized word token emitted by a `Follow` job.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct FollowWord {
        /// Word text.
        pub text: String,
        /// Start time on the prompter clock, in seconds.
        pub start_s: f64,
        /// End time on the prompter clock, in seconds.
        pub end_s: f64,
    }

    /// One track input for a streaming live-listen Enhance job.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ListenEnhanceTrack {
        /// Track file name (`"Mix.wav"`).
        pub file: String,
        /// Full path inside `take_dir` (read only).
        pub input: PathBuf,
    }

    /// Start a streaming chunked live-listen Enhance session (D17.37).
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ListenEnhanceJob {
        /// Job number.
        pub job: u64,
        /// The take folder (read only).
        pub take_dir: PathBuf,
        /// The job's scratch folder inside `.nv-processing`: the only writable folder.
        pub scratch: PathBuf,
        /// Voice tracks to enhance for each lookahead chunk.
        pub tracks: Vec<ListenEnhanceTrack>,
        /// The Enhance model (`Deepfilternet3` or `Fake`).
        pub model: EnhanceModel,
        /// CPU threads; 0 is cores minus 2.
        #[serde(default)]
        pub threads: u32,
    }

    /// Request one ~2 s lookahead window `[from_frame, to_frame)` of raw track frames.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ListenEnhanceChunkReq {
        /// Job number.
        pub job: u64,
        /// Monotonic request sequence number.
        pub seq: u64,
        /// Fixed grid chunk index (`from_frame / chunk_frames`).
        pub chunk_index: u64,
        /// First raw frame (inclusive).
        pub from_frame: u64,
        /// Exclusive end raw frame.
        pub to_frame: u64,
    }

    /// From the service to the worker.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "kebab-case")]
    pub enum ToWorker {
        /// Enhance files.
        Enhance(EnhanceJob),
        /// Transcribe a file.
        Transcribe(TranscribeJob),
        /// Start a live Follow-voice session.
        Follow(FollowJob),
        /// Send one rolling audio window to an active Follow-voice session.
        FollowWindow(FollowWindow),
        /// Start a streaming live-listen Enhance session.
        ListenEnhance(ListenEnhanceJob),
        /// Process one lookahead chunk for an active live-listen Enhance session.
        ListenEnhanceChunk(ListenEnhanceChunkReq),
        /// Apply a voice effect to raw tracks (VX7).
        VoiceFx(VoiceFxJob),
        /// Download a model from the list.
        Download(DownloadJob),
        /// Stop the job; delete its partial output.
        Cancel {
            /// Job number.
            job: u64,
        },
        /// Stop the job and keep its partial output for a resume (a recording started).
        Suspend {
            /// Job number.
            job: u64,
        },
        /// Finish (no job may be running) and exit.
        Shutdown,
    }

    /// Why a job did not finish.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum FailKind {
        /// Cancelled; nothing kept.
        Cancelled,
        /// Suspended; the partial output is kept for a resume.
        Suspended,
        /// The model is missing, damaged or failed.
        Model,
        /// The audio cannot be read (format, NaN).
        Audio,
        /// A file operation failed.
        Io,
        /// The request was not valid.
        Invalid,
        /// The network failed (downloads).
        Network,
        /// The download had the wrong SHA-256 or size.
        Checksum,
        /// Not enough disk space.
        Space,
        /// Something else holds the model (another download).
        Busy,
        /// The GPU failed (driver error, lost device, out of memory while loading): counts
        /// against RustGuard `gpu.compute`.
        GpuFailed,
        /// The model does not fit the free GPU memory budget: refused before loading, so it
        /// never runs out of memory. Does not count against the breaker.
        GpuMemory,
    }

    /// From the worker to the service.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "event", rename_all = "kebab-case")]
    pub enum FromWorker {
        /// The first line: the worker is up.
        Ready {
            /// [`PROTOCOL`].
            protocol: u32,
            /// Where transcriptions run when allowed: `vulkan` when the probe found a GPU,
            /// else `cpu`. Enhance always runs on the CPU.
            backend: String,
            /// The worker's process id.
            pid: u32,
            /// The sandbox in force (`landlock`, `landlock (partial)`, `none: <why>`).
            sandbox: String,
            /// The GPUs the probe found.
            #[serde(default)]
            devices: Vec<GpuDevice>,
            /// Why no GPU, when there is none.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            gpu_note: Option<String>,
            /// The device a GPU job uses, for people ("GPU (Vulkan, NVIDIA GeForce RTX 5080)").
            #[serde(default, skip_serializing_if = "Option::is_none")]
            device: Option<String>,
        },
        /// Job progress, at most [`MAX_PROGRESS_RATE`](super::MAX_PROGRESS_RATE) per second.
        Progress {
            /// Job number.
            job: u64,
            /// Done, 0..=1.
            fraction: f32,
            /// Seconds of audio done.
            done_s: f64,
            /// Seconds of audio in the job.
            total_s: f64,
        },
        /// Download progress, at most 4 per second.
        ModelProgress {
            /// Job number.
            job: u64,
            /// Bytes on disk.
            bytes: u64,
            /// The model's size.
            total: u64,
            /// Average speed.
            bytes_per_s: f64,
            /// Seconds left.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            eta_s: Option<f64>,
        },
        /// Recognized words for one rolling Follow-voice window.
        FollowWords {
            /// Job number.
            job: u64,
            /// Matching [`FollowWindow::seq`].
            seq: u64,
            /// Window start time on the prompter clock, in seconds.
            start_s: f64,
            /// Window end time on the prompter clock, in seconds.
            end_s: f64,
            /// Recognized word tokens.
            #[serde(default)]
            words: Vec<FollowWord>,
        },
        /// One enhanced lookahead chunk was written into `scratch` and is ready for playback.
        ListenEnhanceChunkReady {
            /// Job number.
            job: u64,
            /// Matching [`ListenEnhanceChunkReq::seq`].
            seq: u64,
            /// Fixed grid chunk index.
            chunk_index: u64,
            /// First raw frame covered (inclusive).
            from_frame: u64,
            /// Exclusive end raw frame covered.
            to_frame: u64,
            /// Enhanced chunk WAV paths written inside `scratch`, in `tracks` order.
            outputs: Vec<PathBuf>,
            /// Wall-clock processing time for this chunk in seconds.
            wall_s: f64,
            /// Audio duration of this chunk in seconds.
            audio_s: f64,
        },
        /// The job finished.
        Done {
            /// Job number.
            job: u64,
            /// The files written (inside the scratch folder, or the model file).
            outputs: Vec<PathBuf>,
            /// Where it ran (`cpu` or `vulkan`).
            backend: String,
            /// Wall-clock seconds.
            wall_s: f64,
            /// Seconds per second of audio (0 for downloads).
            rtf: f64,
            /// Where it ran, for people ("GPU (Vulkan, NVIDIA GeForce RTX 5080)").
            #[serde(default, skip_serializing_if = "Option::is_none")]
            device: Option<String>,
            /// A GPU was asked for but the job ran on the CPU, and why.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            gpu_fallback: Option<GpuFallback>,
        },
        /// The job did not finish.
        Failed {
            /// Job number.
            job: u64,
            /// Why, as a kind.
            kind: FailKind,
            /// Why, in plain English.
            message: String,
        },
    }
}

/// Result of `cut_words_ops`: one snapped cut operation and the word range it covers.
#[derive(Clone, Debug, PartialEq)]
pub struct WordCutOp {
    /// First word id in the contiguous range.
    pub from_word_id: u32,
    /// Last word id in the contiguous range.
    pub to_word_id: u32,
    /// The cut operation (`StudioEditOp::Cut`).
    pub op: StudioEditOp,
}

/// Schema version of `transcript.json` (`nv_speech::TRANSCRIPT_SCHEMA`).
pub const TRANSCRIPT_SCHEMA: u32 = 1;
/// Maximum contiguous word ranges per `cut_words` call (`nv_speech::MAX_RANGES_PER_CALL`).
pub const MAX_TRANSCRIPT_RANGES: usize = 50;
/// Norwegian filler words (folded), matching `nv_speech::FILLERS_NB`.
pub const FILLERS_NB: &[&str] = &["eh", "ehm", "øh", "øhm", "æh", "æhm", "hm", "m"];
/// English filler words (folded), matching `nv_speech::FILLERS_EN`.
pub const FILLERS_EN: &[&str] = &["uh", "um", "uhm", "er", "erm", "hm", "m"];

/// Which speech model produced a `transcript.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptModelRef {
    /// Model catalogue id (`"nb-whisper-small"`).
    pub id: String,
    /// SHA-256 hex digest of the model file.
    #[serde(default)]
    pub sha256: String,
}

/// One recognised word in `transcript.json` (schema 1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptWord {
    /// `0..n` word index.
    pub id: u32,
    /// Word text as recognised, with punctuation attached.
    pub text: String,
    /// Snapped start in seconds on the raw take axis.
    pub start: f64,
    /// Snapped end in seconds on the raw take axis.
    pub end: f64,
    /// Unsnapped start in seconds.
    #[serde(default)]
    pub raw_start: f64,
    /// Unsnapped end in seconds.
    #[serde(default)]
    pub raw_end: f64,
    /// Recognition probability `0..=1`.
    #[serde(default)]
    pub p: f32,
    /// Parent segment id.
    #[serde(default)]
    pub segment: u32,
    /// Hesitation word flag.
    #[serde(default)]
    pub filler: bool,
    /// Low-probability flag (`p < 0.5`).
    #[serde(default)]
    pub low: bool,
}

/// One recogniser segment in `transcript.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    /// Segment id.
    pub id: u32,
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// Segment text.
    pub text: String,
}

/// One voiced gap between words (`possible-filler`) in `transcript.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptGap {
    /// Gap id.
    pub id: u32,
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// Id of the word immediately before the gap.
    pub after: u32,
    /// Gap kind (`"possible-filler"`).
    pub kind: String,
}

/// Parsed `transcript.json` (schema 1, shared across daemon, MCP, and app without linking
/// `nv-speech` / `whisper-rs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptDoc {
    /// Schema version (`1`).
    pub schema: u32,
    /// Take folder id.
    #[serde(default)]
    pub take: String,
    /// Transcribed track file name.
    #[serde(default)]
    pub track: String,
    /// ISO 639-1 language code (`"nb"`, `"en"`, ...).
    #[serde(default)]
    pub language: String,
    /// Model reference.
    pub model: TranscriptModelRef,
    /// Execution device (`"cpu"`, `"vulkan"`, ...).
    #[serde(default)]
    pub device: String,
    /// Track sample rate in Hz.
    #[serde(default)]
    pub rate: u32,
    /// Track duration in seconds.
    #[serde(default)]
    pub duration: f64,
    /// Recognised words in time order.
    #[serde(default)]
    pub words: Vec<TranscriptWord>,
    /// Recogniser segments in time order.
    #[serde(default)]
    pub segments: Vec<TranscriptSegment>,
    /// Voiced gaps between words.
    #[serde(default)]
    pub gaps: Vec<TranscriptGap>,
}

fn check_span(kind: &str, index: usize, start: f64, end: f64) -> Result<(), String> {
    if !start.is_finite() || !end.is_finite() {
        return Err(format!(
            "transcript.json {kind} {index} has a non-finite timestamp."
        ));
    }
    if start < 0.0 || end < 0.0 {
        return Err(format!(
            "transcript.json {kind} {index} has a negative timestamp ({start}, {end})."
        ));
    }
    if end < start {
        return Err(format!(
            "transcript.json {kind} {index} ends before it starts ({end} < {start})."
        ));
    }
    Ok(())
}

impl TranscriptDoc {
    /// Parses and validates a `transcript.json` string.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let doc: Self =
            serde_json::from_str(text).map_err(|e| format!("transcript.json is damaged: {e}."))?;
        doc.validate()?;
        Ok(doc)
    }

    /// Validates schema, finite non-negative timestamps, `end >= start` spans, and
    /// non-decreasing word start order.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != TRANSCRIPT_SCHEMA {
            return Err(format!(
                "transcript.json has schema {}, expected {TRANSCRIPT_SCHEMA}.",
                self.schema
            ));
        }
        if !self.duration.is_finite() || self.duration < 0.0 {
            return Err(format!(
                "transcript.json has an invalid duration ({}).",
                self.duration
            ));
        }
        let mut prev_start: Option<f64> = None;
        for (i, w) in self.words.iter().enumerate() {
            check_span("word", i, w.start, w.end)?;
            check_span("word raw", i, w.raw_start, w.raw_end)?;
            if let Some(prev) = prev_start
                && w.start < prev
            {
                return Err(format!(
                    "transcript.json word {i} starts before the previous word ({} < {prev}).",
                    w.start
                ));
            }
            prev_start = Some(w.start);
        }
        for (i, s) in self.segments.iter().enumerate() {
            check_span("segment", i, s.start, s.end)?;
        }
        for (i, g) in self.gaps.iter().enumerate() {
            check_span("gap", i, g.start, g.end)?;
        }
        Ok(())
    }

    /// Serializes to pretty JSON with a trailing newline.
    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).unwrap_or_default();
        s.push('\n');
        s
    }

    /// Effective sample rate (falling back to the take's rate).
    pub fn effective_rate(&self, take_rate: u32) -> u32 {
        if self.rate > 0 {
            self.rate
        } else {
            take_rate.max(1)
        }
    }

    /// Seconds on the raw take axis to a sample frame.
    pub fn frame_of(&self, t: f64, rate: u32) -> u64 {
        (t.max(0.0) * f64::from(rate)).round() as u64
    }

    /// Looks up a word by id.
    pub fn word(&self, id: u32) -> Option<&TranscriptWord> {
        self.words
            .get(id as usize)
            .filter(|w| w.id == id)
            .or_else(|| self.words.iter().find(|w| w.id == id))
    }
}

/// How much of a word is covered by active cuts in the edit list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordCutState {
    /// Not cut.
    Kept,
    /// Entirely covered by cuts.
    Cut,
    /// Partially covered by a timeline cut.
    Partly,
}

impl WordCutState {
    /// Kebab-case name (`"kept"`, `"cut"`, `"partly"`).
    pub fn as_str(self) -> &'static str {
        match self {
            WordCutState::Kept => "kept",
            WordCutState::Cut => "cut",
            WordCutState::Partly => "partly",
        }
    }

    /// True when the word is fully or partially cut.
    pub fn is_cut(self) -> bool {
        self != WordCutState::Kept
    }
}

/// Merges overlapping and touching cuts into sorted `(from, to)` intervals.
pub fn merged_cuts(cuts: &[StudioCut]) -> Vec<(u64, u64)> {
    let mut spans: Vec<(u64, u64)> = cuts
        .iter()
        .filter(|c| c.to > c.from)
        .map(|c| (c.from, c.to))
        .collect();
    spans.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (a, b) in spans {
        match out.last_mut() {
            Some((_, last_end)) if a <= *last_end => {
                *last_end = (*last_end).max(b);
            }
            _ => out.push((a, b)),
        }
    }
    out
}

/// Cut state of `[from, to)` against the merged `union` of active cuts.
pub fn word_cut_state(union: &[(u64, u64)], from: u64, to: u64) -> WordCutState {
    if to <= from {
        let hit = union.iter().any(|&(a, b)| a <= from && from < b);
        return if hit {
            WordCutState::Cut
        } else {
            WordCutState::Kept
        };
    }
    let covered: u64 = union
        .iter()
        .map(|&(a, b)| b.min(to).saturating_sub(a.max(from)))
        .sum();
    if covered == 0 {
        WordCutState::Kept
    } else if covered >= to - from {
        WordCutState::Cut
    } else {
        WordCutState::Partly
    }
}

/// Computes the [`WordCutState`] of each word in `doc` against `cuts`.
pub fn word_cuts(doc: &TranscriptDoc, cuts: &[StudioCut], take_rate: u32) -> Vec<WordCutState> {
    let rate = doc.effective_rate(take_rate);
    let union = merged_cuts(cuts);
    doc.words
        .iter()
        .map(|w| {
            word_cut_state(
                &union,
                doc.frame_of(w.start, rate),
                doc.frame_of(w.end, rate),
            )
        })
        .collect()
}

/// Lower case, letters and digits only, consecutive identical characters folded.
pub fn fold_word(text: &str) -> String {
    let mut out = String::new();
    let mut last: Option<char> = None;
    for c in text.chars().flat_map(char::to_lowercase) {
        if !c.is_alphanumeric() {
            continue;
        }
        if last != Some(c) {
            out.push(c);
        }
        last = Some(c);
    }
    out
}

/// True when `text` is a hesitation/filler word in `language` (matching `nv_speech::is_filler`).
pub fn is_filler_word(text: &str, language: &str) -> bool {
    let f = fold_word(text);
    if f.is_empty() {
        return false;
    }
    match language {
        "nb" | "nn" | "no" => FILLERS_NB.contains(&f.as_str()),
        "en" => FILLERS_EN.contains(&f.as_str()),
        _ => {
            const AMBIGUOUS: &[&str] = &["er"];
            !AMBIGUOUS.contains(&f.as_str())
                && (FILLERS_NB.contains(&f.as_str()) || FILLERS_EN.contains(&f.as_str()))
        }
    }
}

/// Sorts `ids`, removes duplicates and joins consecutive ids into inclusive ranges.
pub fn group_word_ids(ids: &[u32]) -> Vec<RangeInclusive<u32>> {
    let mut v = ids.to_vec();
    v.sort_unstable();
    v.dedup();
    let mut out: Vec<RangeInclusive<u32>> = Vec::new();
    for id in v {
        match out.last_mut() {
            Some(r) if *r.end() + 1 == id => *r = *r.start()..=id,
            _ => out.push(id..=id),
        }
    }
    out
}

/// Groups `word_ids` into snapped [`StudioEditOp::Cut`]s (at most [`MAX_TRANSCRIPT_RANGES`]).
pub fn cut_words_ops(
    doc: &TranscriptDoc,
    take_rate: u32,
    word_ids: &[u32],
    why: &str,
) -> Result<(Vec<u32>, Vec<WordCutOp>), String> {
    if word_ids.is_empty() {
        return Err("No word_ids were given.".into());
    }
    let mut sorted = word_ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    for &id in &sorted {
        if doc.word(id).is_none() {
            return Err(format!("Word id {id} does not exist in transcript.json."));
        }
    }
    let ranges = group_word_ids(&sorted);
    if ranges.len() > MAX_TRANSCRIPT_RANGES {
        return Err(format!(
            "Too many word ranges in one call ({} ranges, maximum {MAX_TRANSCRIPT_RANGES}). Split into smaller batches.",
            ranges.len()
        ));
    }
    let rate = doc.effective_rate(take_rate);
    let mut ops = Vec::with_capacity(ranges.len());
    for r in ranges {
        let first = doc.word(*r.start()).expect("checked above");
        let last = doc.word(*r.end()).expect("checked above");
        let from = doc.frame_of(first.start, rate);
        let to = doc.frame_of(last.end, rate);
        if to > from {
            ops.push(WordCutOp {
                from_word_id: *r.start(),
                to_word_id: *r.end(),
                op: StudioEditOp::Cut {
                    from,
                    to,
                    why: why.to_owned(),
                },
            });
        }
    }
    if ops.is_empty() {
        return Err("The selected words have no audio length to cut.".into());
    }
    Ok((sorted, ops))
}

#[cfg(test)]
mod tests {
    use super::worker::*;
    use super::*;
    use crate::{Event, Request, Response};

    fn round<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(v: &T) {
        let line = serde_json::to_string(v).unwrap();
        let back: T = serde_json::from_str(&line).unwrap();
        assert_eq!(&back, v, "{line}");
    }

    #[test]
    fn requests_responses_and_events_round_trip() {
        round(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::Enhance {
                take: "t".into(),
                track: Some("Mix.wav".into()),
                strength: Some(0.7),
                preview: Some(PreviewRange {
                    from_frame: 0,
                    to_frame: 480_000,
                }),
                model: None,
            },
            by: StudioCaller::User,
        }));
        round(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::ChooseVersion {
                take: "t".into(),
                track: Some("Mix.wav".into()),
                version: Some("enhanced".into()),
                strength: Some(0.75),
            },
            by: StudioCaller::Agent,
        }));
        round(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::PreviewAudition {
                take: "t".into(),
                enhanced: true,
                strength: 0.7,
                loudness_matched: true,
            },
            by: StudioCaller::User,
        }));
        round(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::ListenEnhanced {
                take: "t".into(),
                enabled: true,
                strength: Some(0.65),
            },
            by: StudioCaller::User,
        }));
        let old_status: ProcessingStatus = serde_json::from_str(
            r#"{"jobs":[],"worker":{"running":false,"available":true},"downloads":[],"gpu":{}}"#,
        )
        .expect("older ProcessingStatus JSON decodes with listen_enhanced defaults");
        assert!(!old_status.listen_enhanced);
        assert!(old_status.listen_enhanced_take.is_none());
        assert!(old_status.listen_enhanced_strength.is_none());
        assert!(old_status.listen_enhanced_warning.is_none());
        round(&TakeVersions {
            take: "t".into(),
            tracks: vec![TrackVersionInfo {
                file: "Mix.wav".into(),
                selected: "enhanced".into(),
                versions: vec![VersionInfo {
                    id: "enhanced".into(),
                    file: "enhanced/Mix.enhanced.wav".into(),
                    model: "deepfilternet3".into(),
                    strength: 0.75,
                    by: "you".into(),
                    created_unix: 1_765_622_400,
                    voice_fx: None,
                }],
            }],
        });
        round(&Request::ProcessingCancel(ProcessingCancelRequest {
            job: "job-1".into(),
            by: StudioCaller::Agent,
        }));
        round(&Request::ProcessingStatus(
            ProcessingStatusRequest::default(),
        ));
        round(&Request::ModelsList);
        round(&Request::ModelDownloadStart(ModelIdRequest {
            id: "nb-whisper-small".into(),
            by: StudioCaller::Agent,
        }));
        let dl = ModelDownloadStatus {
            id: "x".into(),
            title: "X".into(),
            by: StudioCaller::Agent,
            state: ModelDownloadState::Running,
            bytes: 1,
            total: 2,
            bytes_per_s: 0.5,
            eta_s: Some(2.0),
            error: None,
        };
        round(&Event::ModelProgress(ModelProgressEvent {
            download: Box::new(dl.clone()),
        }));
        // The install state is flattened into the summary: its fields must not clash.
        for state in [
            ModelInstallState::Missing,
            ModelInstallState::Partial { part_bytes: 5 },
            ModelInstallState::Installed { verified: true },
            ModelInstallState::Corrupt { reason: "r".into() },
        ] {
            round(&Response::Models(ModelsResponse {
                dir: "/m".into(),
                free_bytes: Some(1),
                models: vec![ModelSummary {
                    id: "x".into(),
                    title: "X".into(),
                    kind: "speech".into(),
                    file_name: "x.bin".into(),
                    bytes: 10,
                    sha256: "ab".into(),
                    licence: "MIT".into(),
                    host: "huggingface.co".into(),
                    page: String::new(),
                    consent: "c".into(),
                    state,
                    disk_bytes: 5,
                    download: Some(dl.clone()),
                }],
            }));
        }
        let sample_model = ModelSummary {
            id: "x".into(),
            title: "X".into(),
            kind: "speech".into(),
            file_name: "x.bin".into(),
            bytes: 10,
            sha256: "ab".into(),
            licence: "MIT".into(),
            host: "huggingface.co".into(),
            page: String::new(),
            consent: "c".into(),
            state: ModelInstallState::Installed { verified: true },
            disk_bytes: 10,
            download: None,
        };
        round(&Request::ModelImport(ModelImportRequest {
            id: Some("x".into()),
            path: "/tmp/x.bin".into(),
            by: StudioCaller::User,
        }));
        round(&Request::ModelVerify(ModelIdRequest {
            id: "x".into(),
            by: StudioCaller::User,
        }));
        round(&Response::ModelDownload(ModelDownloadResponse {
            download: dl,
        }));
        round(&Response::ModelDeleted(ModelDeletedResponse {
            id: "x".into(),
            freed_bytes: 3,
        }));
        round(&Response::ModelImported(ModelImportedResponse {
            model: sample_model.clone(),
            replaced: true,
        }));
        round(&Response::ModelVerified(ModelVerifiedResponse {
            model: sample_model,
            verified: true,
        }));
    }

    #[test]
    fn the_wire_format_is_flat_and_has_no_address() {
        let v: serde_json::Value =
            serde_json::to_value(Request::ProcessingStart(ProcessingStartRequest {
                job: ProcessingJobSpec::Transcribe {
                    take: "t".into(),
                    track: None,
                    model: None,
                    language: Some("nb".into()),
                },
                by: StudioCaller::Agent,
            }))
            .unwrap();
        assert_eq!(v["op"], "processing-start");
        assert_eq!(v["job"]["kind"], "transcribe");
        assert_eq!(v["by"], "assistant");
        let r: Request =
            serde_json::from_str(r#"{"op":"processing-status"}"#).expect("all fields optional");
        assert_eq!(
            r,
            Request::ProcessingStatus(ProcessingStatusRequest::default())
        );
        // A download request is an id; an extra "url" is not part of the protocol.
        let r: Request =
            serde_json::from_str(r#"{"op":"model-download-start","id":"whisper-tiny"}"#).unwrap();
        assert_eq!(
            r,
            Request::ModelDownloadStart(ModelIdRequest {
                id: "whisper-tiny".into(),
                by: StudioCaller::User
            })
        );
    }

    #[test]
    fn worker_messages_round_trip() {
        round(&ToWorker::Enhance(EnhanceJob {
            job: 7,
            take_dir: "/t".into(),
            scratch: "/r/.nv-processing/job-7".into(),
            files: vec![EnhanceFile {
                input: "/t/Mix.wav".into(),
                output: "/r/.nv-processing/job-7/Mix.wav".into(),
            }],
            model: EnhanceModel::Fake,
            preview: None,
            threads: 0,
            resume: false,
        }));
        round(&ToWorker::Transcribe(TranscribeJob {
            job: 8,
            take_dir: "/t".into(),
            scratch: "/s".into(),
            input: "/t/Mix.wav".into(),
            output: "/s/transcript.json".into(),
            take: "t".into(),
            model: SpeechModel::Whisper {
                path: "/m/x.bin".into(),
                id: "whisper-tiny".into(),
                sha256: "ab".into(),
            },
            language: "auto".into(),
            threads: 2,
            device: JobDevice::Gpu,
        }));
        round(&ToWorker::Download(DownloadJob {
            job: 9,
            id: "whisper-tiny".into(),
            by: StudioCaller::Agent,
        }));
        round(&ToWorker::ListenEnhance(ListenEnhanceJob {
            job: 10,
            take_dir: "/t".into(),
            scratch: "/r/.nv-processing/listen/t/chunks".into(),
            tracks: vec![ListenEnhanceTrack {
                file: "Mix.wav".into(),
                input: "/t/Mix.wav".into(),
            }],
            model: EnhanceModel::Fake,
            threads: 2,
        }));
        round(&ToWorker::ListenEnhanceChunk(ListenEnhanceChunkReq {
            job: 10,
            seq: 1,
            chunk_index: 0,
            from_frame: 0,
            to_frame: 96_000,
        }));
        round(&FromWorker::ListenEnhanceChunkReady {
            job: 10,
            seq: 1,
            chunk_index: 0,
            from_frame: 0,
            to_frame: 96_000,
            outputs: vec!["/r/.nv-processing/listen/t/chunks/c0_t0.wav".into()],
            wall_s: 0.02,
            audio_s: 2.0,
        });
        round(&ToWorker::Cancel { job: 9 });
        round(&ToWorker::Shutdown);
        round(&FromWorker::Ready {
            protocol: PROTOCOL,
            backend: "cpu".into(),
            pid: 1,
            sandbox: "none".into(),
            devices: Vec::new(),
            gpu_note: Some("no GPU".into()),
            device: None,
        });
        round(&FromWorker::Ready {
            protocol: PROTOCOL,
            backend: "vulkan".into(),
            pid: 1,
            sandbox: "landlock".into(),
            devices: vec![gpu(16_000, Some(15_000))],
            gpu_note: None,
            device: Some(device_label("vulkan", Some("Test GPU"), 0)),
        });
        round(&FromWorker::Failed {
            job: 1,
            kind: FailKind::Suspended,
            message: "m".into(),
        });
        for kind in [FailKind::GpuFailed, FailKind::GpuMemory] {
            round(&FromWorker::Failed {
                job: 1,
                kind,
                message: "m".into(),
            });
        }
        round(&FromWorker::Done {
            job: 1,
            outputs: vec!["/o".into()],
            backend: "cpu".into(),
            wall_s: 1.0,
            rtf: 0.1,
            device: Some("CPU (6 threads)".into()),
            gpu_fallback: Some(GpuFallback {
                kind: FailKind::GpuFailed,
                message: "lost".into(),
            }),
        });
        round(&GpuProbe::cpu("this build has no GPU backend"));
    }

    fn gpu(total: u64, free: Option<u64>) -> GpuDevice {
        GpuDevice {
            index: 0,
            backend: "vulkan".into(),
            name: "Test GPU".into(),
            vram_total_mb: total,
            vram_free_mb: free,
        }
    }

    /// An older peer's lines (before the GPU fields) still read, with the defaults.
    #[test]
    fn older_worker_lines_read_with_gpu_defaults() {
        let ready: FromWorker = serde_json::from_str(
            r#"{"event":"ready","protocol":1,"backend":"cpu","pid":3,"sandbox":"landlock"}"#,
        )
        .unwrap();
        let FromWorker::Ready {
            devices, device, ..
        } = ready
        else {
            panic!("{ready:?}");
        };
        assert!(devices.is_empty());
        assert_eq!(device, None);
        let done: FromWorker = serde_json::from_str(
            r#"{"event":"done","job":1,"outputs":[],"backend":"cpu","wall_s":1,"rtf":0.5}"#,
        )
        .unwrap();
        assert!(matches!(
            done,
            FromWorker::Done {
                gpu_fallback: None,
                ..
            }
        ));
        let job: ToWorker = serde_json::from_str(
            r#"{"op":"transcribe","job":2,"take_dir":"/t","scratch":"/s","input":"/t/a.wav",
                "output":"/s/transcript.json","take":"t","model":{"model":"fake"},
                "language":"en"}"#,
        )
        .unwrap();
        let ToWorker::Transcribe(j) = job else {
            panic!()
        };
        assert_eq!(j.device, JobDevice::Auto);
        let status: ProcessingStatus =
            serde_json::from_str(r#"{"worker":{"running":false,"available":true}}"#).unwrap();
        assert_eq!(status.gpu, ProcessingGpuStatus::default());
        assert_eq!(status.gpu.use_gpu, UseGpu::Auto);
    }

    #[test]
    fn gpu_requests_and_status_round_trip() {
        round(&Request::ProcessingSetGpu(ProcessingGpuRequest {
            use_gpu: Some(UseGpu::Off),
            retry: true,
            by: StudioCaller::User,
        }));
        let r: Request =
            serde_json::from_str(r#"{"op":"processing-set-gpu","retry":true}"#).unwrap();
        assert_eq!(
            r,
            Request::ProcessingSetGpu(ProcessingGpuRequest {
                use_gpu: None,
                retry: true,
                by: StudioCaller::User,
            })
        );
        let v = serde_json::to_value(UseGpu::Off).unwrap();
        assert_eq!(v, "off");
        round(&Response::Processing(ProcessingStatusResponse {
            status: ProcessingStatus {
                jobs: Vec::new(),
                worker: ProcessingWorkerStatus {
                    running: true,
                    backend: Some("vulkan".into()),
                    device: Some("GPU (Vulkan, Test GPU)".into()),
                    available: true,
                    ..ProcessingWorkerStatus::default()
                },
                downloads: Vec::new(),
                gpu: ProcessingGpuStatus {
                    use_gpu: UseGpu::Auto,
                    available: false,
                    probed: true,
                    devices: vec![gpu(1_000, None)],
                    device: None,
                    reason: Some("switched off".into()),
                    tripped: true,
                },
                versions: Vec::new(),
                ..ProcessingStatus::default()
            },
        }));
    }

    #[test]
    fn the_probe_picks_the_device_with_most_free_memory() {
        let mut probe = GpuProbe {
            backend: "vulkan".into(),
            devices: vec![gpu(8_000, Some(2_000)), gpu(16_000, Some(12_000))],
            note: None,
        };
        probe.devices[1].index = 1;
        assert_eq!(probe.best_device().map(|d| d.index), Some(1));
        // A tie keeps the first (ggml lists discrete GPUs first).
        probe.devices[1].vram_free_mb = Some(2_000);
        assert_eq!(probe.best_device().map(|d| d.index), Some(0));
        assert!(GpuProbe::cpu("none").best_device().is_none());
        assert_eq!(
            device_label("vulkan", Some(" NVIDIA GeForce RTX 5080 "), 4),
            "GPU (Vulkan, NVIDIA GeForce RTX 5080)"
        );
        assert_eq!(device_label("cpu", None, 6), "CPU (6 threads)");
        assert_eq!(device_label("cuda", None, 0), "GPU (CUDA)");
        assert_eq!(BackendChoice::parse("vulkan"), Some(BackendChoice::Vulkan));
        assert_eq!(BackendChoice::parse("gpu"), None);
        assert_eq!(BackendChoice::Cpu.as_str(), "cpu");
    }

    #[test]
    fn follow_worker_messages_and_prompter_fields_round_trip() {
        round(&ToWorker::Follow(FollowJob {
            job: 7,
            model: SpeechModel::Fake,
            language: "en".into(),
            threads: 2,
            device: JobDevice::Cpu,
        }));
        round(&ToWorker::FollowWindow(FollowWindow {
            job: 7,
            seq: 3,
            start_s: 1.0,
            end_s: 4.0,
            initial_prompt: Some("Hello world".into()),
            samples_i16: vec![0, 500, -500],
        }));
        round(&FromWorker::FollowWords {
            job: 7,
            seq: 3,
            start_s: 1.0,
            end_s: 4.0,
            words: vec![FollowWord {
                text: "Hello".into(),
                start_s: 1.2,
                end_s: 1.5,
            }],
        });
        let legacy: crate::PrompterState =
            serde_json::from_str(r#"{"loaded":true,"mode":"follow-voice","wpm":140}"#).unwrap();
        assert_eq!(legacy.follow_state, crate::FollowState::VoiceOnly);
        assert!(!legacy.follow_on_cpu);
    }

    #[test]
    fn transcript_doc_word_cuts_fillers_and_range_cap() {
        let mut words = Vec::new();
        for i in 0..105u32 {
            words.push(TranscriptWord {
                id: i,
                text: match i {
                    0 => "Hello".into(),
                    1 => "uhm,".into(),
                    2 => "world.".into(),
                    _ => format!("w{i}"),
                },
                start: f64::from(i) * 0.5,
                end: f64::from(i) * 0.5 + 0.4,
                raw_start: f64::from(i) * 0.5,
                raw_end: f64::from(i) * 0.5 + 0.4,
                p: 0.9,
                segment: 0,
                filler: i == 1,
                low: false,
            });
        }
        let doc = TranscriptDoc {
            schema: TRANSCRIPT_SCHEMA,
            take: "take-1".into(),
            track: "Mix.wav".into(),
            language: "en".into(),
            model: TranscriptModelRef {
                id: "whisper-small".into(),
                sha256: "0".repeat(64),
            },
            device: "cpu".into(),
            rate: 48_000,
            duration: 60.0,
            words,
            segments: Vec::new(),
            gaps: Vec::new(),
        };
        let parsed = TranscriptDoc::from_json(&doc.to_json()).unwrap();
        assert_eq!(parsed, doc);

        assert!(is_filler_word("uhm,", "en"));
        assert!(is_filler_word("øøøhm...", "nb"));
        assert!(!is_filler_word("er", "nb")); // Norwegian "er" = "is"
        assert!(!is_filler_word("er", "")); // ambiguous without language
        assert!(is_filler_word("er", "en"));

        // 51 adjacent words merge into 1 contiguous range and succeed.
        let adj: Vec<u32> = (0..51).collect();
        let (valid, ops) = cut_words_ops(&doc, 48_000, &adj, "you").unwrap();
        assert_eq!(valid.len(), 51);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].from_word_id, 0);
        assert_eq!(ops[0].to_word_id, 50);
        let expected_to = ((50.0_f64 * 0.5 + 0.4) * 48_000.0).round() as u64;
        assert_eq!(
            ops[0].op,
            StudioEditOp::Cut {
                from: 0,
                to: expected_to,
                why: "you".into(),
            }
        );

        // 51 non-adjacent words exceed MAX_TRANSCRIPT_RANGES (50) and refuse.
        let non_adj: Vec<u32> = (0..51).map(|i| i * 2).collect();
        let err = cut_words_ops(&doc, 48_000, &non_adj, "you").unwrap_err();
        assert!(err.contains("50"), "{err}");

        // Word cut states track merged cuts accurately.
        let cuts = vec![
            StudioCut {
                id: "c1".into(),
                from: 24_000,
                to: 43_200,
                why: "filler".into(),
                by: StudioCaller::User,
                step: 1,
            },
            StudioCut {
                id: "c2".into(),
                from: 48_000,
                to: 57_600,
                why: "you".into(),
                by: StudioCaller::User,
                step: 2,
            },
        ];
        let states = word_cuts(&doc, &cuts, 48_000);
        assert_eq!(states[0], WordCutState::Kept);
        assert_eq!(states[1], WordCutState::Cut);
        assert_eq!(states[2], WordCutState::Partly);
    }

    #[test]
    fn transcript_doc_from_json_rejects_invalid_timestamps() {
        let base_doc = || TranscriptDoc {
            schema: TRANSCRIPT_SCHEMA,
            take: "take-1".into(),
            track: "Mix.wav".into(),
            language: "en".into(),
            model: TranscriptModelRef {
                id: "whisper-small".into(),
                sha256: "0".repeat(64),
            },
            device: "cpu".into(),
            rate: 48_000,
            duration: 5.0,
            words: vec![
                TranscriptWord {
                    id: 0,
                    text: "Hello".into(),
                    start: 0.5,
                    end: 1.0,
                    raw_start: 0.5,
                    raw_end: 1.0,
                    p: 0.95,
                    segment: 0,
                    filler: false,
                    low: false,
                },
                TranscriptWord {
                    id: 1,
                    text: "world".into(),
                    start: 1.0,
                    end: 1.5,
                    raw_start: 1.0,
                    raw_end: 1.5,
                    p: 0.92,
                    segment: 0,
                    filler: false,
                    low: false,
                },
            ],
            segments: vec![TranscriptSegment {
                id: 0,
                start: 0.5,
                end: 1.5,
                text: "Hello world".into(),
            }],
            gaps: vec![TranscriptGap {
                id: 0,
                start: 1.5,
                end: 1.7,
                after: 1,
                kind: "possible-filler".into(),
            }],
        };

        // Valid ordered transcript passes (including touching boundary 1.0 == 1.0).
        let valid = base_doc();
        assert_eq!(TranscriptDoc::from_json(&valid.to_json()).unwrap(), valid);

        // NaN and Infinity are rejected both via JSON parsing and direct validation.
        let mut nan_doc = base_doc();
        nan_doc.words[0].start = f64::NAN;
        let err = nan_doc.validate().unwrap_err();
        assert!(err.contains("non-finite"), "{err}");
        let err = TranscriptDoc::from_json(&nan_doc.to_json()).unwrap_err();
        assert!(!err.is_empty());
        let raw_nan = valid.to_json().replace("0.5", "NaN");
        assert!(TranscriptDoc::from_json(&raw_nan).is_err());

        let mut inf_doc = base_doc();
        inf_doc.words[1].end = f64::INFINITY;
        let err = inf_doc.validate().unwrap_err();
        assert!(err.contains("non-finite"), "{err}");
        let err = TranscriptDoc::from_json(&inf_doc.to_json()).unwrap_err();
        assert!(!err.is_empty());
        let raw_inf = valid.to_json().replace("1.5", "Infinity");
        assert!(TranscriptDoc::from_json(&raw_inf).is_err());

        // Negative word time rejected.
        let mut neg_word = base_doc();
        neg_word.words[0].start = -0.1;
        let err = TranscriptDoc::from_json(&neg_word.to_json()).unwrap_err();
        assert!(err.contains("negative"), "{err}");

        // Negative segment time rejected.
        let mut neg_seg = base_doc();
        neg_seg.segments[0].start = -0.2;
        let err = TranscriptDoc::from_json(&neg_seg.to_json()).unwrap_err();
        assert!(err.contains("negative"), "{err}");

        // Negative duration rejected.
        let mut neg_dur = base_doc();
        neg_dur.duration = -1.0;
        let err = TranscriptDoc::from_json(&neg_dur.to_json()).unwrap_err();
        assert!(err.contains("duration"), "{err}");

        // Word end < start rejected.
        let mut bad_span = base_doc();
        bad_span.words[0].start = 1.0;
        bad_span.words[0].end = 0.8;
        let err = TranscriptDoc::from_json(&bad_span.to_json()).unwrap_err();
        assert!(err.contains("ends before it starts"), "{err}");

        // Segment end < start rejected.
        let mut bad_seg = base_doc();
        bad_seg.segments[0].start = 2.0;
        bad_seg.segments[0].end = 1.5;
        let err = TranscriptDoc::from_json(&bad_seg.to_json()).unwrap_err();
        assert!(err.contains("ends before it starts"), "{err}");

        // Gap end < start rejected.
        let mut bad_gap = base_doc();
        bad_gap.gaps[0].start = 2.0;
        bad_gap.gaps[0].end = 1.5;
        let err = TranscriptDoc::from_json(&bad_gap.to_json()).unwrap_err();
        assert!(err.contains("ends before it starts"), "{err}");

        // Decreasing word start time (out-of-order words) rejected.
        let mut out_of_order = base_doc();
        out_of_order.words[0].start = 1.2;
        out_of_order.words[0].end = 1.4;
        out_of_order.words[1].start = 1.0;
        out_of_order.words[1].end = 1.5;
        let err = TranscriptDoc::from_json(&out_of_order.to_json()).unwrap_err();
        assert!(err.contains("previous word"), "{err}");
    }
}
