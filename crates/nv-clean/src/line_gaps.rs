//! "Clean gaps between lines" (D17.47): the stretch between two teleprompter lines (a breath, the
//! key or mouse click of Next line, lip smacks) becomes a natural pause of room tone.
//!
//! The teleprompter knows where every line starts and ends (its line takes). Around each line
//! change this module finds where the speech of the line before ends and where the next line's
//! first word starts, and plans to replace everything in between with room tone
//! ([`SilenceFill::RoomTone`], crossfaded by the player and the exporter) and to cut the middle so
//! the pause is [`LineGapConfig::pause_ms`] long, counted from the last word to the next one. The
//! same is done before the first line and after the last one, with half a pause.
//!
//! It is careful: speech is found as voiced sound (a pitch) with room for the consonants around
//! it and a guard on both sides, so a cut never reaches into a word. A line change where the
//! speech runs across it, a line without speech, or a soundboard sound in the gap is left as it
//! is and reported ([`UnsureLineGap`]). Nothing here touches audio: the plan becomes ordinary
//! edits ([`LineGapPlan::ops`]), one undo step, and the recording files stay as they are.

use crate::audio::{slice_rms_db, validate_interleaved};
use crate::breath::estimate_short_frame_levels;
use crate::dsp::{downmix_mono, voiced_periodicity};
use crate::error::{CleanError, Result};
use crate::job::CancelToken;
use crate::room_tone::DEFAULT_CROSSFADE_MS;
use nv_record::edits::{Op, SilenceFill};
use serde::{Deserialize, Serialize};

/// The pause left between two lines when nothing else is asked for (ms).
pub const DEFAULT_LINE_GAP_PAUSE_MS: u32 = 500;
/// The shortest pause that can be asked for (ms): the guards around the speech take most of it.
pub const MIN_LINE_GAP_PAUSE_MS: u32 = 250;
/// The longest pause that can be asked for (ms).
pub const MAX_LINE_GAP_PAUSE_MS: u32 = 1500;
/// `Cut::why` of the cuts this tool makes.
pub const LINE_GAP_WHY: &str = "line-gap";

/// Analysis hop (ms).
const HOP_MS: f64 = 10.0;
/// Analysis window (ms): two periods of a 70 Hz voice.
const WIN_MS: f64 = 30.0;
/// A window counts as voiced at or above this pitch periodicity.
const VOICED_PERIODICITY: f32 = 0.5;
/// Voiced windows a run needs to count as speech (80 ms: longer than a key press and release).
const MIN_VOICED_WINDOWS: usize = 8;
/// Gap (windows) bridged inside one voiced run.
const RUN_GAP_WINDOWS: usize = 6;
/// Gap (windows) bridged between two runs of one phrase.
const PHRASE_GAP_WINDOWS: usize = 25;
/// How far a word's start may reach back over quieter sound (an "s", a "t"), in windows.
const ONSET_REACH_WINDOWS: usize = 12;
/// How far a word's end may reach on over quieter sound (a final consonant, the decay).
const DECAY_REACH_WINDOWS: usize = 20;
/// Untouched sound kept after the last word, before the room tone starts to fade in (ms).
const GUARD_AFTER_MS: f64 = 60.0;
/// Untouched sound kept before the next word, after the room tone has faded out (ms).
const GUARD_BEFORE_MS: f64 = 40.0;
/// Room tone kept at the least inside a gap, so the cut stays between two stretches of tone.
const MIN_KEEP_MS: f64 = 20.0;
/// Speech that runs across a line change by at most this much still has a clear gap (ms).
const CROSSING_MS: f64 = 500.0;

/// One line as read, in raw frames `[from, to)` (a line take of the teleprompter).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSpan {
    /// First frame.
    pub from: u64,
    /// End frame (exclusive).
    pub to: u64,
    /// What to call it in reports ("line 3", "line 3, take 2").
    pub name: String,
}

/// Settings for [`plan_line_gaps`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LineGapConfig {
    /// The pause left between the last word of one line and the first of the next, in ms
    /// ([`MIN_LINE_GAP_PAUSE_MS`] to [`MAX_LINE_GAP_PAUSE_MS`]). Half of it is left before the
    /// first line and after the last one.
    pub pause_ms: u32,
}

impl Default for LineGapConfig {
    fn default() -> Self {
        Self {
            pause_ms: DEFAULT_LINE_GAP_PAUSE_MS,
        }
    }
}

/// Where a gap is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineGapKind {
    /// Before the first line.
    BeforeFirst,
    /// Between two lines.
    Between,
    /// After the last line.
    AfterLast,
}

/// One gap to clean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineGap {
    /// Where it is.
    pub kind: LineGapKind,
    /// The line before it (`None` before the first line).
    pub after_line: Option<String>,
    /// The line after it (`None` after the last line).
    pub before_line: Option<String>,
    /// The stretch that becomes room tone, raw frames `[from, to)`.
    pub from: u64,
    /// End of that stretch (exclusive).
    pub to: u64,
    /// The new cuts inside it, raw frames, sorted (none when the gap is short already).
    pub cuts: Vec<(u64, u64)>,
    /// Frames of the stretch heard before (without what was cut already).
    pub was_frames: u64,
    /// Frames of it heard after.
    pub kept_frames: u64,
}

impl LineGap {
    /// Frames the new cuts take out.
    pub fn removed_frames(&self) -> u64 {
        self.cuts.iter().map(|&(a, b)| b - a).sum()
    }

    /// "line 2 → line 3", "before line 1", "after line 9".
    pub fn place(&self) -> String {
        place(self.after_line.as_deref(), self.before_line.as_deref())
    }
}

/// A line change left as it is, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsureLineGap {
    /// Where it is.
    pub kind: LineGapKind,
    /// The line before it.
    pub after_line: Option<String>,
    /// The line after it.
    pub before_line: Option<String>,
    /// The raw frame of the line change.
    pub at: u64,
    /// Why it was left, in plain words.
    pub reason: String,
}

impl UnsureLineGap {
    /// Where it is, in words.
    pub fn place(&self) -> String {
        place(self.after_line.as_deref(), self.before_line.as_deref())
    }
}

fn place(after: Option<&str>, before: Option<&str>) -> String {
    match (after, before) {
        (Some(a), Some(b)) => format!("{a} \u{2192} {b}"),
        (None, Some(b)) => format!("before {b}"),
        (Some(a), None) => format!("after {a}"),
        (None, None) => "the take".to_owned(),
    }
}

/// What [`plan_line_gaps`] found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LineGapPlan {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// The pause asked for, in ms.
    pub pause_ms: u32,
    /// Background level in dBFS.
    pub noise_floor_db: f32,
    /// Speech level in dBFS.
    pub speech_level_db: f32,
    /// False when no speech was found at all (nothing can be cleaned safely).
    pub speech_found: bool,
    /// The gaps to clean, in raw order.
    pub gaps: Vec<LineGap>,
    /// The line changes left as they are.
    pub unsure: Vec<UnsureLineGap>,
}

impl LineGapPlan {
    /// Frames all gaps not in `skip` take out (`skip` holds indexes into [`Self::gaps`]).
    pub fn removed_frames(&self, skip: &[usize]) -> u64 {
        self.gaps
            .iter()
            .enumerate()
            .filter(|(i, _)| !skip.contains(i))
            .map(|(_, g)| g.removed_frames())
            .sum()
    }

    /// The edits for the gaps not in `skip`, as one batch: room tone in every one of `tracks`
    /// (where no silence is there already, `existing`: `(track, from, to)`) and the cuts
    /// (`why` = [`LINE_GAP_WHY`]).
    pub fn ops(&self, tracks: &[&str], existing: &[(String, u64, u64)], skip: &[usize]) -> Vec<Op> {
        let mut ops = Vec::new();
        for (i, g) in self.gaps.iter().enumerate() {
            if skip.contains(&i) {
                continue;
            }
            for &track in tracks {
                let mut taken: Vec<(u64, u64)> = existing
                    .iter()
                    .filter(|(t, _, _)| t == track)
                    .map(|&(_, a, b)| (a, b))
                    .collect();
                for (from, to) in subtract(g.from, g.to, &mut taken) {
                    ops.push(Op::Silence {
                        track: track.to_owned(),
                        from,
                        to,
                        fill: SilenceFill::RoomTone,
                    });
                }
            }
            for &(from, to) in &g.cuts {
                ops.push(Op::Cut {
                    from,
                    to,
                    why: LINE_GAP_WHY.to_owned(),
                });
            }
        }
        ops
    }
}

/// `[from, to)` without the ranges in `taken` (sorted and merged here), in order.
fn subtract(from: u64, to: u64, taken: &mut Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    taken.retain(|&(a, b)| a < b);
    taken.sort_unstable();
    let mut out = Vec::new();
    let mut at = from;
    for &(a, b) in taken.iter() {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            out.push((at, a.min(to)));
        }
        at = at.max(b);
        if at >= to {
            break;
        }
    }
    if at < to {
        out.push((at, to));
    }
    out
}

/// Speech found in a recording, raw frames `[from, to)`, sorted and apart.
#[derive(Debug, Clone, Default)]
struct Speech {
    noise_floor_db: f32,
    level_db: f32,
    segs: Vec<(u64, u64)>,
}

fn check_cancel(cancel: Option<&CancelToken>) -> Result<()> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        Err(CleanError::Cancelled)
    } else {
        Ok(())
    }
}

/// Finds speech: runs of voiced windows (a pitch, loud enough), joined into phrases and widened
/// over the quieter consonants at their edges.
fn find_speech(mono: &[f32], rate: u32, cancel: Option<&CancelToken>) -> Result<Speech> {
    let frames = mono.len();
    let hop = ((HOP_MS * 0.001 * f64::from(rate)).round() as usize).max(1);
    let win = ((WIN_MS * 0.001 * f64::from(rate)).round() as usize).max(hop);
    if frames == 0 {
        return Ok(Speech::default());
    }
    let n = frames.div_ceil(hop);
    let mut rms = Vec::with_capacity(n);
    for i in 0..n {
        let a = i * hop;
        rms.push(slice_rms_db(&mono[a..(a + win).min(frames)]));
    }
    let (noise, level) = estimate_short_frame_levels(&rms);
    let mut speech = Speech {
        noise_floor_db: noise,
        level_db: level,
        segs: Vec::new(),
    };
    if level < noise + 10.0 || level <= nv_dsp::SILENCE_DB + 10.0 {
        return Ok(speech);
    }
    let act = (noise + 8.0).min(level - 6.0);
    let voice = (noise + 12.0).max(level - 30.0).min(level - 3.0);

    // Pitch on a copy at about 8 kHz: plenty for 70..400 Hz, and much cheaper.
    let d = (rate / 8000).max(1) as usize;
    let dec: Vec<f32> = mono
        .chunks(d)
        .map(|c| c.iter().sum::<f32>() / c.len() as f32)
        .collect();
    let rate_d = rate / d as u32;
    let mut voiced = vec![false; n];
    for (i, v) in voiced.iter_mut().enumerate() {
        if i.is_multiple_of(4096) {
            check_cancel(cancel)?;
        }
        if rms[i] < voice {
            continue;
        }
        let a = (i * hop) / d;
        let b = ((i * hop + win) / d).min(dec.len());
        if b > a {
            *v = voiced_periodicity(&dec[a..b], rate_d) >= VOICED_PERIODICITY;
        }
    }

    // Voiced runs (small holes bridged), long enough to be a word.
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < n {
        if !voiced[i] {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut count = 0;
        let mut j = i;
        while j < n && j <= end + RUN_GAP_WINDOWS {
            if voiced[j] {
                end = j;
                count += 1;
            }
            j += 1;
        }
        if count >= MIN_VOICED_WINDOWS {
            runs.push((start, end));
        }
        i = end + 1;
    }
    // Phrases.
    let mut phrases: Vec<(usize, usize)> = Vec::new();
    for r in runs {
        match phrases.last_mut() {
            Some(last) if r.0 <= last.1 + PHRASE_GAP_WINDOWS => last.1 = r.1,
            _ => phrases.push(r),
        }
    }
    // Widen over the consonants and the decay.
    let mut prev_end = 0usize;
    for (k, &(s, e)) in phrases.iter().enumerate() {
        let mut s = s;
        let mut reach = 0;
        while s > prev_end && reach < ONSET_REACH_WINDOWS && rms[s - 1] >= act {
            s -= 1;
            reach += 1;
        }
        let next_start = phrases.get(k + 1).map_or(n, |p| p.0);
        let mut e = e;
        let mut reach = 0;
        while e + 1 < next_start && reach < DECAY_REACH_WINDOWS && rms[e + 1] >= act {
            e += 1;
            reach += 1;
        }
        prev_end = e + 1;
        let from = (s * hop) as u64;
        let to = ((e * hop + win).min(frames)) as u64;
        match speech.segs.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => speech.segs.push((from, to)),
        }
    }
    Ok(speech)
}

/// Plans the gaps between `lines` (raw frames, any order; lines fully covered by `cuts` are left
/// out) in an interleaved recording. `cuts` are the take's cuts in raw frames; `protected` are
/// stretches that must not be touched (soundboard sounds), and a gap that meets one is left as
/// it is.
#[allow(clippy::too_many_arguments)]
pub fn plan_line_gaps(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    lines: &[LineSpan],
    cuts: &[(u64, u64)],
    protected: &[(u64, u64)],
    config: &LineGapConfig,
    cancel: Option<&CancelToken>,
) -> Result<LineGapPlan> {
    let frames = validate_interleaved(samples, channels, sample_rate)? as u64;
    if !(MIN_LINE_GAP_PAUSE_MS..=MAX_LINE_GAP_PAUSE_MS).contains(&config.pause_ms) {
        return Err(CleanError::InvalidInput(format!(
            "pause_ms must be {MIN_LINE_GAP_PAUSE_MS} to {MAX_LINE_GAP_PAUSE_MS} ms"
        )));
    }
    let mono = downmix_mono(samples, channels);
    let speech = find_speech(&mono, sample_rate, cancel)?;
    drop(mono);
    check_cancel(cancel)?;

    let mut cut_list: Vec<(u64, u64)> = cuts.iter().copied().filter(|c| c.0 < c.1).collect();
    cut_list.sort_unstable();
    let kept_parts = |a: u64, b: u64| -> Vec<(u64, u64)> {
        let mut taken = cut_list.clone();
        subtract(a, b, &mut taken)
    };
    let mut spans: Vec<&LineSpan> = lines
        .iter()
        .filter(|l| l.from < l.to && l.from < frames)
        .filter(|l| !kept_parts(l.from, l.to.min(frames)).is_empty())
        .collect();
    spans.sort_by_key(|l| (l.from, l.to));

    let mut plan = LineGapPlan {
        sample_rate,
        pause_ms: config.pause_ms,
        noise_floor_db: speech.noise_floor_db,
        speech_level_db: speech.level_db,
        speech_found: !speech.segs.is_empty(),
        gaps: Vec::new(),
        unsure: Vec::new(),
    };
    if spans.is_empty() || speech.segs.is_empty() {
        return Ok(plan);
    }

    let ms = |v: f64| (v * 0.001 * f64::from(sample_rate)).round() as u64;
    let xfade = ms(DEFAULT_CROSSFADE_MS);
    let guard_after = ms(GUARD_AFTER_MS) + xfade;
    let guard_before = ms(GUARD_BEFORE_MS) + xfade;
    let crossing = ms(CROSSING_MS);
    let min_keep = ms(MIN_KEEP_MS);
    let pause = ms(f64::from(config.pause_ms));
    let segs = &speech.segs;

    let last = spans.len() - 1;
    for k in 0..=last + 1 {
        let (kind, before, after) = match k {
            0 => (LineGapKind::BeforeFirst, None, Some(spans[0])),
            k if k == last + 1 => (LineGapKind::AfterLast, Some(spans[last]), None),
            k => (LineGapKind::Between, Some(spans[k - 1]), Some(spans[k])),
        };
        let after_name = before.map(|l| l.name.clone());
        let before_name = after.map(|l| l.name.clone());
        // The line change: where the line before ends and the next one starts (the same frame
        // unless something between them is cut).
        let b_left = before.map_or_else(|| after.map_or(0, |l| l.from), |l| l.to.min(frames));
        let b_right = after.map_or(b_left, |l| l.from.max(b_left));
        let lo = before.map_or(0, |l| l.from);
        let hi = after.map_or(frames, |l| l.to.min(frames));
        let unsure = |reason: String| UnsureLineGap {
            kind,
            after_line: after_name.clone(),
            before_line: before_name.clone(),
            at: b_right,
            reason,
        };

        // Speech before and after the change.
        let mut left = segs
            .iter()
            .rposition(|&(s, e)| s < b_left && e > lo)
            .map(|i| (i, segs[i]));
        let mut right = segs
            .iter()
            .position(|&(s, e)| e > b_right && s < hi)
            .map(|i| (i, segs[i]));
        if let Some((li, (s, e))) = left
            && e > b_left
        {
            if b_left == b_right {
                // One stretch of speech runs over the change.
                if e - b_left <= crossing {
                    // The line before was still ending: the gap starts after it.
                    right = segs
                        .get(li + 1)
                        .filter(|&&(s2, _)| s2 < hi)
                        .map(|&r| (li + 1, r));
                } else if b_left - s <= crossing {
                    // The next line had just started: the gap ends before it.
                    right = Some((li, (s, e)));
                    left = li
                        .checked_sub(1)
                        .map(|i| (i, segs[i]))
                        .filter(|&(_, (_, e0))| e0 > lo);
                } else {
                    let names = place(after_name.as_deref(), before_name.as_deref());
                    plan.unsure.push(unsure(format!(
                        "Speech runs across the line change ({names}); left as is."
                    )));
                    continue;
                }
            } else {
                // Something between the lines is cut: the speech stops at the cut.
                left = Some((li, (s, b_left)));
            }
        }
        if let Some((ri, (s, e))) = right
            && s < b_right
            && b_left != b_right
        {
            right = Some((ri, (b_right, e)));
        }

        let gap_left = match (left, before) {
            (Some((_, (_, e))), _) => e + guard_after,
            (None, None) => 0,
            (None, Some(l)) => {
                plan.unsure.push(unsure(format!(
                    "No speech found in {}; left as is.",
                    l.name
                )));
                continue;
            }
        };
        let gap_right = match (right, after) {
            (Some((_, (s, _))), _) => s.saturating_sub(guard_before),
            (None, None) => frames,
            (None, Some(l)) => {
                plan.unsure.push(unsure(format!(
                    "No speech found in {}; left as is.",
                    l.name
                )));
                continue;
            }
        };
        if gap_right <= gap_left {
            continue;
        }
        if protected
            .iter()
            .any(|&(a, b)| a < gap_right && gap_left < b.max(a + 1))
        {
            plan.unsure.push(unsure(
                "A soundboard sound plays in this gap; left as is.".to_owned(),
            ));
            continue;
        }

        // What to keep inside the stretch: the pause minus the untouched guards.
        let keep = match (left.is_some(), right.is_some()) {
            (true, true) => pause.saturating_sub(guard_after + guard_before),
            (true, false) => (pause / 2).saturating_sub(guard_after),
            (false, true) => (pause / 2).saturating_sub(guard_before),
            (false, false) => pause,
        }
        .max(min_keep);
        let parts = kept_parts(gap_left, gap_right);
        let was: u64 = parts.iter().map(|&(a, b)| b - a).sum();
        if was == 0 {
            continue;
        }
        let mut cuts_here = Vec::new();
        if was > keep {
            // Keep half at each end, so the cut sits in the middle of the room tone.
            let head = keep / 2;
            let cut_from = was_offset(&parts, head);
            let cut_to = was_offset(&parts, was - (keep - head));
            for &(a, b) in &parts {
                let (a, b) = (a.max(cut_from), b.min(cut_to));
                if a < b {
                    cuts_here.push((a, b));
                }
            }
        }
        let removed: u64 = cuts_here.iter().map(|&(a, b)| b - a).sum();
        plan.gaps.push(LineGap {
            kind,
            after_line: after_name,
            before_line: before_name,
            from: gap_left,
            to: gap_right,
            cuts: cuts_here,
            was_frames: was,
            kept_frames: was - removed,
        });
    }
    Ok(plan)
}

/// The raw frame `n` heard frames into `parts`.
fn was_offset(parts: &[(u64, u64)], mut n: u64) -> u64 {
    for &(a, b) in parts {
        if n <= b - a {
            return a + n;
        }
        n -= b - a;
    }
    parts.last().map_or(0, |p| p.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract_leaves_the_rest_in_order() {
        let mut t = vec![(30, 40), (10, 15), (12, 20)];
        assert_eq!(subtract(0, 50, &mut t), vec![(0, 10), (20, 30), (40, 50)]);
        let mut none = Vec::new();
        assert_eq!(subtract(5, 9, &mut none), vec![(5, 9)]);
        let mut all = vec![(0, 100)];
        assert!(subtract(5, 9, &mut all).is_empty());
    }

    #[test]
    fn offsets_skip_what_is_cut() {
        let parts = [(0, 10), (20, 30)];
        assert_eq!(was_offset(&parts, 5), 5);
        assert_eq!(was_offset(&parts, 10), 10);
        assert_eq!(was_offset(&parts, 15), 25);
    }

    #[test]
    fn rejects_a_pause_out_of_range() {
        let cfg = LineGapConfig { pause_ms: 100 };
        let err = plan_line_gaps(&[0.0; 10], 1, 48_000, &[], &[], &[], &cfg, None);
        assert!(err.is_err());
    }
}
