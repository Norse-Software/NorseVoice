//! Follow voice with recognised words: aligning a word stream with the script (phase T5).
//!
//! Implements our design notes §4.6 inside the rules of
//! our design notes §7.3 (D17.19, D17.29, D17.32 point 11):
//!
//! - The recogniser runs on rolling windows (3 s every ~0.5 s), so the same words arrive several
//!   times with slightly different times and text. [`FollowAligner`] keeps one time line of heard
//!   words: a new window replaces what an older window said about the same stretch of time
//!   (dedupe by time), so repeated words never count twice.
//! - Words are normalised ([`normalize_word`]: lower case, no punctuation, simple accents folded,
//!   `æ`, `ø`, `å` kept, simple numbers as digits so "2", "to" and "two" agree) and compared with
//!   an edit distance plus a simple sound key ([`word_similarity`]).
//! - Fillers ("eh", "øh", "um", ...) are dropped. Words heard while the voice-activity detector
//!   said "silence" are dropped too, so a recogniser that "reads" the prompt in silence never moves
//!   the cursor.
//! - A local alignment (Smith–Waterman) of the latest heard words against the current line and
//!   the start of the next line finds where the speaker is. The cursor only moves when at least two
//!   words in a row match. It can move back (a restart of the line) but the aligner never changes
//!   the line or the take: that is up to [`crate::Prompter`] and §7.3 rules 3, 4 and 7.
//! - When the newest window is far behind the clock (a slow CPU), the aligner reports
//!   [`FollowState::Lagging`] and the prompter uses the voice-activity rules alone until the
//!   recogniser catches up (the UI note [`FOLLOW_CPU_NOTE`]).
//!
//! Times: every time is on one clock, the prompter clock ([`crate::Prompter::clock_ms`]), which is
//! the sum of all `dt_ms` passed to [`crate::Prompter::step`]. Window and word times are seconds on
//! that clock.

use crate::model::{Script, ScriptLine};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// How many script words [`initial_prompt`] gives the recogniser by default (research 06 §4.6).
pub const DEFAULT_PROMPT_WORDS: usize = 30;

/// UI note shown when Follow voice runs its recogniser on the CPU (D17.32 point 11).
pub const FOLLOW_CPU_NOTE: &str = "Runs on CPU, may lag";

/// Default lag (ms) between the clock and the newest window end before the recogniser counts as
/// lagging.
pub const DEFAULT_MAX_LAG_MS: u64 = 2500;

/// Default lag (ms) below which a lagging recogniser counts as caught up again.
pub const DEFAULT_RECOVER_LAG_MS: u64 = 1800;

/// Default voiced time (ms) without any new window before the recogniser counts as lagging.
pub const DEFAULT_STALE_VOICED_MS: u64 = 3000;

/// Fillers that are never matched against the script (already folded: lower case, repeated
/// letters once). Norwegian "er" and "å" are real words and are not here.
const FILLERS: &[&str] = &[
    "eh", "ehm", "øh", "øhm", "æh", "æhm", "hm", "m", "uh", "um", "uhm", "erm",
];

/// Alignment scores: a match scores `1 + similarity` (2 for an exact word).
const MISMATCH: f32 = -1.0;
/// A heard word with no script word (an inserted word).
const GAP_HEARD: f32 = -1.5;
/// A script word that was not heard (skipped by the speaker or dropped by the recogniser).
const GAP_SCRIPT: f32 = -0.7;
/// Positional prior per word of distance from the expected position (breaks ties).
const PRIOR_PER_WORD: f32 = 0.02;
/// Extra cost for ending in the next line, so ties stay in the current line.
const NEXT_LINE_PENALTY: f32 = 0.3;
/// Lowest alignment score that can move the cursor (the two newest words exact score 3.5; two
/// exact words just before one wrong word score about 1.6).
const MIN_SCORE: f32 = 1.5;
/// Speed range (words per minute) used to extrapolate from a confirmed word (research 05 §7.3).
const MIN_RATE_WPM: f64 = 90.0;
const MAX_RATE_WPM: f64 = 220.0;
/// Weight of each heard word relative to the one after it in the alignment.
const RECENCY: f32 = 0.75;
/// A heard word ending this close to the window end (ms) may be cut by the window edge.
const EDGE_MS: u64 = 150;
/// Voiced history kept for silence filtering and timing.
const VOICE_HISTORY_MS: u64 = 30_000;

/// One word from the recogniser, with times in seconds on the prompter clock.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecognizedWord {
    /// The word as the recogniser wrote it (punctuation and case are fine).
    pub text: String,
    /// Start in seconds on the prompter clock.
    pub start_s: f64,
    /// End in seconds on the prompter clock.
    pub end_s: f64,
    /// Probability `0..=1` (mean over the word's tokens).
    pub p: f32,
}

impl RecognizedWord {
    /// Creates a word.
    pub fn new(text: impl Into<String>, start_s: f64, end_s: f64, p: f32) -> Self {
        Self {
            text: text.into(),
            start_s,
            end_s,
            p,
        }
    }
}

/// The words the recogniser found in one window of audio.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecognizedWindow {
    /// Start of the window's audio in seconds on the prompter clock.
    pub start_s: f64,
    /// End of the window's audio in seconds on the prompter clock.
    pub end_s: f64,
    /// Words in time order. An empty list is a valid window (nothing recognised).
    pub words: Vec<RecognizedWord>,
}

impl RecognizedWindow {
    /// Creates a window from words that already carry prompter-clock times.
    pub fn new(start_s: f64, end_s: f64, words: Vec<RecognizedWord>) -> Self {
        Self {
            start_s,
            end_s,
            words,
        }
    }

    /// Creates a window of `len_s` seconds starting at `start_s` from words whose times are
    /// relative to the window start (as a recogniser returns them for a window of samples).
    pub fn from_relative(
        start_s: f64,
        len_s: f64,
        words: impl IntoIterator<Item = RecognizedWord>,
    ) -> Self {
        let words = words
            .into_iter()
            .map(|mut w| {
                w.start_s += start_s;
                w.end_s += start_s;
                w
            })
            .collect();
        Self {
            start_s,
            end_s: start_s + len_s.max(0.0),
            words,
        }
    }
}

/// Whether Follow voice uses recognised words right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FollowState {
    /// No word data yet: the voice-activity rules of research 05 §7.3 alone.
    #[default]
    VoiceOnly,
    /// Following recognised words: they correct the word cursor.
    Following,
    /// The recogniser is behind the clock: voice-activity rules alone until it catches up.
    /// The UI shows [`FOLLOW_CPU_NOTE`].
    Lagging,
}

impl FollowState {
    /// True when recognised words correct the cursor.
    pub fn uses_words(self) -> bool {
        self == FollowState::Following
    }
}

/// Status of word following for UI, IPC and MCP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FollowStatus {
    /// Current state.
    pub state: FollowState,
    /// Confidence `0..=1` of the last alignment (share of the latest heard words that matched).
    pub confidence: f32,
    /// Lag (ms) of the newest window behind the clock when it arrived.
    pub lag_ms: u64,
    /// Index in the current line of the last word the recogniser confirmed, if any.
    pub confirmed_word: Option<usize>,
}

/// Tuning for [`FollowAligner`]. All values are hypotheses (H) to be tried on hardware.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FollowConfig {
    /// Use recognised words when they arrive (`false` keeps the voice-activity rules alone).
    pub enabled: bool,
    /// Lag (ms) above which the recogniser counts as lagging.
    pub max_lag_ms: u64,
    /// Lag (ms) below which a lagging recogniser is used again.
    pub recover_lag_ms: u64,
    /// Voiced time (ms) without a new window before the recogniser counts as lagging.
    pub stale_voiced_ms: u64,
    /// Seconds at the start of a window that are trusted less than an older window (cut words).
    pub edge_guard_s: f64,
    /// Seconds of heard words kept.
    pub buffer_s: f64,
    /// Most recent heard words used in one alignment.
    pub max_recent_words: usize,
    /// Words of the next line included in the alignment.
    pub next_line_lookahead: usize,
    /// Similarity `0..=1` that counts as a match.
    pub match_threshold: f32,
    /// Words the cursor must be ahead before a correction moves it back (stops jitter).
    pub backward_hysteresis_words: f64,
    /// Most words added on top of the last confirmed word from the voiced time since it started.
    pub max_extrapolate_words: f64,
    /// Words below this probability are ignored.
    pub min_word_p: f32,
    /// Tolerance (ms) around a word when checking that the voice was on (the recogniser's times
    /// are 20–100 ms off).
    pub silence_tolerance_ms: u64,
    /// EMA weight for correcting the learned speed from confirmed words.
    pub wpm_alpha: f64,
    /// Rule 4 with words: one of this many last words of the line (or a word of the next line)
    /// must be confirmed, and the 1.5 s of continued voice count from the end of the line. The
    /// default 1 means the last word itself, whose end time is known; larger values extrapolate.
    pub line_end_tail_words: usize,
    /// A correction further ahead of the cursor than this (words, counting into the next line)
    /// must be seen in two windows in a row.
    pub max_forward_jump_words: f64,
}

impl Default for FollowConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_lag_ms: DEFAULT_MAX_LAG_MS,
            recover_lag_ms: DEFAULT_RECOVER_LAG_MS,
            stale_voiced_ms: DEFAULT_STALE_VOICED_MS,
            edge_guard_s: 0.25,
            buffer_s: 8.0,
            max_recent_words: 14,
            next_line_lookahead: 12,
            match_threshold: 0.75,
            backward_hysteresis_words: 1.5,
            max_extrapolate_words: 8.0,
            min_word_p: 0.02,
            silence_tolerance_ms: 150,
            wpm_alpha: 0.25,
            line_end_tail_words: 1,
            max_forward_jump_words: 6.0,
        }
    }
}

/// The aligner's own idea of where the speaker is.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FollowCursor {
    /// 0-based index in [`Script::lines`].
    pub line_index: usize,
    /// 0-based word in that line (the word after the last confirmed one).
    pub word_index: usize,
    /// Confidence `0..=1` of the alignment that set it.
    pub confidence: f32,
}

/// A correction from one window, for [`crate::Prompter`] to apply under the §7.3 rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FollowUpdate {
    /// Index in the current line of the last confirmed word (`word_count - 1` when the match is in
    /// the next line).
    pub anchor_word: usize,
    /// Estimated word progress now (`0..=word_count`): the confirmed word plus the speed (measured
    /// on this line, else the learned one) times the voiced time since that word started.
    pub estimate: f64,
    /// The speaker is already reading the next line, so every word of this one was reached.
    pub line_complete: bool,
    /// When the speaker started on the next line (ms), if `line_complete`.
    pub complete_since_ms: Option<u64>,
    /// Script words per voiced minute since the line started, once enough is confirmed.
    pub measured_wpm: Option<f64>,
    /// Confidence `0..=1`.
    pub confidence: f32,
    /// True when the correction moves back from the previous confirmed word (a restart).
    pub moved_back: bool,
}

/// What one [`FollowAligner::feed`] call did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FeedOutcome {
    /// New state, if it changed.
    pub state_changed: Option<FollowState>,
    /// A cursor correction, if the window gave new information while following.
    pub update: Option<FollowUpdate>,
}

/// A normalised word with its sound key.
#[derive(Clone, Debug, PartialEq)]
struct Tok {
    norm: String,
    key: String,
}

impl Tok {
    fn new(text: &str) -> Self {
        let norm = normalize_word(text);
        let key = sound_key(&norm);
        Self { norm, key }
    }
}

#[derive(Clone, Debug)]
struct LineToks {
    word_count: usize,
    /// `(word index in line, token)`; words that normalise to nothing ("—") are left out.
    toks: Vec<(usize, Tok)>,
}

#[derive(Clone, Debug)]
struct RegionTok {
    word: usize,
    in_next: bool,
    tok: Tok,
}

#[derive(Clone, Debug)]
struct Heard {
    tok: Tok,
    start_ms: u64,
    end_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Anchor {
    word: usize,
    in_next: bool,
    /// End of the heard word (newer anchors replace older ones).
    time_ms: u64,
    /// Start of the heard word: the speaker was at the start of `word` then. Words cut at the
    /// window edge have a wrong end, but a right start.
    start_ms: u64,
}

/// Voiced spans from the debounced voice-activity state.
#[derive(Clone, Debug, Default)]
struct VoiceHistory {
    spans: VecDeque<(u64, u64)>,
    open_since: Option<u64>,
    known_from: Option<u64>,
}

impl VoiceHistory {
    fn set(&mut self, active: bool, at_ms: u64) {
        self.known_from.get_or_insert(at_ms);
        match (active, self.open_since) {
            (true, None) => self.open_since = Some(at_ms),
            (false, Some(since)) => {
                self.spans.push_back((since, at_ms.max(since)));
                self.open_since = None;
            }
            _ => {}
        }
    }

    fn observe(&mut self, now_ms: u64) {
        self.known_from.get_or_insert(now_ms);
        while let Some(&(_, end)) = self.spans.front() {
            if end.saturating_add(VOICE_HISTORY_MS) < now_ms {
                self.spans.pop_front();
            } else {
                break;
            }
        }
    }

    fn voiced_ms(&self, from_ms: u64, to_ms: u64, now_ms: u64) -> u64 {
        if to_ms <= from_ms {
            return 0;
        }
        let overlap = |s: u64, e: u64| e.min(to_ms).saturating_sub(s.max(from_ms));
        let mut total: u64 = self.spans.iter().map(|&(s, e)| overlap(s, e)).sum();
        if let Some(since) = self.open_since {
            total += overlap(since, now_ms.max(since));
        }
        total
    }

    /// True when the voice was on around `[start, end]`, or when there is no voice data for it.
    fn heard_in_voice(&self, start_ms: u64, end_ms: u64, tol_ms: u64, now_ms: u64) -> bool {
        let Some(known) = self.known_from else {
            return true;
        };
        if end_ms.saturating_add(tol_ms) < known {
            return true;
        }
        self.voiced_ms(
            start_ms.saturating_sub(tol_ms),
            end_ms.saturating_add(tol_ms),
            now_ms,
        ) > 0
    }
}

/// Aligns a stream of recognised words with the script and keeps a cursor (line, word,
/// confidence). It never changes the line by itself: the owner calls [`Self::set_line`].
#[derive(Clone, Debug)]
pub struct FollowAligner {
    config: FollowConfig,
    lines: Vec<LineToks>,
    line: Option<usize>,
    next_line: Option<usize>,
    region: Vec<RegionTok>,
    line_start_ms: u64,
    carry_ms: u64,
    heard: Vec<Heard>,
    voice: VoiceHistory,
    state: FollowState,
    confidence: f32,
    last_anchor: Option<Anchor>,
    /// When the speaker finished the current line, once the recogniser confirmed its end.
    line_end_ms: Option<u64>,
    /// The recogniser saw the speaker start the current line over.
    line_restarted: bool,
    /// A big forward jump seen in one window, waiting for the next window to confirm it.
    pending_jump: Option<Anchor>,
    last_feed_ms: Option<u64>,
    last_lag_ms: u64,
    now_ms: u64,
}

impl FollowAligner {
    /// Tokenises `script` once. No line is current until [`Self::set_line`].
    pub fn new(script: &Script, config: FollowConfig) -> Self {
        let lines = script
            .lines
            .iter()
            .map(|line| LineToks {
                word_count: line.word_count,
                toks: line
                    .words()
                    .enumerate()
                    .map(|(i, w)| (i, Tok::new(w)))
                    .filter(|(_, t)| !t.norm.is_empty())
                    .collect(),
            })
            .collect();
        Self {
            config,
            lines,
            line: None,
            next_line: None,
            region: Vec::new(),
            line_start_ms: 0,
            carry_ms: 0,
            heard: Vec::new(),
            voice: VoiceHistory::default(),
            state: FollowState::VoiceOnly,
            confidence: 0.0,
            last_anchor: None,
            line_end_ms: None,
            line_restarted: false,
            pending_jump: None,
            last_feed_ms: None,
            last_lag_ms: 0,
            now_ms: 0,
        }
    }

    /// Returns the configuration.
    pub fn config(&self) -> &FollowConfig {
        &self.config
    }

    /// Replaces the configuration.
    pub fn set_config(&mut self, config: FollowConfig) {
        self.config = config;
    }

    /// Forgets heard words and the recogniser state (for example when the worker restarts).
    /// The current line and the voice history stay.
    pub fn reset(&mut self) {
        self.heard.clear();
        self.state = FollowState::VoiceOnly;
        self.confidence = 0.0;
        self.last_anchor = None;
        self.line_end_ms = None;
        self.line_restarted = false;
        self.pending_jump = None;
        self.last_feed_ms = None;
        self.last_lag_ms = 0;
    }

    /// Sets the line being read (and the next line in the prompter queue). Heard words that ended
    /// before `now_ms - carry_ms` are not used for the new line.
    pub fn set_line(
        &mut self,
        line: Option<usize>,
        next_line: Option<usize>,
        now_ms: u64,
        carry_ms: u64,
    ) {
        self.line = line.filter(|&l| l < self.lines.len());
        self.next_line = next_line.filter(|&l| l < self.lines.len());
        self.line_start_ms = now_ms;
        self.carry_ms = carry_ms;
        self.last_anchor = None;
        self.line_end_ms = None;
        self.line_restarted = false;
        self.pending_jump = None;
        self.confidence = 0.0;
        self.region.clear();
        if let Some(l) = self.line {
            for (word, tok) in &self.lines[l].toks {
                self.region.push(RegionTok {
                    word: *word,
                    in_next: false,
                    tok: tok.clone(),
                });
            }
        }
        if let Some(n) = self.next_line {
            for (word, tok) in self.lines[n]
                .toks
                .iter()
                .take(self.config.next_line_lookahead)
            {
                self.region.push(RegionTok {
                    word: *word,
                    in_next: true,
                    tok: tok.clone(),
                });
            }
        }
    }

    /// Current line index, if any.
    pub fn line(&self) -> Option<usize> {
        self.line
    }

    /// Next line index, if any.
    pub fn next_line(&self) -> Option<usize> {
        self.next_line
    }

    /// Records that the voice started (`active`) or stopped at `at_ms`. Give the time the speech
    /// itself started or stopped (the debounced change minus the onset hold or the hangover), so
    /// words heard in silence can be told apart from words heard in speech.
    pub fn set_voice(&mut self, active: bool, at_ms: u64) {
        self.voice.set(active, at_ms);
    }

    /// Voiced time (ms) between `from_ms` and `to_ms`.
    pub fn voiced_ms(&self, from_ms: u64, to_ms: u64) -> u64 {
        self.voice.voiced_ms(from_ms, to_ms, self.now_ms.max(to_ms))
    }

    /// Moves the clock to `now_ms`. Returns the new state when the recogniser went stale
    /// (no window for [`FollowConfig::stale_voiced_ms`] of voiced time).
    pub fn tick(&mut self, now_ms: u64) -> Option<FollowState> {
        self.now_ms = self.now_ms.max(now_ms);
        self.voice.observe(self.now_ms);
        if self.state == FollowState::Following
            && let Some(last) = self.last_feed_ms
            && self.voice.voiced_ms(last, self.now_ms, self.now_ms) > self.config.stale_voiced_ms
        {
            self.state = FollowState::Lagging;
            return Some(self.state);
        }
        None
    }

    /// Current state.
    pub fn state(&self) -> FollowState {
        self.state
    }

    /// Status for UI and IPC.
    pub fn status(&self) -> FollowStatus {
        FollowStatus {
            state: self.state,
            confidence: self.confidence,
            lag_ms: self.last_lag_ms,
            confirmed_word: self
                .last_anchor
                .map(|a| self.anchor_word_in_line(a))
                .filter(|_| self.line.is_some()),
        }
    }

    /// The aligner's cursor: the word after the last confirmed one, if any.
    pub fn cursor(&self) -> Option<FollowCursor> {
        let a = self.last_anchor?;
        let line_index = if a.in_next {
            self.next_line?
        } else {
            self.line?
        };
        let wc = self.lines[line_index].word_count;
        Some(FollowCursor {
            line_index,
            word_index: (a.word + 1).min(wc.saturating_sub(1)),
            confidence: self.confidence,
        })
    }

    /// True when the recogniser has confirmed a word of the current line.
    pub fn has_line_anchor(&self) -> bool {
        self.last_anchor.is_some()
    }

    /// When the speaker finished the current line (ms), once the recogniser confirmed one of the
    /// last [`FollowConfig::line_end_tail_words`] words of it or a word of the next line.
    pub fn line_end_ms(&self) -> Option<u64> {
        self.line_end_ms
    }

    fn anchor_word_in_line(&self, a: Anchor) -> usize {
        if a.in_next {
            self.line
                .map_or(0, |l| self.lines[l].word_count.saturating_sub(1))
        } else {
            a.word
        }
    }

    /// Feeds one recogniser window received at `now_ms`. `expected_word` is the prompter's current
    /// word progress (breaks ties between repeated phrases) and `wpm` its learned speed (used to
    /// extrapolate from the last confirmed word).
    pub fn feed(
        &mut self,
        window: &RecognizedWindow,
        now_ms: u64,
        expected_word: f64,
        wpm: f64,
    ) -> FeedOutcome {
        let mut out = FeedOutcome::default();
        self.now_ms = self.now_ms.max(now_ms);
        let now_ms = self.now_ms;
        if !window.start_s.is_finite() || !window.end_s.is_finite() {
            return out;
        }
        let end_ms = secs_to_ms(window.end_s);
        let lag = now_ms.saturating_sub(end_ms);
        self.last_feed_ms = Some(now_ms);
        self.last_lag_ms = lag;
        self.merge(window);
        let prev = self.state;
        self.state = match prev {
            FollowState::VoiceOnly | FollowState::Following => {
                if lag > self.config.max_lag_ms {
                    FollowState::Lagging
                } else {
                    FollowState::Following
                }
            }
            FollowState::Lagging => {
                if lag <= self.config.recover_lag_ms {
                    FollowState::Following
                } else {
                    FollowState::Lagging
                }
            }
        };
        if self.state != prev {
            out.state_changed = Some(self.state);
        }
        if self.state == FollowState::Following {
            out.update = self.align(expected_word, wpm, end_ms);
        }
        out
    }

    /// Merges a window into the heard time line: the window's words replace older words from
    /// `window.start + edge_guard` on (the newest window has the most context), and the window's
    /// own words before that point are kept only if nothing older covers them.
    fn merge(&mut self, window: &RecognizedWindow) {
        let start_ms = secs_to_ms(window.start_s);
        let end_ms = secs_to_ms(window.end_s);
        let cut_ms = start_ms.saturating_add(secs_to_ms(self.config.edge_guard_s));
        let covered_until = self.heard.last().map(|h| h.end_ms);
        self.heard.retain(|h| h.start_ms < cut_ms);
        let lo = start_ms.saturating_sub(500);
        let hi = end_ms.saturating_add(500);
        for w in &window.words {
            if !w.start_s.is_finite() || !w.end_s.is_finite() || w.p < self.config.min_word_p {
                continue;
            }
            let s = secs_to_ms(w.start_s);
            let e = secs_to_ms(w.end_s).max(s);
            if s < lo || e > hi {
                continue;
            }
            if s < cut_ms && covered_until.is_some_and(|c| s < c) {
                continue;
            }
            let tok = Tok::new(&w.text);
            if tok.norm.is_empty() || is_filler_word(&tok.norm) {
                continue;
            }
            self.heard.push(Heard {
                tok,
                start_ms: s,
                end_ms: e,
            });
        }
        self.heard.sort_by_key(|h| h.start_ms);
        // Two words that overlap in time with the same text are one word.
        self.heard
            .dedup_by(|b, a| a.tok.norm == b.tok.norm && b.start_ms < a.end_ms);
        let keep_from = self
            .now_ms
            .saturating_sub(secs_to_ms(self.config.buffer_s.max(1.0)));
        self.heard.retain(|h| h.end_ms >= keep_from);
    }

    fn align(&mut self, expected_word: f64, wpm: f64, window_end_ms: u64) -> Option<FollowUpdate> {
        let line = self.line?;
        let word_count = self.lines[line].word_count;
        if self.region.is_empty() || word_count == 0 {
            return None;
        }
        let from_ms = self.line_start_ms.saturating_sub(self.carry_ms);
        let tol = self.config.silence_tolerance_ms;
        let recent: Vec<&Heard> = self
            .heard
            .iter()
            .filter(|h| h.end_ms >= from_ms)
            .filter(|h| {
                self.voice
                    .heard_in_voice(h.start_ms, h.end_ms, tol, self.now_ms)
            })
            .collect();
        let take = recent.len().min(self.config.max_recent_words.max(2));
        let heard = &recent[recent.len() - take..];
        if heard.len() < 2 {
            return None;
        }

        let expected_j = self
            .region
            .iter()
            .position(|r| !r.in_next && r.word as f64 >= expected_word.floor())
            .unwrap_or_else(|| self.region.iter().filter(|r| !r.in_next).count())
            + 1;
        let heard_toks: Vec<&Tok> = heard.iter().map(|h| &h.tok).collect();
        let region_toks: Vec<&Tok> = self.region.iter().map(|r| &r.tok).collect();
        let path = align_tail(
            &heard_toks,
            &region_toks,
            self.config.match_threshold,
            expected_j,
            |j| self.region[j].in_next,
        )?;

        // Confidence: share of the latest heard words (up to 6) that matched.
        let n = heard.len();
        let tail_from = n.saturating_sub(6);
        let matched_tail = path
            .iter()
            .filter(|s| s.matched && s.r >= tail_from)
            .count();
        self.confidence = matched_tail as f32 / (n - tail_from) as f32;

        // The anchor is the latest of two heard words in a row that both matched whole script
        // words, at most one skipped script word apart.
        let q = (1..path.len()).rev().find(|&q| {
            let (a, b) = (path[q - 1], path[q]);
            a.full && b.full && b.r == a.r + 1 && b.s > a.s && b.s - a.s <= 2
        })?;
        let step = path[q];
        // Adjacent in the script too (no skipped word): strong enough to confirm the end of the
        // line or to measure the speed.
        let strict = path[q].s == path[q - 1].s + 1;
        let rt = &self.region[step.s];
        let anchor = Anchor {
            word: rt.word,
            in_next: rt.in_next,
            time_ms: heard[step.r].end_ms,
            start_ms: heard[step.r].start_ms,
        };
        if let Some(last) = self.last_anchor
            && (anchor.time_ms <= last.time_ms
                || (anchor.word == last.word && anchor.in_next == last.in_next))
        {
            // Old news or the same word again (a repeated window): no correction.
            return None;
        }
        // A big jump ahead (or into the next line) must be seen in two windows in a row, so one
        // unlucky window (wrong words that happen to be in the script) cannot move the cursor far.
        let position = if anchor.in_next {
            word_count + anchor.word
        } else {
            anchor.word
        };
        // Faster than any reader since the last confirmed word is not believed at once either.
        let too_fast = self.last_anchor.is_some_and(|last| {
            let last_pos = if last.in_next {
                word_count + last.word
            } else {
                last.word
            };
            let dt_min = anchor.time_ms.saturating_sub(last.time_ms) as f64 / 60_000.0;
            position > last_pos && (position - last_pos) as f64 > dt_min * MAX_RATE_WPM * 1.2 + 2.0
        });
        if too_fast || position as f64 - expected_word > self.config.max_forward_jump_words {
            let confirmed = self
                .pending_jump
                .is_some_and(|p| p.in_next == anchor.in_next && p.word.abs_diff(anchor.word) <= 2);
            if !confirmed {
                self.pending_jump = Some(anchor);
                return None;
            }
        }
        self.pending_jump = None;

        let complete_since_ms = if anchor.in_next {
            path.iter()
                .find(|s| s.matched && self.region[s.s].in_next)
                .map(|s| heard[s.r].start_ms)
        } else {
            None
        };
        let moved_back = self
            .last_anchor
            .is_some_and(|last| !last.in_next && !anchor.in_next && anchor.word < last.word);
        if moved_back {
            self.line_restarted = true;
        }
        // Script words per voiced minute since the line started (skipped words included, which is
        // what the cursor needs). Not after a restart or when the line began mid-speech.
        let mut measured_wpm = None;
        if strict
            && !self.line_restarted
            && self.carry_ms == 0
            && !anchor.in_next
            && anchor.word >= 3
        {
            let voiced = self
                .voice
                .voiced_ms(self.line_start_ms, anchor.start_ms, self.now_ms);
            if voiced >= 1000 {
                measured_wpm = Some(anchor.word as f64 / (voiced as f64 / 60_000.0));
            }
        }
        let wpm = measured_wpm
            .map_or(wpm, |m| 0.5 * (wpm + m.clamp(MIN_RATE_WPM, MAX_RATE_WPM)))
            .max(1.0);
        let estimate = if anchor.in_next {
            word_count as f64
        } else {
            let voiced =
                self.voice
                    .voiced_ms(anchor.start_ms, self.now_ms, self.now_ms) as f64;
            let extra = (voiced / 60_000.0 * wpm).min(self.config.max_extrapolate_words);
            (anchor.word as f64 + extra).min(word_count as f64)
        };
        self.last_anchor = Some(anchor);
        let tail = self.config.line_end_tail_words.max(1);
        self.line_end_ms = if anchor.in_next {
            let since = complete_since_ms.unwrap_or(anchor.time_ms);
            Some(self.line_end_ms.map_or(since, |e| e.min(since)))
        } else if anchor.word + tail >= word_count {
            if !strict || anchor.time_ms + EDGE_MS > window_end_ms {
                // Not a strict pair, or the word touches the window edge (it may be cut and its
                // end is not the real end): wait for a better window.
                self.line_end_ms
            } else {
                let left = (word_count - 1 - anchor.word) as f64;
                Some(anchor.time_ms + (left / wpm * 60_000.0) as u64)
            }
        } else {
            None
        };
        Some(FollowUpdate {
            anchor_word: self.anchor_word_in_line(anchor),
            estimate,
            line_complete: anchor.in_next,
            complete_since_ms,
            measured_wpm,
            confidence: self.confidence,
            moved_back,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PathStep {
    r: usize,
    s: usize,
    /// The words match (a cut word at the window edge may match its script word as a prefix).
    matched: bool,
    /// The words match as whole words; only these can confirm a position.
    full: bool,
}

/// Local alignment that must end at the last heard word (trailing heard words cost
/// [`GAP_HEARD`] each). Scores are weighted by recency ([`RECENCY`]). Returns the diagonal steps in order, or `None` without a usable match.
fn align_tail(
    heard: &[&Tok],
    region: &[&Tok],
    threshold: f32,
    expected_j: usize,
    in_next: impl Fn(usize) -> bool,
) -> Option<Vec<PathStep>> {
    const STOP: u8 = 0;
    const DIAG: u8 = 1;
    const UP: u8 = 2;
    const LEFT: u8 = 3;
    let n = heard.len();
    let m = region.len();
    let w = m + 1;
    let mut h = vec![0f32; (n + 1) * w];
    let mut dir = vec![STOP; (n + 1) * w];
    let mut matched = vec![false; (n + 1) * w];
    let mut full = vec![false; (n + 1) * w];
    for i in 1..=n {
        for j in 1..=m {
            // The newest heard word counts fully, each older one a little less, so a restart
            // wins over a long chain of older matches after two or three words.
            let weight = RECENCY.powi((n - i) as i32);
            let whole = word_similarity_tok(heard[i - 1], region[j - 1]);
            let mut sim = whole;
            if i == n {
                // The newest word is often cut at the window edge ("prof" for "profile").
                sim = sim.max(prefix_similarity(heard[i - 1], region[j - 1]));
            }
            let is_match = sim >= threshold;
            let step = if is_match { 1.0 + sim } else { MISMATCH };
            let diag = h[(i - 1) * w + j - 1] + weight * step;
            let up = h[(i - 1) * w + j] + weight * GAP_HEARD;
            let left = h[i * w + j - 1] + weight * GAP_SCRIPT;
            let (mut best, mut d) = (0.0, STOP);
            if diag > best {
                (best, d) = (diag, DIAG);
            }
            if up > best {
                (best, d) = (up, UP);
            }
            if left > best {
                (best, d) = (left, LEFT);
            }
            h[i * w + j] = best;
            dir[i * w + j] = d;
            matched[i * w + j] = d == DIAG && is_match;
            full[i * w + j] = d == DIAG && whole >= threshold;
        }
    }
    let mut best_j = None;
    let mut best_adj = f32::MIN;
    for j in 1..=m {
        let score = h[n * w + j];
        if score < MIN_SCORE {
            continue;
        }
        let mut adj = score - PRIOR_PER_WORD * (j as f32 - expected_j as f32).abs();
        if in_next(j - 1) {
            adj -= NEXT_LINE_PENALTY;
        }
        if adj > best_adj {
            best_adj = adj;
            best_j = Some(j);
        }
    }
    let (mut i, mut j) = (n, best_j?);
    let mut path = Vec::new();
    while i > 0 && j > 0 {
        match dir[i * w + j] {
            DIAG => {
                path.push(PathStep {
                    r: i - 1,
                    s: j - 1,
                    matched: matched[i * w + j],
                    full: full[i * w + j],
                });
                i -= 1;
                j -= 1;
            }
            UP => i -= 1,
            LEFT => j -= 1,
            _ => break,
        }
    }
    path.reverse();
    Some(path)
}

fn secs_to_ms(s: f64) -> u64 {
    if s.is_finite() && s > 0.0 {
        (s * 1000.0).round() as u64
    } else {
        0
    }
}

/// Normalises a word for matching: lower case, letters and digits only, simple accents folded
/// (`é` → `e`, `ä` → `æ`, `ö` → `ø`; `æ`, `ø`, `å` kept), hyphens and apostrophes removed, and
/// simple Norwegian and English number words written as digits ("to", "two" and "2" all become
/// "2"; "tjueen", "enogtjue" and "twenty-one" become "21").
pub fn normalize_word(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars().flat_map(char::to_lowercase) {
        let c = match c {
            'à' | 'á' | 'â' | 'ã' => 'a',
            'ä' => 'æ',
            'ö' => 'ø',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            c => c,
        };
        if c.is_alphanumeric() {
            out.push(c);
        }
    }
    if !out.is_empty() && out.chars().all(|c| c.is_ascii_digit()) {
        let trimmed = out.trim_start_matches('0');
        return if trimmed.is_empty() {
            "0".to_owned()
        } else {
            trimmed.to_owned()
        };
    }
    match number_word(&out) {
        Some(n) => n.to_string(),
        None => out,
    }
}

const UNITS: &[(&str, u32)] = &[
    ("null", 0),
    ("zero", 0),
    ("en", 1),
    ("ei", 1),
    ("ett", 1),
    ("one", 1),
    ("to", 2),
    ("two", 2),
    ("tre", 3),
    ("three", 3),
    ("fire", 4),
    ("four", 4),
    ("fem", 5),
    ("five", 5),
    ("seks", 6),
    ("six", 6),
    ("sju", 7),
    ("syv", 7),
    ("seven", 7),
    ("åtte", 8),
    ("eight", 8),
    ("ni", 9),
    ("nine", 9),
];

const TEENS: &[(&str, u32)] = &[
    ("ti", 10),
    ("ten", 10),
    ("elleve", 11),
    ("eleven", 11),
    ("tolv", 12),
    ("twelve", 12),
    ("tretten", 13),
    ("thirteen", 13),
    ("fjorten", 14),
    ("fourteen", 14),
    ("femten", 15),
    ("fifteen", 15),
    ("seksten", 16),
    ("sixteen", 16),
    ("sytten", 17),
    ("seventeen", 17),
    ("atten", 18),
    ("eighteen", 18),
    ("nitten", 19),
    ("nineteen", 19),
    ("hundre", 100),
    ("hundred", 100),
    ("tusen", 1000),
    ("thousand", 1000),
];

const TENS: &[(&str, u32)] = &[
    ("tjue", 20),
    ("twenty", 20),
    ("tretti", 30),
    ("tredve", 30),
    ("thirty", 30),
    ("førti", 40),
    ("firti", 40),
    ("forty", 40),
    ("femti", 50),
    ("fifty", 50),
    ("seksti", 60),
    ("sixty", 60),
    ("sytti", 70),
    ("søtti", 70),
    ("seventy", 70),
    ("åtti", 80),
    ("eighty", 80),
    ("nitti", 90),
    ("ninety", 90),
];

fn lookup(table: &[(&str, u32)], word: &str) -> Option<u32> {
    table.iter().find(|(w, _)| *w == word).map(|(_, n)| *n)
}

/// Simple number words: units, teens, tens, "tjueen"/"twentyone" and "enogtjue".
fn number_word(word: &str) -> Option<u32> {
    if word.is_empty() {
        return None;
    }
    if let Some(n) = lookup(UNITS, word)
        .or_else(|| lookup(TEENS, word))
        .or_else(|| lookup(TENS, word))
    {
        return Some(n);
    }
    for (tens, t) in TENS {
        if let Some(rest) = word.strip_prefix(tens)
            && let Some(u) = lookup(UNITS, rest).filter(|&u| u > 0)
        {
            return Some(t + u);
        }
    }
    if let Some(pos) = word.find("og") {
        let (unit, tens) = (&word[..pos], &word[pos + 2..]);
        if let (Some(u), Some(t)) = (lookup(UNITS, unit).filter(|&u| u > 0), lookup(TENS, tens)) {
            return Some(t + u);
        }
    }
    None
}

/// True when a word is a hesitation ("eh", "øhm", "ummm"). Takes raw or normalised text.
pub fn is_filler_word(word: &str) -> bool {
    let mut folded = String::new();
    let mut last = None;
    for c in word.chars().flat_map(char::to_lowercase) {
        if !c.is_alphanumeric() {
            continue;
        }
        if last != Some(c) {
            folded.push(c);
        }
        last = Some(c);
    }
    !folded.is_empty() && FILLERS.contains(&folded.as_str())
}

/// A rough sound key: common spelling variants made equal and doubled letters folded.
fn sound_key(norm: &str) -> String {
    let chars: Vec<char> = norm.chars().collect();
    let mut out = String::with_capacity(norm.len());
    let mut i = 0;
    while i < chars.len() {
        let next = chars.get(i + 1).copied();
        let piece: &str = match (chars[i], next) {
            ('p', Some('h')) => {
                i += 1;
                "f"
            }
            ('t', Some('h')) | ('d', Some('t')) => {
                i += 1;
                "t"
            }
            ('c', Some('k')) => {
                i += 1;
                "k"
            }
            ('h', Some('v' | 'j')) if i == 0 => "",
            ('g', Some('j')) | ('k', Some('j')) => {
                i += 1;
                "j"
            }
            ('c' | 'q', _) => "k",
            ('z', _) => "s",
            ('w', _) => "v",
            ('x', _) => "ks",
            ('y', _) => "i",
            (c, _) => {
                out.push(c);
                ""
            }
        };
        out.push_str(piece);
        i += 1;
    }
    let mut folded = String::with_capacity(out.len());
    let mut last = None;
    for c in out.chars() {
        if last != Some(c) {
            folded.push(c);
        }
        last = Some(c);
    }
    folded
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn word_similarity_tok(a: &Tok, b: &Tok) -> f32 {
    if a.norm == b.norm {
        return 1.0;
    }
    if a.norm.is_empty() || b.norm.is_empty() {
        return 0.0;
    }
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if digits(&a.norm) || digits(&b.norm) {
        // Different numbers, or a number and a word, never match.
        return 0.0;
    }
    if a.key == b.key {
        return 0.9;
    }
    let ac: Vec<char> = a.norm.chars().collect();
    let bc: Vec<char> = b.norm.chars().collect();
    let len = ac.len().max(bc.len());
    let sim = 1.0 - levenshtein(&ac, &bc) as f32 / len as f32;
    if ac.len().min(bc.len()) <= 3 {
        // One letter off in a short word is a different word ("to" / "tå").
        sim.min(0.6)
    } else {
        sim
    }
}

/// A word cut at the end of a window: at least two letters and half of the script word, and a
/// prefix of it, counts as a match at the threshold.
fn prefix_similarity(heard: &Tok, script: &Tok) -> f32 {
    let h = heard.norm.chars().count();
    let s = script.norm.chars().count();
    if h >= 2 && h < s && 2 * h >= s && script.norm.starts_with(&heard.norm) {
        0.75
    } else {
        0.0
    }
}

/// Similarity `0..=1` of two words after [`normalize_word`]: 1 for the same word, 0.9 for the
/// same sound key, otherwise one minus the relative edit distance (short words need an exact or
/// sound match).
pub fn word_similarity(a: &str, b: &str) -> f32 {
    word_similarity_tok(&Tok::new(a), &Tok::new(b))
}

/// The next `max_words` script words as a prompt for the recogniser (`initial_prompt` in
/// whisper.cpp), starting at word `first_word` of the first line given and continuing through the
/// following lines. Words are written as in the script.
pub fn initial_prompt<'a>(
    lines: impl IntoIterator<Item = &'a ScriptLine>,
    first_word: usize,
    max_words: usize,
) -> String {
    let mut out = String::new();
    let mut taken = 0;
    for (n, line) in lines.into_iter().enumerate() {
        let skip = if n == 0 { first_word } else { 0 };
        for word in line.words().skip(skip) {
            if taken >= max_words {
                return out;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
            taken += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_text;

    #[test]
    fn normalises_case_punctuation_accents_and_norwegian_letters() {
        assert_eq!(normalize_word("Først,"), "først");
        assert_eq!(normalize_word("ÅPNER!"), "åpner");
        assert_eq!(normalize_word("«Blåbærsyltetøy»"), "blåbærsyltetøy");
        assert_eq!(normalize_word("Café"), "cafe");
        assert_eq!(normalize_word("för"), "før");
        assert_eq!(normalize_word("e-post"), "epost");
        assert_eq!(normalize_word("don't"), "dont");
        assert_eq!(normalize_word("—"), "");
    }

    #[test]
    fn simple_numbers_agree_as_written_and_spoken() {
        for (a, b) in [
            ("2", "to"),
            ("2", "two"),
            ("3.", "tre"),
            ("21", "tjueen"),
            ("21", "enogtjue"),
            ("21", "twenty-one"),
            ("7", "syv"),
            ("7", "sju"),
            ("40", "førti"),
            ("08", "åtte"),
            ("100", "hundre"),
        ] {
            assert_eq!(normalize_word(a), normalize_word(b), "{a} vs {b}");
        }
        assert_eq!(normalize_word("2026"), "2026");
        assert_ne!(normalize_word("tre"), normalize_word("4"));
        assert_eq!(word_similarity("3", "4"), 0.0);
        // "Tog" (train) is not a number.
        assert_eq!(normalize_word("tog"), "tog");
    }

    #[test]
    fn similarity_tolerates_spelling_but_not_short_word_changes() {
        assert_eq!(word_similarity("Hello,", "hello"), 1.0);
        assert!(word_similarity("tester", "testar") >= 0.75);
        assert!(word_similarity("photo", "foto") >= 0.75);
        assert!(word_similarity("hvem", "vem") >= 0.75);
        assert!(word_similarity("mikrofonen", "mikrofon") >= 0.75);
        assert!(word_similarity("to", "tå") < 0.75);
        assert!(word_similarity("cat", "hat") < 0.75);
        assert!(word_similarity("alpha", "zebra") < 0.75);
    }

    #[test]
    fn fillers_are_recognised_in_both_languages() {
        for f in ["eh", "Ehhh...", "øh", "øhm", "um", "Ummm", "hmm", "æh"] {
            assert!(is_filler_word(f), "{f}");
        }
        for w in ["er", "å", "en", "uhyre", "home"] {
            assert!(!is_filler_word(w), "{w}");
        }
    }

    #[test]
    fn initial_prompt_takes_the_next_words_across_lines() {
        let script = parse_text("One two three four. Five six seven.\nEight nine ten eleven.\n");
        let p = initial_prompt(script.lines.iter(), 2, 30);
        assert_eq!(p, "three four. Five six seven. Eight nine ten eleven.");
        let p = initial_prompt(script.lines.iter(), 0, 5);
        assert_eq!(p, "One two three four. Five");
        assert_eq!(initial_prompt(script.lines.iter().skip(9), 0, 30), "");
    }

    fn words(list: &[(&str, f64, f64)]) -> Vec<RecognizedWord> {
        list.iter()
            .map(|&(t, s, e)| RecognizedWord::new(t, s, e, 0.9))
            .collect()
    }

    #[test]
    fn merge_replaces_overlapping_time_and_keeps_older_words() {
        let script = parse_text("Alpha bravo charlie delta echo foxtrot golf hotel.\n");
        let mut a = FollowAligner::new(&script, FollowConfig::default());
        a.set_line(Some(0), None, 0, 0);
        a.feed(
            &RecognizedWindow::new(
                0.0,
                3.0,
                words(&[
                    ("alpha", 0.1, 0.4),
                    ("bravo", 0.5, 0.9),
                    ("charlie", 1.0, 1.4),
                    ("dalta", 1.5, 1.9),
                ]),
            ),
            3100,
            0.0,
            150.0,
        );
        // The next window overlaps from 0.5 s: its version of the same words wins, "alpha" stays.
        a.feed(
            &RecognizedWindow::new(
                0.5,
                3.5,
                words(&[
                    ("bravo", 0.52, 0.92),
                    ("charlie", 1.02, 1.42),
                    ("delta", 1.52, 1.92),
                    ("echo", 2.0, 2.4),
                ]),
            ),
            3600,
            0.0,
            150.0,
        );
        let texts: Vec<&str> = a.heard.iter().map(|h| h.tok.norm.as_str()).collect();
        assert_eq!(texts, ["alpha", "bravo", "charlie", "delta", "echo"]);
    }

    #[test]
    fn alignment_finds_position_despite_wrong_inserted_and_skipped_words() {
        let script = parse_text(
            "Alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima.\n",
        );
        let mut a = FollowAligner::new(&script, FollowConfig::default());
        a.set_line(Some(0), None, 0, 0);
        // "charlie" wrong, "eh" filler, "delta" skipped, "banana" inserted.
        let w = words(&[
            ("Alpha", 0.0, 0.3),
            ("bravo", 0.4, 0.7),
            ("garlic", 0.8, 1.1),
            ("eh", 1.2, 1.3),
            ("echo", 1.4, 1.7),
            ("banana", 1.8, 2.0),
            ("foxtrot", 2.1, 2.4),
            ("golf", 2.5, 2.8),
        ]);
        let out = a.feed(&RecognizedWindow::new(0.0, 3.0, w), 3000, 5.0, 150.0);
        assert_eq!(out.state_changed, Some(FollowState::Following));
        let up = out.update.expect("update");
        assert_eq!(up.anchor_word, 6, "golf");
        assert!(!up.line_complete);
        assert_eq!(a.cursor().unwrap().word_index, 7);
        assert!(up.confidence > 0.5);
    }

    #[test]
    fn same_window_twice_gives_no_second_update() {
        let script = parse_text("Alpha bravo charlie delta echo foxtrot.\n");
        let mut a = FollowAligner::new(&script, FollowConfig::default());
        a.set_line(Some(0), None, 0, 0);
        let win = RecognizedWindow::new(
            0.0,
            2.0,
            words(&[
                ("alpha", 0.0, 0.3),
                ("bravo", 0.4, 0.7),
                ("charlie", 0.8, 1.1),
            ]),
        );
        assert!(a.feed(&win, 2100, 0.0, 150.0).update.is_some());
        assert!(a.feed(&win, 2600, 0.0, 150.0).update.is_none());
        assert!(a.feed(&win, 3100, 0.0, 150.0).update.is_none());
    }

    #[test]
    fn next_line_words_mark_the_line_complete() {
        let script = parse_text("Alpha bravo charlie delta.\nEcho foxtrot golf hotel.\n");
        let mut a = FollowAligner::new(&script, FollowConfig::default());
        a.set_line(Some(0), Some(1), 0, 0);
        let win = RecognizedWindow::new(
            0.0,
            3.0,
            words(&[
                ("charlie", 0.0, 0.3),
                ("delta", 0.4, 0.7),
                ("echo", 1.0, 1.3),
                ("foxtrot", 1.4, 1.7),
            ]),
        );
        let up = a.feed(&win, 3000, 3.0, 150.0).update.expect("update");
        assert!(up.line_complete);
        assert_eq!(up.complete_since_ms, Some(1000));
        assert_eq!(up.estimate, 4.0);
        assert_eq!(a.cursor().unwrap().line_index, 1);
    }

    #[test]
    fn lag_and_staleness_switch_to_lagging_and_back() {
        let script = parse_text("Alpha bravo charlie delta.\n");
        let mut a = FollowAligner::new(&script, FollowConfig::default());
        a.set_line(Some(0), None, 0, 0);
        let empty = |end: f64| RecognizedWindow::new(end - 3.0, end, Vec::new());
        assert_eq!(
            a.feed(&empty(3.0), 3500, 0.0, 150.0).state_changed,
            Some(FollowState::Following)
        );
        // 3 s behind the clock.
        assert_eq!(
            a.feed(&empty(4.0), 7000, 0.0, 150.0).state_changed,
            Some(FollowState::Lagging)
        );
        // 2 s behind: still lagging (recovery needs <= 1.8 s).
        assert_eq!(a.feed(&empty(5.5), 7500, 0.0, 150.0).state_changed, None);
        assert_eq!(
            a.feed(&empty(7.0), 8000, 0.0, 150.0).state_changed,
            Some(FollowState::Following)
        );
        // No window during 3 s of voice: stale.
        a.set_voice(true, 8000);
        assert_eq!(a.tick(10_000), None);
        assert_eq!(a.tick(11_100), Some(FollowState::Lagging));
    }
}
