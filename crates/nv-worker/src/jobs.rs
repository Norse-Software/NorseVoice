//! The jobs: Enhance, transcription and model downloads, each on its own thread with its own
//! sandbox layer. Transcriptions may run on the GPU (see [`crate::gpu`]); the rest run on the CPU.

use crate::gpu::Gpu;
use crate::sandbox::{self, Net, Policy};
use crate::{BACKEND, CANCEL, Control, Out, SUSPEND, lock};
use nv_enhance::{
    Continue, DEEPFILTERNET3, DenoiseSession, Denoiser, EnhanceOptions, Enhancer, MODEL_RATE,
    ModelFiles,
};
use nv_ipc::StudioCaller;
use nv_ipc::worker::{
    DownloadJob, EnhanceJob, EnhanceModel, FailKind, FollowJob, FollowWindow, FollowWord,
    FromWorker, GpuFallback, JobDevice, ListenEnhanceJob, SCRATCH_DIR, SpeechModel, ToWorker,
    TranscribeJob, device_label,
};
use nv_models::speech::{fits_gpu, gpu_budget_mb, gpu_need_mb};
use nv_models::{ModelManager, Origin};
use nv_speech::{Language, RawSegment, RawToken, TranscribeOptions, Transcriber};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The shortest time between two progress messages of one job (4 per second).
const PROGRESS_EVERY: Duration = Duration::from_millis(1000 / nv_ipc::MAX_PROGRESS_RATE as u64);

/// A loaded speech model and what it was loaded for: file, id, sha256, language, threads, GPU device.
type CachedTranscriber = (
    PathBuf,
    String,
    String,
    String,
    u32,
    Option<u32>,
    Transcriber,
);

/// What the worker keeps between jobs: the models it loaded (until it exits).
pub(crate) struct State {
    models: Arc<ModelManager>,
    fake: bool,
    sandbox: bool,
    gpu: Gpu,
    denoiser: Mutex<Option<(PathBuf, Arc<dyn Denoiser>)>>,
    transcriber: Mutex<Option<CachedTranscriber>>,
}

impl State {
    pub(crate) fn new(models: Arc<ModelManager>, fake: bool, sandbox: bool, gpu: Gpu) -> Self {
        State {
            models,
            fake,
            sandbox,
            gpu,
            denoiser: Mutex::new(None),
            transcriber: Mutex::new(None),
        }
    }
}

/// CPU threads for a job: as asked, or cores minus 2 (at least 1).
fn effective_threads(asked: u32) -> u32 {
    if asked > 0 {
        return asked;
    }
    std::thread::available_parallelism()
        .map_or(1, |n| u32::try_from(n.get()).unwrap_or(1))
        .saturating_sub(2)
        .max(1)
}

/// The job number of a job request (0 for the others).
pub(crate) fn job_number(req: &ToWorker) -> u64 {
    match req {
        ToWorker::Enhance(j) => j.job,
        ToWorker::Transcribe(j) => j.job,
        ToWorker::Follow(j) => j.job,
        ToWorker::FollowWindow(w) => w.job,
        ToWorker::ListenEnhance(j) => j.job,
        ToWorker::ListenEnhanceChunk(c) => c.job,
        ToWorker::VoiceFx(j) => j.job,
        ToWorker::Download(j) => j.job,
        ToWorker::Cancel { job } | ToWorker::Suspend { job } => *job,
        ToWorker::Shutdown => 0,
    }
}

/// Whether the request is a job that uses the CPU (only one of those runs at a time; downloads
/// run beside it).
pub(crate) fn is_compute(req: &ToWorker) -> bool {
    matches!(
        req,
        ToWorker::Enhance(_)
            | ToWorker::Transcribe(_)
            | ToWorker::Follow(_)
            | ToWorker::ListenEnhance(_)
            | ToWorker::VoiceFx(_)
    )
}

/// At most one message per [`PROGRESS_EVERY`], and always the last.
pub(crate) struct Throttle {
    last: Option<Instant>,
}

impl Throttle {
    pub(crate) fn new() -> Self {
        Throttle { last: None }
    }

    pub(crate) fn ready(&mut self, last_one: bool) -> bool {
        let now = Instant::now();
        if last_one
            || self
                .last
                .is_none_or(|t| now.duration_since(t) >= PROGRESS_EVERY)
        {
            self.last = Some(now);
            return true;
        }
        false
    }
}

#[derive(Debug)]
pub(crate) struct Fail(pub(crate) FailKind, pub(crate) String);

impl Fail {
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Fail(FailKind::Invalid, msg.into())
    }
}

/// Runs one job on the calling thread (a fresh thread per job) and returns its last message.
pub(crate) fn run(state: &State, req: ToWorker, control: &Control, out: &Out) -> FromWorker {
    let job = job_number(&req);
    let started = Instant::now();
    let result = match req {
        ToWorker::Enhance(j) => enhance(state, &j, control, out),
        ToWorker::Transcribe(j) => transcribe(state, &j, control, out),
        ToWorker::Follow(j) => follow(state, &j, control, out),
        ToWorker::ListenEnhance(j) => listen_enhance(state, &j, control, out),
        ToWorker::VoiceFx(j) => crate::voice_fx::apply(state, &j, control, out),
        ToWorker::Download(j) => download(state, &j, control, out),
        _ => Err(Fail::invalid("not a job")),
    };
    let result = result.and_then(|done| {
        // A cancel that came after the last block still wins: nothing is kept.
        match control.get() {
            CANCEL => Err(Fail(FailKind::Cancelled, "cancelled".into())),
            _ => Ok(done),
        }
    });
    match result {
        Ok(done) => {
            let wall_s = started.elapsed().as_secs_f64();
            FromWorker::Done {
                job,
                outputs: done.outputs,
                backend: done.backend,
                wall_s,
                rtf: if done.audio_s > 0.0 {
                    wall_s / done.audio_s
                } else {
                    0.0
                },
                device: done.device,
                gpu_fallback: done.gpu_fallback,
            }
        }
        Err(Fail(kind, message)) => FromWorker::Failed { job, kind, message },
    }
}

/// A finished job.
pub(crate) struct JobDone {
    outputs: Vec<PathBuf>,
    /// Seconds of audio (0 for downloads).
    audio_s: f64,
    backend: String,
    device: Option<String>,
    gpu_fallback: Option<GpuFallback>,
}

impl JobDone {
    pub(crate) fn cpu(outputs: Vec<PathBuf>, audio_s: f64, threads: Option<u32>) -> Self {
        JobDone {
            outputs,
            audio_s,
            backend: BACKEND.into(),
            device: threads.map(|t| device_label(BACKEND, None, t)),
            gpu_fallback: None,
        }
    }
}

pub(crate) type JobResult = Result<JobDone, Fail>;

/// Sandboxes the job thread. A failure to sandbox is not fatal (old kernels); what is in force
/// was reported in `ready`.
pub(crate) fn restrict(state: &State, policy: Policy) {
    if state.sandbox {
        let _ = sandbox::apply(&policy);
    }
}

/// Checks that the service gave paths inside the folders it should.
pub(crate) fn check_inside(path: &Path, dir: &Path, what: &str) -> Result<(), Fail> {
    if path.is_absolute()
        && path.starts_with(dir)
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        Ok(())
    } else {
        Err(Fail::invalid(format!(
            "the {what} {} is not inside {}",
            path.display(),
            dir.display()
        )))
    }
}

fn track_seconds(path: &Path) -> Result<(f64, u32), Fail> {
    let info = nv_speech::wav_info(path).map_err(|e| {
        Fail(
            FailKind::Audio,
            format!("{} cannot be read: {e}", path.display()),
        )
    })?;
    Ok((info.duration_s(), info.sample_rate))
}

fn enhance_error(e: nv_enhance::Error) -> Fail {
    use nv_enhance::Error as E;
    let kind = match &e {
        E::Cancelled => FailKind::Cancelled,
        E::Suspended => FailKind::Suspended,
        E::Model(_) => FailKind::Model,
        E::InvalidAudio(_) => FailKind::Audio,
        E::Invalid(_) => FailKind::Invalid,
        E::Io(_) => FailKind::Io,
        #[allow(unreachable_patterns)]
        _ => FailKind::Io,
    };
    Fail(kind, e.to_string())
}

fn fake_refused() -> Fail {
    Fail::invalid("the fake models run only in a worker started with --fake (tests and demos)")
}

fn denoiser(state: &State, model: &EnhanceModel) -> Result<Arc<dyn Denoiser>, Fail> {
    let archive = match model {
        EnhanceModel::Fake if !state.fake => return Err(fake_refused()),
        EnhanceModel::Fake => return Ok(Arc::new(nv_enhance::FakeModel::default())),
        EnhanceModel::Deepfilternet3 { archive } => {
            check_inside(archive, state.models.dir(), "model")?;
            archive
        }
    };
    let mut cache = lock(&state.denoiser);
    if let Some((path, d)) = cache.as_ref()
        && path == archive
    {
        return Ok(d.clone());
    }
    let files = ModelFiles::from_archive_verified(archive, &DEEPFILTERNET3).map_err(|e| {
        Fail(
            FailKind::Model,
            format!(
                "the DeepFilterNet3 model cannot be loaded ({e}); download it again in Settings › \
                 Models"
            ),
        )
    })?;
    let d: Arc<dyn Denoiser> = Arc::new(
        nv_enhance::DeepFilterNet3::load(&files, EnhanceOptions::default().atten_limit_db)
            .map_err(enhance_error)?,
    );
    *cache = Some((archive.clone(), d.clone()));
    Ok(d)
}

fn enhance(state: &State, j: &EnhanceJob, control: &Control, out: &Out) -> JobResult {
    // Enhance runs on the CPU (DeepFilterNet3 on tract): no GPU device is opened.
    restrict(
        state,
        Policy {
            read: vec![j.take_dir.clone(), state.models.dir().to_path_buf()],
            write: vec![j.scratch.clone()],
            gpu: Vec::new(),
            net: Net::Nothing,
        },
    );
    if j.files.is_empty() {
        return Err(Fail::invalid("no files to enhance"));
    }
    let mut lengths = Vec::with_capacity(j.files.len());
    for f in &j.files {
        check_inside(&f.input, &j.take_dir, "track")?;
        check_inside(&f.output, &j.scratch, "output")?;
        let (secs, rate) = track_seconds(&f.input)?;
        let secs = match j.preview {
            Some(p) => {
                let frames = p.to_frame.saturating_sub(p.from_frame) as f64;
                (frames / f64::from(rate.max(1))).min(secs)
            }
            None => secs,
        };
        lengths.push(secs);
    }
    let total_s: f64 = lengths.iter().sum();
    let model = denoiser(state, &j.model)?;
    let opts = EnhanceOptions {
        threads: j.threads as usize,
        resume: j.resume,
        ..EnhanceOptions::default()
    };
    let enhancer = Enhancer::with_model(model, opts).map_err(enhance_error)?;
    let mut throttle = Throttle::new();
    let mut before = 0.0;
    let mut outputs = Vec::with_capacity(j.files.len());
    for (f, len) in j.files.iter().zip(&lengths) {
        if j.resume && f.output.is_file() {
            // Finished before the job was suspended.
            before += len;
            outputs.push(f.output.clone());
            continue;
        }
        let progress = |frac: f32| {
            match control.get() {
                CANCEL => return Continue::Cancel,
                SUSPEND => return Continue::Suspend,
                _ => {}
            }
            let done_s = before + f64::from(frac) * len;
            if throttle.ready(false) {
                out.send(&FromWorker::Progress {
                    job: j.job,
                    fraction: (done_s / total_s.max(1e-9)).clamp(0.0, 1.0) as f32,
                    done_s,
                    total_s,
                });
            }
            Continue::Yes
        };
        match j.preview {
            Some(p) => enhancer
                .enhance_range(&f.input, &f.output, p.from_frame, p.to_frame, progress)
                .map(|_| ()),
            None => enhancer
                .enhance_file(&f.input, &f.output, progress)
                .map(|_| ()),
        }
        .map_err(enhance_error)?;
        before += len;
        outputs.push(f.output.clone());
    }
    out.send(&FromWorker::Progress {
        job: j.job,
        fraction: 1.0,
        done_s: total_s,
        total_s,
    });
    Ok(JobDone::cpu(
        outputs,
        total_s,
        Some(effective_threads(j.threads)),
    ))
}

fn speech_error(e: nv_speech::SpeechError, control: &Control) -> Fail {
    use nv_speech::SpeechError as E;
    let kind = match &e {
        E::Cancelled if control.get() == SUSPEND => FailKind::Suspended,
        E::Cancelled => FailKind::Cancelled,
        E::Io(_) => FailKind::Io,
        E::InvalidInput(_) => FailKind::Audio,
        E::Model(_) => FailKind::Model,
        _ => FailKind::Invalid,
    };
    Fail(kind, e.to_string())
}

fn language(code: &str) -> Result<Language, Fail> {
    match code {
        "" | "auto" => Ok(Language::Auto),
        "nb" | "no" | "nn" => Ok(Language::Nb),
        "en" => Ok(Language::En),
        other => Err(Fail::invalid(format!(
            "unknown language \"{other}\"; use auto, nb or en"
        ))),
    }
}

/// Where a transcription runs.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Placement {
    Cpu,
    Gpu { index: u32, name: String },
}

/// Why one try at a transcription stopped.
enum Attempt {
    /// The GPU failed (loading or running): the CPU may take over.
    Gpu(String),
    /// Anything else: the job ends.
    Fail(Fail),
}

/// Where the job starts: the GPU when the job allows it, the probe found one and the model fits
/// the budget of the memory free now; else the CPU (with the reason when a GPU was asked for), or
/// a refusal when the job may not use the CPU.
fn place_speech(
    state: &State,
    device: JobDevice,
    model: &str,
    need_mb: u64,
) -> Result<(Placement, Option<GpuFallback>), Fail> {
    let gpu_only = device == JobDevice::Gpu;
    if device == JobDevice::Cpu {
        return Ok((Placement::Cpu, None));
    }
    let Some(dev) = state.gpu.probe.best_device() else {
        if gpu_only {
            let why = state
                .gpu
                .probe
                .note
                .clone()
                .unwrap_or_else(|| "no GPU was found".into());
            return Err(Fail(
                FailKind::GpuMemory,
                format!("No GPU can take this transcription now: {why}"),
            ));
        }
        // No GPU: the CPU is the normal place, nothing to report.
        return Ok((Placement::Cpu, None));
    };
    let free = state.gpu.free_now_mb(dev.index).unwrap_or(0);
    if !fits_gpu(need_mb, free) {
        let message = format!(
            "{model} needs about {need_mb} MB of GPU memory, but only {} MB of the {free} MB free \
             on {} may be used (1 GB and 40 % of the free memory are left for other programs)",
            gpu_budget_mb(free),
            dev.name
        );
        return if gpu_only {
            Err(Fail(FailKind::GpuMemory, message))
        } else {
            Ok((
                Placement::Cpu,
                Some(GpuFallback {
                    kind: FailKind::GpuMemory,
                    message,
                }),
            ))
        };
    }
    Ok((
        Placement::Gpu {
            index: dev.index,
            name: dev.name.clone(),
        },
        None,
    ))
}

fn transcribe(state: &State, j: &TranscribeJob, control: &Control, out: &Out) -> JobResult {
    // A transcription may run on the GPU: its device nodes are opened (only those), nothing else
    // changes (see crate::sandbox).
    restrict(
        state,
        Policy {
            read: vec![j.take_dir.clone(), state.models.dir().to_path_buf()],
            write: vec![j.scratch.clone()],
            gpu: if j.device == JobDevice::Cpu {
                Vec::new()
            } else {
                state.gpu.device_paths.clone()
            },
            net: Net::Nothing,
        },
    );
    check_inside(&j.input, &j.take_dir, "track")?;
    check_inside(&j.output, &j.scratch, "output")?;
    let lang = language(&j.language)?;
    let (total_s, _) = track_seconds(&j.input)?;
    let throttle = Arc::new(Mutex::new(Throttle::new()));
    let send_progress = {
        let (out, throttle, job) = (out.clone(), throttle.clone(), j.job);
        move |fraction: f32, last: bool| {
            if lock(&throttle).ready(last) {
                out.send(&FromWorker::Progress {
                    job,
                    fraction: fraction.clamp(0.0, 1.0),
                    done_s: f64::from(fraction.clamp(0.0, 1.0)) * total_s,
                    total_s,
                });
            }
        }
    };
    let (model_id, need_mb) = speech_model_meta(state, &j.model)?;
    let threads = effective_threads(j.threads);
    let (mut placement, mut fallback) = place_speech(state, j.device, &model_id, need_mb)?;
    let mut transcript = loop {
        match transcribe_on(state, j, lang, &placement, threads, control, &send_progress) {
            Ok(t) => break t,
            Err(Attempt::Fail(f)) => return Err(f),
            Err(Attempt::Gpu(message)) => {
                if j.device == JobDevice::Gpu {
                    return Err(Fail(FailKind::GpuFailed, message));
                }
                // The GPU failed: this job goes on on the CPU, and says so.
                fallback = Some(GpuFallback {
                    kind: FailKind::GpuFailed,
                    message,
                });
                placement = Placement::Cpu;
            }
        }
    };
    transcript.take.clone_from(&j.take);
    std::fs::write(&j.output, transcript.to_json()).map_err(|e| {
        Fail(
            FailKind::Io,
            format!("transcript.json cannot be written: {e}"),
        )
    })?;
    send_progress(1.0, true);
    let (backend, device) = match &placement {
        Placement::Cpu => (BACKEND.to_owned(), device_label(BACKEND, None, threads)),
        Placement::Gpu { name, .. } => (
            state.gpu.probe.backend.clone(),
            device_label(&state.gpu.probe.backend, Some(name), 0),
        ),
    };
    Ok(JobDone {
        outputs: vec![j.output.clone()],
        audio_s: total_s,
        backend,
        device: Some(device),
        gpu_fallback: fallback,
    })
}

/// Verifies `path`, `id` and caller-supplied `supplied_sha256` before loading Whisper:
/// - `path` must stay inside `state.models.dir()` and be a regular file.
/// - A catalog file name must match its catalog `id`.
/// - Catalog models (`nv_models::find(id)`, or test entries in `state.models.find(id)`) refuse any
///   caller `supplied_sha256` that differs from the catalog, check file size, and recompute SHA-256
///   if the `.verified` stamp is missing, stale, or mismatched.
/// - Imported models outside the catalog require a `.verified` stamp next to `path`, refuse any
///   caller `supplied_sha256` that differs from the import stamp, and recompute SHA-256 if the
///   stamp's size or mtime does not match the file on disk.
fn verify_whisper_model(
    state: &State,
    path: &Path,
    id: &str,
    supplied_sha256: &str,
) -> Result<(String, u64), Fail> {
    check_inside(path, state.models.dir(), "model")?;
    let meta = std::fs::metadata(path).map_err(|e| {
        Fail(
            FailKind::Model,
            format!(
                "the speech model {id} at {} cannot be read ({e})",
                path.display()
            ),
        )
    })?;
    if !meta.is_file() {
        return Err(Fail(
            FailKind::Model,
            format!(
                "the speech model {id} at {} is not a regular file",
                path.display()
            ),
        ));
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if let Some(by_file) = nv_models::speech::model_by_file(file_name)
        && by_file.id != id
    {
        return Err(Fail::invalid(format!(
            "the model file {file_name} belongs to {}, not {id}",
            by_file.id
        )));
    }
    let supplied = supplied_sha256.to_ascii_lowercase();
    let catalog_entry = nv_models::find(id).or_else(|| state.models.find(id));
    if let Some(info) = catalog_entry {
        if info.kind() != nv_models::ModelKind::Speech {
            return Err(Fail::invalid(format!("{id} is not a speech model")));
        }
        let expected = info.sha256();
        if supplied != expected {
            return Err(Fail::invalid(format!(
                "supplied SHA-256 for speech model {id} does not match the catalog"
            )));
        }
        if meta.len() != info.bytes() {
            return Err(Fail(
                FailKind::Model,
                format!(
                    "the speech model {id} has {} bytes, expected {}",
                    meta.len(),
                    info.bytes()
                ),
            ));
        }
        let stamp_ok = nv_models::read_stamp_for(path, &meta).as_deref() == Some(expected);
        if !stamp_ok {
            let (actual, _) = nv_models::sha256_file(path).map_err(|e| {
                Fail(
                    FailKind::Model,
                    format!("the speech model {id} cannot be hashed ({e})"),
                )
            })?;
            if actual != expected {
                return Err(Fail(
                    FailKind::Model,
                    format!("the speech model {id} has SHA-256 {actual}, expected {expected}"),
                ));
            }
        }
        return Ok((expected.to_owned(), meta.len()));
    }

    let Some((stamped_sha, _, _)) = nv_models::read_stamp_raw(path) else {
        return Err(Fail::invalid(format!(
            "the speech model {id} is not in the catalog and has no import verification stamp"
        )));
    };
    if supplied != stamped_sha {
        return Err(Fail::invalid(format!(
            "supplied SHA-256 for imported speech model {id} does not match the import stamp"
        )));
    }
    let stamp_fresh =
        nv_models::read_stamp_for(path, &meta).as_deref() == Some(stamped_sha.as_str());
    if !stamp_fresh {
        let (actual, _) = nv_models::sha256_file(path).map_err(|e| {
            Fail(
                FailKind::Model,
                format!("the speech model {id} cannot be hashed ({e})"),
            )
        })?;
        if actual != stamped_sha {
            return Err(Fail(
                FailKind::Model,
                format!("the speech model {id} has SHA-256 {actual}, expected {stamped_sha}"),
            ));
        }
    }
    Ok((stamped_sha, meta.len()))
}

fn speech_model_meta(state: &State, model: &SpeechModel) -> Result<(String, u64), Fail> {
    match model {
        SpeechModel::Fake if !state.fake => Err(fake_refused()),
        SpeechModel::Fake => Ok(("fake".to_owned(), gpu_need_mb("fake", 0))),
        SpeechModel::Whisper { path, id, sha256 } => {
            let (_verified_sha, bytes) = verify_whisper_model(state, path, id, sha256)?;
            Ok((id.clone(), gpu_need_mb(id, bytes)))
        }
    }
}

struct WhisperLoad<'a> {
    path: &'a Path,
    id: &'a str,
    sha256: &'a str,
    lang: Language,
    threads: u32,
    gpu: Option<u32>,
}

fn with_cached_transcriber<T>(
    state: &State,
    spec: WhisperLoad<'_>,
    control: &Control,
    f: impl FnOnce(&Transcriber) -> nv_speech::Result<T>,
) -> Result<T, Attempt> {
    let WhisperLoad {
        path,
        id,
        sha256,
        lang,
        threads,
        gpu,
    } = spec;
    let mut cache = lock(&state.transcriber);
    let code = lang.whisper_code().to_owned();
    let sha_lower = sha256.to_ascii_lowercase();
    let fresh = !matches!(cache.as_ref(),
        Some((p, cid, csha, l, t, g, _))
            if p == path && cid == id && *csha == sha_lower && *l == code && *t == threads && *g == gpu);
    if fresh {
        // Free the old model (and its GPU memory) before loading the next.
        *cache = None;
        let opts = TranscribeOptions {
            threads,
            model_id: Some(id.to_owned()),
            model_sha256: Some(sha_lower.clone()),
            gpu_device: gpu,
            ..TranscribeOptions::new(lang)
        };
        let t = match Transcriber::new(path, opts) {
            Ok(t) => t,
            Err(e) if gpu.is_some() => {
                return Err(Attempt::Gpu(format!(
                    "the GPU could not load the speech model {id} ({e})"
                )));
            }
            Err(e) => {
                return Err(Attempt::Fail(Fail(
                    FailKind::Model,
                    format!(
                        "the speech model {id} cannot be loaded ({e}); download it again \
                         in Settings › Models"
                    ),
                )));
            }
        };
        *cache = Some((
            path.to_path_buf(),
            id.to_owned(),
            sha_lower,
            code,
            threads,
            gpu,
            t,
        ));
    }
    let Some((_, _, _, _, _, _, t)) = cache.as_ref() else {
        return Err(Attempt::Fail(Fail::invalid("no speech model")));
    };
    match f(t) {
        Ok(res) => Ok(res),
        Err(nv_speech::SpeechError::Model(e)) if gpu.is_some() => {
            // Drop the model from the GPU before the CPU takes over.
            *cache = None;
            Err(Attempt::Gpu(format!(
                "the GPU failed while transcribing ({e})"
            )))
        }
        Err(e) => Err(Attempt::Fail(speech_error(e, control))),
    }
}

fn listen_enhance(state: &State, j: &ListenEnhanceJob, control: &Control, out: &Out) -> JobResult {
    let models_dir = match &j.model {
        EnhanceModel::Fake => None,
        EnhanceModel::Deepfilternet3 { archive } => {
            check_inside(archive, state.models.dir(), "model")?;
            Some(state.models.dir())
        }
    };
    let scratch_root = j
        .take_dir
        .parent()
        .map(|p| p.join(SCRATCH_DIR))
        .unwrap_or_else(|| j.take_dir.join(SCRATCH_DIR));
    check_inside(&j.scratch, &scratch_root, "scratch")?;
    restrict(
        state,
        sandbox::listen_enhance_policy(&j.take_dir, &j.scratch, models_dir),
    );
    if j.tracks.is_empty() {
        return Err(Fail::invalid("no tracks for live listen enhance"));
    }
    for t in &j.tracks {
        check_inside(&t.input, &j.take_dir, "track")?;
    }
    fs::create_dir_all(&j.scratch).map_err(|e| {
        Fail(
            FailKind::Io,
            format!("cannot create listen scratch dir: {e}"),
        )
    })?;

    let model = denoiser(state, &j.model)?;
    let hop = model.hop_size().max(1);
    let delay = model.delay();
    let stream_48k = delay.is_multiple_of(hop);
    let fallback_enhancer = Enhancer::with_model(
        model.clone(),
        EnhanceOptions {
            threads: j.threads as usize,
            ..EnhanceOptions::default()
        },
    )
    .map_err(enhance_error)?;

    struct TrackStream {
        reader: SeekWavReader,
        sessions: Vec<Box<dyn DenoiseSession>>,
        next_frame: Option<u64>,
        raw_buf: Vec<f32>,
    }

    let mut track_streams = Vec::with_capacity(j.tracks.len());
    for t in &j.tracks {
        let reader = SeekWavReader::open(&t.input).map_err(|e| Fail(FailKind::Audio, e))?;
        track_streams.push(TrackStream {
            reader,
            sessions: Vec::new(),
            next_frame: None,
            raw_buf: Vec::new(),
        });
    }

    let mut total_audio_s = 0.0_f64;
    let mut hop_in = vec![0.0f32; hop];
    let mut hop_out = vec![0.0f32; hop];

    while let Some(req) = control.listen.wait_next(control) {
        if req.to_frame <= req.from_frame {
            continue;
        }
        let chunk_started = Instant::now();
        let mut outputs = Vec::with_capacity(track_streams.len());
        let mut chunk_audio_s = 0.0_f64;

        for (t_idx, st) in track_streams.iter_mut().enumerate() {
            if control.get() != crate::GO {
                break;
            }
            let rate = st.reader.sample_rate;
            let ch = usize::from(st.reader.channels);
            let from = req.from_frame.min(st.reader.frames);
            let to = req.to_frame.min(st.reader.frames);
            let frames_out = to.saturating_sub(from) as usize;
            let out_path = j.scratch.join(format!("c{}_t{t_idx}.wav", req.chunk_index));
            let tmp_path = j
                .scratch
                .join(format!("c{}_t{t_idx}.wav.tmp", req.chunk_index));

            if frames_out == 0 {
                write_f32_wav_atomic(&tmp_path, &out_path, rate, st.reader.channels, &[])
                    .map_err(|e| Fail(FailKind::Io, e))?;
                outputs.push(out_path);
                continue;
            }
            chunk_audio_s = chunk_audio_s.max(frames_out as f64 / f64::from(rate.max(1)));

            let interleaved = if rate == MODEL_RATE && stream_48k {
                let contiguous = st.next_frame == Some(from) && st.sessions.len() == ch;
                let (read_from, drop_out) = if contiguous {
                    (from + delay as u64, 0usize)
                } else {
                    st.sessions.clear();
                    for _ in 0..ch {
                        st.sessions.push(model.session().map_err(enhance_error)?);
                    }
                    let warmup_start = from.saturating_sub(2 * u64::from(MODEL_RATE));
                    let pre = (from - warmup_start) as usize + delay;
                    (warmup_start, pre)
                };
                let read_end = to + delay as u64;
                let total_in = (read_end - read_from) as usize;
                let n_hops = total_in.div_ceil(hop);
                let avail_end = read_end.min(st.reader.frames);
                let avail_frames = avail_end.saturating_sub(read_from);
                st.raw_buf.clear();
                if avail_frames > 0 {
                    st.reader
                        .read_frames_into(read_from, avail_frames, &mut st.raw_buf)
                        .map_err(|e| Fail(FailKind::Audio, e))?;
                }
                let padded_frames = n_hops * hop;
                let mut channel_out = vec![vec![0.0f32; frames_out]; ch];
                let mut cancelled = false;

                for c in 0..ch {
                    if control.get() != crate::GO {
                        cancelled = true;
                        break;
                    }
                    let sess = &mut st.sessions[c];
                    let mut out_idx = 0usize;
                    let mut emitted = 0usize;
                    for h in 0..n_hops {
                        if h % 50 == 0 && control.get() != crate::GO {
                            cancelled = true;
                            break;
                        }
                        let base = h * hop;
                        for (k, dst) in hop_in.iter_mut().enumerate() {
                            let f = base + k;
                            *dst = if f < avail_frames as usize {
                                st.raw_buf[f * ch + c]
                            } else {
                                0.0
                            };
                        }
                        sess.process(&hop_in, &mut hop_out).map_err(enhance_error)?;
                        for &s in &hop_out {
                            if emitted >= drop_out && out_idx < frames_out {
                                channel_out[c][out_idx] = if s.is_finite() { s } else { 0.0 };
                                out_idx += 1;
                            }
                            emitted += 1;
                        }
                    }
                    if cancelled {
                        break;
                    }
                    let _ = padded_frames;
                }
                if cancelled {
                    let _ = fs::remove_file(&tmp_path);
                    break;
                }
                st.next_frame = if from.is_multiple_of(hop as u64)
                    && to.is_multiple_of(hop as u64)
                    && to == req.to_frame
                {
                    Some(to)
                } else {
                    None
                };

                let mut out_interleaved = vec![0.0f32; frames_out * ch];
                for f in 0..frames_out {
                    for c in 0..ch {
                        out_interleaved[f * ch + c] = channel_out[c][f];
                    }
                }
                out_interleaved
            } else {
                let warmup_start = from.saturating_sub(2 * u64::from(rate));
                let read_frames = to - warmup_start;
                st.raw_buf.clear();
                st.reader
                    .read_frames_into(warmup_start, read_frames, &mut st.raw_buf)
                    .map_err(|e| Fail(FailKind::Audio, e))?;
                let enhanced = fallback_enhancer
                    .enhance_buffer(rate, st.reader.channels, &st.raw_buf, |_| {
                        match control.get() {
                            crate::CANCEL => Continue::Cancel,
                            crate::SUSPEND => Continue::Suspend,
                            _ => Continue::Yes,
                        }
                    })
                    .map_err(enhance_error)?;
                let skip = (from - warmup_start) as usize * ch;
                let take = frames_out * ch;
                enhanced[skip..(skip + take).min(enhanced.len())].to_vec()
            };

            write_f32_wav_atomic(&tmp_path, &out_path, rate, st.reader.channels, &interleaved)
                .map_err(|e| Fail(FailKind::Io, e))?;
            outputs.push(out_path);
        }

        if control.get() != crate::GO {
            break;
        }
        total_audio_s += chunk_audio_s;
        out.send(&FromWorker::ListenEnhanceChunkReady {
            job: j.job,
            seq: req.seq,
            chunk_index: req.chunk_index,
            from_frame: req.from_frame,
            to_frame: req.to_frame,
            outputs,
            wall_s: chunk_started.elapsed().as_secs_f64(),
            audio_s: chunk_audio_s,
        });
    }

    if let Ok(entries) = fs::read_dir(&j.scratch) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|ext| ext == "tmp") {
                let _ = fs::remove_file(p);
            }
        }
    }

    match control.get() {
        SUSPEND => Err(Fail(FailKind::Suspended, "suspended".into())),
        _ => {
            let _ = total_audio_s;
            Err(Fail(FailKind::Cancelled, "cancelled".into()))
        }
    }
}

pub(crate) struct SeekWavReader {
    file: BufReader<File>,
    tag: u16,
    pub(crate) channels: u16,
    pub(crate) sample_rate: u32,
    bits: u16,
    data_offset: u64,
    pub(crate) frames: u64,
    cursor: u64,
    byte_buf: Vec<u8>,
}

impl SeekWavReader {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let mut file = BufReader::with_capacity(
            64 * 1024,
            File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?,
        );
        let head = read_exact_vec(&mut file, 12, path)?;
        let rf64 = match &head[0..4] {
            b"RIFF" => false,
            b"RF64" => true,
            _ => return Err(format!("{}: not a RIFF/RF64 WAV file", path.display())),
        };
        if &head[8..12] != b"WAVE" {
            return Err(format!("{}: not a WAVE file", path.display()));
        }
        let file_len = file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("{}: seek failed: {e}", path.display()))?;
        file.seek(SeekFrom::Start(12))
            .map_err(|e| format!("{}: seek failed: {e}", path.display()))?;

        let mut ds64_data: Option<u64> = None;
        let mut fmt: Option<(u16, u16, u32, u16)> = None;
        loop {
            let mut h = [0u8; 8];
            if file.read_exact(&mut h).is_err() {
                return Err(format!("{}: WAV has no data chunk", path.display()));
            }
            let id = [h[0], h[1], h[2], h[3]];
            let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
            match &id {
                b"ds64" if rf64 => {
                    let b = read_exact_vec(&mut file, size as usize, path)?;
                    if b.len() >= 16 {
                        ds64_data = Some(u64::from_le_bytes([
                            b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
                        ]));
                    }
                    if size & 1 == 1 {
                        file.seek(SeekFrom::Current(1))
                            .map_err(|e| format!("{}: seek failed: {e}", path.display()))?;
                    }
                }
                b"fmt " => {
                    let b = read_exact_vec(&mut file, size as usize, path)?;
                    if b.len() < 16 {
                        return Err(format!("{}: short fmt chunk", path.display()));
                    }
                    let mut tag = u16::from_le_bytes([b[0], b[1]]);
                    if tag == 0xFFFE && b.len() >= 26 {
                        tag = u16::from_le_bytes([b[24], b[25]]);
                    }
                    fmt = Some((
                        tag,
                        u16::from_le_bytes([b[2], b[3]]),
                        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                        u16::from_le_bytes([b[14], b[15]]),
                    ));
                    if size & 1 == 1 {
                        file.seek(SeekFrom::Current(1))
                            .map_err(|e| format!("{}: seek failed: {e}", path.display()))?;
                    }
                }
                b"data" => {
                    let (tag, channels, sample_rate, bits) =
                        fmt.ok_or_else(|| format!("{}: data before fmt", path.display()))?;
                    let ok = matches!((tag, bits), (1, 16 | 24 | 32) | (3, 32 | 64));
                    if !ok || channels == 0 || sample_rate == 0 {
                        return Err(format!(
                            "{}: unsupported WAV format ({tag}/{bits}, ch={channels}, rate={sample_rate})",
                            path.display()
                        ));
                    }
                    let data_offset = file
                        .stream_position()
                        .map_err(|e| format!("{}: pos failed: {e}", path.display()))?;
                    let max_avail = file_len.saturating_sub(data_offset);
                    let data_bytes = if size == u64::from(u32::MAX) {
                        ds64_data.unwrap_or(max_avail).min(max_avail)
                    } else {
                        size.min(max_avail)
                    };
                    let frame_bytes = u64::from(channels) * u64::from(bits / 8);
                    return Ok(Self {
                        file,
                        tag,
                        channels,
                        sample_rate,
                        bits,
                        data_offset,
                        frames: data_bytes / frame_bytes,
                        cursor: u64::MAX,
                        byte_buf: Vec::new(),
                    });
                }
                _ => {
                    let skip = size as i64 + (size & 1) as i64;
                    file.seek(SeekFrom::Current(skip))
                        .map_err(|e| format!("{}: seek failed: {e}", path.display()))?;
                }
            }
        }
    }

    pub(crate) fn read_frames_into(
        &mut self,
        from: u64,
        frames: u64,
        dst: &mut Vec<f32>,
    ) -> Result<u64, String> {
        dst.clear();
        if from >= self.frames || frames == 0 {
            return Ok(0);
        }
        let to_read = frames.min(self.frames - from);
        let frame_bytes = usize::from(self.channels) * usize::from(self.bits / 8);
        let need_bytes = to_read as usize * frame_bytes;
        if self.cursor != from {
            self.file
                .seek(SeekFrom::Start(
                    self.data_offset + from * frame_bytes as u64,
                ))
                .map_err(|e| format!("WAV seek failed: {e}"))?;
        }
        self.byte_buf.resize(need_bytes, 0);
        self.file
            .read_exact(&mut self.byte_buf[..need_bytes])
            .map_err(|e| format!("WAV read failed: {e}"))?;
        self.cursor = from + to_read;
        dst.reserve(to_read as usize * usize::from(self.channels));
        match (self.tag, self.bits) {
            (1, 16) => {
                for &b in self.byte_buf[..need_bytes].as_chunks::<2>().0 {
                    dst.push(f32::from(i16::from_le_bytes(b)) / 32768.0);
                }
            }
            (1, 24) => {
                for &b in self.byte_buf[..need_bytes].as_chunks::<3>().0 {
                    let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                    dst.push(v as f32 / 8_388_608.0);
                }
            }
            (1, 32) => {
                for &b in self.byte_buf[..need_bytes].as_chunks::<4>().0 {
                    let v = i32::from_le_bytes(b);
                    dst.push((f64::from(v) / 2_147_483_648.0) as f32);
                }
            }
            (3, 32) => {
                for &b in self.byte_buf[..need_bytes].as_chunks::<4>().0 {
                    let v = f32::from_le_bytes(b);
                    dst.push(if v.is_finite() { v } else { 0.0 });
                }
            }
            (3, 64) => {
                for &b in self.byte_buf[..need_bytes].as_chunks::<8>().0 {
                    let v = f64::from_le_bytes(b);
                    dst.push(if v.is_finite() { v as f32 } else { 0.0 });
                }
            }
            _ => return Err("unsupported WAV sample format".into()),
        }
        Ok(to_read)
    }
}

fn read_exact_vec<R: Read>(r: &mut R, n: usize, path: &Path) -> Result<Vec<u8>, String> {
    if n > 1024 * 1024 {
        return Err(format!("{}: WAV chunk too large ({n})", path.display()));
    }
    let mut v = vec![0u8; n];
    r.read_exact(&mut v)
        .map_err(|e| format!("{}: unexpected EOF: {e}", path.display()))?;
    Ok(v)
}

fn write_f32_wav_atomic(
    tmp: &Path,
    dst: &Path,
    sample_rate: u32,
    channels: u16,
    samples: &[f32],
) -> Result<(), String> {
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(4);
    let block_align = channels.saturating_mul(4);
    let res = (|| -> std::io::Result<()> {
        let mut f = File::create(tmp)?;
        f.write_all(b"RIFF")?;
        f.write_all(&riff_size.to_le_bytes())?;
        f.write_all(b"WAVEfmt ")?;
        f.write_all(&16u32.to_le_bytes())?;
        f.write_all(&3u16.to_le_bytes())?;
        f.write_all(&channels.to_le_bytes())?;
        f.write_all(&sample_rate.to_le_bytes())?;
        f.write_all(&byte_rate.to_le_bytes())?;
        f.write_all(&block_align.to_le_bytes())?;
        f.write_all(&32u16.to_le_bytes())?;
        f.write_all(b"data")?;
        f.write_all(&data_bytes.to_le_bytes())?;
        let mut raw = Vec::with_capacity(samples.len() * 4);
        for &s in samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        f.write_all(&raw)?;
        f.flush()?;
        fs::rename(tmp, dst)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(tmp);
        return Err(format!("write {}: {e}", dst.display()));
    }
    Ok(())
}

/// Live Follow-voice recognition inside the tightest Landlock sandbox (read-only models, zero
/// take access, zero writes, zero network).
fn follow(state: &State, j: &FollowJob, control: &Control, out: &Out) -> JobResult {
    let policy = match &j.model {
        SpeechModel::Fake => sandbox::follow_policy(None, &[]),
        SpeechModel::Whisper { path, .. } => {
            check_inside(path, state.models.dir(), "model")?;
            let gpu = if j.device == JobDevice::Cpu {
                Vec::new()
            } else {
                state.gpu.device_paths.clone()
            };
            sandbox::follow_policy(Some(state.models.dir()), &gpu)
        }
    };
    restrict(state, policy);
    let lang = language(&j.language)?;
    let threads = if j.threads > 0 {
        j.threads
    } else {
        2.min(effective_threads(0))
    };
    let (model_id, need_mb) = speech_model_meta(state, &j.model)?;
    let (mut placement, mut fallback) = place_speech(state, j.device, &model_id, need_mb)?;

    // Warm up / verify model load before the first window so startup failures fail fast.
    if let SpeechModel::Whisper { path, id, sha256 } = &j.model {
        loop {
            let gpu_idx = match placement {
                Placement::Cpu => None,
                Placement::Gpu { index, .. } => Some(index),
            };
            match with_cached_transcriber(
                state,
                WhisperLoad {
                    path,
                    id,
                    sha256,
                    lang,
                    threads,
                    gpu: gpu_idx,
                },
                control,
                |_| Ok(()),
            ) {
                Ok(()) => break,
                Err(Attempt::Fail(f)) => return Err(f),
                Err(Attempt::Gpu(message)) => {
                    if j.device == JobDevice::Gpu {
                        return Err(Fail(FailKind::GpuFailed, message));
                    }
                    fallback = Some(GpuFallback {
                        kind: FailKind::GpuFailed,
                        message,
                    });
                    placement = Placement::Cpu;
                }
            }
        }
    } else if !state.fake {
        return Err(fake_refused());
    }

    let mut audio_s = 0.0_f64;
    while let Some(win) = control.follow.wait_next(control) {
        let len = win.samples_i16.len().min(160_000);
        let audio16k: Vec<f32> = win.samples_i16[..len]
            .iter()
            .map(|&s| f32::from(s) / 32768.0)
            .collect();
        let words = loop {
            match follow_window_on(
                state, &j.model, lang, &placement, threads, control, &win, &audio16k,
            ) {
                Ok(w) => break w,
                Err(Attempt::Fail(f)) => return Err(f),
                Err(Attempt::Gpu(message)) => {
                    if j.device == JobDevice::Gpu {
                        return Err(Fail(FailKind::GpuFailed, message));
                    }
                    fallback = Some(GpuFallback {
                        kind: FailKind::GpuFailed,
                        message,
                    });
                    placement = Placement::Cpu;
                }
            }
        };
        audio_s += (win.end_s - win.start_s).max(0.0);
        out.send(&FromWorker::FollowWords {
            job: j.job,
            seq: win.seq,
            start_s: win.start_s,
            end_s: win.end_s,
            words,
        });
    }

    match control.get() {
        CANCEL => Err(Fail(FailKind::Cancelled, "cancelled".into())),
        SUSPEND => Err(Fail(FailKind::Suspended, "suspended".into())),
        _ => {
            let (backend, device) = match &placement {
                Placement::Cpu => (BACKEND.to_owned(), device_label(BACKEND, None, threads)),
                Placement::Gpu { name, .. } => (
                    state.gpu.probe.backend.clone(),
                    device_label(&state.gpu.probe.backend, Some(name), 0),
                ),
            };
            Ok(JobDone {
                outputs: Vec::new(),
                audio_s,
                backend,
                device: Some(device),
                gpu_fallback: fallback,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn follow_window_on(
    state: &State,
    model: &SpeechModel,
    lang: Language,
    placement: &Placement,
    threads: u32,
    control: &Control,
    win: &FollowWindow,
    audio16k: &[f32],
) -> Result<Vec<FollowWord>, Attempt> {
    let gpu = match placement {
        Placement::Cpu => None,
        Placement::Gpu { index, .. } => Some(*index),
    };
    match model {
        SpeechModel::Fake if !state.fake => Err(Attempt::Fail(fake_refused())),
        SpeechModel::Fake => {
            if gpu.is_some() && state.gpu.fake.is_some_and(|f| f.fail_init) {
                return Err(Attempt::Gpu(
                    "the GPU could not load the model (a made-up driver error)".into(),
                ));
            }
            Ok(fake_follow_words(win, audio16k))
        }
        SpeechModel::Whisper { path, id, sha256 } => {
            let words = with_cached_transcriber(
                state,
                WhisperLoad {
                    path,
                    id,
                    sha256,
                    lang,
                    threads,
                    gpu,
                },
                control,
                |t| {
                    t.transcribe_follow_window(
                        audio16k,
                        win.initial_prompt.as_deref(),
                        &control.speech,
                    )
                },
            )?;
            Ok(words
                .into_iter()
                .map(|w| FollowWord {
                    text: w.text,
                    start_s: win.start_s + w.raw_start,
                    end_s: win.start_s + w.raw_end,
                })
                .collect())
        }
    }
}

fn fake_follow_words(win: &FollowWindow, audio16k: &[f32]) -> Vec<FollowWord> {
    if audio16k.is_empty() {
        return Vec::new();
    }
    let tail = &audio16k[audio16k.len().saturating_sub(16_000)..];
    let sum_sq: f64 = tail.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum_sq / tail.len() as f64).sqrt();
    if rms < 0.005 {
        return Vec::new();
    }
    let prompt_words: Vec<&str> = win
        .initial_prompt
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .take(3)
        .collect();
    let words: Vec<&str> = if prompt_words.is_empty() {
        vec!["hello", "world", "here"]
    } else {
        prompt_words
    };
    let span_end = win.end_s.max(win.start_s + 0.3);
    let span_start = win
        .start_s
        .max(span_end - (words.len() as f64 * 0.35 + 0.1));
    words
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let s = span_start + (i as f64) * 0.3;
            let e = (s + 0.25).min(span_end);
            FollowWord {
                text: text.to_owned(),
                start_s: s,
                end_s: e,
            }
        })
        .collect()
}

/// One try at a transcription on `placement`.
fn transcribe_on(
    state: &State,
    j: &TranscribeJob,
    lang: Language,
    placement: &Placement,
    threads: u32,
    control: &Control,
    send_progress: &(impl Fn(f32, bool) + Clone + Send + Sync + 'static),
) -> Result<nv_speech::Transcript, Attempt> {
    let gpu = match placement {
        Placement::Cpu => None,
        Placement::Gpu { index, .. } => Some(*index),
    };
    match &j.model {
        SpeechModel::Fake if !state.fake => Err(Attempt::Fail(fake_refused())),
        SpeechModel::Fake => {
            if gpu.is_some() && state.gpu.fake.is_some_and(|f| f.fail_init) {
                return Err(Attempt::Gpu(
                    "the GPU could not load the model (a made-up driver error)".into(),
                ));
            }
            let mut t = fake_transcript(j, lang, control, send_progress).map_err(Attempt::Fail)?;
            t.device = if gpu.is_some() {
                state.gpu.probe.backend.clone()
            } else {
                BACKEND.into()
            };
            Ok(t)
        }
        SpeechModel::Whisper { path, id, sha256 } => with_cached_transcriber(
            state,
            WhisperLoad {
                path,
                id,
                sha256,
                lang,
                threads,
                gpu,
            },
            control,
            |t| {
                let progress = send_progress.clone();
                let pf: nv_speech::ProgressFn = Arc::new(move |p: nv_speech::Progress| {
                    progress(p.fraction, false);
                });
                t.transcribe_file(&j.input, Some(pf), &control.speech)
            },
        ),
    }
}

/// Words the fake model "hears": one every 0.6 s, eight to a segment.
const FAKE_WORDS: &[&str] = &[
    "this",
    "is",
    "a",
    "made",
    "up",
    "transcript",
    "for",
    "tests",
    "eh",
    "and",
    "demos",
    "only",
];

fn fake_transcript(
    j: &TranscribeJob,
    lang: Language,
    control: &Control,
    progress: &impl Fn(f32, bool),
) -> Result<nv_speech::Transcript, Fail> {
    let (audio, info) = nv_speech::read_mono_16k(
        &j.input,
        &mut |f| progress((f * 0.9) as f32, false),
        &control.speech,
    )
    .map_err(|e| speech_error(e, control))?;
    let duration = info.duration_s();
    let mut raw: Vec<RawSegment> = Vec::new();
    let mut t = 0.2;
    let mut i = 0;
    while t + 0.4 <= duration {
        if i % 8 == 0 {
            raw.push(RawSegment {
                start: t,
                end: t,
                text: String::new(),
                tokens: Vec::new(),
            });
        }
        let word = FAKE_WORDS[i % FAKE_WORDS.len()];
        if let Some(seg) = raw.last_mut() {
            seg.tokens.push(RawToken {
                bytes: format!(" {word}").into_bytes(),
                t0: t,
                t1: t + 0.4,
                p: 0.9,
            });
            seg.text.push(' ');
            seg.text.push_str(word);
            seg.end = t + 0.4;
        }
        t += 0.6;
        i += 1;
    }
    let code = match lang {
        Language::Nb => "nb",
        _ => "en",
    };
    let source = nv_speech::Source {
        take: j.take.clone(),
        track: j
            .input
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        rate: info.sample_rate,
        duration,
    };
    let model = nv_speech::ModelRef {
        id: "fake".into(),
        sha256: "0".repeat(64),
    };
    Ok(nv_speech::assemble(&raw, &audio, &source, code, &model))
}

fn origin(by: StudioCaller) -> Origin {
    match by {
        StudioCaller::User => Origin::You,
        StudioCaller::Agent => Origin::Assistant,
    }
}

fn download_error(e: nv_models::Error) -> Fail {
    use nv_models::Error as E;
    let kind = match &e {
        E::Cancelled => FailKind::Cancelled,
        E::ChecksumMismatch { .. } | E::SizeMismatch { .. } => FailKind::Checksum,
        E::Stalled | E::Network(_) | E::Http(_) | E::ForbiddenUrl(_) => FailKind::Network,
        E::NotEnoughSpace { .. } => FailKind::Space,
        E::Busy(_) => FailKind::Busy,
        E::UnknownModel(_) | E::UnknownFile { .. } | E::NoDataDir => FailKind::Invalid,
        _ => FailKind::Io,
    };
    Fail(kind, e.to_string())
}

fn download(state: &State, j: &DownloadJob, control: &Control, out: &Out) -> JobResult {
    restrict(
        state,
        Policy {
            read: Vec::new(),
            write: vec![state.models.dir().to_path_buf()],
            gpu: Vec::new(),
            net: Net::Https,
        },
    );
    let req = state
        .models
        .request(&j.id, origin(j.by))
        .map_err(download_error)?;
    let mut throttle = Throttle::new();
    let path = state
        .models
        .download(&req, &control.model, |p| {
            let last = p.bytes >= p.total;
            if throttle.ready(last) {
                out.send(&FromWorker::ModelProgress {
                    job: j.job,
                    bytes: p.bytes,
                    total: p.total,
                    bytes_per_s: p.bytes_per_s,
                    eta_s: p.eta_s,
                });
            }
        })
        .map_err(download_error)?;
    Ok(JobDone::cpu(vec![path], 0.0, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::UNIX_EPOCH;

    fn write_stamp(model_path: &Path, sha256: &str) {
        let meta = fs::metadata(model_path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        fs::write(
            nv_models::stamp_path_for(model_path),
            format!("{sha256}\n{}\n{mtime}\n", meta.len()),
        )
        .unwrap();
    }

    #[test]
    fn verify_whisper_model_checks_stamps_recomputes_and_rejects_non_speech() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        fs::create_dir_all(&models_dir).unwrap();

        let data = vec![0x33u8; 4096];
        let model_path = models_dir.join("test-whisper.bin");
        fs::write(&model_path, &data).unwrap();
        let expected_sha: &'static str = Box::leak(
            nv_models::sha256_file(&model_path)
                .unwrap()
                .0
                .into_boxed_str(),
        );
        let entry = nv_models::test_entry(
            "test-whisper",
            "test-whisper.bin",
            "http://127.0.0.1:9/test-whisper.bin".into(),
            expected_sha,
            data.len() as u64,
        );
        let mgr = Arc::new(ModelManager::for_tests(&models_dir, vec![entry]));
        let state = State::new(mgr.clone(), false, false, Gpu::cpu("cpu"));

        // 1. Missing stamp on valid file: recomputes SHA-256 and succeeds.
        assert_eq!(
            verify_whisper_model(&state, &model_path, "test-whisper", expected_sha).unwrap(),
            (expected_sha.to_owned(), data.len() as u64)
        );

        // 2. Imported via ModelManager::import_file: writes stamp and verifies cleanly.
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("src.bin");
        fs::write(&src, &data).unwrap();
        mgr.import_file(&src).unwrap();
        assert_eq!(
            verify_whisper_model(
                &state,
                &model_path,
                "test-whisper",
                &expected_sha.to_ascii_uppercase(),
            )
            .unwrap(),
            (expected_sha.to_owned(), data.len() as u64)
        );

        // 3. Stale mtime on valid file: recomputes SHA-256 and succeeds.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&model_path, &data).unwrap();
        assert_eq!(
            verify_whisper_model(&state, &model_path, "test-whisper", expected_sha).unwrap(),
            (expected_sha.to_owned(), data.len() as u64)
        );

        // 4. Non-speech catalog model id (deepfilternet3) is rejected.
        let df_path = models_dir.join("DeepFilterNet3_onnx.tar.gz");
        fs::write(&df_path, b"not-speech").unwrap();
        let df = nv_models::find("deepfilternet3").unwrap();
        assert!(verify_whisper_model(&state, &df_path, "deepfilternet3", df.sha256()).is_err());

        // 5. External imported model with matching stamp succeeds even if mtime refreshes on identical bytes.
        let ext_path = models_dir.join("external-whisper.bin");
        fs::write(&ext_path, &data).unwrap();
        write_stamp(&ext_path, expected_sha);
        assert_eq!(
            verify_whisper_model(&state, &ext_path, "external-whisper", expected_sha).unwrap(),
            (expected_sha.to_owned(), data.len() as u64)
        );
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&ext_path, &data).unwrap();
        assert_eq!(
            verify_whisper_model(&state, &ext_path, "external-whisper", expected_sha).unwrap(),
            (expected_sha.to_owned(), data.len() as u64)
        );
    }
}
