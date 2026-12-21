//! whisper.cpp on the CPU or a GPU, through whisper-rs (research 06, 4.1, 4.4 and 5.1).
//!
//! [`Transcriber::new`] loads a ggml model once; [`Transcriber::transcribe_file`] reads a take's
//! WAV file, resamples it to 16 kHz mono, runs the recogniser with token timestamps and turns the
//! result into a [`Transcript`] with snapped words, fillers and voiced gaps ([`assemble`]).
//! Progress is reported through a callback and the job can be cancelled between blocks and inside
//! the recogniser (whisper.cpp's abort callback).

use crate::audio::{WHISPER_RATE, read_mono_16k, wav_info};
use crate::catalog::{Language, model_by_file};
use crate::energy::Envelope;
use crate::error::{Result, SpeechError};
use crate::filler::{find_voiced_gaps, mark_fillers};
use crate::snap::snap_words;
use crate::transcript::{ModelRef, TRANSCRIPT_SCHEMA, Transcript, Word, round_ms};
use crate::words::{RawSegment, RawToken, words_from_segments};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// A shared cancel flag. Clones share the flag.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A fresh, not cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing flag (for example one a job runner already has).
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }

    /// The flag itself.
    pub fn as_atomic(&self) -> &Arc<AtomicBool> {
        &self.0
    }

    /// Asks the job to stop.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// True once [`CancelToken::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Which part of the job is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Reading and resampling the WAV file.
    Reading,
    /// The recogniser.
    Recognising,
    /// Snapping, fillers and gaps.
    Finishing,
}

/// One progress report.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Progress {
    /// The stage.
    pub stage: Stage,
    /// Done of the whole job, 0..=1 (reading is the first 10 %, finishing the last 5 %).
    pub fraction: f32,
    /// Length of the audio in seconds.
    pub total_s: f64,
}

/// Progress callback. It is called from the transcribing thread.
pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

/// How long the parts took, for the job's `stats` (research 06, 6.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    /// Length of the audio in seconds.
    pub audio_s: f64,
    /// Reading and resampling, in seconds.
    pub read_s: f64,
    /// The recogniser, in seconds.
    pub recognise_s: f64,
    /// Snapping, fillers and gaps, in seconds.
    pub finish_s: f64,
    /// Real-time factor of the whole job (time / audio length).
    pub rtf: f64,
    /// Real-time factor of the recogniser alone.
    pub recognise_rtf: f64,
    /// Threads given to whisper.cpp.
    pub threads: u32,
}

/// Options for [`Transcriber::new`].
#[derive(Clone, Debug, Default)]
pub struct TranscribeOptions {
    /// Language to recognise, or automatic detection.
    pub language: Language,
    /// CPU threads; 0 means the number of cores minus 2 (at least 1).
    pub threads: u32,
    /// Beam width; 0 or 1 is greedy decoding. 0 in `Default`, [`TranscribeOptions::new`] uses 5.
    pub beam_size: u32,
    /// Model id for `transcript.json`; `None` looks the file name up in the catalogue and falls
    /// back to the file stem.
    pub model_id: Option<String>,
    /// Expected SHA-256 of the model file when the caller already checked it (verified against
    /// the catalogue and `.verified` stamp, recomputing on missing/stale stamp); `None` hashes the
    /// file while loading.
    pub model_sha256: Option<String>,
    /// Text that steers the recogniser (names, the script).
    pub initial_prompt: Option<String>,
    /// Run on this GPU (the device index from [`crate::gpu::vulkan_devices`]); `None` is the
    /// CPU. Only in a build with a GPU backend (the `vulkan` feature); without one the model
    /// loads on the CPU. Call it only after a probe in a child process found the device (see
    /// [`crate::gpu`]).
    pub gpu_device: Option<u32>,
}

impl TranscribeOptions {
    /// `language` with defaults: automatic threads and a beam of 5.
    pub fn new(language: Language) -> Self {
        Self {
            language,
            beam_size: 5,
            ..Self::default()
        }
    }
}

/// Where a transcript comes from.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The take (folder name), may be empty.
    pub take: String,
    /// The track file name.
    pub track: String,
    /// Sample rate of the track file.
    pub rate: u32,
    /// Length in seconds.
    pub duration: f64,
}

/// SHA-256 of a file, lower-case hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Whisper's language code as written in `transcript.json` (`no` becomes `nb`).
fn iso_language(code: &str) -> String {
    match code {
        "no" => "nb".to_owned(),
        c => c.to_owned(),
    }
}

/// Builds the transcript from recogniser segments and the 16 kHz audio they came from: words,
/// snapping, filler flags and voiced gaps. Pure; used by [`Transcriber`] and by tests with made-up
/// word streams.
pub fn assemble(
    raw: &[RawSegment],
    audio16k: &[f32],
    source: &Source,
    language: &str,
    model: &ModelRef,
) -> Transcript {
    let (mut words, mut segments) = words_from_segments(raw);
    let duration = round_ms(source.duration);
    for w in &mut words {
        w.raw_start = w.raw_start.min(duration);
        w.raw_end = w.raw_end.min(duration);
    }
    for s in &mut segments {
        s.start = s.start.min(duration);
        s.end = s.end.min(duration);
    }
    let env = Envelope::from_samples(audio16k, WHISPER_RATE);
    snap_words(&mut words, &env);
    mark_fillers(&mut words, language);
    let gaps = find_voiced_gaps(&words, audio16k, WHISPER_RATE, &env);
    Transcript {
        schema: TRANSCRIPT_SCHEMA,
        take: source.take.clone(),
        track: source.track.clone(),
        language: language.to_owned(),
        model: model.clone(),
        device: "cpu".to_owned(),
        rate: source.rate,
        duration,
        words,
        segments,
        gaps,
    }
}

/// A loaded model, ready to transcribe takes one after another.
pub struct Transcriber {
    ctx: WhisperContext,
    model: ModelRef,
    opts: TranscribeOptions,
    threads: u32,
    device: &'static str,
}

impl std::fmt::Debug for Transcriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transcriber")
            .field("model", &self.model)
            .field("threads", &self.threads)
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

fn model_err(e: impl std::fmt::Display) -> SpeechError {
    SpeechError::Model(e.to_string())
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Verifies `id`, any caller-supplied `supplied_sha256`, the `.verified` stamp next to
/// `model_path`, and (when needed) the file's SHA-256 before whisper.cpp opens `model_path`.
fn verify_model_sha256(
    model_path: &Path,
    id: &str,
    supplied_sha256: Option<&str>,
) -> Result<String> {
    let meta = std::fs::metadata(model_path)?;
    if !meta.is_file() {
        return Err(SpeechError::Model(format!(
            "no model file at {}",
            model_path.display()
        )));
    }
    let file_name = model_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if let Some(by_file) = model_by_file(file_name)
        && by_file.id != id
    {
        return Err(SpeechError::Model(format!(
            "model file {file_name} belongs to {}, not {id}",
            by_file.id
        )));
    }
    let supplied_lower = supplied_sha256
        .map(|s| {
            let lower = s.to_ascii_lowercase();
            if !is_sha256_hex(&lower) {
                return Err(SpeechError::Model(format!("{id}: invalid SHA-256 \"{s}\"")));
            }
            Ok(lower)
        })
        .transpose()?;

    if let Some(entry) = nv_models::find(id) {
        if entry.kind() != nv_models::ModelKind::Speech {
            return Err(SpeechError::Model(format!("{id} is not a speech model")));
        }
        if let Some(supplied) = supplied_lower.as_deref()
            && supplied != entry.sha256()
        {
            return Err(SpeechError::Model(format!(
                "{id}: SHA-256 {supplied} does not match catalog entry {}",
                entry.sha256()
            )));
        }
        if meta.len() != entry.bytes() {
            return Err(SpeechError::Model(format!(
                "{id}: {} bytes, expected {}",
                meta.len(),
                entry.bytes()
            )));
        }
        let stamp_ok = supplied_lower.is_some()
            && nv_models::read_stamp_for(model_path, &meta).as_deref() == Some(entry.sha256());
        if !stamp_ok {
            let actual = sha256_file(model_path)?;
            if actual != entry.sha256() {
                return Err(SpeechError::Model(format!(
                    "{id}: SHA-256 {actual} does not match catalog entry {}",
                    entry.sha256()
                )));
            }
        }
        return Ok(entry.sha256().to_owned());
    }

    let stamp = nv_models::read_stamp_for(model_path, &meta);
    if let Some(supplied) = supplied_lower {
        if let Some(stamped) = stamp.as_deref() {
            if stamped != supplied {
                return Err(SpeechError::Model(format!(
                    "{id}: SHA-256 {supplied} does not match import stamp {stamped}"
                )));
            }
            return Ok(supplied);
        }
        let actual = sha256_file(model_path)?;
        if actual != supplied {
            return Err(SpeechError::Model(format!(
                "{id}: SHA-256 {actual} does not match expected {supplied}"
            )));
        }
        return Ok(actual);
    }

    let actual = sha256_file(model_path)?;
    if let Some(stamped) = stamp
        && stamped != actual
    {
        return Err(SpeechError::Model(format!(
            "{id}: SHA-256 {actual} does not match import stamp {stamped}"
        )));
    }
    Ok(actual)
}

impl Transcriber {
    /// Loads the ggml model at `model_path` on the CPU, or on the GPU in
    /// [`TranscribeOptions::gpu_device`] (a build with a GPU backend only). A GPU that cannot
    /// take the model gives [`SpeechError::Model`]; the caller decides whether to try the CPU.
    pub fn new(model_path: &Path, opts: TranscribeOptions) -> Result<Transcriber> {
        if !model_path.is_file() {
            return Err(SpeechError::Model(format!(
                "no model file at {}",
                model_path.display()
            )));
        }
        let path_str = model_path
            .to_str()
            .ok_or_else(|| SpeechError::Model("the model path is not UTF-8".into()))?;
        let file_name = model_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let id = opts.model_id.clone().unwrap_or_else(|| {
            model_by_file(file_name).map_or_else(
                || {
                    model_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown")
                        .to_owned()
                },
                |m| m.id.to_owned(),
            )
        });
        let sha256 = verify_model_sha256(model_path, &id, opts.model_sha256.as_deref())?;
        // Keep whisper.cpp and ggml from writing to stderr; without a log backend the lines are
        // dropped. Safe to call more than once.
        whisper_rs::install_logging_hooks();
        let gpu = opts.gpu_device.filter(|_| crate::gpu::HAS_GPU_BACKEND);
        let mut params = WhisperContextParameters::default();
        params.use_gpu(gpu.is_some());
        if let Some(d) = gpu {
            params.gpu_device(i32::try_from(d).unwrap_or(0));
            // Flash attention is ggml's fast path on a GPU; it only rules out DTW timestamps,
            // which we do not use (token timestamps are snapped instead).
            params.flash_attn(true);
        }
        let ctx = WhisperContext::new_with_params(path_str, params).map_err(model_err)?;
        let threads = if opts.threads > 0 {
            opts.threads
        } else {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get() as u32)
                .saturating_sub(2)
                .max(1)
        };
        Ok(Transcriber {
            ctx,
            model: ModelRef { id, sha256 },
            opts,
            threads,
            device: if gpu.is_some() {
                crate::gpu::GPU_BACKEND
            } else {
                "cpu"
            },
        })
    }

    /// Where the model runs: `cpu` or the GPU backend (`vulkan`), also written into
    /// `transcript.json`.
    pub fn device(&self) -> &'static str {
        self.device
    }

    /// The model as written into transcripts.
    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    /// Threads given to whisper.cpp.
    pub fn threads(&self) -> u32 {
        self.threads
    }

    /// Transcribes one WAV file (a track of a take). The take is the file's folder name.
    pub fn transcribe_file(
        &self,
        wav: &Path,
        progress: Option<ProgressFn>,
        cancel: &CancelToken,
    ) -> Result<Transcript> {
        self.transcribe_file_with_stats(wav, progress, cancel)
            .map(|(t, _)| t)
    }

    /// [`Transcriber::transcribe_file`] that also says how long it took.
    pub fn transcribe_file_with_stats(
        &self,
        wav: &Path,
        progress: Option<ProgressFn>,
        cancel: &CancelToken,
    ) -> Result<(Transcript, Stats)> {
        let started = Instant::now();
        let report = |p: Progress| {
            if let Some(f) = &progress {
                f(p);
            }
        };
        let total_s = wav_info(wav)?.duration_s();
        let (audio, info) = read_mono_16k(
            wav,
            &mut |frac| {
                report(Progress {
                    stage: Stage::Reading,
                    fraction: (frac * 0.1) as f32,
                    total_s,
                });
            },
            cancel,
        )?;
        let total_s = info.duration_s();
        let read_s = started.elapsed().as_secs_f64();
        let source = Source {
            take: wav
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned(),
            track: wav
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned(),
            rate: info.sample_rate,
            duration: total_s,
        };
        let (t, mut stats) = self.transcribe_samples(&audio, &source, progress.clone(), cancel)?;
        stats.read_s = read_s;
        stats.rtf = started.elapsed().as_secs_f64() / total_s.max(1e-9);
        Ok((t, stats))
    }

    /// Transcribes one live Follow-voice window (`audio16k` at 16 kHz mono) using greedy decoding
    /// and an optional script `initial_prompt`, returning raw recognized [`Word`]s on window time.
    pub fn transcribe_follow_window(
        &self,
        audio16k: &[f32],
        initial_prompt: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Vec<Word>> {
        if cancel.is_cancelled() {
            return Err(SpeechError::Cancelled);
        }
        if audio16k.is_empty() || is_silent_pcm(audio16k) {
            return Ok(Vec::new());
        }
        let total_s = audio16k.len() as f64 / WHISPER_RATE as f64;
        let prompt = initial_prompt.or(self.opts.initial_prompt.as_deref());
        let (raw, _, _) = self.run_whisper_raw(audio16k, prompt, true, total_s, None, cancel)?;
        let (words, _) = words_from_segments(&raw);
        Ok(words)
    }

    /// Transcribes 16 kHz mono samples that came from `source`.
    pub fn transcribe_samples(
        &self,
        audio16k: &[f32],
        source: &Source,
        progress: Option<ProgressFn>,
        cancel: &CancelToken,
    ) -> Result<(Transcript, Stats)> {
        let started = Instant::now();
        let total_s = source.duration;
        let (raw, language, recognise_s) = self.run_whisper_raw(
            audio16k,
            self.opts.initial_prompt.as_deref(),
            self.opts.beam_size <= 1,
            total_s,
            progress.clone(),
            cancel,
        )?;
        if let Some(f) = &progress {
            f(Progress {
                stage: Stage::Finishing,
                fraction: 0.95,
                total_s,
            });
        }
        let t1 = Instant::now();
        let mut transcript = assemble(&raw, audio16k, source, &language, &self.model);
        self.device.clone_into(&mut transcript.device);
        let finish_s = t1.elapsed().as_secs_f64();
        if let Some(f) = &progress {
            f(Progress {
                stage: Stage::Finishing,
                fraction: 1.0,
                total_s,
            });
        }
        let total = started.elapsed().as_secs_f64();
        let audio_s = total_s.max(1e-9);
        Ok((
            transcript,
            Stats {
                audio_s: total_s,
                read_s: 0.0,
                recognise_s,
                finish_s,
                rtf: total / audio_s,
                recognise_rtf: recognise_s / audio_s,
                threads: self.threads,
            },
        ))
    }

    fn run_whisper_raw(
        &self,
        audio16k: &[f32],
        initial_prompt: Option<&str>,
        greedy: bool,
        total_s: f64,
        progress: Option<ProgressFn>,
        cancel: &CancelToken,
    ) -> Result<(Vec<RawSegment>, String, f64)> {
        if cancel.is_cancelled() {
            return Err(SpeechError::Cancelled);
        }
        let mut raw: Vec<RawSegment> = Vec::new();
        let mut language = match self.opts.language {
            Language::Auto => String::new(),
            l => iso_language(l.whisper_code()),
        };
        let mut recognise_s = 0.0;
        // whisper.cpp ignores input shorter than one second: pad with silence.
        let min_len = WHISPER_RATE as usize + WHISPER_RATE as usize / 10;
        let padded;
        let input: &[f32] = if audio16k.is_empty() {
            &[]
        } else if audio16k.len() < min_len {
            let mut v = audio16k.to_vec();
            v.resize(min_len, 0.0);
            padded = v;
            &padded
        } else {
            audio16k
        };
        if !input.is_empty() {
            let mut state = self.ctx.create_state().map_err(model_err)?;
            let strategy = if !greedy && self.opts.beam_size > 1 {
                SamplingStrategy::BeamSearch {
                    beam_size: self.opts.beam_size as i32,
                    patience: -1.0,
                }
            } else {
                SamplingStrategy::Greedy { best_of: 1 }
            };
            let mut params = FullParams::new(strategy);
            params.set_n_threads(self.threads as i32);
            params.set_language(Some(self.opts.language.whisper_code()));
            params.set_translate(false);
            params.set_token_timestamps(true);
            params.set_print_special(false);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            if let Some(p) = initial_prompt {
                params.set_initial_prompt(p);
            }
            if let Some(f) = progress {
                params.set_progress_callback_safe(move |pct: i32| {
                    f(Progress {
                        stage: Stage::Recognising,
                        fraction: (0.1 + 0.85 * (pct.clamp(0, 100) as f32 / 100.0)).min(0.95),
                        total_s,
                    });
                });
            }
            let flag = cancel.as_atomic().clone();
            // whisper-rs 0.16 stores the closure as `Box<dyn FnMut() -> bool>` but its trampoline
            // reads the pointer as the closure's own type `F`. Handing it a closure that already is
            // `Box<dyn FnMut() -> bool>` makes the two types the same, so the call is sound.
            let abort: Box<dyn FnMut() -> bool> = Box::new(move || flag.load(Ordering::Relaxed));
            params.set_abort_callback_safe::<_, Box<dyn FnMut() -> bool>>(abort);
            let t0 = Instant::now();
            let res = state.full(params, input);
            recognise_s = t0.elapsed().as_secs_f64();
            if cancel.is_cancelled() {
                return Err(SpeechError::Cancelled);
            }
            res.map_err(model_err)?;
            if language.is_empty() {
                language = whisper_rs::get_lang_str(state.full_lang_id_from_state())
                    .map(iso_language)
                    .unwrap_or_default();
            }
            let eot = self.ctx.token_eot();
            for seg in state.as_iter() {
                let text = seg
                    .to_bytes()
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                let mut tokens = Vec::new();
                for i in 0..seg.n_tokens() {
                    let Some(tok) = seg.get_token(i) else {
                        continue;
                    };
                    if tok.token_id() >= eot {
                        continue;
                    }
                    let data = tok.token_data();
                    tokens.push(RawToken {
                        bytes: tok.to_bytes().map(<[u8]>::to_vec).unwrap_or_default(),
                        t0: data.t0 as f64 / 100.0,
                        t1: data.t1 as f64 / 100.0,
                        p: data.p,
                    });
                }
                raw.push(RawSegment {
                    start: seg.start_timestamp() as f64 / 100.0,
                    end: seg.end_timestamp() as f64 / 100.0,
                    text,
                    tokens,
                });
            }
        }
        Ok((raw, language, recognise_s))
    }
}

fn is_silent_pcm(samples: &[f32]) -> bool {
    if samples.is_empty() {
        return true;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum_sq / samples.len() as f64).sqrt();
    rms < 0.0025
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("nv-speech-unit-{name}-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn transcriber_new_refuses_mismatched_catalog_sha256() {
        let dir = TempDir::new("cat-sha");
        let path = dir.0.join("ggml-tiny.bin");
        fs::write(&path, b"not a valid model").unwrap();
        let dummy_sha = sha256_file(&path).unwrap();
        let opts = TranscribeOptions {
            model_id: Some("whisper-tiny".into()),
            model_sha256: Some(dummy_sha),
            ..TranscribeOptions::new(Language::En)
        };
        let err = Transcriber::new(&path, opts).unwrap_err();
        assert!(
            matches!(&err, SpeechError::Model(m) if m.contains("SHA-256")),
            "expected SHA-256 mismatch error, got {err:?}"
        );
    }

    #[test]
    fn transcriber_new_recomputes_when_stamp_missing_and_rejects_bad_bytes() {
        let dir = TempDir::new("no-stamp");
        let path = dir.0.join("custom.bin");
        fs::write(&path, b"not a valid model").unwrap();
        let opts = TranscribeOptions {
            model_id: Some("custom".into()),
            model_sha256: Some("a".repeat(64)),
            ..TranscribeOptions::new(Language::En)
        };
        let err = Transcriber::new(&path, opts).unwrap_err();
        assert!(
            matches!(&err, SpeechError::Model(m) if m.contains("SHA-256")),
            "expected recomputed SHA-256 mismatch error, got {err:?}"
        );
    }

    #[test]
    fn verify_model_sha256_handles_valid_missing_and_stale_stamps() {
        let dir = TempDir::new("verify-ok");
        let path = dir.0.join("custom.bin");
        let payload = b"synthetic model payload";
        fs::write(&path, payload).unwrap();
        let expected = sha256_file(&path).unwrap();

        // Missing stamp: recomputes SHA-256 and accepts matching bytes.
        assert_eq!(
            verify_model_sha256(&path, "custom", Some(&expected.to_ascii_uppercase())).unwrap(),
            expected
        );

        // Fresh stamp: accepts matching sum, rejects mismatching supplied sum.
        let meta = fs::metadata(&path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        fs::write(
            nv_models::stamp_path_for(&path),
            format!("{expected}\n{}\n{mtime}\n", payload.len()),
        )
        .unwrap();
        assert_eq!(
            verify_model_sha256(&path, "custom", Some(&expected)).unwrap(),
            expected
        );
        assert!(verify_model_sha256(&path, "custom", Some(&"b".repeat(64))).is_err());

        // Stale mtime with unchanged bytes: recomputes SHA-256 and still accepts.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, payload).unwrap();
        assert_eq!(
            verify_model_sha256(&path, "custom", Some(&expected)).unwrap(),
            expected
        );

        // Catalog file name with wrong id is refused.
        let cat_path = dir.0.join("ggml-tiny.bin");
        fs::write(&cat_path, payload).unwrap();
        assert!(verify_model_sha256(&cat_path, "custom", Some(&expected)).is_err());
    }
}
