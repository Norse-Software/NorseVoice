//! The transcript and the cut list together (research 06, 4.5 and 7.3; D17.16, D17.17).
//!
//! The cut list (`edits.toml`) is the only truth about what is cut. Struck-through words are
//! computed from it every time ([`word_cuts`]), so after undo and redo the struck words follow the
//! list without anything to keep in sync.
//!
//! Striking words makes [`Op::Cut`]s from the first word's snapped `start` to the last word's
//! snapped `end`. Applied with one [`nv_record::EditList::apply`] they are one undo step. A call
//! may hold at most [`MAX_RANGES_PER_CALL`] ranges (research 06, 4.7).

use crate::error::{Result, SpeechError};
use crate::transcript::Transcript;
use nv_record::{EditState, Op};
use serde::{Deserialize, Serialize};
use std::ops::{Range, RangeInclusive};

/// Most word ranges (runs of neighbouring words) in one call.
pub const MAX_RANGES_PER_CALL: usize = 50;

/// How much of a word the cut list takes out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WordCut {
    /// Nothing of it is cut.
    Kept,
    /// All of it is cut: shown struck through and grey.
    Cut,
    /// Part of it is cut (a cut made on the timeline that ends inside the word).
    Partly,
}

/// The frames of word `id` in the cut list's time base.
fn word_frames(t: &Transcript, id: u32) -> Result<Range<u64>> {
    let w = t.word(id).ok_or(SpeechError::UnknownId(id))?;
    Ok(t.frame_of(w.start)..t.frame_of(w.end))
}

/// Covered length of `r` by the merged, sorted `union`.
fn covered(union: &[Range<u64>], r: &Range<u64>) -> u64 {
    union
        .iter()
        .map(|c| {
            let a = c.start.max(r.start);
            let b = c.end.min(r.end);
            b.saturating_sub(a)
        })
        .sum()
}

/// One [`WordCut`] per word, in word order, for the cut list's current state. Use
/// `edit_list.state()` after any change, undo or redo.
pub fn word_cuts(t: &Transcript, state: &EditState) -> Vec<WordCut> {
    let union = state.cut_union();
    t.words
        .iter()
        .map(|w| {
            let r = t.frame_of(w.start)..t.frame_of(w.end);
            if r.is_empty() {
                // A word without length is cut when its position is.
                return if union.iter().any(|c| c.start <= r.start && r.start < c.end) {
                    WordCut::Cut
                } else {
                    WordCut::Kept
                };
            }
            match covered(&union, &r) {
                0 => WordCut::Kept,
                n if n >= r.end - r.start => WordCut::Cut,
                _ => WordCut::Partly,
            }
        })
        .collect()
}

/// Sorts `ids`, drops duplicates and joins neighbours into runs: `[7, 3, 4, 5, 9]` gives
/// `[3..=5, 7..=7, 9..=9]`.
pub fn group_ids(ids: &[u32]) -> Vec<RangeInclusive<u32>> {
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

/// Joins overlapping or touching ranges.
fn join_ranges(ranges: &[RangeInclusive<u32>]) -> Vec<RangeInclusive<u32>> {
    let mut v: Vec<RangeInclusive<u32>> = ranges.to_vec();
    v.sort_by_key(|r| (*r.start(), *r.end()));
    let mut out: Vec<RangeInclusive<u32>> = Vec::new();
    for r in v {
        match out.last_mut() {
            Some(last) if *r.start() <= last.end().saturating_add(1) => {
                *last = *last.start()..=(*last.end()).max(*r.end());
            }
            _ => out.push(r),
        }
    }
    out
}

fn check_ranges(
    t: &Transcript,
    ranges: &[RangeInclusive<u32>],
) -> Result<Vec<RangeInclusive<u32>>> {
    if ranges.is_empty() {
        return Err(SpeechError::InvalidInput("no words given".into()));
    }
    for r in ranges {
        if r.start() > r.end() {
            return Err(SpeechError::InvalidInput(format!(
                "word range {}..={} is backwards",
                r.start(),
                r.end()
            )));
        }
        for id in [*r.start(), *r.end()] {
            if t.word(id).is_none() {
                return Err(SpeechError::UnknownId(id));
            }
        }
    }
    let joined = join_ranges(ranges);
    if joined.len() > MAX_RANGES_PER_CALL {
        return Err(SpeechError::TooManyRanges {
            got: joined.len(),
            max: MAX_RANGES_PER_CALL,
        });
    }
    Ok(joined)
}

/// One [`Op::Cut`] per range of word ids (inclusive), from the first word's snapped start to the
/// last word's snapped end, with `why` as the reason. Overlapping and touching ranges are joined
/// first; more than [`MAX_RANGES_PER_CALL`] after that is an error. Apply the result with one
/// `EditList::apply` to make it one undo step.
pub fn cut_word_ranges(
    t: &Transcript,
    ranges: &[RangeInclusive<u32>],
    why: &str,
) -> Result<Vec<Op>> {
    let joined = check_ranges(t, ranges)?;
    let mut ops = Vec::with_capacity(joined.len());
    for r in joined {
        let from = word_frames(t, *r.start())?.start;
        let to = word_frames(t, *r.end())?.end;
        if to > from {
            ops.push(Op::Cut {
                from,
                to,
                why: why.to_owned(),
            });
        }
    }
    if ops.is_empty() {
        return Err(SpeechError::InvalidInput(
            "the words have no length to cut".into(),
        ));
    }
    Ok(ops)
}

/// [`cut_word_ranges`] for a list of word ids (as MCP `cut_words { word_ids }` gives them).
/// Neighbouring ids become one cut.
pub fn cut_words(t: &Transcript, ids: &[u32], why: &str) -> Result<Vec<Op>> {
    cut_word_ranges(t, &group_ids(ids), why)
}

/// One [`Op::Cut`] per voiced gap (for "Remove fillers…"). At most [`MAX_RANGES_PER_CALL`].
pub fn cut_gaps(t: &Transcript, gap_ids: &[u32], why: &str) -> Result<Vec<Op>> {
    let mut ids = gap_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Err(SpeechError::InvalidInput("no gaps given".into()));
    }
    if ids.len() > MAX_RANGES_PER_CALL {
        return Err(SpeechError::TooManyRanges {
            got: ids.len(),
            max: MAX_RANGES_PER_CALL,
        });
    }
    ids.iter()
        .map(|&id| {
            let g = t.gap(id).ok_or(SpeechError::UnknownId(id))?;
            Ok(Op::Cut {
                from: t.frame_of(g.start),
                to: t.frame_of(g.end),
                why: why.to_owned(),
            })
        })
        .collect()
}

/// [`Op::RestoreRange`]s that bring struck words back ("Restore"). Ranges of words with nothing
/// cut are skipped, because the cut list refuses to restore where nothing is cut. Errors when
/// none of the words is cut.
pub fn restore_words(t: &Transcript, state: &EditState, ids: &[u32]) -> Result<Vec<Op>> {
    let joined = check_ranges(t, &group_ids(ids))?;
    let union = state.cut_union();
    let mut ops = Vec::new();
    for r in joined {
        let from = word_frames(t, *r.start())?.start;
        let to = word_frames(t, *r.end())?.end;
        if to > from && covered(&union, &(from..to)) > 0 {
            ops.push(Op::RestoreRange { from, to });
        }
    }
    if ops.is_empty() {
        return Err(SpeechError::InvalidInput("none of the words is cut".into()));
    }
    Ok(ops)
}
