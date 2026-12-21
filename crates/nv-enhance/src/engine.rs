//! The Enhance engine: chunks with overlap, threads, delay compensation, resampling, progress,
//! cancel, suspend and resume.
//!
//! All the work happens at the model rate (48 kHz). A file at another rate is resampled on the
//! way in and on the way out (see `resample.rs`).
//!
//! **Chunks.** The 48 kHz signal is cut at fixed boundaries `b_k = k * chunk`. Chunk `k` starts
//! a fresh model state `overlap` before `b_k` (warm-up, thrown away), and runs on `crossfade`
//! past its end. Over `[b_k, b_k + crossfade)` the output fades linearly from chunk `k - 1` to
//! chunk `k`. The boundaries depend only on the options, never on the number of threads, and
//! every chunk starts from the same fresh state, so 1 thread and 8 threads give the same bits.
//!
//! **Delay.** The model's delay is removed: chunk `k` reads `delay` samples further and drops
//! the first `delay` output samples, so the enhanced file lines up with the original.
//!
//! **Resume.** Every finished chunk is synced to the partial file (`<output>.nv-part`) before
//! its length goes into the header. A job that is suspended, or whose process dies, can be run
//! again with `resume`: it keeps the part of the file that only depends on finished chunks and
//! recomputes from there. The result is bit for bit the same as an uninterrupted run.

use std::collections::BTreeMap;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::model::{DeepFilterNet3, Denoiser, ModelFiles};
use crate::resample::Resampler;
use crate::wav::{F32Writer, WavReader};

/// The rate the models run at.
pub const MODEL_RATE: u32 = 48_000;

/// Suffix of the partial output file, next to the output.
pub const PART_SUFFIX: &str = ".nv-part";

/// Hops between two looks at the cancel flag in a worker (0.5 s of audio).
const CANCEL_CHECK_HOPS: u64 = 50;

/// What the progress callback wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Continue {
    /// Keep going.
    Yes,
    /// Stop and delete the partial output ([`Error::Cancelled`]).
    Cancel,
    /// Stop and keep the partial output for a later run with `resume` ([`Error::Suspended`]).
    /// For example when a recording starts and CPU jobs must wait (research 06, section 6.5).
    Suspend,
}

impl From<bool> for Continue {
    /// `true` is [`Continue::Yes`], `false` is [`Continue::Cancel`].
    fn from(go: bool) -> Self {
        if go { Continue::Yes } else { Continue::Cancel }
    }
}

/// Options for [`Enhancer`].
#[derive(Clone, Debug, PartialEq)]
pub struct EnhanceOptions {
    /// Worker threads; 0 picks [`EnhanceOptions::auto_threads`]. Only speed depends on it.
    pub threads: usize,
    /// The strongest attenuation DeepFilterNet3 may apply, in dB. 100 or more means no limit.
    /// Used by [`Enhancer::new`]; a model given to [`Enhancer::with_model`] has its own settings.
    pub atten_limit_db: f32,
    /// Chunk length in seconds (research 06: 30 s).
    pub chunk_seconds: f32,
    /// Warm-up before each chunk, in seconds, that is computed and thrown away. Research 06
    /// suggested 1 s; 2 s is the default because DF3's feature normalisation has a time
    /// constant of 1 s, and with 2 s a chunked run scores within 0.1 dB SI-SDR of one long run
    /// (1 s: 0.5 dB lower, measured with 3 s chunks).
    pub overlap_seconds: f32,
    /// Linear crossfade from one chunk to the next, in seconds. At most half a chunk.
    pub crossfade_seconds: f32,
    /// Continue an interrupted job from its partial file if it belongs to the same job.
    pub resume: bool,
}

impl Default for EnhanceOptions {
    fn default() -> Self {
        EnhanceOptions {
            threads: 0,
            atten_limit_db: 100.0,
            chunk_seconds: 30.0,
            overlap_seconds: 2.0,
            crossfade_seconds: 0.25,
            resume: false,
        }
    }
}

impl EnhanceOptions {
    /// Cores minus 2, at least 1 (research 06, section 6.1).
    pub fn auto_threads() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(2))
            .unwrap_or(1)
            .max(1)
    }

    fn validate(&self) -> Result<()> {
        let ok = |v: f32| v.is_finite() && v >= 0.0;
        if !(self.chunk_seconds.is_finite() && self.chunk_seconds >= 0.1) {
            return Err(Error::Invalid("chunk_seconds must be at least 0.1".into()));
        }
        if !ok(self.overlap_seconds) || self.overlap_seconds > self.chunk_seconds {
            return Err(Error::Invalid(
                "overlap_seconds must be between 0 and chunk_seconds".into(),
            ));
        }
        if !ok(self.crossfade_seconds) || self.crossfade_seconds > self.chunk_seconds / 2.0 {
            return Err(Error::Invalid(
                "crossfade_seconds must be between 0 and half of chunk_seconds".into(),
            ));
        }
        if !ok(self.atten_limit_db) {
            return Err(Error::Invalid("atten_limit_db must be 0 or more".into()));
        }
        if self.threads > 256 {
            return Err(Error::Invalid("threads must be at most 256".into()));
        }
        Ok(())
    }
}

/// What a finished run did.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The model's name.
    pub model: String,
    /// Frames in (and out; always equal).
    pub frames: u64,
    pub sample_rate: u32,
    pub channels: u16,
    /// True when the input was not at 48 kHz and was resampled in and out.
    pub resampled: bool,
    /// Chunks in the whole file.
    pub chunks: usize,
    /// `Some(k)` when the run continued an interrupted job at chunk `k`.
    pub resumed_at_chunk: Option<usize>,
    /// Threads used.
    pub threads: usize,
    /// Length of the audio in seconds.
    pub audio_seconds: f64,
    /// Wall-clock time of the run in seconds.
    pub wall_seconds: f64,
    /// `wall_seconds / audio_seconds` (lower is faster; 0.1 is ten times real time).
    pub realtime_factor: f64,
}

/// Runs a [`Denoiser`] over whole files or buffers.
pub struct Enhancer {
    model: Arc<dyn Denoiser>,
    opts: EnhanceOptions,
}

impl Enhancer {
    /// DeepFilterNet3 from its files, with `opts.atten_limit_db`.
    pub fn new(model: &ModelFiles, opts: EnhanceOptions) -> Result<Self> {
        opts.validate()?;
        let df3 = DeepFilterNet3::load(model, opts.atten_limit_db)?;
        Self::with_model(Arc::new(df3), opts)
    }

    /// Any model behind the [`Denoiser`] trait, for example [`FakeModel`](crate::FakeModel).
    pub fn with_model(model: Arc<dyn Denoiser>, opts: EnhanceOptions) -> Result<Self> {
        opts.validate()?;
        if model.hop_size() == 0 {
            return Err(Error::Model("the model has a hop size of 0".into()));
        }
        Ok(Enhancer { model, opts })
    }

    /// The model's name.
    pub fn model_name(&self) -> &str {
        self.model.name()
    }

    /// The options.
    pub fn options(&self) -> &EnhanceOptions {
        &self.opts
    }

    /// Where the partial output of `output` lives while a job runs or is suspended.
    pub fn part_path(output: &Path) -> PathBuf {
        let mut name = output.file_name().unwrap_or_default().to_os_string();
        name.push(PART_SUFFIX);
        output.with_file_name(name)
    }

    /// Enhances `input` (WAV or RF64, any rate, any channel count; each channel on its own) into
    /// `output` as 32-bit float WAV at the input's rate, with exactly as many frames, lined up
    /// sample for sample. The file appears atomically (partial file, `fsync`, `rename`).
    ///
    /// `progress` gets the fraction done (0.0 to 1.0, never going back) about every 50 ms and
    /// after every written chunk, and decides whether to go on. On any error except [`Error::Suspended`] no output and no
    /// partial file is left.
    pub fn enhance_file(
        &self,
        input: &Path,
        output: &Path,
        mut progress: impl FnMut(f32) -> Continue,
    ) -> Result<Report> {
        let started = Instant::now();
        if same_file(input, output) {
            return Err(Error::Invalid("the output must not be the input".into()));
        }
        let reader = WavReader::open(input)?;
        let (rate, channels, frames) = (reader.sample_rate(), reader.channels(), reader.frames());
        drop(reader);
        let part = Self::part_path(output);
        let fingerprint = self.fingerprint(input, rate, channels, frames)?;
        let geo = Geometry::new(&self.opts, &*self.model, rate, channels, frames);

        let mut start = Start::fresh();
        let mut writer = None;
        if self.opts.resume
            && let Some((w, done)) = F32Writer::reopen(&part, channels, rate, fingerprint)?
        {
            start = geo.resume_point(done);
            writer = Some(w.truncated(start.out_frame)?);
        }
        let mut writer = match writer {
            Some(w) => w,
            None => F32Writer::create(&part, channels, rate, fingerprint)?,
        };

        let source = Source::File(input);
        let result = self.run(&geo, &source, start, &mut writer, &mut progress);
        match result {
            Ok(threads) => {
                let written = writer.finish()?;
                if written != frames {
                    let _ = fs::remove_file(&part);
                    return Err(Error::Model(format!(
                        "wrote {written} frames, expected {frames}"
                    )));
                }
                if let Err(e) = fs::rename(&part, output) {
                    let _ = fs::remove_file(&part);
                    return Err(e.into());
                }
                if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty())
                    && let Ok(d) = fs::File::open(dir)
                {
                    let _ = d.sync_all();
                }
                Ok(self.report(&geo, start, threads, started))
            }
            Err(Error::Suspended) => {
                writer.checkpoint()?;
                Err(Error::Suspended)
            }
            Err(e) => {
                drop(writer);
                let _ = fs::remove_file(&part);
                Err(e)
            }
        }
    }

    /// Enhances interleaved samples in memory (for "Preview 10 s"). Returns as many samples as
    /// it got, lined up with the input. [`Continue::Suspend`] counts as cancel here.
    pub fn enhance_buffer(
        &self,
        sample_rate: u32,
        channels: u16,
        samples: &[f32],
        mut progress: impl FnMut(f32) -> Continue,
    ) -> Result<Vec<f32>> {
        if sample_rate == 0 || channels == 0 {
            return Err(Error::Invalid(
                "sample rate and channels must be above 0".into(),
            ));
        }
        if !samples.len().is_multiple_of(usize::from(channels)) {
            return Err(Error::Invalid(
                "the sample count is not a whole number of frames".into(),
            ));
        }
        let frames = (samples.len() / usize::from(channels)) as u64;
        let geo = Geometry::new(&self.opts, &*self.model, sample_rate, channels, frames);
        let mut out = MemSink(Vec::with_capacity(samples.len()));
        let source = Source::Mem {
            samples,
            channels: usize::from(channels),
        };
        match self.run(&geo, &source, Start::fresh(), &mut out, &mut progress) {
            Ok(_) => Ok(out.0),
            Err(Error::Suspended) => Err(Error::Cancelled),
            Err(e) => Err(e),
        }
    }

    fn report(&self, geo: &Geometry, start: Start, threads: usize, started: Instant) -> Report {
        let audio_seconds = geo.n_src as f64 / f64::from(geo.rate);
        let wall_seconds = started.elapsed().as_secs_f64();
        Report {
            model: self.model.name().to_string(),
            frames: geo.n_src,
            sample_rate: geo.rate,
            channels: geo.channels as u16,
            resampled: geo.rate != MODEL_RATE,
            chunks: geo.chunks,
            resumed_at_chunk: (start.chunk > 0).then_some(start.chunk),
            threads,
            audio_seconds,
            wall_seconds,
            realtime_factor: if audio_seconds > 0.0 {
                wall_seconds / audio_seconds
            } else {
                0.0
            },
        }
    }

    /// A hash of everything the output depends on, kept in the partial file.
    fn fingerprint(&self, input: &Path, rate: u32, channels: u16, frames: u64) -> Result<[u8; 32]> {
        let meta = fs::metadata(input)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let o = &self.opts;
        let text = format!(
            "nv-enhance 1\nmodel {}\nhop {}\ndelay {}\natten {}\nchunk {} {} {}\n\
             input {} {} {rate} {channels} {frames}\n",
            self.model.name(),
            self.model.hop_size(),
            self.model.delay(),
            o.atten_limit_db.to_bits(),
            o.chunk_seconds.to_bits(),
            o.overlap_seconds.to_bits(),
            o.crossfade_seconds.to_bits(),
            meta.len(),
            mtime,
        );
        Ok(Sha256::digest(text.as_bytes()).into())
    }

    /// The core loop. Returns the number of threads used.
    fn run(
        &self,
        geo: &Geometry,
        source: &Source<'_>,
        start: Start,
        sink: &mut dyn Sink,
        progress: &mut dyn FnMut(f32) -> Continue,
    ) -> Result<usize> {
        let mut out = OutStage::new(geo, start);
        let todo = geo.chunks - start.chunk;
        let threads = match self.opts.threads {
            0 => EnhanceOptions::auto_threads(),
            n => n,
        }
        .min(todo)
        .max(1);
        let hops_before = geo.hops_before(start.chunk);
        match progress(geo.fraction(hops_before)) {
            Continue::Yes => {}
            Continue::Cancel => return Err(Error::Cancelled),
            Continue::Suspend => return Err(Error::Suspended),
        }
        if todo == 0 {
            out.finish(sink)?;
            if progress(1.0) == Continue::Cancel {
                return Err(Error::Cancelled);
            }
            return Ok(threads);
        }

        let window = threads + 1;
        let sched = Mutex::new(Sched {
            next: start.chunk,
            limit: start.chunk + window,
            stop: false,
        });
        let wake = Condvar::new();
        let cancel = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel::<Msg>();

        std::thread::scope(|scope| {
            for _ in 0..threads {
                let tx = tx.clone();
                let (sched, wake, cancel) = (&sched, &wake, &cancel);
                scope.spawn(move || self.worker(geo, source, sched, wake, cancel, &tx));
            }
            drop(tx);

            let mut pending: BTreeMap<usize, Vec<Vec<f32>>> = BTreeMap::new();
            let mut want = start.chunk;
            let mut hops_done = hops_before;
            let mut last_call = Instant::now();
            let mut last_fraction = 0.0f32;
            let result: Result<()> = loop {
                if want >= geo.chunks {
                    break Ok(());
                }
                let msg = match rx.recv() {
                    Ok(m) => m,
                    Err(_) => break Err(Error::Model("the Enhance workers stopped".into())),
                };
                let mut wrote = false;
                match msg {
                    Msg::Progress(n) => hops_done += n,
                    Msg::Done(_, Ok(None)) => {}
                    Msg::Done(k, Ok(Some(data))) => {
                        pending.insert(k, data);
                        let before = want;
                        let mut failed = None;
                        while let Some(data) = pending.remove(&want) {
                            if let Err(e) = out.push_chunk(want, data, sink) {
                                failed = Some(e);
                                break;
                            }
                            want += 1;
                        }
                        if failed.is_none() && want > before {
                            let finished = if want == geo.chunks {
                                out.finish(sink)
                            } else {
                                Ok(())
                            };
                            failed = finished.and_then(|()| sink.checkpoint()).err();
                            wrote = true;
                            sched.lock().unwrap_or_else(|p| p.into_inner()).limit = want + window;
                            wake.notify_all();
                        }
                        if let Some(e) = failed {
                            break Err(e);
                        }
                    }
                    Msg::Done(_, Err(e)) | Msg::Failed(e) => break Err(e),
                }
                // About every 50 ms, and after every written chunk (so a checkpoint is always
                // followed by a chance to cancel or suspend, however fast the model is).
                if want < geo.chunks && (wrote || last_call.elapsed() >= Duration::from_millis(50))
                {
                    let f = geo.fraction(hops_done).max(last_fraction);
                    last_fraction = f;
                    last_call = Instant::now();
                    match progress(f) {
                        Continue::Yes => {}
                        Continue::Cancel => break Err(Error::Cancelled),
                        Continue::Suspend => break Err(Error::Suspended),
                    }
                }
            };
            // Stop the workers in every case; the scope waits for them.
            cancel.store(true, Ordering::Relaxed);
            sched.lock().unwrap_or_else(|p| p.into_inner()).stop = true;
            wake.notify_all();
            result
        })?;
        if progress(1.0) == Continue::Cancel {
            return Err(Error::Cancelled);
        }
        Ok(threads)
    }

    /// One worker thread: takes chunks in order, at most `window` ahead of the writer.
    fn worker(
        &self,
        geo: &Geometry,
        source: &Source<'_>,
        sched: &Mutex<Sched>,
        wake: &Condvar,
        cancel: &AtomicBool,
        tx: &mpsc::Sender<Msg>,
    ) {
        let mut reader = match source.open() {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Msg::Failed(e));
                return;
            }
        };
        loop {
            let k = {
                let mut g = sched.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if g.stop || g.next >= geo.chunks {
                        return;
                    }
                    if g.next < g.limit {
                        break;
                    }
                    g = wake.wait(g).unwrap_or_else(|p| p.into_inner());
                }
                g.next += 1;
                g.next - 1
            };
            let res = catch_unwind(AssertUnwindSafe(|| {
                self.run_chunk(geo, &mut reader, k, cancel, tx)
            }))
            .unwrap_or_else(|_| Err(Error::Model("an Enhance worker panicked".into())));
            let failed = res.is_err();
            if tx.send(Msg::Done(k, res)).is_err() || failed {
                return;
            }
        }
    }

    /// Runs one chunk on all channels. `Ok(None)` means it saw the cancel flag.
    fn run_chunk(
        &self,
        geo: &Geometry,
        reader: &mut Reader<'_>,
        k: usize,
        cancel: &AtomicBool,
        tx: &mpsc::Sender<Msg>,
    ) -> Result<Option<Vec<Vec<f32>>>> {
        let (b, _) = geo.bounds(k);
        let (s, t) = geo.compute_range(k);
        let input = reader.read48(geo, s, t + geo.delay)?;
        let keep_start = (geo.delay + (b - s)) as usize;
        let keep_len = (t - b) as usize;
        let hops = geo.hops(k);
        if input.iter().all(|c| c.iter().all(|&v| v == 0.0)) {
            // Digital silence in, digital silence out, without running the model.
            let _ = tx.send(Msg::Progress(hops * input.len() as u64));
            return Ok(Some(vec![vec![0.0; keep_len]; input.len()]));
        }
        let hop = geo.hop;
        let mut result = Vec::with_capacity(input.len());
        let mut frame = vec![0.0f32; hop];
        for x in &input {
            let mut session = self.model.session()?;
            let n = x.len().div_ceil(hop) * hop;
            let mut y = vec![0.0f32; n];
            let mut unreported = 0u64;
            for (i, o) in y.chunks_exact_mut(hop).enumerate() {
                let a = (i * hop).min(x.len());
                let z = (a + hop).min(x.len());
                frame[..z - a].copy_from_slice(&x[a..z]);
                frame[z - a..].fill(0.0);
                session.process(&frame, o)?;
                unreported += 1;
                if unreported == CANCEL_CHECK_HOPS {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    let _ = tx.send(Msg::Progress(unreported));
                    unreported = 0;
                }
            }
            let _ = tx.send(Msg::Progress(unreported));
            let mut kept = y.split_off(keep_start);
            kept.truncate(keep_len);
            if let Some(i) = kept.iter().position(|v| !v.is_finite()) {
                return Err(Error::Model(format!(
                    "the model produced a non-finite sample in chunk {k} at {i}"
                )));
            }
            result.push(kept);
        }
        Ok(Some(result))
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

enum Msg {
    Progress(u64),
    Done(usize, Result<Option<Vec<Vec<f32>>>>),
    Failed(Error),
}

struct Sched {
    next: usize,
    limit: usize,
    stop: bool,
}

/// Where a run starts: chunk, first final 48 kHz sample, first output frame.
#[derive(Clone, Copy, Debug)]
struct Start {
    chunk: usize,
    final48: u64,
    out_frame: u64,
}

impl Start {
    fn fresh() -> Self {
        Start {
            chunk: 0,
            final48: 0,
            out_frame: 0,
        }
    }
}

/// Chunk layout of one job, all in 48 kHz samples unless named otherwise.
struct Geometry {
    rate: u32,
    channels: usize,
    n_src: u64,
    n48: u64,
    chunk: u64,
    overlap: u64,
    fade: u64,
    chunks: usize,
    hop: usize,
    delay: u64,
    up: Option<Resampler>,
    down: Option<Resampler>,
    /// Model hops of the whole job, all channels.
    total_hops: u64,
}

impl Geometry {
    fn new(o: &EnhanceOptions, model: &dyn Denoiser, rate: u32, channels: u16, n_src: u64) -> Self {
        let samples = |s: f32| (f64::from(s) * f64::from(MODEL_RATE)).round() as u64;
        let (up, down) = if rate == MODEL_RATE {
            (None, None)
        } else {
            (
                Some(Resampler::new(rate, MODEL_RATE)),
                Some(Resampler::new(MODEL_RATE, rate)),
            )
        };
        let n48 = up.as_ref().map_or(n_src, |r| r.out_len(n_src));
        let chunk = samples(o.chunk_seconds).max(1);
        let mut g = Geometry {
            rate,
            channels: usize::from(channels),
            n_src,
            n48,
            chunk,
            overlap: samples(o.overlap_seconds),
            fade: samples(o.crossfade_seconds).min(chunk / 2),
            chunks: n48.div_ceil(chunk) as usize,
            hop: model.hop_size(),
            delay: model.delay() as u64,
            up,
            down,
            total_hops: 0,
        };
        g.total_hops = g.hops_before(g.chunks);
        g
    }

    fn bounds(&self, k: usize) -> (u64, u64) {
        let b = k as u64 * self.chunk;
        (b, (b + self.chunk).min(self.n48))
    }

    /// The output range a chunk computes, before the warm-up is dropped.
    fn compute_range(&self, k: usize) -> (u64, u64) {
        let (b, e) = self.bounds(k);
        (
            b.saturating_sub(self.overlap),
            (e + self.fade).min(self.n48),
        )
    }

    /// Model hops per channel for chunk `k`.
    fn hops(&self, k: usize) -> u64 {
        let (s, t) = self.compute_range(k);
        (t + self.delay - s).div_ceil(self.hop as u64)
    }

    /// Model hops of chunks before `k`, all channels.
    fn hops_before(&self, k: usize) -> u64 {
        (0..k).map(|i| self.hops(i)).sum::<u64>() * self.channels as u64
    }

    /// Fraction done after `hops` hops (all channels). Kept below 1 until the end.
    fn fraction(&self, hops: u64) -> f32 {
        if self.total_hops == 0 {
            return 0.0;
        }
        (hops as f64 / self.total_hops as f64).min(0.999) as f32
    }

    /// The first output frame whose computation only needs final samples from `final48` on.
    fn out_frame_from(&self, final48: u64) -> u64 {
        match &self.down {
            None => final48,
            Some(r) => r.first_output_from(final48 as i64),
        }
    }

    /// Where to continue a job whose partial file has `done` output frames: the latest chunk
    /// whose untouched part (after the crossfade) begins at or before `done`.
    fn resume_point(&self, done: u64) -> Start {
        for k in (1..self.chunks).rev() {
            let (b, e) = self.bounds(k);
            let final48 = b + self.fade;
            if final48 >= e {
                continue;
            }
            let out_frame = self.out_frame_from(final48);
            if out_frame <= done && out_frame <= self.n_src {
                return Start {
                    chunk: k,
                    final48,
                    out_frame,
                };
            }
        }
        Start::fresh()
    }
}

/// Where the audio comes from.
enum Source<'a> {
    File(&'a Path),
    Mem { samples: &'a [f32], channels: usize },
}

impl Source<'_> {
    fn open(&self) -> Result<Reader<'_>> {
        Ok(match self {
            Source::File(p) => {
                let r = WavReader::open(p)?;
                Reader {
                    channels: usize::from(r.channels()),
                    frames: r.frames(),
                    kind: ReaderKind::File(r),
                    scratch: Vec::new(),
                }
            }
            Source::Mem { samples, channels } => Reader {
                channels: *channels,
                frames: (samples.len() / channels) as u64,
                kind: ReaderKind::Mem(samples),
                scratch: Vec::new(),
            },
        })
    }
}

struct Reader<'a> {
    kind: ReaderKind<'a>,
    channels: usize,
    frames: u64,
    scratch: Vec<f32>,
}

enum ReaderKind<'a> {
    File(WavReader),
    Mem(&'a [f32]),
}

impl Reader<'_> {
    /// Source frames `[from, from + n)` into `self.scratch` (interleaved), checked for NaN.
    fn read_src(&mut self, from: u64, n: u64) -> Result<()> {
        self.scratch.clear();
        match &mut self.kind {
            ReaderKind::File(r) => r.read_into(from, n, &mut self.scratch)?,
            ReaderKind::Mem(s) => {
                let a = from as usize * self.channels;
                let z = (from + n) as usize * self.channels;
                self.scratch.extend_from_slice(&s[a..z]);
            }
        }
        if let Some(i) = self.scratch.iter().position(|v| !v.is_finite()) {
            let frame = from + (i / self.channels) as u64;
            let channel = i % self.channels;
            return Err(Error::InvalidAudio(format!(
                "the input has a NaN or infinite sample at frame {frame}, channel {channel}"
            )));
        }
        Ok(())
    }

    /// The 48 kHz signal `[a, z)` per channel, zero past its end.
    fn read48(&mut self, geo: &Geometry, a: u64, z: u64) -> Result<Vec<Vec<f32>>> {
        let ch = self.channels;
        let mut out = vec![Vec::with_capacity((z - a) as usize); ch];
        match &geo.up {
            None => {
                let end = z.min(self.frames);
                if a < end {
                    self.read_src(a, end - a)?;
                    for (i, &v) in self.scratch.iter().enumerate() {
                        out[i % ch].push(v);
                    }
                }
            }
            Some(r) => {
                let o_end = z.min(geo.n48);
                if a < o_end {
                    let (i0, i1) = r.input_span(a, o_end);
                    let lo = i0.max(0) as u64;
                    let hi = (i1.max(0) as u64).min(self.frames).max(lo);
                    self.read_src(lo, hi - lo)?;
                    let mut padded = Vec::with_capacity((i1 - i0) as usize);
                    for (c, o) in out.iter_mut().enumerate() {
                        padded.clear();
                        padded.resize((lo as i64 - i0) as usize, 0.0);
                        padded.extend(self.scratch.iter().skip(c).step_by(ch));
                        padded.resize((i1 - i0) as usize, 0.0);
                        r.run(&padded, i0, a, o_end, o);
                    }
                }
            }
        }
        for o in &mut out {
            o.resize((z - a) as usize, 0.0);
        }
        Ok(out)
    }
}

/// Where finished audio goes.
trait Sink {
    fn write(&mut self, interleaved: &[f32]) -> Result<()>;
    fn checkpoint(&mut self) -> Result<()>;
}

impl Sink for F32Writer {
    fn write(&mut self, interleaved: &[f32]) -> Result<()> {
        F32Writer::write(self, interleaved)
    }
    fn checkpoint(&mut self) -> Result<()> {
        F32Writer::checkpoint(self)
    }
}

struct MemSink(Vec<f32>);

impl Sink for MemSink {
    fn write(&mut self, interleaved: &[f32]) -> Result<()> {
        self.0.extend_from_slice(interleaved);
        Ok(())
    }
    fn checkpoint(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Crossfades chunks into the final 48 kHz signal and turns it into output frames.
struct OutStage<'g> {
    geo: &'g Geometry,
    /// The previous chunk's run-on past its end (per channel).
    tail: Vec<Vec<f32>>,
    /// Final 48 kHz samples not yet turned into output, starting at `buf_first`.
    buf: Vec<Vec<f32>>,
    buf_first: u64,
    /// Next output frame.
    next_out: u64,
    /// The first final sample still to come (after a resume, earlier ones are not computed).
    final_start: u64,
    interleaved: Vec<f32>,
    padded: Vec<f32>,
    resampled: Vec<Vec<f32>>,
}

impl<'g> OutStage<'g> {
    fn new(geo: &'g Geometry, start: Start) -> Self {
        OutStage {
            geo,
            tail: vec![Vec::new(); geo.channels],
            buf: vec![Vec::new(); geo.channels],
            buf_first: start.final48,
            next_out: start.out_frame,
            final_start: start.final48,
            interleaved: Vec::new(),
            padded: Vec::new(),
            resampled: vec![Vec::new(); geo.channels],
        }
    }

    /// Chunk `k`'s output `[b_k, t_k)` per channel. Chunks must come in order.
    fn push_chunk(&mut self, k: usize, cur: Vec<Vec<f32>>, sink: &mut dyn Sink) -> Result<()> {
        let (b, e) = self.geo.bounds(k);
        let body = (e - b) as usize;
        // After a resume, the first chunk only contributes from `final_start` on.
        let skip = self.final_start.saturating_sub(b).min(body as u64) as usize;
        for (c, mut cur) in cur.into_iter().enumerate() {
            let tail = std::mem::take(&mut self.tail[c]);
            let f = tail.len().min(body);
            for (j, (y, &p)) in cur[..f].iter_mut().zip(&tail).enumerate() {
                let w = (j as f32 + 0.5) / f as f32;
                *y = p + (*y - p) * w;
            }
            self.tail[c] = cur.split_off(body.min(cur.len()));
            self.buf[c].extend_from_slice(&cur[skip..]);
        }
        self.final_start = e;
        self.emit(false, sink)
    }

    /// Writes what is left once the last chunk is in.
    fn finish(&mut self, sink: &mut dyn Sink) -> Result<()> {
        self.emit(true, sink)
    }

    fn emit(&mut self, done: bool, sink: &mut dyn Sink) -> Result<()> {
        let geo = self.geo;
        let channels = self.buf.len();
        let avail = self.buf.first().map_or(0, Vec::len);
        let final_end = self.buf_first + avail as u64;
        let Some(r) = &geo.down else {
            // 48 kHz in and out: the final samples are the output.
            let n = (geo.n_src.saturating_sub(self.next_out)).min(avail as u64) as usize;
            self.interleaved.clear();
            for i in 0..n {
                for c in 0..channels {
                    self.interleaved.push(self.buf[c][i]);
                }
            }
            sink.write(&self.interleaved)?;
            for b in &mut self.buf {
                b.clear();
            }
            self.buf_first = final_end;
            self.next_out += n as u64;
            return Ok(());
        };
        let p_hi = if done {
            geo.n_src
        } else {
            r.outputs_before(final_end as i64).min(geo.n_src)
        };
        if p_hi <= self.next_out {
            return Ok(());
        }
        let (i0, i1) = r.input_span(self.next_out, p_hi);
        if i0 >= 0 && (i0 as u64) < self.buf_first {
            return Err(Error::Model(
                "internal: the resampler needs audio that is no longer kept".into(),
            ));
        }
        for c in 0..channels {
            self.padded.clear();
            for idx in i0..i1 {
                // Before 0 and past the end of the signal: silence.
                let v = if idx >= self.buf_first as i64 && (idx as u64) < final_end {
                    self.buf[c][(idx as u64 - self.buf_first) as usize]
                } else {
                    0.0
                };
                self.padded.push(v);
            }
            self.resampled[c].clear();
            r.run(
                &self.padded,
                i0,
                self.next_out,
                p_hi,
                &mut self.resampled[c],
            );
        }
        let n = (p_hi - self.next_out) as usize;
        self.interleaved.clear();
        for i in 0..n {
            for c in 0..channels {
                self.interleaved.push(self.resampled[c][i]);
            }
        }
        sink.write(&self.interleaved)?;
        self.next_out = p_hi;
        // Keep only what later outputs need.
        let keep_from = if p_hi < geo.n_src {
            (r.input_span(p_hi, p_hi + 1).0.max(0) as u64).max(self.buf_first)
        } else {
            final_end
        }
        .min(final_end);
        let drop_n = (keep_from - self.buf_first) as usize;
        for b in &mut self.buf {
            b.drain(..drop_n);
        }
        self.buf_first = keep_from;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeModel;

    fn geo(rate: u32, frames: u64, chunk: f32) -> Geometry {
        let o = EnhanceOptions {
            chunk_seconds: chunk,
            overlap_seconds: 0.5,
            crossfade_seconds: 0.1,
            ..EnhanceOptions::default()
        };
        Geometry::new(&o, &FakeModel::default(), rate, 1, frames)
    }

    #[test]
    fn chunks_cover_the_signal() {
        let g = geo(48_000, 48_000 * 5 + 17, 2.0);
        assert_eq!(g.chunks, 3);
        assert_eq!(g.bounds(2), (192_000, 240_017));
        assert_eq!(g.compute_range(0), (0, 96_000 + 4_800));
        assert_eq!(g.compute_range(1), (96_000 - 24_000, 192_000 + 4_800));
        assert_eq!(g.compute_range(2).1, 240_017);
    }

    #[test]
    fn resume_points_fall_on_chunk_starts_after_the_fade() {
        let g = geo(48_000, 48_000 * 7, 2.0);
        assert_eq!(g.resume_point(0).chunk, 0);
        assert_eq!(g.resume_point(96_000 + 4_799).chunk, 0);
        let s = g.resume_point(96_000 + 4_800);
        assert_eq!((s.chunk, s.final48, s.out_frame), (1, 100_800, 100_800));
        assert_eq!(g.resume_point(u64::MAX).chunk, 3);
        // At another rate the output frame is the first one that needs only kept audio.
        let g = geo(44_100, 44_100 * 7, 2.0);
        let s = g.resume_point(u64::MAX);
        assert_eq!(s.chunk, 3);
        assert!(s.out_frame > 0);
    }

    #[test]
    fn options_are_checked() {
        let bad = [
            EnhanceOptions {
                chunk_seconds: 0.0,
                ..EnhanceOptions::default()
            },
            EnhanceOptions {
                crossfade_seconds: 20.0,
                ..EnhanceOptions::default()
            },
            EnhanceOptions {
                overlap_seconds: f32::NAN,
                ..EnhanceOptions::default()
            },
            EnhanceOptions {
                atten_limit_db: -3.0,
                ..EnhanceOptions::default()
            },
        ];
        for o in bad {
            assert!(Enhancer::with_model(Arc::new(FakeModel::default()), o).is_err());
        }
    }
}
