//! Voice-activity, fixed-speed, and manual teleprompter progression (S13).
//!
//! Pure state machine implementing our design notes §7.3 & §7.4:
//! - Modes: [`PrompterMode::Manual`], [`PrompterMode::FixedSpeed`], [`PrompterMode::FollowVoice`].
//! - Voice activity detection (VAD) from 10 ms speech probability (`>= 0.6`) or level above noise
//!   floor (`>= noise_floor + 12 dB`), requiring 100 ms onset hold before turning on and 250 ms
//!   hangover before turning off.
//! - Word cursor advances only while voice is active in `FollowVoice`, using a per-line EMA
//!   learned WPM (`alpha = 0.3`, clamped to `90..=220`, initialized at `150`).
//! - Line auto-advance in `FollowVoice` when `>= 80%` of words are reached and silence lasts
//!   `>= 450 ms` (configurable `300..=1500 ms`), or when `100%` of words are reached and speaking
//!   continues for `> 1.5 s`. Never advances while speaking below 100%.
//! - Long silence (`>= 4 s`) below `80%` emits [`PrompterEvent::PressSpaceHintShown`] without
//!   advancing.
//! - `[pause]` and `---` ([`PauseKind::Manual`] / [`PauseKind::Break`]) always wait for manual
//!   confirmation via [`Prompter::next_line`] or [`Prompter::confirm_pause`].
//! - Recording pause (`set_recording_paused(true)`) and manual hold (`set_manual_hold(true)`)
//!   freeze automatic progression while still allowing manual navigation (`next_line`, `prev_line`,
//!   `jump_to_line`).
//! - Supports optional active line subsets (e.g. a "Record missing lines" queue).
//! - Follow voice with recognised words (phase T5, research 06 §4.6): [`Prompter::feed_words`]
//!   hands recogniser windows to a [`FollowAligner`], which corrects the word cursor forward or
//!   back ([`PrompterEvent::WordCorrected`]). It never changes the line or the take: line changes
//!   still follow rules 3 and 4, and while the aligner has confirmed a word on the line, rule 4
//!   also needs the recogniser to confirm the end of the line. Without word data, or while the
//!   recogniser lags ([`FollowState::Lagging`]), the voice-activity rules above apply alone.

use crate::error::{Result, ScriptError};
use crate::follow::{
    DEFAULT_PROMPT_WORDS, FollowAligner, FollowConfig, FollowState, FollowStatus, RecognizedWindow,
    initial_prompt,
};
use crate::model::{DEFAULT_WPM, LineId, LineSegment, PauseKind, Script, ScriptItem, ScriptLine};
use serde::{Deserialize, Serialize};

/// Minimum speaking rate in words per minute (research 05, §7.3).
pub const MIN_WPM: u16 = 90;

/// Maximum speaking rate in words per minute (research 05, §7.3).
pub const MAX_WPM: u16 = 220;

/// Step size for +/- speed adjustments in Fixed speed mode (research 05, §7.3).
pub const WPM_STEP: u16 = 10;

/// Standard VAD measurement interval in milliseconds (research 05, §7.3 rule 1).
pub const VAD_STEP_MS: u64 = 10;

/// Default RNNoise speech probability threshold (research 05, §7.3 rule 1).
pub const DEFAULT_SPEECH_PROB_THRESHOLD: f32 = 0.6;

/// Default speech level margin above noise floor in dB (research 05, §7.3 rule 1).
pub const DEFAULT_LEVEL_ABOVE_FLOOR_DB: f32 = 12.0;

/// Default assumed noise floor in dBFS when none is provided dynamically.
pub const DEFAULT_NOISE_FLOOR_DB: f32 = -60.0;

/// Required continuous active duration (ms) before VAD turns ON (research 05, §7.3 rule 1).
pub const DEFAULT_VAD_ONSET_MS: u64 = 100;

/// Required continuous silent duration (ms) before VAD turns OFF (research 05, §7.3 rule 1).
pub const DEFAULT_VAD_HANGOVER_MS: u64 = 250;

/// Default silence duration (ms) after >= 80% words to advance to the next line (§7.3 rule 3).
pub const DEFAULT_NEXT_LINE_SILENCE_MS: u64 = 450;

/// Minimum allowed `Pause before next line` setting in milliseconds (§7.3 rule 3).
pub const MIN_NEXT_LINE_SILENCE_MS: u64 = 300;

/// Maximum allowed `Pause before next line` setting in milliseconds (§7.3 rule 3).
pub const MAX_NEXT_LINE_SILENCE_MS: u64 = 1500;

/// Default word progress fraction required before silence triggers line advance (§7.3 rule 3).
pub const DEFAULT_ADVANCE_WORD_FRACTION: f64 = 0.80;

/// Default continuous speaking overrun (ms) after 100% of words that forces advance (§7.3 rule 4).
pub const DEFAULT_SPEAKING_OVERRUN_ADVANCE_MS: u64 = 1500;

/// Default mid-line silence duration (ms) before showing "Press Space for the next line" (§7.3 rule 5).
pub const DEFAULT_LONG_SILENCE_HINT_MS: u64 = 4000;

/// Default exponential moving average weight for per-line learned WPM (§7.3 rule 2).
pub const DEFAULT_WPM_EMA_ALPHA: f64 = 0.3;

/// Heard words from this long before a manual line change (ms) still count for the new line.
const MANUAL_ADVANCE_CARRY_MS: u64 = 1000;

/// Teleprompter progression mode (research 05, §7.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrompterMode {
    /// Words advance at guiding WPM and stop at the end of the line; user advances manually.
    #[default]
    Manual,
    /// Words and timed pauses advance automatically at a fixed WPM (`90..=220`).
    FixedSpeed,
    /// Words advance only while voice activity is detected, at the speaker's learned WPM.
    FollowVoice,
}

/// Configuration for the 10 ms voice-activity detector (research 05, §7.3 rule 1).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VadConfig {
    /// Speech probability threshold from RNNoise (`0.0..=1.0`, default `0.6`).
    pub speech_prob_threshold: f32,
    /// Required level in dB above the noise floor (`default 12.0`).
    pub level_above_floor_db: f32,
    /// Fallback noise floor in dBFS when samples do not carry one (`default -60.0`).
    pub noise_floor_db: f32,
    /// Continuous active speech duration (ms) required before VAD becomes active (`default 100`).
    pub onset_hold_ms: u64,
    /// Continuous silent duration (ms) required before VAD becomes inactive (`default 250`).
    pub hangover_ms: u64,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            speech_prob_threshold: DEFAULT_SPEECH_PROB_THRESHOLD,
            level_above_floor_db: DEFAULT_LEVEL_ABOVE_FLOOR_DB,
            noise_floor_db: DEFAULT_NOISE_FLOOR_DB,
            onset_hold_ms: DEFAULT_VAD_ONSET_MS,
            hangover_ms: DEFAULT_VAD_HANGOVER_MS,
        }
    }
}

impl VadConfig {
    /// Evaluates whether a single envelope sample crosses the instantaneous voice threshold.
    pub fn is_raw_active(&self, sample: SpeechEnvelopeSample) -> bool {
        let prob_active = sample
            .speech_prob
            .is_some_and(|p| p.is_finite() && p >= self.speech_prob_threshold);
        let level_active = sample.level_db.is_some_and(|lvl| {
            let floor = sample
                .noise_floor_db
                .filter(|f| f.is_finite())
                .unwrap_or(self.noise_floor_db);
            lvl.is_finite() && floor.is_finite() && lvl >= floor + self.level_above_floor_db
        });
        prob_active || level_active
    }
}

/// One speech-envelope / VAD measurement frame (typically sampled every 10 ms).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpeechEnvelopeSample {
    /// Optional RNNoise speech probability in `[0.0, 1.0]`.
    pub speech_prob: Option<f32>,
    /// Optional instantaneous or short-window level in dBFS.
    pub level_db: Option<f32>,
    /// Optional estimated noise floor in dBFS for this frame.
    pub noise_floor_db: Option<f32>,
}

impl SpeechEnvelopeSample {
    /// Creates a sample from an RNNoise-style speech probability.
    pub fn from_prob(speech_prob: f32) -> Self {
        Self {
            speech_prob: Some(speech_prob),
            level_db: None,
            noise_floor_db: None,
        }
    }

    /// Creates a sample from a signal level in dBFS and optional noise floor in dBFS.
    pub fn from_level_db(level_db: f32, noise_floor_db: Option<f32>) -> Self {
        Self {
            speech_prob: None,
            level_db: Some(level_db),
            noise_floor_db,
        }
    }

    /// Creates a sample carrying both speech probability and audio level.
    pub fn both(speech_prob: f32, level_db: f32, noise_floor_db: Option<f32>) -> Self {
        Self {
            speech_prob: Some(speech_prob),
            level_db: Some(level_db),
            noise_floor_db,
        }
    }

    /// Convenience synthetic active speech frame (`speech_prob = 1.0`).
    pub fn speaking() -> Self {
        Self::from_prob(1.0)
    }

    /// Convenience synthetic silent frame (`speech_prob = 0.0`).
    pub fn silent() -> Self {
        Self::from_prob(0.0)
    }
}

/// Configuration for [`Prompter`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrompterConfig {
    /// Progression mode (`Manual`, `FixedSpeed`, or `FollowVoice`).
    pub mode: PrompterMode,
    /// Target speed in `Manual` (guiding) and `FixedSpeed` modes (`90..=220`).
    pub fixed_wpm: u16,
    /// Silence threshold (ms) after `>= advance_word_fraction` to move to next line (`300..=1500`).
    pub next_line_silence_ms: u64,
    /// Fraction of words in the current line required before silence can advance (`default 0.80`).
    pub advance_word_fraction: f64,
    /// Continuous speaking overrun (ms) after 100% of words before forcing advance (`default 1500`).
    pub speaking_overrun_advance_ms: u64,
    /// Silence duration (ms) mid-line (< 80%) before showing "Press Space for the next line" (`4000`).
    pub long_silence_hint_ms: u64,
    /// EMA alpha (`0.0..=1.0`) for updating learned WPM per completed line (`default 0.3`).
    pub wpm_ema_alpha: f64,
    /// Whether reaching the end of the script requests recording auto-pause (D17.29 / §7.4).
    pub pause_at_end_of_script: bool,
    /// Voice-activity detector thresholds and timing.
    pub vad: VadConfig,
    /// Follow voice with recognised words (phase T5).
    #[serde(default)]
    pub follow: FollowConfig,
}

impl Default for PrompterConfig {
    fn default() -> Self {
        Self {
            mode: PrompterMode::Manual,
            fixed_wpm: DEFAULT_WPM,
            next_line_silence_ms: DEFAULT_NEXT_LINE_SILENCE_MS,
            advance_word_fraction: DEFAULT_ADVANCE_WORD_FRACTION,
            speaking_overrun_advance_ms: DEFAULT_SPEAKING_OVERRUN_ADVANCE_MS,
            long_silence_hint_ms: DEFAULT_LONG_SILENCE_HINT_MS,
            wpm_ema_alpha: DEFAULT_WPM_EMA_ALPHA,
            pause_at_end_of_script: true,
            vad: VadConfig::default(),
            follow: FollowConfig::default(),
        }
    }
}

impl PrompterConfig {
    /// Returns a copy with `fixed_wpm` clamped to `90..=220`.
    pub fn with_fixed_wpm(mut self, wpm: u16) -> Self {
        self.fixed_wpm = wpm.clamp(MIN_WPM, MAX_WPM);
        self
    }

    /// Returns a copy with `mode` set.
    pub fn with_mode(mut self, mode: PrompterMode) -> Self {
        self.mode = mode;
        self
    }

    /// Returns a copy with `next_line_silence_ms` clamped to `300..=1500`.
    pub fn with_next_line_silence_ms(mut self, ms: u64) -> Self {
        self.next_line_silence_ms = ms.clamp(MIN_NEXT_LINE_SILENCE_MS, MAX_NEXT_LINE_SILENCE_MS);
        self
    }

    /// Returns a copy with `pause_at_end_of_script` set.
    pub fn with_pause_at_end_of_script(mut self, enabled: bool) -> Self {
        self.pause_at_end_of_script = enabled;
        self
    }

    /// Returns a copy with the Follow voice word-alignment settings replaced.
    pub fn with_follow(mut self, follow: FollowConfig) -> Self {
        self.follow = follow;
        self
    }
}

/// Waiting or completion state of the teleprompter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum PrompterWaitState {
    /// Actively reading the current line.
    #[default]
    Reading,
    /// Stopped at a `[pause]` or `---` marker waiting for manual confirmation (`Space`).
    ManualPauseMarker { kind: PauseKind },
    /// Waiting during a timed pause (`[pause 2s]` or `//`) in `FixedSpeed` mode.
    TimedPause { kind: PauseKind, remaining_ms: u64 },
    /// Reached the end of the active script or queue.
    EndOfScript,
}

/// Why the teleprompter advanced from one line to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdvanceReason {
    /// Reached `>= 80%` words followed by silence `>= next_line_silence_ms`.
    VoiceSilence,
    /// Reached `100%` of words and continued speaking for `> 1.5 s`.
    VoiceOverrun,
    /// Finished line (and any timed pause) in `FixedSpeed` mode.
    FixedSpeed,
    /// Triggered manually (`Space`, `Page Down`, `Right`, pedal).
    Manual,
}

/// Event emitted by [`Prompter`] state transitions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum PrompterEvent {
    /// Debounced voice activity state changed (`voice: yes/no`).
    VadChanged { active: bool },
    /// Highlighted word index moved forward inside the current line.
    WordAdvanced { line_id: LineId, word_index: usize },
    /// Recognised words moved the highlighted word (forward, or back on a restart). Never changes
    /// the line or the take (§7.3 rule 7). Sent as `prompter-follow { word }` (research 06 §4.6).
    WordCorrected { line_id: LineId, word_index: usize },
    /// Follow voice switched between word following and the voice-activity rules.
    FollowStateChanged { state: FollowState },
    /// Stopped at a manual pause marker (`[pause]` / `---`) and waiting for Space.
    PausedAtMarker {
        kind: PauseKind,
        after_line: Option<LineId>,
    },
    /// Moved to the next line.
    LineAdvanced {
        from: LineId,
        to: LineId,
        reason: AdvanceReason,
    },
    /// Mid-line silence exceeded 4 s below 80%; UI should show "Press Space for the next line".
    PressSpaceHintShown,
    /// Per-line learned WPM was updated after completing a line in `FollowVoice` mode.
    LearnedWpmUpdated { wpm: u16 },
    /// Reached the end of the script or missing-lines queue.
    EndOfScript { should_auto_pause: bool },
}

/// Read-only snapshot of teleprompter state for UI, IPC, and MCP status queries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrompterSnapshot {
    pub mode: PrompterMode,
    pub position_in_queue: Option<usize>,
    pub total_in_queue: usize,
    pub line_index: Option<usize>,
    pub line_id: Option<LineId>,
    pub word_index: usize,
    pub word_count: usize,
    pub word_progress_fraction: f64,
    pub voice_active: bool,
    pub silence_ms: u64,
    pub current_wpm: u16,
    pub suggest_press_space: bool,
    pub recording_paused: bool,
    pub manual_hold: bool,
    pub wait_state: PrompterWaitState,
    pub remaining_words: usize,
    pub estimated_remaining_secs: f64,
    /// Word following status (state, confidence, lag).
    pub follow: FollowStatus,
}

/// Pure-model teleprompter progression engine (S13).
#[derive(Clone, Debug)]
pub struct Prompter {
    script: Script,
    /// Ordered indices into `script.lines` (full script or a targeted subset like missing lines).
    queue: Vec<usize>,
    /// Current 0-based position inside `queue`.
    pos: usize,
    config: PrompterConfig,
    /// Learned speaking speed in `FollowVoice` mode.
    learned_wpm: f64,
    /// Fractional spoken word cursor within the current line (`0.0..=word_count`).
    word_progress: f64,
    /// Last emitted discrete word index on the current line.
    last_word_index: usize,
    /// Inline pause cursor when stepping through inline timed pauses in `FixedSpeed`.
    inline_pause_cursor: usize,
    /// Total active speaking time (ms) accumulated on the current line.
    line_speaking_ms: u64,
    /// Continuous active speaking time (ms) after reaching 100% of words on the current line.
    overrun_speaking_ms: u64,
    /// Debounced VAD state (`voice: yes/no`).
    voice_active: bool,
    /// Continuous raw active duration while `voice_active == false`.
    raw_on_ms: u64,
    /// Continuous raw silent duration while `voice_active == true`.
    raw_off_ms: u64,
    /// Continuous silent duration (ms) for the current silent stretch (starts at `hangover_ms` when VAD drops).
    silence_ms: u64,
    /// Whether "Press Space for the next line" hint has been triggered on the current line.
    suggest_press_space: bool,
    /// Freezes all automatic progression when recording is paused (still allows manual navigation).
    recording_paused: bool,
    /// Explicit user hold that suspends automatic progression until released.
    manual_hold: bool,
    /// Current waiting or completion state.
    wait_state: PrompterWaitState,
    /// Recognised-word aligner for Follow voice (phase T5).
    follow: FollowAligner,
    /// Prompter clock: sum of every `dt_ms` passed to [`Prompter::step`].
    clock_ms: u64,
    /// Clock at the start of the current `step` call.
    step_origin_ms: u64,
    /// `dt_ms` of the current `step` call.
    step_total_ms: u64,
    /// Heard-word carry (ms) for the next line change.
    next_carry_ms: u64,
}

impl Prompter {
    /// Creates a teleprompter over all lines in `script`.
    pub fn new(script: Script, config: PrompterConfig) -> Self {
        let queue: Vec<usize> = (0..script.lines.len()).collect();
        Self::with_line_queue(script, queue, config)
    }

    /// Creates a teleprompter over a specific ordered subset of `script.lines` indices
    /// (for example, from [`crate::MissingLinesQueue::line_indices`]).
    ///
    /// Duplicate or out-of-bounds indices are ignored while preserving order.
    pub fn with_line_queue(
        script: Script,
        line_indices: Vec<usize>,
        mut config: PrompterConfig,
    ) -> Self {
        config.fixed_wpm = config.fixed_wpm.clamp(MIN_WPM, MAX_WPM);
        config.next_line_silence_ms = config
            .next_line_silence_ms
            .clamp(MIN_NEXT_LINE_SILENCE_MS, MAX_NEXT_LINE_SILENCE_MS);
        config.wpm_ema_alpha = config.wpm_ema_alpha.clamp(0.0, 1.0);
        config.advance_word_fraction = config.advance_word_fraction.clamp(0.0, 1.0);

        let mut deduped = Vec::with_capacity(line_indices.len());
        for idx in line_indices {
            if idx < script.lines.len() && !deduped.contains(&idx) {
                deduped.push(idx);
            }
        }
        let wait_state = if deduped.is_empty() {
            PrompterWaitState::EndOfScript
        } else {
            PrompterWaitState::Reading
        };

        let follow = FollowAligner::new(&script, config.follow);
        let mut prompter = Self {
            script,
            queue: deduped,
            pos: 0,
            learned_wpm: f64::from(DEFAULT_WPM),
            config,
            word_progress: 0.0,
            last_word_index: 0,
            inline_pause_cursor: 0,
            line_speaking_ms: 0,
            overrun_speaking_ms: 0,
            voice_active: false,
            raw_on_ms: 0,
            raw_off_ms: 0,
            silence_ms: 0,
            suggest_press_space: false,
            recording_paused: false,
            manual_hold: false,
            wait_state,
            follow,
            clock_ms: 0,
            step_origin_ms: 0,
            step_total_ms: 0,
            next_carry_ms: 0,
        };
        prompter.sync_follow_line();
        prompter
    }

    /// Returns the underlying script.
    pub fn script(&self) -> &Script {
        &self.script
    }

    /// Returns the current teleprompter configuration.
    pub fn config(&self) -> &PrompterConfig {
        &self.config
    }

    /// Returns the active queue of line indices into [`Script::lines`].
    pub fn queue(&self) -> &[usize] {
        &self.queue
    }

    /// Replaces the active line queue (e.g. switching between the full script and
    /// [`crate::MissingLinesQueue::line_indices`]) without resetting speed, mode, or learned WPM.
    pub fn set_line_queue(&mut self, line_indices: Vec<usize>, preserve_current: bool) {
        let cur_line = self.current_line().map(|l| l.index);
        let mut deduped = Vec::with_capacity(line_indices.len());
        for idx in line_indices {
            if idx < self.script.lines.len() && !deduped.contains(&idx) {
                deduped.push(idx);
            }
        }
        self.queue = deduped;
        self.pos = if preserve_current
            && let Some(cur) = cur_line
            && let Some(p) = self.queue.iter().position(|&idx| idx == cur)
        {
            p
        } else {
            0
        };
        self.wait_state = if self.queue.is_empty() {
            PrompterWaitState::EndOfScript
        } else {
            PrompterWaitState::Reading
        };
        self.reset_line_progress();
        if self.wait_state == PrompterWaitState::EndOfScript {
            self.follow.set_line(None, None, self.clock_ms, 0);
        }
    }

    /// Returns the currently active [`ScriptLine`], if not at [`PrompterWaitState::EndOfScript`]
    /// (or if the script is non-empty and positioned on a valid line).
    pub fn current_line(&self) -> Option<&ScriptLine> {
        if self.wait_state == PrompterWaitState::EndOfScript {
            return None;
        }
        self.queue
            .get(self.pos)
            .and_then(|&idx| self.script.lines.get(idx))
    }

    /// Returns the current 0-based position in the active queue.
    pub fn queue_position(&self) -> Option<usize> {
        if self.wait_state == PrompterWaitState::EndOfScript || self.queue.is_empty() {
            None
        } else {
            Some(self.pos)
        }
    }

    /// Returns the current 0-based word index inside the active line.
    pub fn current_word_index(&self) -> usize {
        self.current_word_index_for_current_line()
    }

    /// Returns the current speaking speed in WPM (learned in `FollowVoice`, configured otherwise).
    pub fn current_wpm(&self) -> u16 {
        match self.config.mode {
            PrompterMode::FollowVoice => {
                self.learned_wpm
                    .round()
                    .clamp(f64::from(MIN_WPM), f64::from(MAX_WPM)) as u16
            }
            PrompterMode::Manual | PrompterMode::FixedSpeed => self.config.fixed_wpm,
        }
    }

    /// Returns the current debounced voice-activity state (`voice: yes/no`).
    pub fn is_voice_active(&self) -> bool {
        self.voice_active
    }

    /// Returns the current waiting/completion state.
    pub fn wait_state(&self) -> PrompterWaitState {
        self.wait_state
    }

    /// Returns `true` when the prompter recommends showing `"Press Space for the next line"`.
    pub fn suggest_press_space(&self) -> bool {
        self.suggest_press_space
    }

    /// Returns `true` when recording pause is freezing automatic progression.
    pub fn is_recording_paused(&self) -> bool {
        self.recording_paused
    }

    /// Returns `true` when manual hold is active.
    pub fn is_manual_hold(&self) -> bool {
        self.manual_hold
    }

    /// Returns `true` when the end of the script or queue has been reached.
    pub fn is_end_of_script(&self) -> bool {
        self.wait_state == PrompterWaitState::EndOfScript
    }

    /// Sets the progression mode (`Manual`, `FixedSpeed`, or `FollowVoice`).
    pub fn set_mode(&mut self, mode: PrompterMode) {
        if mode != self.config.mode {
            // Word data from an earlier Follow voice session is stale.
            self.follow.reset();
        }
        self.config.mode = mode;
        if mode != PrompterMode::FixedSpeed
            && matches!(self.wait_state, PrompterWaitState::TimedPause { .. })
        {
            // Leaving FixedSpeed cancels any timed wait; manual pauses stay active.
            self.wait_state = PrompterWaitState::Reading;
        }
        if mode != PrompterMode::FollowVoice {
            self.suggest_press_space = false;
        }
    }

    /// Sets the target speed in `FixedSpeed` / guiding `Manual` mode, clamped to `90..=220` WPM.
    pub fn set_fixed_wpm(&mut self, wpm: u16) {
        self.config.fixed_wpm = wpm.clamp(MIN_WPM, MAX_WPM);
    }

    /// Increases `fixed_wpm` by [`WPM_STEP`] (`10`), clamped at [`MAX_WPM`] (`220`).
    pub fn increase_speed(&mut self) -> u16 {
        self.set_fixed_wpm(self.config.fixed_wpm.saturating_add(WPM_STEP));
        self.config.fixed_wpm
    }

    /// Decreases `fixed_wpm` by [`WPM_STEP`] (`10`), clamped at [`MIN_WPM`] (`90`).
    pub fn decrease_speed(&mut self) -> u16 {
        self.set_fixed_wpm(self.config.fixed_wpm.saturating_sub(WPM_STEP));
        self.config.fixed_wpm
    }

    /// Freezes or unfreezes automatic progression for a recording pause (§7.3 rule 9 & §7.4).
    pub fn set_recording_paused(&mut self, paused: bool) {
        self.recording_paused = paused;
        if paused {
            // Reset short transient VAD timers so resuming starts cleanly without stale onset/hangover.
            self.raw_on_ms = 0;
            self.raw_off_ms = 0;
            if self.voice_active {
                self.voice_active = false;
                self.follow.set_voice(false, self.clock_ms);
            }
        }
    }

    /// Enables or disables manual hold, suspending automatic advancement without pausing recording.
    pub fn set_manual_hold(&mut self, hold: bool) {
        self.manual_hold = hold;
    }

    /// Captures a read-only status snapshot.
    pub fn snapshot(&self) -> PrompterSnapshot {
        let line = self.current_line();
        let word_count = line.map_or(0, |l| l.word_count);
        let word_progress_fraction = if word_count == 0 {
            if line.is_some() { 1.0 } else { 0.0 }
        } else {
            (self.word_progress / word_count as f64).clamp(0.0, 1.0)
        };
        let word_index = self.current_word_index_for_current_line();
        let remaining_words = self.remaining_words();
        let wpm = self.current_wpm().max(1);
        let estimated_remaining_secs = (remaining_words as f64 / f64::from(wpm)) * 60.0;

        PrompterSnapshot {
            mode: self.config.mode,
            position_in_queue: self.queue_position(),
            total_in_queue: self.queue.len(),
            line_index: line.map(|l| l.index),
            line_id: line.map(|l| l.id.clone()),
            word_index,
            word_count,
            word_progress_fraction,
            voice_active: self.voice_active,
            silence_ms: self.silence_ms,
            current_wpm: wpm,
            suggest_press_space: self.suggest_press_space,
            recording_paused: self.recording_paused,
            manual_hold: self.manual_hold,
            wait_state: self.wait_state,
            remaining_words,
            estimated_remaining_secs,
            follow: self.follow.status(),
        }
    }

    /// Prompter clock in milliseconds: the sum of every `dt_ms` passed to [`Self::step`]. Times in
    /// [`RecognizedWindow`]s are seconds on this clock.
    pub fn clock_ms(&self) -> u64 {
        self.clock_ms
    }

    /// Whether Follow voice currently uses recognised words.
    pub fn follow_state(&self) -> FollowState {
        self.follow.state()
    }

    /// Word following status (state, confidence, lag, confirmed word).
    pub fn follow_status(&self) -> FollowStatus {
        self.follow.status()
    }

    /// The recognised-word aligner (read only).
    pub fn follow_aligner(&self) -> &FollowAligner {
        &self.follow
    }

    /// Replaces the Follow voice word-alignment settings.
    pub fn set_follow_config(&mut self, follow: FollowConfig) {
        self.config.follow = follow;
        self.follow.set_config(follow);
    }

    /// Forgets recognised words (for example after the recogniser restarted). Follow voice uses
    /// the voice-activity rules until the next window arrives.
    pub fn reset_follow(&mut self) {
        self.follow.reset();
    }

    /// The next [`DEFAULT_PROMPT_WORDS`] script words from the current word, as `initial_prompt`
    /// for the recogniser (research 06 §4.6). Empty at the end of the script.
    pub fn initial_prompt(&self) -> String {
        self.initial_prompt_words(DEFAULT_PROMPT_WORDS)
    }

    /// The next `max_words` script words from the current word through the following lines of the
    /// active queue.
    pub fn initial_prompt_words(&self, max_words: usize) -> String {
        if self.wait_state == PrompterWaitState::EndOfScript {
            return String::new();
        }
        let lines = self
            .queue
            .iter()
            .skip(self.pos)
            .filter_map(|&idx| self.script.lines.get(idx));
        initial_prompt(lines, self.current_word_index(), max_words)
    }

    /// Feeds one recogniser window (Follow voice with words, phase T5).
    ///
    /// Window and word times are seconds on [`Self::clock_ms`]. Only used in
    /// [`PrompterMode::FollowVoice`] with [`FollowConfig::enabled`]. While the aligner follows,
    /// the word cursor is corrected ([`PrompterEvent::WordCorrected`]); a restart moves it back but
    /// never changes the line or the take (§7.3 rule 7). Words from the next line mark the current
    /// line as fully read, so the line changes by rule 3 (silence) or rule 4 (voice continues for
    /// more than 1.5 s). A window far behind the clock switches to [`FollowState::Lagging`] and
    /// the voice-activity rules alone.
    pub fn feed_words(&mut self, window: &RecognizedWindow) -> Vec<PrompterEvent> {
        let mut events = Vec::new();
        if self.config.mode != PrompterMode::FollowVoice || !self.config.follow.enabled {
            return events;
        }
        let wpm = self
            .learned_wpm
            .clamp(f64::from(MIN_WPM), f64::from(MAX_WPM));
        let outcome = self
            .follow
            .feed(window, self.clock_ms, self.word_progress, wpm);
        if let Some(state) = outcome.state_changed {
            events.push(PrompterEvent::FollowStateChanged { state });
        }
        let Some(update) = outcome.update else {
            return events;
        };
        if self.recording_paused
            || self.manual_hold
            || self.wait_state != PrompterWaitState::Reading
        {
            return events;
        }
        let Some(line) = self.current_line().cloned() else {
            return events;
        };
        if line.word_count == 0 {
            return events;
        }
        let max_words = line.word_count as f64;

        if let Some(measured) = update.measured_wpm {
            let alpha = self.config.follow.wpm_alpha.clamp(0.0, 1.0);
            let prev = self.current_wpm();
            self.learned_wpm = ((1.0 - alpha) * self.learned_wpm
                + alpha * measured.clamp(f64::from(MIN_WPM), f64::from(MAX_WPM)))
            .clamp(f64::from(MIN_WPM), f64::from(MAX_WPM));
            let next = self.current_wpm();
            if next != prev {
                events.push(PrompterEvent::LearnedWpmUpdated { wpm: next });
            }
        }

        let target = if update.line_complete {
            max_words
        } else {
            update.estimate.clamp(0.0, max_words)
        };
        let forward = target > self.word_progress + 1e-9;
        let backward =
            target < self.word_progress - self.config.follow.backward_hysteresis_words.max(0.0);
        if forward || backward {
            let old_idx = self.current_word_index_for_current_line();
            self.word_progress = target;
            let new_idx = self.current_word_index_for_current_line();
            self.last_word_index = new_idx;
            if new_idx != old_idx {
                events.push(PrompterEvent::WordCorrected {
                    line_id: line.id.clone(),
                    word_index: new_idx,
                });
            }
        }
        if self.word_progress < max_words {
            // Not at the end any more (a restart): rule 4 starts over.
            self.overrun_speaking_ms = 0;
        }

        if self.voice_active {
            if self.word_progress >= max_words && self.overrun_ready(&line) {
                self.maybe_update_learned_wpm(false, &mut events);
                self.advance_follow_voice_line(AdvanceReason::VoiceOverrun, &mut events);
            }
        } else {
            self.check_silence_thresholds(&mut events);
        }
        events
    }

    /// Rule 4 (all words reached, voice continues for more than 1.5 s). Without word data, while
    /// lagging, or before the recogniser confirmed any word on this line, the 1.5 s count from
    /// when the estimated cursor reached the end. Once it has confirmed a word on the line, the end
    /// of the line must be confirmed too, and the 1.5 s count from when the speaker finished it.
    fn overrun_ready(&self, line: &ScriptLine) -> bool {
        let limit = self.config.speaking_overrun_advance_ms;
        if self.config.mode != PrompterMode::FollowVoice
            || !self.follow.state().uses_words()
            || !self.follow.has_line_anchor()
            || self.follow.line() != Some(line.index)
        {
            return self.overrun_speaking_ms > limit;
        }
        self.follow
            .line_end_ms()
            .is_some_and(|end| self.follow.voiced_ms(end, self.clock_ms) > limit)
    }

    /// Tells the aligner which line is current (and the next one in the queue). Called on every
    /// line change and restart, before `wait_state` is updated, so it only looks at the queue.
    fn sync_follow_line(&mut self) {
        let carry = std::mem::take(&mut self.next_carry_ms);
        let line = self.queue.get(self.pos).copied();
        let next = self.queue.get(self.pos + 1).copied();
        self.follow.set_line(line, next, self.clock_ms, carry);
    }

    /// Tells the aligner the voice changed at debounced time `at_ms`. The speech itself started
    /// one onset hold earlier, or stopped one hangover earlier.
    fn record_voice(&mut self, active: bool, at_ms: u64) {
        let lead = if active {
            self.config.vad.onset_hold_ms
        } else {
            self.config.vad.hangover_ms
        };
        self.follow.set_voice(active, at_ms.saturating_sub(lead));
    }

    /// Clock time (ms) inside the current step when `remaining_ms` of it is left.
    fn step_time_at(&self, remaining_ms: u64) -> u64 {
        self.step_origin_ms + self.step_total_ms.saturating_sub(remaining_ms)
    }

    /// Confirms a manual pause marker (`[pause]` / `---`) if currently waiting on one.
    ///
    /// Returns `true` if a manual pause was waiting and confirmed.
    pub fn confirm_pause(&mut self) -> Vec<PrompterEvent> {
        if !matches!(self.wait_state, PrompterWaitState::ManualPauseMarker { .. }) {
            return Vec::new();
        }
        let mut events = Vec::new();
        self.advance_past_current_line(AdvanceReason::Manual, &mut events);
        events
    }

    /// Manually advances to the next line (or confirms a waiting `[pause]` marker).
    ///
    /// Works even during [`Self::is_recording_paused`] or [`Self::is_manual_hold`] (§7.4).
    pub fn next_line(&mut self) -> Vec<PrompterEvent> {
        let mut events = Vec::new();
        if self.queue.is_empty() || self.wait_state == PrompterWaitState::EndOfScript {
            return events;
        }
        match self.wait_state {
            PrompterWaitState::ManualPauseMarker { .. } => {
                self.advance_past_current_line(AdvanceReason::Manual, &mut events);
            }
            PrompterWaitState::TimedPause { .. } => {
                // Space skips the remaining timed pause in FixedSpeed (§7.3 table).
                self.advance_past_current_line(AdvanceReason::Manual, &mut events);
            }
            PrompterWaitState::Reading => {
                self.maybe_update_learned_wpm(true, &mut events);
                self.advance_past_current_line(AdvanceReason::Manual, &mut events);
            }
            PrompterWaitState::EndOfScript => {}
        }
        events
    }

    /// Manually moves back to the previous line, resetting word progress on that line.
    ///
    /// Works even during recording pause (§7.4: `Page Up` moves prompter without resuming).
    pub fn prev_line(&mut self) -> Option<LineId> {
        if self.queue.is_empty() {
            return None;
        }
        if self.wait_state == PrompterWaitState::EndOfScript {
            self.pos = self.queue.len().saturating_sub(1);
            self.reset_line_progress();
            self.wait_state = PrompterWaitState::Reading;
            return self.current_line().map(|l| l.id.clone());
        }
        if matches!(
            self.wait_state,
            PrompterWaitState::ManualPauseMarker { .. } | PrompterWaitState::TimedPause { .. }
        ) {
            // Backing out of a pause between lines returns to the start of the current line.
            self.reset_line_progress();
            self.wait_state = PrompterWaitState::Reading;
            return self.current_line().map(|l| l.id.clone());
        }
        if self.pos > 0 {
            self.pos -= 1;
        }
        self.reset_line_progress();
        self.wait_state = PrompterWaitState::Reading;
        self.current_line().map(|l| l.id.clone())
    }

    /// Jumps to a 0-based `line_index` in [`Script::lines`] (must be present in the active queue).
    pub fn jump_to_line(&mut self, line_index: usize) -> Result<()> {
        let queue_pos = self
            .queue
            .iter()
            .position(|&idx| idx == line_index)
            .ok_or_else(|| {
                ScriptError::Invalid(format!(
                    "line index {line_index} is not in the active prompter queue"
                ))
            })?;
        self.pos = queue_pos;
        self.reset_line_progress();
        self.wait_state = PrompterWaitState::Reading;
        Ok(())
    }

    /// Jumps to a line by its stable [`LineId`] (must be present in the active queue).
    pub fn jump_to_line_id(&mut self, id: &LineId) -> Result<()> {
        let line_index = self
            .script
            .line_index(id)
            .ok_or_else(|| ScriptError::Invalid(format!("line id '{id}' not found in script")))?;
        self.jump_to_line(line_index)
    }

    /// Resets word progress and timers on the current line (used by "Retake line" / "Pick up").
    pub fn restart_current_line(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        if self.wait_state == PrompterWaitState::EndOfScript {
            self.pos = self.queue.len().saturating_sub(1);
        }
        self.reset_line_progress();
        self.wait_state = PrompterWaitState::Reading;
    }

    /// Advances the teleprompter by `dt_ms` using a single synthetic or measured envelope sample.
    pub fn step(&mut self, sample: SpeechEnvelopeSample, dt_ms: u64) -> Vec<PrompterEvent> {
        let mut events = Vec::new();
        if dt_ms == 0 {
            return events;
        }
        self.step_origin_ms = self.clock_ms;
        self.step_total_ms = dt_ms;
        self.clock_ms = self.clock_ms.saturating_add(dt_ms);
        if !(self.recording_paused
            || self.manual_hold
            || self.wait_state == PrompterWaitState::EndOfScript
            || self.queue.is_empty())
        {
            match self.config.mode {
                PrompterMode::Manual => self.step_manual(dt_ms, &mut events),
                PrompterMode::FixedSpeed => self.step_fixed_speed(dt_ms, &mut events),
                PrompterMode::FollowVoice => self.step_follow_voice(sample, dt_ms, &mut events),
            }
        }
        if let Some(state) = self.follow.tick(self.clock_ms) {
            events.push(PrompterEvent::FollowStateChanged { state });
        }
        events
    }

    /// Feeds a slice of envelope samples, each spanning `dt_ms` milliseconds.
    pub fn step_envelope(
        &mut self,
        samples: &[SpeechEnvelopeSample],
        dt_ms: u64,
    ) -> Vec<PrompterEvent> {
        let mut all = Vec::new();
        for &sample in samples {
            all.extend(self.step(sample, dt_ms));
        }
        all
    }

    /// Advances `Manual` or `FixedSpeed` mode without requiring a speech sample.
    pub fn tick(&mut self, dt_ms: u64) -> Vec<PrompterEvent> {
        self.step(SpeechEnvelopeSample::silent(), dt_ms)
    }

    /// Updates debounced voice activity (`voice_active`) from `sample` without advancing words or
    /// lines. Used when capture meters are active outside active `FollowVoice` progression.
    pub fn feed_vad(&mut self, sample: SpeechEnvelopeSample, dt_ms: u64) -> Vec<PrompterEvent> {
        let mut events = Vec::new();
        if dt_ms == 0 || self.recording_paused {
            return events;
        }
        self.clock_ms = self.clock_ms.saturating_add(dt_ms);
        let raw_active = self.config.vad.is_raw_active(sample);
        self.update_vad_only(raw_active, dt_ms, &mut events);
        events
    }

    /// Returns milliseconds until the next state transition (line advance, timed pause, manual
    /// pause marker, or end of script) in [`PrompterMode::FixedSpeed`], or `None` when not
    /// auto-advancing (wrong mode, paused, manual hold, waiting at a manual pause, or at end).
    pub fn ms_until_next_fixed_event(&self) -> Option<u64> {
        if self.config.mode != PrompterMode::FixedSpeed
            || self.recording_paused
            || self.manual_hold
            || self.queue.is_empty()
        {
            return None;
        }
        match self.wait_state {
            PrompterWaitState::EndOfScript | PrompterWaitState::ManualPauseMarker { .. } => None,
            PrompterWaitState::TimedPause { remaining_ms, .. } => Some(remaining_ms),
            PrompterWaitState::Reading => {
                let line = self.current_line()?;
                if line.word_count == 0 {
                    return Some(0);
                }
                let wpm = f64::from(self.config.fixed_wpm.max(MIN_WPM));
                let inline_pauses = inline_timed_pause_points(line);
                let next_target_words = inline_pauses
                    .get(self.inline_pause_cursor)
                    .map_or(line.word_count as f64, |(word_pos, _)| *word_pos as f64);
                let words_left = (next_target_words - self.word_progress).max(0.0);
                let ms = if words_left <= 0.0 {
                    0
                } else {
                    ((words_left / wpm) * 60_000.0).ceil() as u64
                };
                Some(ms)
            }
        }
    }

    fn step_manual(&mut self, dt_ms: u64, events: &mut Vec<PrompterEvent>) {
        if self.wait_state != PrompterWaitState::Reading {
            return;
        }
        let Some(line) = self.current_line().cloned() else {
            return;
        };
        if line.word_count == 0 {
            return;
        }
        let delta_words = (dt_ms as f64 / 60_000.0) * f64::from(self.config.fixed_wpm);
        let max_words = line.word_count as f64;
        self.word_progress = (self.word_progress + delta_words).min(max_words);
        self.emit_word_advance_if_changed(&line, events);
    }

    fn step_fixed_speed(&mut self, mut remaining_ms: u64, events: &mut Vec<PrompterEvent>) {
        while remaining_ms > 0 {
            match self.wait_state {
                PrompterWaitState::EndOfScript | PrompterWaitState::ManualPauseMarker { .. } => {
                    break;
                }
                PrompterWaitState::TimedPause {
                    kind,
                    remaining_ms: pause_left,
                } => {
                    if remaining_ms < pause_left {
                        self.wait_state = PrompterWaitState::TimedPause {
                            kind,
                            remaining_ms: pause_left - remaining_ms,
                        };
                        break;
                    }
                    remaining_ms -= pause_left;
                    self.wait_state = PrompterWaitState::Reading;
                    if self.is_current_line_finished() {
                        self.advance_past_current_line(AdvanceReason::FixedSpeed, events);
                    }
                }
                PrompterWaitState::Reading => {
                    let Some(line) = self.current_line().cloned() else {
                        self.wait_state = PrompterWaitState::EndOfScript;
                        break;
                    };
                    if line.word_count == 0 {
                        self.on_fixed_line_words_completed(&line, events);
                        continue;
                    }
                    let wpm = f64::from(self.config.fixed_wpm.max(MIN_WPM));
                    let inline_pauses = inline_timed_pause_points(&line);
                    let next_target_words = inline_pauses
                        .get(self.inline_pause_cursor)
                        .map_or(line.word_count as f64, |(word_pos, _)| *word_pos as f64);
                    let words_left = (next_target_words - self.word_progress).max(0.0);
                    let ms_to_target = if words_left <= 0.0 {
                        0
                    } else {
                        ((words_left / wpm) * 60_000.0).ceil() as u64
                    };

                    if remaining_ms < ms_to_target {
                        let delta_words = (remaining_ms as f64 / 60_000.0) * wpm;
                        self.word_progress =
                            (self.word_progress + delta_words).min(line.word_count as f64);
                        self.emit_word_advance_if_changed(&line, events);
                        break;
                    }

                    remaining_ms -= ms_to_target;
                    self.word_progress = next_target_words.min(line.word_count as f64);
                    self.emit_word_advance_if_changed(&line, events);

                    if let Some(&(_, kind)) = inline_pauses.get(self.inline_pause_cursor) {
                        self.inline_pause_cursor += 1;
                        if kind.is_manual() {
                            self.wait_state = PrompterWaitState::ManualPauseMarker { kind };
                            events.push(PrompterEvent::PausedAtMarker {
                                kind,
                                after_line: Some(line.id.clone()),
                            });
                            break;
                        } else if let Some(dur) = kind.duration_ms().filter(|&d| d > 0) {
                            self.wait_state = PrompterWaitState::TimedPause {
                                kind,
                                remaining_ms: dur,
                            };
                            continue;
                        }
                    }

                    if self.is_current_line_finished() {
                        self.on_fixed_line_words_completed(&line, events);
                    }
                }
            }
        }
    }

    fn on_fixed_line_words_completed(
        &mut self,
        line: &ScriptLine,
        events: &mut Vec<PrompterEvent>,
    ) {
        let trailing = self.trailing_pauses_after_line(line.index);
        if let Some(manual_kind) = trailing.iter().copied().find(|k| k.is_manual()) {
            self.wait_state = PrompterWaitState::ManualPauseMarker { kind: manual_kind };
            events.push(PrompterEvent::PausedAtMarker {
                kind: manual_kind,
                after_line: Some(line.id.clone()),
            });
            return;
        }
        let timed_ms: u64 = trailing.iter().filter_map(|k| k.duration_ms()).sum();
        if timed_ms > 0 {
            let kind = trailing
                .iter()
                .copied()
                .find(|k| k.duration_ms().is_some())
                .unwrap_or(PauseKind::Breath);
            self.wait_state = PrompterWaitState::TimedPause {
                kind,
                remaining_ms: timed_ms,
            };
            return;
        }
        self.advance_past_current_line(AdvanceReason::FixedSpeed, events);
    }

    fn step_follow_voice(
        &mut self,
        sample: SpeechEnvelopeSample,
        mut remaining_ms: u64,
        events: &mut Vec<PrompterEvent>,
    ) {
        let raw_active = self.config.vad.is_raw_active(sample);
        while remaining_ms > 0 {
            if self.wait_state != PrompterWaitState::Reading {
                // Still update VAD state cleanly while parked at a manual pause marker.
                self.update_vad_only(raw_active, remaining_ms, events);
                break;
            }

            if raw_active {
                self.raw_off_ms = 0;
                if !self.voice_active {
                    let needed = self.config.vad.onset_hold_ms.saturating_sub(self.raw_on_ms);
                    if remaining_ms < needed {
                        self.raw_on_ms += remaining_ms;
                        self.apply_follow_voice_silence(remaining_ms, events);
                        break;
                    }
                    remaining_ms -= needed;
                    if needed > 0 {
                        self.apply_follow_voice_silence(needed, events);
                        if self.wait_state != PrompterWaitState::Reading {
                            self.raw_on_ms = 0;
                            self.voice_active = true;
                            self.record_voice(true, self.step_time_at(remaining_ms));
                            events.push(PrompterEvent::VadChanged { active: true });
                            continue;
                        }
                    }
                    self.raw_on_ms = 0;
                    self.voice_active = true;
                    self.record_voice(true, self.step_time_at(remaining_ms));
                    self.silence_ms = 0;
                    self.suggest_press_space = false;
                    events.push(PrompterEvent::VadChanged { active: true });
                }

                // Voice is active: advance words, never advance line unless 100% + > 1.5s overrun.
                self.apply_follow_voice_speaking(remaining_ms, events);
                break;
            } else {
                self.raw_on_ms = 0;
                if self.voice_active {
                    let needed = self.config.vad.hangover_ms.saturating_sub(self.raw_off_ms);
                    if remaining_ms < needed {
                        self.raw_off_ms += remaining_ms;
                        self.apply_follow_voice_speaking(remaining_ms, events);
                        break;
                    }
                    remaining_ms -= needed;
                    if needed > 0 {
                        self.apply_follow_voice_speaking(needed, events);
                    }
                    self.raw_off_ms = 0;
                    self.voice_active = false;
                    self.record_voice(false, self.step_time_at(remaining_ms));
                    self.overrun_speaking_ms = 0;
                    // Continuous silence began when raw speech stopped (`hangover_ms` ago).
                    self.silence_ms = self.config.vad.hangover_ms;
                    events.push(PrompterEvent::VadChanged { active: false });
                    self.check_silence_thresholds(events);
                    continue;
                }

                self.apply_follow_voice_silence(remaining_ms, events);
                break;
            }
        }
    }

    fn update_vad_only(&mut self, raw_active: bool, dt_ms: u64, events: &mut Vec<PrompterEvent>) {
        if raw_active {
            self.raw_off_ms = 0;
            if !self.voice_active {
                self.raw_on_ms = self.raw_on_ms.saturating_add(dt_ms);
                if self.raw_on_ms >= self.config.vad.onset_hold_ms {
                    self.raw_on_ms = 0;
                    self.voice_active = true;
                    self.record_voice(true, self.clock_ms);
                    self.silence_ms = 0;
                    events.push(PrompterEvent::VadChanged { active: true });
                }
            }
        } else {
            self.raw_on_ms = 0;
            if self.voice_active {
                self.raw_off_ms = self.raw_off_ms.saturating_add(dt_ms);
                if self.raw_off_ms >= self.config.vad.hangover_ms {
                    self.raw_off_ms = 0;
                    self.voice_active = false;
                    self.record_voice(false, self.clock_ms);
                    self.silence_ms = self.config.vad.hangover_ms;
                    events.push(PrompterEvent::VadChanged { active: false });
                }
            } else {
                self.silence_ms = self.silence_ms.saturating_add(dt_ms);
            }
        }
    }

    fn apply_follow_voice_speaking(&mut self, dt_ms: u64, events: &mut Vec<PrompterEvent>) {
        if dt_ms == 0 || self.wait_state != PrompterWaitState::Reading {
            return;
        }
        let Some(line) = self.current_line().cloned() else {
            self.wait_state = PrompterWaitState::EndOfScript;
            return;
        };

        self.line_speaking_ms = self.line_speaking_ms.saturating_add(dt_ms);
        if line.word_count == 0 {
            self.overrun_speaking_ms = self.overrun_speaking_ms.saturating_add(dt_ms);
            if self.overrun_speaking_ms > self.config.speaking_overrun_advance_ms {
                self.advance_follow_voice_line(AdvanceReason::VoiceOverrun, events);
            }
            return;
        }

        let max_words = line.word_count as f64;
        let wpm = self
            .learned_wpm
            .clamp(f64::from(MIN_WPM), f64::from(MAX_WPM));

        if self.word_progress < max_words {
            let ms_to_end = (((max_words - self.word_progress) / wpm) * 60_000.0).max(0.0);
            if (dt_ms as f64) <= ms_to_end {
                self.word_progress =
                    (self.word_progress + (dt_ms as f64 / 60_000.0) * wpm).min(max_words);
                self.emit_word_advance_if_changed(&line, events);
            } else {
                self.word_progress = max_words;
                self.emit_word_advance_if_changed(&line, events);
                let extra_ms = dt_ms.saturating_sub(ms_to_end.ceil() as u64);
                self.overrun_speaking_ms = self.overrun_speaking_ms.saturating_add(extra_ms);
            }
        } else {
            self.overrun_speaking_ms = self.overrun_speaking_ms.saturating_add(dt_ms);
        }

        // Rule 4: never advance while speaking, except when 100% of words are reached and
        // speaking continues for over 1.5 s.
        if self.word_progress >= max_words && self.overrun_ready(&line) {
            self.maybe_update_learned_wpm(false, events);
            self.advance_follow_voice_line(AdvanceReason::VoiceOverrun, events);
        }
    }

    fn apply_follow_voice_silence(&mut self, dt_ms: u64, events: &mut Vec<PrompterEvent>) {
        if dt_ms == 0 || self.wait_state != PrompterWaitState::Reading {
            return;
        }
        self.silence_ms = self.silence_ms.saturating_add(dt_ms);
        self.check_silence_thresholds(events);
    }

    fn check_silence_thresholds(&mut self, events: &mut Vec<PrompterEvent>) {
        if self.voice_active || self.wait_state != PrompterWaitState::Reading {
            return;
        }
        let Some(line) = self.current_line().cloned() else {
            return;
        };
        let fraction = if line.word_count == 0 {
            1.0
        } else {
            (self.word_progress / line.word_count as f64).clamp(0.0, 1.0)
        };

        // Rule 3: >= 80% words reached and silence >= 450 ms -> advance (or pause at `[pause]`).
        if fraction >= self.config.advance_word_fraction
            && self.silence_ms >= self.config.next_line_silence_ms
        {
            self.maybe_update_learned_wpm(false, events);
            self.advance_follow_voice_line(AdvanceReason::VoiceSilence, events);
            return;
        }

        // Rule 5: long silence mid-line (< 80%) waits and shows hint after 4 s.
        if fraction < self.config.advance_word_fraction
            && self.silence_ms >= self.config.long_silence_hint_ms
            && !self.suggest_press_space
        {
            self.suggest_press_space = true;
            events.push(PrompterEvent::PressSpaceHintShown);
        }
    }

    fn advance_follow_voice_line(
        &mut self,
        reason: AdvanceReason,
        events: &mut Vec<PrompterEvent>,
    ) {
        let Some(line) = self.current_line().cloned() else {
            return;
        };
        let trailing = self.trailing_pauses_after_line(line.index);
        if let Some(manual_kind) = trailing.into_iter().find(|k| k.is_manual()) {
            self.wait_state = PrompterWaitState::ManualPauseMarker { kind: manual_kind };
            events.push(PrompterEvent::PausedAtMarker {
                kind: manual_kind,
                after_line: Some(line.id),
            });
            return;
        }
        self.advance_past_current_line(reason, events);
    }

    fn advance_past_current_line(
        &mut self,
        reason: AdvanceReason,
        events: &mut Vec<PrompterEvent>,
    ) {
        let Some(from_line) = self
            .queue
            .get(self.pos)
            .and_then(|&idx| self.script.lines.get(idx))
            .map(|l| l.id.clone())
        else {
            self.wait_state = PrompterWaitState::EndOfScript;
            return;
        };

        self.next_carry_ms = match reason {
            AdvanceReason::VoiceOverrun => self
                .overrun_speaking_ms
                .saturating_add(MANUAL_ADVANCE_CARRY_MS),
            AdvanceReason::Manual => MANUAL_ADVANCE_CARRY_MS,
            AdvanceReason::VoiceSilence | AdvanceReason::FixedSpeed => 0,
        };
        if self.pos + 1 < self.queue.len() {
            self.pos += 1;
            self.reset_line_progress();
            self.wait_state = PrompterWaitState::Reading;
            let to_line = self.script.lines[self.queue[self.pos]].id.clone();
            events.push(PrompterEvent::LineAdvanced {
                from: from_line,
                to: to_line,
                reason,
            });
        } else {
            self.wait_state = PrompterWaitState::EndOfScript;
            self.suggest_press_space = false;
            self.next_carry_ms = 0;
            self.follow.set_line(None, None, self.clock_ms, 0);
            events.push(PrompterEvent::EndOfScript {
                should_auto_pause: self.config.pause_at_end_of_script,
            });
        }
    }

    fn maybe_update_learned_wpm(&mut self, manual_skip: bool, events: &mut Vec<PrompterEvent>) {
        if self.config.mode != PrompterMode::FollowVoice {
            return;
        }
        let Some(line) = self.current_line() else {
            return;
        };
        if line.word_count == 0 || self.line_speaking_ms == 0 {
            return;
        }
        let fraction = self.word_progress / line.word_count as f64;
        if manual_skip && fraction < self.config.advance_word_fraction {
            // Do not skew learned speed when a user skips a line before reading most of it.
            return;
        }
        let minutes = self.line_speaking_ms as f64 / 60_000.0;
        let measured =
            (line.word_count as f64 / minutes).clamp(f64::from(MIN_WPM), f64::from(MAX_WPM));
        let alpha = self.config.wpm_ema_alpha.clamp(0.0, 1.0);
        let prev_rounded = self.current_wpm();
        self.learned_wpm = ((1.0 - alpha) * self.learned_wpm + alpha * measured)
            .clamp(f64::from(MIN_WPM), f64::from(MAX_WPM));
        let next_rounded = self.current_wpm();
        if next_rounded != prev_rounded {
            events.push(PrompterEvent::LearnedWpmUpdated { wpm: next_rounded });
        }
    }

    fn reset_line_progress(&mut self) {
        self.word_progress = 0.0;
        self.last_word_index = 0;
        self.inline_pause_cursor = 0;
        self.line_speaking_ms = 0;
        self.overrun_speaking_ms = 0;
        self.silence_ms = 0;
        self.suggest_press_space = false;
        self.sync_follow_line();
    }

    fn is_current_line_finished(&self) -> bool {
        let Some(line) = self.current_line() else {
            return false;
        };
        self.word_progress >= line.word_count as f64
    }

    fn current_word_index_for_current_line(&self) -> usize {
        let Some(line) = self.current_line() else {
            return 0;
        };
        if line.word_count == 0 {
            return 0;
        }
        (self.word_progress.floor() as usize).min(line.word_count - 1)
    }

    fn emit_word_advance_if_changed(&mut self, line: &ScriptLine, events: &mut Vec<PrompterEvent>) {
        if line.word_count == 0 {
            return;
        }
        let idx = (self.word_progress.floor() as usize).min(line.word_count - 1);
        if idx > self.last_word_index {
            self.last_word_index = idx;
            events.push(PrompterEvent::WordAdvanced {
                line_id: line.id.clone(),
                word_index: idx,
            });
        }
    }

    /// Collects pause markers in [`Script::items`] immediately following `line_index` up to the
    /// next spoken line.
    fn trailing_pauses_after_line(&self, line_index: usize) -> Vec<PauseKind> {
        let mut seen_line = false;
        let mut pauses = Vec::new();
        for item in &self.script.items {
            match item {
                ScriptItem::Line { index } if *index == line_index => {
                    seen_line = true;
                }
                ScriptItem::Line { .. } if seen_line => break,
                ScriptItem::Pause(p) if seen_line => {
                    pauses.push(p.kind);
                }
                _ => {}
            }
        }
        pauses
    }

    fn remaining_words(&self) -> usize {
        if self.wait_state == PrompterWaitState::EndOfScript || self.queue.is_empty() {
            return 0;
        }
        let mut total = 0usize;
        if let Some(line) = self.current_line() {
            let spoken = (self.word_progress.floor() as usize).min(line.word_count);
            total = total.saturating_add(line.word_count.saturating_sub(spoken));
        }
        for &idx in self.queue.iter().skip(self.pos + 1) {
            if let Some(line) = self.script.lines.get(idx) {
                total = total.saturating_add(line.word_count);
            }
        }
        total
    }
}

/// Computes `(word_offset, PauseKind)` pairs for inline pauses inside `line.segments`.
fn inline_timed_pause_points(line: &ScriptLine) -> Vec<(usize, PauseKind)> {
    let mut words_seen = 0usize;
    let mut points = Vec::new();
    for seg in &line.segments {
        match seg {
            LineSegment::Text { text, .. } => {
                words_seen += text.split_whitespace().count();
            }
            LineSegment::Pause(kind) => {
                points.push((words_seen, *kind));
            }
            LineSegment::Note(_) => {}
        }
    }
    points
}
