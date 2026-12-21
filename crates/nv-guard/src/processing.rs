//! RustGuard features for the processing worker `norse-voice-enhance` (research 06 §6.3, E1).
//!
//! * `enhance.worker`: the worker process may be started. Requires the fact `enhance.installed`
//!   (the binary was found next to the service or in the package folders). A breaker switches it
//!   off after [`WORKER_CRASHES`] crashes, hangs or protocol errors within [`WORKER_WINDOW`],
//!   until the person starts a job again in the app ("until the next click").
//! * `enhance.run`, `asr.run`, `voicefx.apply` and `models.download`: Enhance, transcription,
//!   "Apply voice effect…" on a finished take (VX7) and model downloads.
//!   Each follows `enhance.worker` (mirrored into the fact `enhance.worker`), so switching one off
//!   with `RUSTGUARD=asr.run=off` leaves the others alone.
//!
//! * `gpu.compute` (phase T4): transcription may run on a GPU. Requires the fact `gpu.usable`,
//!   which the service sets from the worker's probe (the worker probes, never the service). A
//!   breaker switches it off after [`GPU_FAILURES`] GPU failures within [`GPU_WINDOW`] (a driver
//!   error, a lost device, a worker that died during a GPU job), for the rest of the session or
//!   until the person clicks "Try GPU again" ([`crate::Sentinel::gpu_retry`]). A job refused
//!   because it does not fit the free GPU memory does not count. When it is off, jobs run on the
//!   CPU: nothing else changes.

use norse_rustguard::{Breaker, Feature, Guard, ReEnable, Require, Source};
use std::time::Duration;

/// Worker failures within [`WORKER_WINDOW`] that switch `enhance.worker` off.
pub const WORKER_CRASHES: u32 = 3;
/// Time window for [`WORKER_CRASHES`].
pub const WORKER_WINDOW: Duration = Duration::from_secs(10 * 60);

/// GPU failures within [`GPU_WINDOW`] that switch `gpu.compute` off (until "Try GPU again").
pub const GPU_FAILURES: u32 = 3;
/// Time window for [`GPU_FAILURES`].
pub const GPU_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Fact keys of the processing features.
pub mod facts {
    /// The worker binary was found.
    pub const INSTALLED: &str = "enhance.installed";
    /// Mirror of `enhance.worker`, so the job features follow it.
    pub const WORKER: &str = "enhance.worker";
    /// The worker's probe found a GPU jobs may use (`yes` or `no`).
    pub const GPU_USABLE: &str = "gpu.usable";
    /// The GPU backend the probe found (`vulkan`, or `cpu` for none).
    pub const GPU_BACKEND: &str = "gpu.backend";
}

/// What a processing job needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProcessingCapability {
    /// Enhance (`enhance.run`).
    Enhance,
    /// Transcription (`asr.run`).
    Transcribe,
    /// "Apply voice effect…" on a finished take (`voicefx.apply`).
    VoiceFx,
    /// A model download (`models.download`).
    Download,
}

impl ProcessingCapability {
    /// The RustGuard feature id.
    pub const fn key(self) -> &'static str {
        match self {
            ProcessingCapability::Enhance => "enhance.run",
            ProcessingCapability::Transcribe => "asr.run",
            ProcessingCapability::VoiceFx => "voicefx.apply",
            ProcessingCapability::Download => "models.download",
        }
    }

    /// Name for people.
    pub const fn label(self) -> &'static str {
        match self {
            ProcessingCapability::Enhance => "Enhance",
            ProcessingCapability::Transcribe => "Transcription",
            ProcessingCapability::VoiceFx => "Apply voice effect",
            ProcessingCapability::Download => "Model download",
        }
    }
}

/// The RustGuard features of the processing worker.
pub struct ProcessingFeatures {
    /// `enhance.worker`: the worker process may run.
    pub worker: Feature,
    /// `enhance.run`: Enhance jobs.
    pub enhance: Feature,
    /// `asr.run`: transcription jobs.
    pub asr: Feature,
    /// `voicefx.apply`: voice effects on finished takes.
    pub voice_fx: Feature,
    /// `models.download`: model downloads (from the fixed list only).
    pub download: Feature,
    /// `gpu.compute`: transcription may run on a GPU.
    pub gpu: Feature,
}

impl ProcessingFeatures {
    pub(crate) fn register(guard: &Guard) -> Self {
        let worker = guard
            .feature(
                "enhance.worker",
                "The processing worker (norse-voice-enhance) that runs Enhance, transcription and \
                 model downloads in its own process",
            )
            .requires(
                Require::fact_from(facts::INSTALLED, &[Source::Probe, Source::App]).because(
                    "The processing worker norse-voice-enhance is not installed next to \
                     norse-voiced.",
                ),
            )
            .breaker(
                Breaker::off_for_session()
                    .trips_after(WORKER_CRASHES, WORKER_WINDOW)
                    .reenable(ReEnable::Manual),
            )
            .register();
        let follow = |cap: ProcessingCapability, explain: &'static str| {
            guard
                .feature(cap.key(), explain)
                .requires(
                    Require::fact(facts::WORKER)
                        .because("The processing worker is switched off or not installed."),
                )
                .register()
        };
        let enhance = follow(
            ProcessingCapability::Enhance,
            "Enhance: DeepFilterNet3 on a copy of a track, as a new version",
        );
        let asr = follow(
            ProcessingCapability::Transcribe,
            "Transcription: speech recognition on the computer into transcript.json",
        );
        let voice_fx = follow(
            ProcessingCapability::VoiceFx,
            "Apply voice effect: a voice effect on the raw tracks of a finished take, as a new \
             version",
        );
        let download = follow(
            ProcessingCapability::Download,
            "Model downloads from the fixed list with pinned SHA-256",
        );
        let gpu = guard
            .feature(
                "gpu.compute",
                "Transcription on a GPU (Vulkan) in the processing worker; the CPU is always the \
                 fallback",
            )
            .requires(
                Require::fact_from(facts::GPU_USABLE, &[Source::Probe]).because(
                    "No GPU the processing worker can use was found (it probes when it starts \
                     for a job).",
                ),
            )
            .breaker(
                Breaker::off_for_session()
                    .trips_after(GPU_FAILURES, GPU_WINDOW)
                    .reenable(ReEnable::Manual),
            )
            .register();
        let f = ProcessingFeatures {
            worker,
            enhance,
            asr,
            voice_fx,
            download,
            gpu,
        };
        f.sync(guard);
        f
    }

    /// The feature for `cap`.
    pub fn feature(&self, cap: ProcessingCapability) -> &Feature {
        match cap {
            ProcessingCapability::Enhance => &self.enhance,
            ProcessingCapability::Transcribe => &self.asr,
            ProcessingCapability::VoiceFx => &self.voice_fx,
            ProcessingCapability::Download => &self.download,
        }
    }

    /// Mirrors `enhance.worker` into its fact, so the job features follow it.
    pub fn sync(&self, guard: &Guard) {
        let on = if self.worker.is_enabled() {
            "yes"
        } else {
            "no"
        };
        guard.fact(facts::WORKER, on, Source::App);
    }
}

impl crate::Sentinel {
    /// The processing worker's features.
    pub fn processing(&self) -> &ProcessingFeatures {
        &self.processing
    }

    /// Whether the worker binary was found (`Source::Probe`: looked for on disk).
    pub fn processing_installed(&self, found: bool, source: Source) {
        self.guard
            .fact(facts::INSTALLED, if found { "yes" } else { "no" }, source);
        self.processing.sync(&self.guard);
    }

    /// The worker crashed, hung or broke the protocol: counts against its breaker. Returns true
    /// while it may still run.
    pub fn processing_worker_failed(&self, why: &str) -> bool {
        self.processing
            .worker
            .fail(&std::io::Error::other(why.to_owned()));
        self.processing.sync(&self.guard);
        self.processing.worker.is_enabled()
    }

    /// The person started a job in the app: a tripped worker breaker is reset ("until the next
    /// click", research 06 §6.3).
    pub fn processing_retry(&self) {
        if !self.processing.worker.is_enabled() {
            self.processing.worker.reset();
            self.processing.sync(&self.guard);
        }
    }

    /// The worker's GPU probe: `backend` is `vulkan` (or another GPU backend) when it found a
    /// device jobs may use, else `cpu`.
    pub fn gpu_probed(&self, usable: bool, backend: &str) {
        self.guard
            .fact(facts::GPU_BACKEND, backend.to_owned(), Source::Probe);
        self.guard.fact(
            facts::GPU_USABLE,
            if usable { "yes" } else { "no" },
            Source::Probe,
        );
    }

    /// A GPU failure (driver error, lost device, a worker that died during a GPU job): counts
    /// against the `gpu.compute` breaker. Returns true while the GPU may still be used.
    pub fn gpu_failed(&self, why: &str) -> bool {
        self.processing
            .gpu
            .fail(&std::io::Error::other(why.to_owned()));
        self.processing.gpu.is_enabled()
    }

    /// "Try GPU again": resets a tripped `gpu.compute` breaker. The fact from the last probe
    /// still applies; the next worker probes again.
    pub fn gpu_retry(&self) {
        self.processing.gpu.reset();
    }

    /// `gpu.compute` was switched off by its breaker (not merely for lack of a GPU).
    pub fn gpu_tripped(&self) -> bool {
        !self.processing.gpu.is_enabled() && self.gpu_has_device()
    }

    /// The last probe found a usable GPU (whether or not the breaker allows it now).
    fn gpu_has_device(&self) -> bool {
        self.guard
            .get_fact(facts::GPU_USABLE)
            .is_some_and(|f| f.is_true())
    }

    /// Whether a job may use the GPU now, or why not.
    pub fn check_gpu(&self) -> Result<(), String> {
        let f = &self.processing.gpu;
        if f.is_enabled() {
            return Ok(());
        }
        Err(f
            .reason()
            .unwrap_or_else(|| "the GPU is switched off".into()))
    }

    /// Whether a job of this kind may run now, or why not.
    pub fn check_processing(&self, cap: ProcessingCapability) -> Result<(), String> {
        let f = self.processing.feature(cap);
        if f.is_enabled() {
            return Ok(());
        }
        let worker_why = (!self.processing.worker.is_enabled())
            .then(|| self.processing.worker.reason())
            .flatten();
        let why = worker_why
            .or_else(|| f.reason())
            .unwrap_or_else(|| "it is switched off".into());
        Err(format!("{} is switched off: {why}", cap.label()))
    }
}
