//! Background job runner, progress reporting, cancellation, and atomic `EditList` integration
//! for all Phase 1 & Phase 2 Clean up tools (`norse-voiced` Wave 6 / `studio.rs`).

use crate::audio::{AudioBuf, validate_tracks};
use crate::breath::{BreathConfig, BreathGainEdit, BreathPlan, find_breaths_with_control};
use crate::clicks::{ClickConfig, ClickReport, find_clicks_with_control};
use crate::error::{CleanError, Result};
use crate::loudness::{
    LoudnessMeasurement, PlatformTarget, TargetEvaluation, evaluate_target,
    measure_loudness_with_control,
};
use crate::match_voice::{MatchVoiceConfig, MatchVoicePlan, analyze_match_voice_with_control};
use crate::plosive::{DEFAULT_POP_SOFTEN_DB, PopConfig, PopPlan, find_pops_with_control};
use crate::room_tone::{RoomTone, RoomToneProfile, silence_ops_with_room_tone};
use crate::silence::{
    SilenceConfig, SilenceReport, TightenPausesConfig, TightenPausesPlan,
    find_silences_tracks_with_control, find_silences_with_control,
    plan_tighten_pauses_tracks_with_control, plan_tighten_pauses_with_control,
};
use nv_record::edits::Op;
use nv_record::{Applied, Caller, CivilTime, EditList, Marker};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default minimum interval between consecutive progress callbacks.
pub const DEFAULT_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

static ACTIVE_CLEAN_JOBS: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently running Clean up worker threads.
///
/// Used by daemon idle-state verification tests (`active_clean_jobs() == 0` when idle).
pub fn active_clean_jobs() -> usize {
    ACTIVE_CLEAN_JOBS.load(Ordering::SeqCst)
}

/// Cheap, clonable cancellation flag shared between caller and Clean up worker thread.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// Creates a fresh, non-cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing shared atomic cancellation flag.
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }

    /// Accesses the underlying shared atomic flag.
    pub fn as_atomic(&self) -> &Arc<AtomicBool> {
        &self.0
    }

    /// Requests cancellation. The running job exits at the next chunk/pass boundary with
    /// [`CleanError::Cancelled`].
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Returns `true` once [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl From<Arc<AtomicBool>> for CancelToken {
    fn from(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
}

/// Identifies which Phase 1 or Phase 2 Clean up tool a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanTool {
    /// Phase 1: detect silent stretches (`silence::find_silences`).
    FindSilences,
    /// Phase 1: detect and shorten long pauses (`silence::plan_tighten_pauses`).
    TightenPauses,
    /// Phase 1: capture clean room tone (`room_tone::RoomTone`).
    CaptureRoomTone,
    /// Phase 1: fill silence gaps with room tone (`room_tone`).
    FillRoomTone,
    /// Phase 1: measure EBU R128 loudness, peak, RMS, and noise floor (`loudness::measure_loudness`).
    MeasureLoudness,
    /// Phase 1: evaluate loudness against a platform target (`loudness::evaluate_target`).
    CheckTarget,
    /// Phase 2: detect breath segments (`breath::find_breaths`).
    FindBreaths,
    /// Phase 2: detect and attenuate breaths (`breath`).
    ReduceBreaths,
    /// Phase 2: detect plosive bursts (`plosive::find_pops`).
    FindPops,
    /// Phase 2: detect and repair plosive bursts (`plosive`).
    FixPops,
    /// Phase 2: detect mouth clicks as timeline markers only (`clicks::find_clicks`, D17.29).
    FindClicks,
    /// Phase 2: spectral EQ and level matching against a reference take (`match_voice`).
    MatchVoice,
}

impl CleanTool {
    /// Human-readable display label for progress and UI status.
    pub fn label(self) -> &'static str {
        match self {
            Self::FindSilences => "Find silences",
            Self::TightenPauses => "Tighten pauses",
            Self::CaptureRoomTone => "Capture room tone",
            Self::FillRoomTone => "Fill room tone",
            Self::MeasureLoudness => "Measure loudness",
            Self::CheckTarget => "Check target",
            Self::FindBreaths => "Find breaths",
            Self::ReduceBreaths => "Reduce breaths",
            Self::FindPops => "Find pops",
            Self::FixPops => "Fix pops",
            Self::FindClicks => "Find clicks",
            Self::MatchVoice => "Match voice",
        }
    }

    /// Stable kebab-case identifier (`"tighten-pauses"`, `"reduce-breaths"`, etc.).
    pub fn id(self) -> &'static str {
        match self {
            Self::FindSilences => "find-silences",
            Self::TightenPauses => "tighten-pauses",
            Self::CaptureRoomTone => "capture-room-tone",
            Self::FillRoomTone => "fill-room-tone",
            Self::MeasureLoudness => "measure-loudness",
            Self::CheckTarget => "check-target",
            Self::FindBreaths => "find-breaths",
            Self::ReduceBreaths => "reduce-breaths",
            Self::FindPops => "find-pops",
            Self::FixPops => "fix-pops",
            Self::FindClicks => "find-clicks",
            Self::MatchVoice => "match-voice",
        }
    }

    /// Default undo-step label when edits produced by this tool are applied.
    pub fn default_undo_label(self) -> &'static str {
        self.label()
    }
}

/// Execution phase reported in [`CleanProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanStage {
    /// Loading audio or room tone from disk.
    Loading,
    /// Running offline DSP / acoustic analysis.
    Analyzing,
    /// Building candidate edits or corrective parameters.
    Planning,
    /// Rendering offline audio repairs or writing outputs.
    Applying,
    /// Job completed.
    Finishing,
}

/// Progress update emitted on the Clean up worker thread.
#[derive(Debug, Clone, PartialEq)]
pub struct CleanProgress {
    /// Tool being executed.
    pub tool: CleanTool,
    /// Current processing stage.
    pub stage: CleanStage,
    /// Overall completion fraction in `0.0..=1.0`, monotonically non-decreasing.
    pub fraction: f32,
    /// Human-readable status message for the current stage.
    pub message: String,
}

/// Rate-limited progress callback invoked from the Clean up worker thread.
pub type CleanProgressFn = Box<dyn FnMut(CleanProgress) + Send>;

/// Optional completion callback invoked on the worker thread right before it exits.
pub type CleanDoneFn = Box<dyn FnOnce(&Result<CleanJobOutcome>) + Send>;

/// Cancellation and rate-limited progress controller passed through Clean up stages.
pub struct CleanJobControl {
    tool: CleanTool,
    cancel: CancelToken,
    callback: Option<CleanProgressFn>,
    report_interval: Duration,
    last_sent: Option<Instant>,
    stage: CleanStage,
    message: String,
    window_base: f32,
    window_span: f32,
    base: f32,
    span: f32,
    last_fraction: f32,
}

impl CleanJobControl {
    /// Creates a headless controller with no callback and a private non-cancelled token.
    pub fn none() -> Self {
        Self::new(CancelToken::new(), None)
    }

    /// Creates a controller with a shared [`CancelToken`] and an optional progress callback.
    pub fn new(cancel: CancelToken, callback: Option<CleanProgressFn>) -> Self {
        Self {
            tool: CleanTool::FindSilences,
            cancel,
            callback,
            report_interval: DEFAULT_PROGRESS_INTERVAL,
            last_sent: None,
            stage: CleanStage::Loading,
            message: String::new(),
            window_base: 0.0,
            window_span: 1.0,
            base: 0.0,
            span: 1.0,
            last_fraction: 0.0,
        }
    }

    /// Overrides the minimum interval between consecutive progress callbacks.
    ///
    /// Pass [`Duration::ZERO`] to receive every checkpoint update without rate-limiting.
    pub fn with_report_interval(mut self, interval: Duration) -> Self {
        self.report_interval = interval;
        self
    }

    /// Accesses the cancel token attached to this controller.
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// Returns `true` if cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Returns `Err(CleanError::Cancelled)` when cancelled.
    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            Err(CleanError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(crate) fn set_tool(&mut self, tool: CleanTool) {
        self.tool = tool;
    }

    pub(crate) fn with_window<R>(
        &mut self,
        base: f32,
        span: f32,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let prev_base = self.window_base;
        let prev_span = self.window_span;
        let prev_stage_base = self.base;
        let prev_stage_span = self.span;
        self.window_base = prev_base + prev_span * base;
        self.window_span = prev_span * span;
        let res = f(self);
        self.window_base = prev_base;
        self.window_span = prev_span;
        self.base = prev_stage_base;
        self.span = prev_stage_span;
        res
    }

    pub(crate) fn stage(
        &mut self,
        stage: CleanStage,
        base: f32,
        span: f32,
        message: impl Into<String>,
    ) -> Result<()> {
        self.stage = stage;
        self.message = message.into();
        self.base = self.window_base + self.window_span * base;
        self.span = self.window_span * span;
        self.step(0.0)
    }

    pub(crate) fn step(&mut self, local: f32) -> Result<()> {
        self.check_cancelled()?;
        let raw = self.base + self.span * local.clamp(0.0, 1.0);
        let fraction = raw.clamp(0.0, 1.0).max(self.last_fraction);
        self.last_fraction = fraction;
        let due = self
            .last_sent
            .is_none_or(|t| t.elapsed() >= self.report_interval);
        if due && let Some(cb) = self.callback.as_mut() {
            cb(CleanProgress {
                tool: self.tool,
                stage: self.stage,
                fraction,
                message: self.message.clone(),
            });
            self.last_sent = Some(Instant::now());
        }
        Ok(())
    }

    pub(crate) fn done(&mut self) {
        self.last_fraction = 1.0;
        if let Some(cb) = self.callback.as_mut() {
            cb(CleanProgress {
                tool: self.tool,
                stage: CleanStage::Finishing,
                fraction: 1.0,
                message: format!("{} complete", self.tool.label()),
            });
            self.last_sent = Some(Instant::now());
        }
    }
}

/// Audio input accepted by Clean up jobs.
#[derive(Debug, Clone)]
pub enum CleanAudioInput {
    /// Pre-loaded interleaved `f32` audio buffer.
    Buffer(AudioBuf),
    /// Path to a WAV/RF64 file loaded inside the worker thread.
    Wav(PathBuf),
    /// Equal-length mono tracks (used natively by multi-track silence/pause tools;
    /// averaged to mono for single-buffer tools).
    Tracks {
        /// Per-track mono sample vectors of equal length.
        tracks: Vec<Vec<f32>>,
        /// Common sample rate in Hz.
        sample_rate: u32,
    },
}

impl CleanAudioInput {
    /// Wraps an in-memory [`AudioBuf`].
    pub fn buffer(buf: AudioBuf) -> Self {
        Self::Buffer(buf)
    }

    /// References a WAV/RF64 file on disk.
    pub fn wav(path: impl Into<PathBuf>) -> Self {
        Self::Wav(path.into())
    }

    /// Wraps equal-length mono tracks.
    pub fn tracks(tracks: Vec<Vec<f32>>, sample_rate: u32) -> Self {
        Self::Tracks {
            tracks,
            sample_rate,
        }
    }
}

/// Room tone source accepted by [`CleanJob::FillRoomTone`].
#[derive(Debug, Clone)]
pub enum RoomToneInput {
    /// Previously captured [`RoomTone`].
    Captured(RoomTone),
    /// Path to a saved room tone WAV file (`room-tone.wav`).
    Wav(PathBuf),
    /// Automatically capture `duration_s` seconds of quiet room tone from `source`.
    CaptureFrom {
        /// Audio recording to capture from.
        source: CleanAudioInput,
        /// Duration to capture in seconds.
        duration_s: f64,
    },
}

/// Specification of a single offline Phase 1 or Phase 2 Clean up job.
#[derive(Debug, Clone)]
pub enum CleanJob {
    /// Phase 1: detect silent stretches.
    FindSilences {
        /// Audio input.
        input: CleanAudioInput,
        /// Silence detector configuration.
        config: SilenceConfig,
    },
    /// Phase 1: plan pause tightening and optionally emit [`Op::Cut`] operations.
    TightenPauses {
        /// Audio input.
        input: CleanAudioInput,
        /// Pause tightening configuration.
        config: TightenPausesConfig,
        /// When `true`, returns the plan without populating `edit_ops`.
        preview: bool,
    },
    /// Phase 1: capture clean room tone from a dedicated recording or quietest take segment.
    CaptureRoomTone {
        /// Audio input.
        input: CleanAudioInput,
        /// Desired capture duration in seconds (ignored when `from_dedicated_recording` is `true`).
        duration_s: f64,
        /// `true` when `input` (or `range`) is already a dedicated room tone recording.
        from_dedicated_recording: bool,
        /// Optional `[from, to)` frame subrange inside `input`.
        range: Option<(u64, u64)>,
        /// Optional path to write the captured room tone WAV atomically on the worker thread.
        save_to: Option<PathBuf>,
    },
    /// Phase 1: generate non-destructive room-tone [`Op::Silence`] operations and optionally
    /// render crossfaded audio preview/output.
    FillRoomTone {
        /// Target track name for [`Op::Silence`].
        track: String,
        /// Frame intervals `[from, to)` to fill with room tone.
        ranges: Vec<(u64, u64)>,
        /// Optional room tone source (required when `audio` is `Some` and `preview` is `false`).
        room_tone: Option<RoomToneInput>,
        /// Optional audio buffer to render crossfaded room tone fill into.
        audio: Option<CleanAudioInput>,
        /// Crossfade duration in milliseconds (`DEFAULT_CROSSFADE_MS`).
        crossfade_ms: f64,
        /// Deterministic loop-offset seed.
        seed: u64,
        /// When `true`, returns profile/plan without emitting `edit_ops` or rendering audio.
        preview: bool,
    },
    /// Phase 1: measure EBU R128 loudness, peak, RMS, and noise floor.
    MeasureLoudness {
        /// Audio input.
        input: CleanAudioInput,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
    },
    /// Phase 1: measure loudness and evaluate against a [`PlatformTarget`].
    CheckTarget {
        /// Audio input.
        input: CleanAudioInput,
        /// Platform loudness specification.
        target: PlatformTarget,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
    },
    /// Phase 2: detect breath candidates without modifying audio.
    FindBreaths {
        /// Audio input.
        input: CleanAudioInput,
        /// Breath detection configuration.
        config: BreathConfig,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
    },
    /// Phase 2: detect breaths, produce [`BreathGainEdit`] items, and optionally render attenuated audio.
    ReduceBreaths {
        /// Audio input.
        input: CleanAudioInput,
        /// Breath detection and attenuation configuration.
        config: BreathConfig,
        /// Optional target track name for generated [`BreathGainEdit`] items.
        track: Option<String>,
        /// Candidate IDs (`"b1"`, ...) to keep untouched.
        skip_ids: Vec<String>,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
        /// When `true`, returns the plan and gain edits without rendering modified audio.
        preview: bool,
    },
    /// Phase 2: detect plosive bursts without modifying audio.
    FindPops {
        /// Audio input.
        input: CleanAudioInput,
        /// Plosive detection configuration.
        config: PopConfig,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
    },
    /// Phase 2: detect plosives and optionally render localized zero-phase high-pass repairs.
    FixPops {
        /// Audio input.
        input: CleanAudioInput,
        /// Plosive detection and repair configuration.
        config: PopConfig,
        /// Optional subset of candidate IDs (`"p1"`, ...) to repair; `None` repairs all detected pops.
        only_ids: Option<Vec<String>>,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
        /// When `true`, returns the plan without rendering repaired audio.
        preview: bool,
    },
    /// Phase 2: detect mouth clicks strictly as timeline markers (D17.29).
    FindClicks {
        /// Audio input.
        input: CleanAudioInput,
        /// Mouth-click detection configuration.
        config: ClickConfig,
        /// Optional `[from, to)` frame subrange.
        range: Option<(u64, u64)>,
    },
    /// Phase 2: analyze spectral difference against `reference` and optionally render matched `target`.
    MatchVoice {
        /// Reference audio input.
        reference: CleanAudioInput,
        /// Target audio input to match toward `reference`.
        target: CleanAudioInput,
        /// Spectral matching configuration.
        config: MatchVoiceConfig,
        /// When `true`, returns [`MatchVoicePlan`] without rendering matched audio.
        preview: bool,
    },
}

impl CleanJob {
    /// Returns the [`CleanTool`] executed by this job.
    pub fn tool(&self) -> CleanTool {
        match self {
            Self::FindSilences { .. } => CleanTool::FindSilences,
            Self::TightenPauses { .. } => CleanTool::TightenPauses,
            Self::CaptureRoomTone { .. } => CleanTool::CaptureRoomTone,
            Self::FillRoomTone { .. } => CleanTool::FillRoomTone,
            Self::MeasureLoudness { .. } => CleanTool::MeasureLoudness,
            Self::CheckTarget { .. } => CleanTool::CheckTarget,
            Self::FindBreaths { .. } => CleanTool::FindBreaths,
            Self::ReduceBreaths { .. } => CleanTool::ReduceBreaths,
            Self::FindPops { .. } => CleanTool::FindPops,
            Self::FixPops { .. } => CleanTool::FixPops,
            Self::FindClicks { .. } => CleanTool::FindClicks,
            Self::MatchVoice { .. } => CleanTool::MatchVoice,
        }
    }
}

/// Tool-specific structured output returned inside [`CleanJobOutcome`].
#[derive(Debug, Clone, PartialEq)]
pub enum CleanOutcomeData {
    /// Output of [`CleanJob::FindSilences`].
    Silences(SilenceReport),
    /// Output of [`CleanJob::TightenPauses`].
    TightenPauses(TightenPausesPlan),
    /// Output of [`CleanJob::CaptureRoomTone`].
    CaptureRoomTone(RoomTone),
    /// Output of [`CleanJob::FillRoomTone`].
    FillRoomTone {
        /// Number of non-empty silence fill ranges planned.
        ops_count: usize,
        /// Profile of the room tone used, if supplied.
        room_tone: Option<RoomToneProfile>,
        /// Rendered interleaved audio buffer when `audio` was provided and `preview == false`.
        rendered: Option<AudioBuf>,
    },
    /// Output of [`CleanJob::MeasureLoudness`].
    Loudness(LoudnessMeasurement),
    /// Output of [`CleanJob::CheckTarget`].
    TargetCheck(TargetEvaluation),
    /// Output of [`CleanJob::FindBreaths`].
    Breaths(BreathPlan),
    /// Output of [`CleanJob::ReduceBreaths`].
    ReduceBreaths {
        /// Breath detection and attenuation plan.
        plan: BreathPlan,
        /// Non-destructive `[[gain]]` descriptors for active breaths.
        gain_edits: Vec<BreathGainEdit>,
        /// Attenuated audio buffer when `preview == false`.
        rendered: Option<AudioBuf>,
    },
    /// Output of [`CleanJob::FindPops`].
    Pops(PopPlan),
    /// Output of [`CleanJob::FixPops`].
    FixPops {
        /// Plosive detection and repair plan.
        plan: PopPlan,
        /// Repaired audio buffer when `preview == false`.
        rendered: Option<AudioBuf>,
    },
    /// Output of [`CleanJob::FindClicks`].
    Clicks(ClickReport),
    /// Output of [`CleanJob::MatchVoice`].
    MatchVoice {
        /// Spectral matching analysis and `VoiceEqParams` proposal.
        plan: MatchVoicePlan,
        /// Spectrally matched target audio buffer when `preview == false`.
        rendered: Option<AudioBuf>,
    },
}

/// Structured result of running any [`CleanJob`], including ready-to-apply `nv-record` edit
/// operations and undo metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct CleanJobOutcome {
    /// Tool that produced this outcome.
    pub tool: CleanTool,
    /// Structured tool output.
    pub data: CleanOutcomeData,
    /// Ready-to-apply non-destructive edit-list operations (`Op::Cut`, `Op::Silence`, ...),
    /// applied together as **one** undoable history step via [`Self::apply_to_edit_list`].
    pub edit_ops: Vec<Op>,
    /// Undo-step label for mutating jobs (e.g. `"Tighten pauses"`, `"Fill room tone"`,
    /// `"Reduce breaths"`).
    pub undo_label: Option<String>,
    /// Timeline marker suggestions (e.g. mouth clicks from `FindClicks`, D17.29).
    pub markers: Vec<Marker>,
}

impl CleanJobOutcome {
    /// Returns `true` when `edit_ops` contains at least one [`Op`] to apply to an [`EditList`].
    pub fn has_edit_ops(&self) -> bool {
        !self.edit_ops.is_empty()
    }

    /// Applies [`Self::edit_ops`] into `edits` atomically as **one** undoable step
    /// (`EditList::apply`), checking `expect_version`.
    ///
    /// Returns `Ok(None)` when [`Self::edit_ops`] is empty (after still validating
    /// `expect_version` if `Some`).
    pub fn apply_to_edit_list(
        &self,
        edits: &mut EditList,
        by: Caller,
        expect_version: Option<u64>,
        now: CivilTime,
    ) -> nv_record::Result<Option<Applied>> {
        if let Some(expected) = expect_version
            && expected != edits.version()
        {
            return Err(nv_record::Error::VersionMismatch {
                expected,
                actual: edits.version(),
            });
        }
        if self.edit_ops.is_empty() {
            return Ok(None);
        }
        let label = self
            .undo_label
            .as_deref()
            .unwrap_or_else(|| self.tool.default_undo_label());
        edits
            .apply_with_tool(
                by,
                label,
                Some(self.tool.id()),
                &self.edit_ops,
                expect_version,
                now,
            )
            .map(Some)
    }
}

struct ActiveJobGuard;

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        ACTIVE_CLEAN_JOBS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Handle to a running Clean up worker thread.
///
/// The worker thread exits immediately when finished or cancelled. Dropping this handle cancels
/// an unfinished job and joins the worker thread so no orphan threads remain at idle.
pub struct CleanJobHandle {
    cancel: CancelToken,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<CleanJobOutcome>>>,
}

impl CleanJobHandle {
    /// Returns the cancellation token for this job.
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// Requests cooperative cancellation at the next chunk/pass boundary.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Returns `true` once the worker thread has finished its work (completed, failed, or cancelled).
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Non-blocking join: returns `Some(outcome)` if the worker has finished, `None` otherwise.
    pub fn try_join(&mut self) -> Option<Result<CleanJobOutcome>> {
        if !self.is_finished() {
            return None;
        }
        self.thread.take().map(join_thread)
    }

    /// Blocks until the worker thread finishes and returns its outcome.
    pub fn join(mut self) -> Result<CleanJobOutcome> {
        match self.thread.take() {
            Some(jh) => join_thread(jh),
            None => Err(CleanError::Cancelled),
        }
    }

    /// Requests cancellation and waits for the worker thread to exit.
    pub fn cancel_and_join(self) -> Result<CleanJobOutcome> {
        self.cancel.cancel();
        self.join()
    }
}

impl Drop for CleanJobHandle {
    fn drop(&mut self) {
        if let Some(jh) = self.thread.take() {
            if !self.finished.load(Ordering::Acquire) {
                self.cancel.cancel();
            }
            let _ = jh.join();
        }
    }
}

fn join_thread(jh: JoinHandle<Result<CleanJobOutcome>>) -> Result<CleanJobOutcome> {
    match jh.join() {
        Ok(res) => res,
        Err(_) => Err(CleanError::InvalidInput(
            "clean-up worker thread panicked".into(),
        )),
    }
}

/// Spawns a cancellable OS worker thread executing `job` with [`DEFAULT_PROGRESS_INTERVAL`].
pub fn spawn_clean_job(
    job: CleanJob,
    cancel: CancelToken,
    on_progress: Option<CleanProgressFn>,
) -> Result<CleanJobHandle> {
    spawn_clean_job_with_done(job, cancel, on_progress, DEFAULT_PROGRESS_INTERVAL, None)
}

/// Spawns a cancellable OS worker thread executing `job` with a custom progress report interval.
pub fn spawn_clean_job_with_interval(
    job: CleanJob,
    cancel: CancelToken,
    on_progress: Option<CleanProgressFn>,
    report_interval: Duration,
) -> Result<CleanJobHandle> {
    spawn_clean_job_with_done(job, cancel, on_progress, report_interval, None)
}

/// Spawns a cancellable OS worker thread executing `job` with custom progress interval and an
/// optional completion callback invoked on the worker thread right before exit.
pub fn spawn_clean_job_with_done(
    job: CleanJob,
    cancel: CancelToken,
    on_progress: Option<CleanProgressFn>,
    report_interval: Duration,
    on_done: Option<CleanDoneFn>,
) -> Result<CleanJobHandle> {
    let finished = Arc::new(AtomicBool::new(false));
    let finished_thread = Arc::clone(&finished);
    let cancel_thread = cancel.clone();
    let tool = job.tool();

    ACTIVE_CLEAN_JOBS.fetch_add(1, Ordering::SeqCst);
    let spawn_res = thread::Builder::new()
        .name(format!("nv-clean-{}", tool.label().replace(' ', "-")))
        .spawn(move || {
            let _guard = ActiveJobGuard;
            let mut ctl = CleanJobControl::new(cancel_thread, on_progress)
                .with_report_interval(report_interval);
            let res = run_clean_job(&job, &mut ctl);
            finished_thread.store(true, Ordering::Release);
            if let Some(done_cb) = on_done {
                done_cb(&res);
            }
            res
        });

    match spawn_res {
        Ok(jh) => Ok(CleanJobHandle {
            cancel,
            finished,
            thread: Some(jh),
        }),
        Err(err) => {
            ACTIVE_CLEAN_JOBS.fetch_sub(1, Ordering::SeqCst);
            Err(CleanError::Io(err))
        }
    }
}

/// Executes a [`CleanJob`] synchronously on the calling thread using `control` for progress and
/// cancellation.
pub fn run_clean_job(job: &CleanJob, control: &mut CleanJobControl) -> Result<CleanJobOutcome> {
    let tool = job.tool();
    control.set_tool(tool);
    control.check_cancelled()?;

    let outcome = match job {
        CleanJob::FindSilences { input, config } => run_find_silences(input, config, control)?,
        CleanJob::TightenPauses {
            input,
            config,
            preview,
        } => run_tighten_pauses(input, config, *preview, control)?,
        CleanJob::CaptureRoomTone {
            input,
            duration_s,
            from_dedicated_recording,
            range,
            save_to,
        } => run_capture_room_tone(
            input,
            *duration_s,
            *from_dedicated_recording,
            *range,
            save_to.as_deref(),
            control,
        )?,
        CleanJob::FillRoomTone {
            track,
            ranges,
            room_tone,
            audio,
            crossfade_ms,
            seed,
            preview,
        } => run_fill_room_tone(
            track,
            ranges,
            room_tone.as_ref(),
            audio.as_ref(),
            *crossfade_ms,
            *seed,
            *preview,
            control,
        )?,
        CleanJob::MeasureLoudness { input, range } => run_measure_loudness(input, *range, control)?,
        CleanJob::CheckTarget {
            input,
            target,
            range,
        } => run_check_target(input, *target, *range, control)?,
        CleanJob::FindBreaths {
            input,
            config,
            range,
        } => run_find_breaths(input, config, *range, control)?,
        CleanJob::ReduceBreaths {
            input,
            config,
            track,
            skip_ids,
            range,
            preview,
        } => run_reduce_breaths(
            input,
            config,
            track.as_deref(),
            skip_ids,
            *range,
            *preview,
            control,
        )?,
        CleanJob::FindPops {
            input,
            config,
            range,
        } => run_find_pops(input, config, *range, control)?,
        CleanJob::FixPops {
            input,
            config,
            only_ids,
            range,
            preview,
        } => run_fix_pops(
            input,
            config,
            only_ids.as_deref(),
            *range,
            *preview,
            control,
        )?,
        CleanJob::FindClicks {
            input,
            config,
            range,
        } => run_find_clicks(input, config, *range, control)?,
        CleanJob::MatchVoice {
            reference,
            target,
            config,
            preview,
        } => run_match_voice(reference, target, config, *preview, control)?,
    };

    control.check_cancelled()?;
    control.done();
    Ok(outcome)
}

fn load_audio_buf(input: &CleanAudioInput, ctl: &mut CleanJobControl) -> Result<(AudioBuf, bool)> {
    ctl.check_cancelled()?;
    match input {
        CleanAudioInput::Buffer(buf) => Ok((buf.clone(), false)),
        CleanAudioInput::Wav(path) => {
            ctl.stage(CleanStage::Loading, 0.0, 0.08, "Loading WAV audio")?;
            let buf = AudioBuf::read_wav(path)?;
            ctl.check_cancelled()?;
            Ok((buf, true))
        }
        CleanAudioInput::Tracks {
            tracks,
            sample_rate,
        } => {
            let refs: Vec<&[f32]> = tracks.iter().map(Vec::as_slice).collect();
            let frames = validate_tracks(&refs, *sample_rate)?;
            let mut mono = vec![0.0f32; frames];
            let inv = 1.0 / refs.len() as f32;
            for (i, dst) in mono.iter_mut().enumerate() {
                let mut sum = 0.0f32;
                for t in &refs {
                    sum += t[i];
                }
                *dst = sum * inv;
            }
            Ok((AudioBuf::mono(*sample_rate, mono)?, false))
        }
    }
}

fn slice_audio_range(buf: &AudioBuf, range: Option<(u64, u64)>) -> Result<(u64, &[f32])> {
    let total = buf.frames() as u64;
    match range {
        None => Ok((0, &buf.samples)),
        Some((from, to)) => {
            if from > to || to > total {
                return Err(CleanError::InvalidInput(format!(
                    "frame range [{from}, {to}) out of bounds for {total} frames"
                )));
            }
            let ch = buf.channels as usize;
            Ok((from, &buf.samples[from as usize * ch..to as usize * ch]))
        }
    }
}

fn run_find_silences(
    input: &CleanAudioInput,
    config: &SilenceConfig,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let report = match input {
        CleanAudioInput::Tracks {
            tracks,
            sample_rate,
        } => {
            let refs: Vec<&[f32]> = tracks.iter().map(Vec::as_slice).collect();
            find_silences_tracks_with_control(&refs, *sample_rate, config, ctl)?
        }
        _ => {
            let (buf, loaded) = load_audio_buf(input, ctl)?;
            let (base, span) = if loaded { (0.08, 0.92) } else { (0.0, 1.0) };
            ctl.with_window(base, span, |c| {
                find_silences_with_control(&buf.samples, buf.channels, buf.sample_rate, config, c)
            })?
        }
    };
    Ok(CleanJobOutcome {
        tool: CleanTool::FindSilences,
        data: CleanOutcomeData::Silences(report),
        edit_ops: Vec::new(),
        undo_label: None,
        markers: Vec::new(),
    })
}

fn run_tighten_pauses(
    input: &CleanAudioInput,
    config: &TightenPausesConfig,
    preview: bool,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let plan = match input {
        CleanAudioInput::Tracks {
            tracks,
            sample_rate,
        } => {
            let refs: Vec<&[f32]> = tracks.iter().map(Vec::as_slice).collect();
            plan_tighten_pauses_tracks_with_control(&refs, *sample_rate, config, ctl)?
        }
        _ => {
            let (buf, loaded) = load_audio_buf(input, ctl)?;
            let (base, span) = if loaded { (0.08, 0.92) } else { (0.0, 1.0) };
            ctl.with_window(base, span, |c| {
                plan_tighten_pauses_with_control(
                    &buf.samples,
                    buf.channels,
                    buf.sample_rate,
                    config,
                    c,
                )
            })?
        }
    };
    let edit_ops = if preview { Vec::new() } else { plan.ops() };
    let undo_label = (!edit_ops.is_empty()).then(|| CleanTool::TightenPauses.label().to_string());
    Ok(CleanJobOutcome {
        tool: CleanTool::TightenPauses,
        data: CleanOutcomeData::TightenPauses(plan),
        edit_ops,
        undo_label,
        markers: Vec::new(),
    })
}

fn run_capture_room_tone(
    input: &CleanAudioInput,
    duration_s: f64,
    from_dedicated_recording: bool,
    range: Option<(u64, u64)>,
    save_to: Option<&std::path::Path>,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (buf, loaded) = load_audio_buf(input, ctl)?;
    let (offset, slice) = slice_audio_range(&buf, range)?;
    let base = if loaded { 0.08 } else { 0.0 };
    let work_span = if save_to.is_some() {
        0.85 - base
    } else {
        1.0 - base
    };

    let mut rt = if from_dedicated_recording {
        ctl.stage(
            CleanStage::Analyzing,
            base,
            work_span,
            "Profiling room tone recording",
        )?;
        let mut r = RoomTone::from_recording(slice.to_vec(), buf.channels, buf.sample_rate)?;
        if range.is_some() {
            let frames = slice.len() as u64 / u64::from(buf.channels);
            r.source_range = Some((offset, offset + frames));
        }
        r
    } else {
        let mut r = ctl.with_window(base, work_span, |c| {
            RoomTone::capture_from_take_with_control(
                slice,
                buf.channels,
                buf.sample_rate,
                duration_s,
                c,
            )
        })?;
        if let Some((a, b)) = r.source_range {
            r.source_range = Some((a + offset, b + offset));
        }
        r
    };

    if let Some(path) = save_to {
        ctl.stage(CleanStage::Applying, 0.85, 0.15, "Saving room tone WAV")?;
        rt.save_wav(path)?;
    }

    // Touch `rt` mutably only if needed later; keep compiler clean.
    let _ = &mut rt;

    Ok(CleanJobOutcome {
        tool: CleanTool::CaptureRoomTone,
        data: CleanOutcomeData::CaptureRoomTone(rt),
        edit_ops: Vec::new(),
        undo_label: None,
        markers: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_fill_room_tone(
    track: &str,
    ranges: &[(u64, u64)],
    room_tone_input: Option<&RoomToneInput>,
    audio_input: Option<&CleanAudioInput>,
    crossfade_ms: f64,
    seed: u64,
    preview: bool,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    if track.trim().is_empty() {
        return Err(CleanError::InvalidInput(
            "track name must be non-empty".into(),
        ));
    }

    let mut loaded_rt: Option<RoomTone> = None;
    if let Some(rt_in) = room_tone_input {
        ctl.stage(CleanStage::Loading, 0.0, 0.25, "Preparing room tone")?;
        loaded_rt = Some(match rt_in {
            RoomToneInput::Captured(rt) => rt.clone(),
            RoomToneInput::Wav(path) => RoomTone::load_wav(path)?,
            RoomToneInput::CaptureFrom { source, duration_s } => {
                let (buf, _) = load_audio_buf(source, ctl)?;
                ctl.with_window(0.05, 0.20, |c| {
                    RoomTone::capture_from_take_with_control(
                        &buf.samples,
                        buf.channels,
                        buf.sample_rate,
                        *duration_s,
                        c,
                    )
                })?
            }
        });
    }

    ctl.stage(
        CleanStage::Planning,
        0.25,
        0.15,
        "Planning room tone silence ops",
    )?;
    let edit_ops = if preview {
        Vec::new()
    } else {
        silence_ops_with_room_tone(track, ranges)
    };
    let ops_count = ranges.iter().filter(|&&(a, b)| a < b).count();
    let undo_label = (!edit_ops.is_empty()).then(|| CleanTool::FillRoomTone.label().to_string());

    let rendered = if !preview && let Some(audio_in) = audio_input {
        let rt = loaded_rt.as_ref().ok_or_else(|| {
            CleanError::InvalidInput(
                "room_tone must be provided when rendering FillRoomTone audio".into(),
            )
        })?;
        let (mut buf, _) = load_audio_buf(audio_in, ctl)?;
        ctl.stage(
            CleanStage::Applying,
            0.40,
            0.60,
            "Rendering crossfaded room tone fill",
        )?;
        ctl.with_window(0.40, 0.60, |c| {
            rt.fill_gaps_in_place_with_control(
                &mut buf.samples,
                buf.channels,
                buf.sample_rate,
                ranges,
                crossfade_ms,
                seed,
                c,
            )
        })?;
        Some(buf)
    } else {
        None
    };

    Ok(CleanJobOutcome {
        tool: CleanTool::FillRoomTone,
        data: CleanOutcomeData::FillRoomTone {
            ops_count,
            room_tone: loaded_rt.map(|rt| rt.profile),
            rendered,
        },
        edit_ops,
        undo_label,
        markers: Vec::new(),
    })
}

fn run_measure_loudness(
    input: &CleanAudioInput,
    range: Option<(u64, u64)>,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (buf, loaded) = load_audio_buf(input, ctl)?;
    let (_offset, slice) = slice_audio_range(&buf, range)?;
    let (base, span) = if loaded { (0.08, 0.92) } else { (0.0, 1.0) };
    let m = ctl.with_window(base, span, |c| {
        measure_loudness_with_control(slice, buf.channels, buf.sample_rate, c)
    })?;
    Ok(CleanJobOutcome {
        tool: CleanTool::MeasureLoudness,
        data: CleanOutcomeData::Loudness(m),
        edit_ops: Vec::new(),
        undo_label: None,
        markers: Vec::new(),
    })
}

fn run_check_target(
    input: &CleanAudioInput,
    target: PlatformTarget,
    range: Option<(u64, u64)>,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (buf, loaded) = load_audio_buf(input, ctl)?;
    let (_offset, slice) = slice_audio_range(&buf, range)?;
    let (base, span) = if loaded { (0.08, 0.87) } else { (0.0, 0.95) };
    let m = ctl.with_window(base, span, |c| {
        measure_loudness_with_control(slice, buf.channels, buf.sample_rate, c)
    })?;
    ctl.stage(
        CleanStage::Planning,
        0.95,
        0.05,
        "Evaluating platform target",
    )?;
    let eval = evaluate_target(&m, target);
    Ok(CleanJobOutcome {
        tool: CleanTool::CheckTarget,
        data: CleanOutcomeData::TargetCheck(eval),
        edit_ops: Vec::new(),
        undo_label: None,
        markers: Vec::new(),
    })
}

fn run_find_breaths(
    input: &CleanAudioInput,
    config: &BreathConfig,
    range: Option<(u64, u64)>,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (buf, loaded) = load_audio_buf(input, ctl)?;
    let (offset, slice) = slice_audio_range(&buf, range)?;
    let (base, span) = if loaded { (0.08, 0.92) } else { (0.0, 1.0) };
    let mut plan = ctl.with_window(base, span, |c| {
        find_breaths_with_control(slice, buf.channels, buf.sample_rate, config, c)
    })?;
    if offset > 0 {
        for b in &mut plan.breaths {
            b.from += offset;
            b.to += offset;
        }
    }
    Ok(CleanJobOutcome {
        tool: CleanTool::FindBreaths,
        data: CleanOutcomeData::Breaths(plan),
        edit_ops: Vec::new(),
        undo_label: None,
        markers: Vec::new(),
    })
}

fn run_reduce_breaths(
    input: &CleanAudioInput,
    config: &BreathConfig,
    track: Option<&str>,
    skip_ids: &[String],
    range: Option<(u64, u64)>,
    preview: bool,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (mut buf, loaded) = load_audio_buf(input, ctl)?;
    let (offset, slice) = slice_audio_range(&buf, range)?;
    let base = if loaded { 0.08 } else { 0.0 };
    let detect_span = if preview { 1.0 - base } else { 0.72 - base };

    let mut plan = ctl.with_window(base, detect_span, |c| {
        find_breaths_with_control(slice, buf.channels, buf.sample_rate, config, c)
    })?;
    if offset > 0 {
        for b in &mut plan.breaths {
            b.from += offset;
            b.to += offset;
        }
    }
    for id in skip_ids {
        plan.set_skipped(id, true);
    }
    let gain_edits = plan.gain_edits(track);

    let rendered = if !preview {
        ctl.stage(CleanStage::Applying, 0.72, 0.28, "Attenuating breaths")?;
        ctl.with_window(0.72, 0.28, |c| {
            plan.apply_interleaved_with_control(&mut buf.samples, buf.channels, c)
        })?;
        Some(buf)
    } else {
        None
    };

    // The edit list gets one level change per breath (F1): that is what playback and export use.
    // `rendered` is the same reduction applied to the loaded buffer, for callers that want audio.
    let edit_ops = if preview {
        Vec::new()
    } else {
        plan.gain_ops(track)
    };
    let undo_label = (!edit_ops.is_empty()).then(|| CleanTool::ReduceBreaths.label().to_string());

    Ok(CleanJobOutcome {
        tool: CleanTool::ReduceBreaths,
        data: CleanOutcomeData::ReduceBreaths {
            plan,
            gain_edits,
            rendered,
        },
        edit_ops,
        undo_label,
        markers: Vec::new(),
    })
}

fn run_find_pops(
    input: &CleanAudioInput,
    config: &PopConfig,
    range: Option<(u64, u64)>,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (buf, loaded) = load_audio_buf(input, ctl)?;
    let (offset, slice) = slice_audio_range(&buf, range)?;
    let (base, span) = if loaded { (0.08, 0.92) } else { (0.0, 1.0) };
    let mut plan = ctl.with_window(base, span, |c| {
        find_pops_with_control(slice, buf.channels, buf.sample_rate, config, c)
    })?;
    if offset > 0 {
        for p in &mut plan.pops {
            p.from += offset;
            p.to += offset;
            p.peak_frame += offset;
        }
    }
    Ok(CleanJobOutcome {
        tool: CleanTool::FindPops,
        data: CleanOutcomeData::Pops(plan),
        edit_ops: Vec::new(),
        undo_label: None,
        markers: Vec::new(),
    })
}

fn run_fix_pops(
    input: &CleanAudioInput,
    config: &PopConfig,
    only_ids: Option<&[String]>,
    range: Option<(u64, u64)>,
    preview: bool,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (mut buf, loaded) = load_audio_buf(input, ctl)?;
    let (offset, slice) = slice_audio_range(&buf, range)?;
    let base = if loaded { 0.08 } else { 0.0 };
    let detect_span = if preview { 1.0 - base } else { 0.72 - base };

    let mut plan = ctl.with_window(base, detect_span, |c| {
        find_pops_with_control(slice, buf.channels, buf.sample_rate, config, c)
    })?;
    if offset > 0 {
        for p in &mut plan.pops {
            p.from += offset;
            p.to += offset;
            p.peak_frame += offset;
        }
    }
    if let Some(ids) = only_ids {
        for pop in &mut plan.pops {
            if !ids.iter().any(|id| id == &pop.id) {
                pop.skipped = true;
            }
        }
    }

    let rendered = if !preview {
        ctl.stage(CleanStage::Applying, 0.72, 0.28, "Repairing plosives")?;
        ctl.with_window(0.72, 0.28, |c| {
            plan.apply_interleaved_with_control(&mut buf.samples, buf.channels, c)
        })?;
        Some(buf)
    } else {
        None
    };

    // The edit list gets one level dip per pop (F1). `rendered` is the high-pass repair of the
    // loaded buffer, for callers that want audio; the take itself is never rewritten.
    let edit_ops = if preview {
        Vec::new()
    } else {
        plan.gain_ops(None, DEFAULT_POP_SOFTEN_DB)
    };
    let undo_label = (!edit_ops.is_empty()).then(|| CleanTool::FixPops.label().to_string());

    Ok(CleanJobOutcome {
        tool: CleanTool::FixPops,
        data: CleanOutcomeData::FixPops { plan, rendered },
        edit_ops,
        undo_label,
        markers: Vec::new(),
    })
}

fn run_find_clicks(
    input: &CleanAudioInput,
    config: &ClickConfig,
    range: Option<(u64, u64)>,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (buf, loaded) = load_audio_buf(input, ctl)?;
    let (offset, slice) = slice_audio_range(&buf, range)?;
    let (base, span) = if loaded { (0.08, 0.92) } else { (0.0, 1.0) };
    let mut report = ctl.with_window(base, span, |c| {
        find_clicks_with_control(slice, buf.channels, buf.sample_rate, config, c)
    })?;
    if offset > 0 {
        for click in &mut report.clicks {
            click.frame += offset;
            click.from += offset;
            click.to += offset;
            click.time_s = click.frame as f64 / f64::from(buf.sample_rate);
        }
    }
    let markers = report.markers();
    Ok(CleanJobOutcome {
        tool: CleanTool::FindClicks,
        data: CleanOutcomeData::Clicks(report),
        edit_ops: Vec::new(),
        undo_label: None,
        markers,
    })
}

fn run_match_voice(
    reference: &CleanAudioInput,
    target: &CleanAudioInput,
    config: &MatchVoiceConfig,
    preview: bool,
    ctl: &mut CleanJobControl,
) -> Result<CleanJobOutcome> {
    let (ref_buf, ref_loaded) = load_audio_buf(reference, ctl)?;
    let (mut tgt_buf, tgt_loaded) = load_audio_buf(target, ctl)?;
    if ref_buf.sample_rate != tgt_buf.sample_rate {
        return Err(CleanError::InvalidInput(format!(
            "sample rate mismatch: reference is {} Hz, target is {} Hz",
            ref_buf.sample_rate, tgt_buf.sample_rate
        )));
    }
    let base = if ref_loaded || tgt_loaded { 0.08 } else { 0.0 };
    let analyze_span = if preview { 1.0 - base } else { 0.72 - base };

    let plan = ctl.with_window(base, analyze_span, |c| {
        analyze_match_voice_with_control(
            &ref_buf.samples,
            ref_buf.channels,
            &tgt_buf.samples,
            tgt_buf.channels,
            ref_buf.sample_rate,
            config,
            c,
        )
    })?;

    let rendered = if !preview {
        ctl.stage(
            CleanStage::Applying,
            0.72,
            0.28,
            "Applying spectral voice match",
        )?;
        ctl.with_window(0.72, 0.28, |c| {
            plan.apply_spectral_match_with_control(
                &mut tgt_buf.samples,
                tgt_buf.channels,
                config.apply_level_match,
                c,
            )
        })?;
        Some(tgt_buf)
    } else {
        None
    };

    let undo_label = (!preview).then(|| CleanTool::MatchVoice.label().to_string());

    Ok(CleanJobOutcome {
        tool: CleanTool::MatchVoice,
        data: CleanOutcomeData::MatchVoice { plan, rendered },
        edit_ops: Vec::new(),
        undo_label,
        markers: Vec::new(),
    })
}
