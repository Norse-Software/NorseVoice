//! Per-line takes tracking, similarity re-linking, take selection edit ops, and missing-lines
//! queue (S14).
//!
//! Pure data model implementing our design notes §7.1 & §7.2:
//! - Tracks multiple takes per [`LineId`] with 1-based take index, raw frame range `[from, to)`,
//!   timestamp, [`LineTakeStatus`], and chosen/selected flag (defaulting to the latest usable take).
//! - Generates deterministic [`nv_record::edits::Op`] sequences for `EditList::apply` when
//!   choosing a take (cutting unselected ranges with `why = "retake"`, and restoring any retake
//!   cuts over the chosen range when updating an existing [`EditState`]).
//! - Re-links takes to an edited [`Script`] by exact [`LineId`] first and then by normalized text
//!   similarity (`> 0.8` by default), keeping unmatched takes as orphaned (`"Not in the script any
//!   more"`).
//! - Computes a [`MissingLinesQueue`] of lines with zero usable takes (no takes, all rejected, or
//!   all empty) for targeted "Record missing lines" pick-up sessions.

use crate::error::{Result, ScriptError};
use crate::model::{LineId, Script, ScriptLine, normalize_for_id};
use nv_record::edits::{EditState, Op, union_ranges};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// Default minimum text similarity (`> 0.8`) required to re-link takes after a script edit
/// (research 05, §7.1).
pub const DEFAULT_RELINK_THRESHOLD: f64 = 0.8;

/// `Cut::why` tag emitted when cutting unselected line takes (research 05, §7.2).
pub const RETAKE_CUT_WHY: &str = "retake";

/// A take shorter than this (0.4 s at 48 kHz) never replaces a longer chosen one: it is a line
/// passed on the way to another, not a reading.
pub const MIN_READING_FRAMES: u64 = 19_200;

/// Status of an individual recorded take for a script line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineTakeStatus {
    /// Complete, usable take (`from < to`).
    #[default]
    Recorded,
    /// Explicitly rejected / discarded by the user.
    Rejected,
    /// Empty or zero-length attempt (`from >= to`).
    Empty,
}

/// One recorded take of a single [`ScriptLine`] in raw recording frame coordinates `[from, to)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineTake {
    /// 1-based take number within this line (`1, 2, 3, ...`).
    pub take_number: u32,
    /// Start frame in the raw take (inclusive).
    pub from: u64,
    /// End frame in the raw take (exclusive).
    pub to: u64,
    /// Whether this take is usable, rejected, or empty.
    pub status: LineTakeStatus,
    /// Whether this take is currently chosen / starred as the active take for the line.
    pub selected: bool,
    /// Optional local civil timestamp (`YYYY-MM-DDTHH:MM:SS`) when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    /// Optional note attached to this take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl LineTake {
    /// Number of raw frames in `[from, to)`.
    pub fn frame_len(&self) -> u64 {
        self.to.saturating_sub(self.from)
    }

    /// Returns `true` when this take has audio (`from < to`) and is [`LineTakeStatus::Recorded`].
    pub fn is_usable(&self) -> bool {
        self.status == LineTakeStatus::Recorded && self.from < self.to
    }

    /// Formats the accessible list label per research 05 S14 (e.g. `"Line 12, take 2 of 3, chosen"`).
    pub fn accessible_label(&self, line_number: usize, total_takes: usize) -> String {
        let mut label = format!(
            "Line {line_number}, take {} of {total_takes}",
            self.take_number
        );
        if self.selected {
            label.push_str(", chosen");
        } else {
            match self.status {
                LineTakeStatus::Recorded => {}
                LineTakeStatus::Rejected => label.push_str(", rejected"),
                LineTakeStatus::Empty => label.push_str(", empty"),
            }
        }
        label
    }
}

/// All takes associated with one [`LineId`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineTakes {
    pub line_id: LineId,
    /// Snapshot of the line's spoken text when recorded, used for similarity re-linking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_text: Option<String>,
    #[serde(default)]
    pub takes: Vec<LineTake>,
}

impl LineTakes {
    /// Returns the currently chosen take, if any.
    pub fn selected_take(&self) -> Option<&LineTake> {
        self.takes.iter().find(|t| t.selected)
    }

    /// Looks up a take by its 1-based `take_number`.
    pub fn take(&self, take_number: u32) -> Option<&LineTake> {
        self.takes.iter().find(|t| t.take_number == take_number)
    }

    /// Mutably looks up a take by its 1-based `take_number`.
    pub fn take_mut(&mut self, take_number: u32) -> Option<&mut LineTake> {
        self.takes.iter_mut().find(|t| t.take_number == take_number)
    }

    /// Counts usable (`Recorded` and non-empty) takes for this line.
    pub fn usable_count(&self) -> usize {
        self.takes.iter().filter(|t| t.is_usable()).count()
    }

    /// Returns `true` when at least one usable take exists for this line.
    pub fn has_usable_take(&self) -> bool {
        self.takes.iter().any(LineTake::is_usable)
    }

    /// Returns the 1-based number of the latest usable take, if any.
    pub fn latest_usable_take_number(&self) -> Option<u32> {
        self.takes
            .iter()
            .rev()
            .find(|t| t.is_usable())
            .map(|t| t.take_number)
    }
}

/// Takes whose original line could not be matched (`> 0.8`) after a script edit
/// ("Not in the script any more", research 05 §7.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanedLineTakes {
    pub original_line_id: LineId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_text: Option<String>,
    #[serde(default)]
    pub takes: Vec<LineTake>,
}

/// Deterministic edit plan produced when selecting a preferred take for a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakeSelectionPlan {
    pub line_id: LineId,
    pub take_number: u32,
    pub ops: Vec<Op>,
    /// Human-readable undo step label (e.g. `"Choose take 2 for line 12"`).
    pub label: String,
}

/// Why a script line needs targeted recording in [`MissingLinesQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MissingReason {
    /// No takes have been recorded for this line yet.
    NoTakes,
    /// At least one take was recorded, but all usable candidates were rejected.
    AllRejected,
    /// Only zero-length / empty attempts exist for this line.
    AllEmpty,
}

/// One script line needing recording in a "Record missing lines" session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingLine {
    pub line_id: LineId,
    /// 0-based index in [`Script::lines`].
    pub line_index: usize,
    /// 1-based line number for UI display.
    pub line_number: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub text: String,
    pub reason: MissingReason,
    /// Number of prior non-usable attempts (`Rejected` / `Empty`).
    pub previous_attempts: usize,
}

/// Ordered queue of lines without usable takes for "Record missing lines" (research 05 §7.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingLinesQueue {
    pub lines: Vec<MissingLine>,
}

impl MissingLinesQueue {
    /// Returns `true` when every line in the script has at least one usable take.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Number of lines needing recording.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Returns the 0-based [`Script::lines`] indices in reading order (ready for
    /// [`crate::Prompter::with_line_queue`]).
    pub fn line_indices(&self) -> Vec<usize> {
        self.lines.iter().map(|l| l.line_index).collect()
    }

    /// Returns the [`LineId`]s in reading order.
    pub fn line_ids(&self) -> Vec<LineId> {
        self.lines.iter().map(|l| l.line_id.clone()).collect()
    }
}

/// How an old [`LineId`] was matched during script re-linking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RelinkKind {
    /// Exact [`LineId`] match preserved across the script edit.
    ExactId,
    /// Matched to an edited line via normalized text similarity (`> threshold`).
    Similarity,
}

/// One successful re-link entry in [`RelinkReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RelinkMatch {
    pub old_id: LineId,
    pub new_id: LineId,
    pub similarity: f64,
    pub kind: RelinkKind,
}

/// Outcome of re-linking a [`TakeStore`] against an edited [`Script`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RelinkReport {
    pub matched: Vec<RelinkMatch>,
    pub orphaned: Vec<OrphanedLineTakes>,
}

/// Collection of recorded takes keyed by [`LineId`], plus any orphaned takes from edited scripts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeStore {
    #[serde(default)]
    lines: BTreeMap<LineId, LineTakes>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    orphaned: Vec<OrphanedLineTakes>,
}

impl TakeStore {
    /// Creates an empty take store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconstructs a [`TakeStore`] from script line/retake markers inside `journal` and
    /// `script`. When `total_frames` is `None`, the shortest track length from `journal` is used.
    pub fn from_journal(
        journal: &nv_record::Journal,
        script: Option<&Script>,
        total_frames: Option<u64>,
    ) -> Self {
        crate::journal::reconstruct_take_store(journal, script, total_frames)
    }

    /// Reconstructs a [`TakeStore`] from raw [`nv_record::Marker`] entries and `total_frames`.
    pub fn from_markers(
        markers: &[nv_record::Marker],
        script: Option<&Script>,
        total_frames: u64,
    ) -> Self {
        crate::journal::reconstruct_take_store_from_markers(markers, script, total_frames)
    }

    /// Returns the take group for `line_id`, if any takes exist.
    pub fn get(&self, line_id: &LineId) -> Option<&LineTakes> {
        self.lines.get(line_id)
    }

    /// Iterates over all tracked line take groups in deterministic [`LineId`] order.
    pub fn iter(&self) -> impl Iterator<Item = (&LineId, &LineTakes)> {
        self.lines.iter()
    }

    /// Returns takes that could not be re-linked after a script edit ("Not in the script any more").
    pub fn orphaned(&self) -> &[OrphanedLineTakes] {
        &self.orphaned
    }

    /// Records a new take `[from, to)` for `line_id` and returns its 1-based take number.
    ///
    /// Per D17.29 and research 05 §7.2, a usable new take (`from < to`) becomes the chosen take
    /// by default, deselecting earlier takes on that line. Empty ranges (`from >= to`) are stored
    /// as [`LineTakeStatus::Empty`] without changing the current selection.
    pub fn record_take(
        &mut self,
        line_id: LineId,
        from: u64,
        to: u64,
        recorded_at: Option<String>,
    ) -> u32 {
        self.record_take_inner(line_id, None, from, to, recorded_at)
    }

    /// Records a new take for `line`, storing `line.text` so later script edits can re-link
    /// automatically by text similarity without requiring the previous [`Script`].
    pub fn record_take_for_line(
        &mut self,
        line: &ScriptLine,
        from: u64,
        to: u64,
        recorded_at: Option<String>,
    ) -> u32 {
        self.record_take_inner(
            line.id.clone(),
            Some(line.text.clone()),
            from,
            to,
            recorded_at,
        )
    }

    fn record_take_inner(
        &mut self,
        line_id: LineId,
        line_text: Option<String>,
        from: u64,
        to: u64,
        recorded_at: Option<String>,
    ) -> u32 {
        let entry = self
            .lines
            .entry(line_id.clone())
            .or_insert_with(|| LineTakes {
                line_id,
                line_text: line_text.clone(),
                takes: Vec::new(),
            });
        if line_text.is_some() {
            entry.line_text = line_text;
        }
        let next_num = entry
            .takes
            .iter()
            .map(|t| t.take_number)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let usable = from < to;
        let passed_by = to.saturating_sub(from) < MIN_READING_FRAMES
            && entry
                .selected_take()
                .is_some_and(|t| t.frame_len() >= MIN_READING_FRAMES);
        let choose = usable && !passed_by;
        if choose {
            for t in &mut entry.takes {
                t.selected = false;
            }
        }
        entry.takes.push(LineTake {
            take_number: next_num,
            from,
            to,
            status: if usable {
                LineTakeStatus::Recorded
            } else {
                LineTakeStatus::Empty
            },
            selected: choose,
            recorded_at,
            note: None,
        });
        next_num
    }

    /// Records a retake attempt for `line_id` (alias for [`Self::record_take`] that makes the
    /// latest usable attempt the selected take).
    pub fn mark_retake(
        &mut self,
        line_id: &LineId,
        from: u64,
        to: u64,
        recorded_at: Option<String>,
    ) -> u32 {
        self.record_take(line_id.clone(), from, to, recorded_at)
    }

    /// Updates the status of `take_number` on `line_id`.
    ///
    /// If the currently selected take becomes `Rejected` or `Empty`, it is deselected and the
    /// latest remaining usable take (if any) is selected automatically.
    pub fn set_take_status(
        &mut self,
        line_id: &LineId,
        take_number: u32,
        status: LineTakeStatus,
    ) -> Result<()> {
        let entry = self.lines.get_mut(line_id).ok_or_else(|| {
            ScriptError::Invalid(format!("no takes recorded for line '{line_id}'"))
        })?;
        let take = entry.take_mut(take_number).ok_or_else(|| {
            ScriptError::Invalid(format!("take {take_number} not found for line '{line_id}'"))
        })?;
        if status == LineTakeStatus::Recorded && take.from >= take.to {
            return Err(ScriptError::Invalid(format!(
                "take {take_number} for line '{line_id}' has empty range [{}, {})",
                take.from, take.to
            )));
        }
        let was_selected = take.selected;
        take.status = status;
        if status != LineTakeStatus::Recorded && was_selected {
            take.selected = false;
            if let Some(fallback_num) = entry.latest_usable_take_number()
                && let Some(fallback) = entry.take_mut(fallback_num)
            {
                fallback.selected = true;
            }
        }
        Ok(())
    }

    /// Selects `take_number` as the chosen take for `line_id`.
    ///
    /// Fails if the line/take does not exist or if the take is `Empty` or `Rejected`.
    pub fn select_take(&mut self, line_id: &LineId, take_number: u32) -> Result<()> {
        let entry = self.lines.get_mut(line_id).ok_or_else(|| {
            ScriptError::Invalid(format!("no takes recorded for line '{line_id}'"))
        })?;
        let target = entry.take(take_number).ok_or_else(|| {
            ScriptError::Invalid(format!("take {take_number} not found for line '{line_id}'"))
        })?;
        if !target.is_usable() {
            return Err(ScriptError::Invalid(format!(
                "take {take_number} for line '{line_id}' is not usable ({:?}, {}..{})",
                target.status, target.from, target.to
            )));
        }
        for t in &mut entry.takes {
            t.selected = t.take_number == take_number;
        }
        Ok(())
    }

    /// Produces stateless [`nv_record::edits::Op::Cut`] operations (`why = "retake"`) for every
    /// unselected non-empty take on `line_id`.
    ///
    /// Suitable when applying the initial take choice to an empty edit list. When an existing
    /// [`EditState`] already has retake cuts (e.g. switching from take 3 back to take 2), prefer
    /// [`Self::selection_ops_for_state`].
    pub fn selection_ops(&self, line_id: &LineId) -> Result<Vec<Op>> {
        let entry = self.lines.get(line_id).ok_or_else(|| {
            ScriptError::Invalid(format!("no takes recorded for line '{line_id}'"))
        })?;
        if entry.has_usable_take() && entry.selected_take().is_none() {
            return Err(ScriptError::Invalid(format!(
                "no take is selected for line '{line_id}'"
            )));
        }

        let mut cut_ranges: Vec<Range<u64>> = entry
            .takes
            .iter()
            .filter(|t| !t.selected && t.from < t.to)
            .map(|t| t.from..t.to)
            .collect();
        cut_ranges = union_ranges(cut_ranges);

        Ok(cut_ranges
            .into_iter()
            .map(|r| Op::Cut {
                from: r.start,
                to: r.end,
                why: RETAKE_CUT_WHY.to_string(),
            })
            .collect())
    }

    /// Produces minimal, deterministic [`nv_record::edits::Op`] operations against an existing
    /// [`EditState`] so the selected take is audible and all unselected takes for `line_id` are
    /// cut with `why = "retake"`.
    ///
    /// - Any existing `why == "retake"` cuts overlapping the selected take are restored via
    ///   [`Op::Restore`] (when fully inside the take) or [`Op::RestoreRange`] (when partial).
    /// - Any non-empty unselected take sub-ranges not already covered by cuts in `state` are cut
    ///   via [`Op::Cut`] with `why = "retake"`.
    /// - Returns an empty `Vec` if `state` already matches the selection (callers should only call
    ///   `EditList::apply` when `!ops.is_empty()`).
    pub fn selection_ops_for_state(&self, line_id: &LineId, state: &EditState) -> Result<Vec<Op>> {
        let entry = self.lines.get(line_id).ok_or_else(|| {
            ScriptError::Invalid(format!("no takes recorded for line '{line_id}'"))
        })?;
        if entry.has_usable_take() && entry.selected_take().is_none() {
            return Err(ScriptError::Invalid(format!(
                "no take is selected for line '{line_id}'"
            )));
        }

        let mut ops = Vec::new();

        // 1. Restore any existing `retake` cuts covering the selected take.
        if let Some(sel) = entry.selected_take()
            && sel.from < sel.to
        {
            let mut partial_ranges: Vec<Range<u64>> = Vec::new();
            for cut in &state.cuts {
                if cut.why != RETAKE_CUT_WHY {
                    continue;
                }
                if cut.from < sel.to && sel.from < cut.to {
                    if cut.from >= sel.from && cut.to <= sel.to {
                        ops.push(Op::Restore { id: cut.id.clone() });
                    } else {
                        partial_ranges.push(sel.from.max(cut.from)..sel.to.min(cut.to));
                    }
                }
            }
            for r in union_ranges(partial_ranges) {
                ops.push(Op::RestoreRange {
                    from: r.start,
                    to: r.end,
                });
            }
        }

        // 2. Cut any unselected non-empty take sub-ranges not already cut in `state`.
        let existing_cuts = state.cut_union();
        let wanted_cuts = union_ranges(
            entry
                .takes
                .iter()
                .filter(|t| !t.selected && t.from < t.to)
                .map(|t| t.from..t.to)
                .collect(),
        );
        for wanted in wanted_cuts {
            for uncovered in subtract_ranges(wanted, &existing_cuts) {
                ops.push(Op::Cut {
                    from: uncovered.start,
                    to: uncovered.end,
                    why: RETAKE_CUT_WHY.to_string(),
                });
            }
        }

        Ok(ops)
    }

    /// Selects `take_number` for `line_id` and builds a [`TakeSelectionPlan`] (ready to apply in
    /// one undo step via `EditList::apply`).
    pub fn select_take_and_plan(
        &mut self,
        line_id: &LineId,
        take_number: u32,
        line_number: Option<usize>,
        state: Option<&EditState>,
    ) -> Result<TakeSelectionPlan> {
        self.select_take(line_id, take_number)?;
        let ops = match state {
            Some(s) => self.selection_ops_for_state(line_id, s)?,
            None => self.selection_ops(line_id)?,
        };
        let label = match line_number {
            Some(n) => format!("Choose take {take_number} for line {n}"),
            None => format!("Choose take {take_number}"),
        };
        Ok(TakeSelectionPlan {
            line_id: line_id.clone(),
            take_number,
            ops,
            label,
        })
    }

    /// Computes the ordered queue of script lines that currently have zero usable takes
    /// (never recorded, all takes rejected, or all takes empty).
    pub fn missing_lines(&self, script: &Script) -> MissingLinesQueue {
        let mut missing = Vec::new();
        for line in &script.lines {
            let reason_and_count = match self.lines.get(&line.id) {
                None => Some((MissingReason::NoTakes, 0)),
                Some(group) if group.takes.is_empty() => Some((MissingReason::NoTakes, 0)),
                Some(group) if group.has_usable_take() => None,
                Some(group) => {
                    let any_rejected = group
                        .takes
                        .iter()
                        .any(|t| t.status == LineTakeStatus::Rejected);
                    let reason = if any_rejected {
                        MissingReason::AllRejected
                    } else {
                        MissingReason::AllEmpty
                    };
                    Some((reason, group.takes.len()))
                }
            };

            if let Some((reason, previous_attempts)) = reason_and_count {
                missing.push(MissingLine {
                    line_id: line.id.clone(),
                    line_index: line.index,
                    line_number: line.number(),
                    section: line.section.clone(),
                    text: line.text.clone(),
                    reason,
                    previous_attempts,
                });
            }
        }
        MissingLinesQueue { lines: missing }
    }

    /// Re-links stored takes to `new_script` after a script edit (research 05, §7.1).
    ///
    /// 1. Exact [`LineId`] matches in `new_script` keep their link (`similarity = 1.0`).
    /// 2. Remaining take groups (including previously orphaned ones) with known text are matched
    ///    1-to-1 to unmatched lines in `new_script` when [`text_similarity`] is strictly greater
    ///    than `min_similarity` (default [`DEFAULT_RELINK_THRESHOLD`] = `0.8`).
    /// 3. Remaining unmatched non-empty take groups are stored in [`Self::orphaned`] (`"Not in the
    ///    script any more"`).
    ///
    /// Pass `old_script` if takes were recorded via [`Self::record_take`] without line text.
    pub fn relink_to_script(
        &mut self,
        new_script: &Script,
        old_script: Option<&Script>,
        min_similarity: f64,
    ) -> RelinkReport {
        struct OldEntry {
            id: LineId,
            text: Option<String>,
            takes: Vec<LineTake>,
        }

        let mut pool: Vec<OldEntry> = Vec::new();
        for (id, group) in std::mem::take(&mut self.lines) {
            if group.takes.is_empty() {
                continue;
            }
            let text = group.line_text.or_else(|| {
                old_script
                    .and_then(|s| s.line_by_id(&id))
                    .map(|l| l.text.clone())
            });
            pool.push(OldEntry {
                id,
                text,
                takes: group.takes,
            });
        }
        for orphan in std::mem::take(&mut self.orphaned) {
            if orphan.takes.is_empty() {
                continue;
            }
            let text = orphan.original_text.or_else(|| {
                old_script
                    .and_then(|s| s.line_by_id(&orphan.original_line_id))
                    .map(|l| l.text.clone())
            });
            pool.push(OldEntry {
                id: orphan.original_line_id,
                text,
                takes: orphan.takes,
            });
        }

        let mut claimed_old = vec![false; pool.len()];
        let mut claimed_new: BTreeSet<usize> = BTreeSet::new();
        let mut report = RelinkReport::default();

        // Pass 1: exact LineId matches.
        for (old_idx, old) in pool.iter().enumerate() {
            if let Some(new_idx) = new_script.line_index(&old.id)
                && !claimed_new.contains(&new_idx)
            {
                claimed_old[old_idx] = true;
                claimed_new.insert(new_idx);
                let new_line = &new_script.lines[new_idx];
                self.lines.insert(
                    new_line.id.clone(),
                    LineTakes {
                        line_id: new_line.id.clone(),
                        line_text: Some(new_line.text.clone()),
                        takes: old.takes.clone(),
                    },
                );
                report.matched.push(RelinkMatch {
                    old_id: old.id.clone(),
                    new_id: new_line.id.clone(),
                    similarity: 1.0,
                    kind: RelinkKind::ExactId,
                });
            }
        }

        // Pass 2: normalized text similarity strictly > `min_similarity`.
        let mut candidates: Vec<(f64, usize, usize)> = Vec::new();
        for (old_idx, old) in pool.iter().enumerate() {
            if claimed_old[old_idx] {
                continue;
            }
            let Some(old_text) = old.text.as_deref() else {
                continue;
            };
            for (new_idx, new_line) in new_script.lines.iter().enumerate() {
                if claimed_new.contains(&new_idx) {
                    continue;
                }
                let sim = text_similarity(old_text, &new_line.text);
                if sim > min_similarity {
                    candidates.push((sim, old_idx, new_idx));
                }
            }
        }

        candidates.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        for (sim, old_idx, new_idx) in candidates {
            if claimed_old[old_idx] || claimed_new.contains(&new_idx) {
                continue;
            }
            claimed_old[old_idx] = true;
            claimed_new.insert(new_idx);
            let old = &pool[old_idx];
            let new_line = &new_script.lines[new_idx];
            self.lines.insert(
                new_line.id.clone(),
                LineTakes {
                    line_id: new_line.id.clone(),
                    line_text: Some(new_line.text.clone()),
                    takes: old.takes.clone(),
                },
            );
            report.matched.push(RelinkMatch {
                old_id: old.id.clone(),
                new_id: new_line.id.clone(),
                similarity: sim,
                kind: RelinkKind::Similarity,
            });
        }

        // Pass 3: unmatched takes become orphaned ("Not in the script any more").
        for (old_idx, old) in pool.into_iter().enumerate() {
            if !claimed_old[old_idx] {
                let orphan = OrphanedLineTakes {
                    original_line_id: old.id,
                    original_text: old.text,
                    takes: old.takes,
                };
                report.orphaned.push(orphan.clone());
                self.orphaned.push(orphan);
            }
        }

        report
    }
}

/// Computes normalized character-level Levenshtein similarity in `[0.0, 1.0]`.
///
/// Texts are normalized by lowercasing and collapsing whitespace before comparing so casing or
/// spacing tweaks do not break re-linking.
pub fn text_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_for_id(a);
    let nb = normalize_for_id(b);
    let ca: Vec<char> = na.chars().collect();
    let cb: Vec<char> = nb.chars().collect();
    let max_len = ca.len().max(cb.len());
    if max_len == 0 {
        return 1.0;
    }
    let dist = levenshtein_chars(&ca, &cb);
    1.0 - (dist as f64 / max_len as f64)
}

fn levenshtein_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Subtracts sorted, disjoint `cuts` from `range`, returning uncovered sub-ranges.
fn subtract_ranges(range: Range<u64>, cuts: &[Range<u64>]) -> Vec<Range<u64>> {
    if range.start >= range.end {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = range.start;
    for cut in cuts {
        if cut.end <= cursor {
            continue;
        }
        if cut.start >= range.end {
            break;
        }
        if cut.start > cursor {
            out.push(cursor..cut.start);
        }
        cursor = cursor.max(cut.end);
        if cursor >= range.end {
            break;
        }
    }
    if cursor < range.end {
        out.push(cursor..range.end);
    }
    out
}
