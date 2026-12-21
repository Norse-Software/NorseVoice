//! Journal line markers and `TakeStore` reconstruction from `take.toml` (D17 / S14).
//!
//! Represents script line start/advance events and `"Retake line"` triggers cleanly as
//! [`nv_record::Marker`] entries (`MarkerKind::User` with structured prefixes) so `nv_record`
//! persists them inside `take.toml` and WAV `cue ` chunks without modifying `nv_record`.

use crate::error::Result;
use crate::model::{LineId, Script, ScriptLine};
use crate::takes::TakeStore;
use nv_record::{Journal, Marker, MarkerKind, Take};
use serde::{Deserialize, Serialize};

/// Structured label prefix for script line start/advance markers in `take.toml`.
pub const LINE_START_MARKER_PREFIX: &str = "script:line ";

/// Structured label prefix for `"Retake line"` markers in `take.toml`.
pub const RETAKE_LINE_MARKER_PREFIX: &str = "script:retake ";

/// Kind of script line marker recorded in a take journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineMarkerKind {
    /// A script line started (or resumed on a different line) at `frame`.
    LineStart,
    /// `"Retake line"` was triggered at `frame`, ending the previous attempt on `line_id` and
    /// starting `take_number` in the same recording.
    RetakeLine,
}

/// Structured representation of a script line marker stored in [`nv_record::Journal::markers`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineMarker {
    /// Frame position in the raw take where the line or retake started.
    pub frame: u64,
    /// Whether this marker starts a line or triggers a retake of a line.
    pub kind: LineMarkerKind,
    /// Stable identifier of the script line (`L-...`).
    pub line_id: LineId,
    /// 1-based take number starting at `frame`.
    pub take_number: u32,
    /// Optional 1-based line number (`ScriptLine::number()`) for human-readable UI labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_number: Option<usize>,
}

impl LineMarker {
    /// Creates a [`LineMarkerKind::LineStart`] marker.
    pub fn line_start(
        frame: u64,
        line_id: LineId,
        take_number: u32,
        line_number: Option<usize>,
    ) -> Self {
        Self {
            frame,
            kind: LineMarkerKind::LineStart,
            line_id,
            take_number: take_number.max(1),
            line_number: line_number.filter(|&n| n > 0),
        }
    }

    /// Creates a [`LineMarkerKind::RetakeLine`] marker.
    pub fn retake_line(
        frame: u64,
        line_id: LineId,
        take_number: u32,
        line_number: Option<usize>,
    ) -> Self {
        Self {
            frame,
            kind: LineMarkerKind::RetakeLine,
            line_id,
            take_number: take_number.max(1),
            line_number: line_number.filter(|&n| n > 0),
        }
    }

    /// Builds a marker for a parsed [`ScriptLine`], preserving its 1-based [`ScriptLine::number`].
    pub fn for_script_line(
        frame: u64,
        kind: LineMarkerKind,
        line: &ScriptLine,
        take_number: u32,
    ) -> Self {
        Self {
            frame,
            kind,
            line_id: line.id.clone(),
            take_number: take_number.max(1),
            line_number: Some(line.number()),
        }
    }

    /// Formats a short timeline/comp label per research 05 §7.2 (e.g. `"L12 2"`).
    pub fn display_label(&self) -> String {
        let line_ref = match self.line_number {
            Some(n) => format!("L{n}"),
            None => self.line_id.to_string(),
        };
        match self.kind {
            LineMarkerKind::LineStart => format!("{line_ref} {}", self.take_number),
            LineMarkerKind::RetakeLine => format!("Retake {line_ref} {}", self.take_number),
        }
    }

    /// Converts this script marker into an [`nv_record::Marker`] (`MarkerKind::User`) for
    /// persistence in `take.toml` and WAV `cue ` lists.
    pub fn to_record_marker(&self) -> Marker {
        let prefix = match self.kind {
            LineMarkerKind::LineStart => LINE_START_MARKER_PREFIX,
            LineMarkerKind::RetakeLine => RETAKE_LINE_MARKER_PREFIX,
        };
        let take_number = self.take_number.max(1);
        let clean_id = sanitize_marker_id(self.line_id.as_str());
        let id = if clean_id.is_empty() {
            "L-unknown"
        } else {
            clean_id.as_str()
        };
        let label = match self.line_number.filter(|&n| n > 0) {
            Some(line_no) => format!("{prefix}take={take_number} line={line_no} id={id}"),
            None => format!("{prefix}take={take_number} id={id}"),
        };
        Marker {
            frame: self.frame,
            kind: MarkerKind::User,
            label,
        }
    }

    /// Parses an [`nv_record::Marker`] back into a [`LineMarker`] if it carries a valid script
    /// line or retake marker label. Returns `None` for ordinary user, pause, or dropout markers.
    pub fn from_record_marker(marker: &Marker) -> Option<Self> {
        if marker.kind != MarkerKind::User {
            return None;
        }
        let (kind, rest) = if let Some(rest) = marker.label.strip_prefix(LINE_START_MARKER_PREFIX) {
            (LineMarkerKind::LineStart, rest)
        } else {
            let rest = marker.label.strip_prefix(RETAKE_LINE_MARKER_PREFIX)?;
            (LineMarkerKind::RetakeLine, rest)
        };

        let (meta, raw_id) = rest.split_once(" id=")?;
        let id = raw_id.trim();
        if id.is_empty() {
            return None;
        }

        let mut take_number: Option<u32> = None;
        let mut line_number: Option<usize> = None;
        for token in meta.split_whitespace() {
            if let Some(val) = token.strip_prefix("take=") {
                let parsed: u32 = val.parse().ok()?;
                if parsed == 0 {
                    return None;
                }
                take_number = Some(parsed);
            } else {
                let val = token.strip_prefix("line=")?;
                let parsed: usize = val.parse().ok()?;
                if parsed == 0 {
                    return None;
                }
                line_number = Some(parsed);
            }
        }

        Some(Self {
            frame: marker.frame,
            kind,
            line_id: LineId::new(id),
            take_number: take_number?,
            line_number,
        })
    }
}

impl From<&LineMarker> for Marker {
    fn from(value: &LineMarker) -> Self {
        value.to_record_marker()
    }
}

fn sanitize_marker_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if matches!(c, '\0' | '\r' | '\n') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Records a [`LineMarker`] onto an active [`nv_record::Take`] and saves `take.toml`.
pub fn record_line_marker(take: &mut Take, marker: &LineMarker) -> Result<()> {
    let raw = marker.to_record_marker();
    take.add_marker(raw.frame, raw.kind, &raw.label)?;
    Ok(())
}

/// Records a [`LineMarkerKind::LineStart`] marker at `take.position()` for `line` and saves
/// `take.toml`.
pub fn record_line_start(
    take: &mut Take,
    line: &ScriptLine,
    take_number: u32,
) -> Result<LineMarker> {
    let marker = LineMarker::for_script_line(
        take.position(),
        LineMarkerKind::LineStart,
        line,
        take_number,
    );
    record_line_marker(take, &marker)?;
    Ok(marker)
}

/// Records a [`LineMarkerKind::RetakeLine`] marker at `take.position()` for `line` (starting
/// `next_take_number`) and saves `take.toml`.
pub fn record_retake_marker(
    take: &mut Take,
    line: &ScriptLine,
    next_take_number: u32,
) -> Result<LineMarker> {
    let marker = LineMarker::for_script_line(
        take.position(),
        LineMarkerKind::RetakeLine,
        line,
        next_take_number,
    );
    record_line_marker(take, &marker)?;
    Ok(marker)
}

/// Appends a [`LineMarker`] directly to an in-memory [`nv_record::Journal`].
pub fn push_line_marker(journal: &mut Journal, marker: &LineMarker) {
    journal.markers.push(marker.to_record_marker());
}

/// Extracts all script [`LineMarker`] entries from `journal` in stable chronological order.
pub fn extract_line_markers(journal: &Journal) -> Vec<LineMarker> {
    extract_line_markers_from_slice(&journal.markers)
}

/// Extracts all script [`LineMarker`] entries from a marker slice in stable chronological order.
pub fn extract_line_markers_from_slice(markers: &[Marker]) -> Vec<LineMarker> {
    let mut parsed: Vec<(usize, LineMarker)> = markers
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| LineMarker::from_record_marker(m).map(|lm| (idx, lm)))
        .collect();
    parsed.sort_by_key(|(idx, lm)| (lm.frame, *idx));
    parsed.into_iter().map(|(_, lm)| lm).collect()
}

/// Infers total raw audio frames from `journal.tracks` (shortest track, matching `nv_record`),
/// returning `0` when the journal has no tracks.
pub fn journal_total_frames(journal: &Journal) -> u64 {
    journal
        .tracks
        .iter()
        .map(|t| {
            t.final_frames
                .unwrap_or_else(|| t.frames_written.max(t.frames_flushed))
        })
        .min()
        .unwrap_or(0)
}

/// Rebuilds a [`TakeStore`] from script line and retake markers inside `journal`.
///
/// - When `total_frames` is `None`, [`journal_total_frames`] is used.
/// - When `script` is provided, matching [`ScriptLine::text`] is stored on each [`crate::LineTakes`]
///   group so later script edits can re-link by similarity.
/// - Non-script markers (`User` notes, `Pause`, `TxDropped`, `TxBack`, `Dropout`) do not split
///   line takes: per research 05 §7.4, a pause mid-line with `"Resume here"` continues the same
///   take across the pause seam.
/// - If a [`LineMarkerKind::RetakeLine`] is immediately followed at the same frame by a
///   [`LineMarkerKind::LineStart`] for the same `line_id` and `take_number`, they coalesce into one
///   attempt rather than producing a spurious empty take.
pub fn reconstruct_take_store(
    journal: &Journal,
    script: Option<&Script>,
    total_frames: Option<u64>,
) -> TakeStore {
    let end_frame = total_frames.unwrap_or_else(|| journal_total_frames(journal));
    reconstruct_take_store_from_markers(&journal.markers, script, end_frame)
}

/// Rebuilds a [`TakeStore`] from raw [`nv_record::Marker`] entries and an explicit `total_frames`
/// end position.
pub fn reconstruct_take_store_from_markers(
    markers: &[Marker],
    script: Option<&Script>,
    total_frames: u64,
) -> TakeStore {
    let line_markers = extract_line_markers_from_slice(markers);
    let mut store = TakeStore::new();
    let mut active: Option<(LineId, u32, u64)> = None;

    for lm in line_markers {
        let pos = lm.frame.min(total_frames);
        if let Some((cur_id, cur_take, cur_start)) = active.take() {
            if lm.kind == LineMarkerKind::LineStart
                && cur_id == lm.line_id
                && cur_take == lm.take_number
                && cur_start == pos
            {
                active = Some((cur_id, cur_take, cur_start));
                continue;
            }
            record_reconstructed_take(&mut store, script, cur_id, cur_start, pos);
        }
        active = Some((lm.line_id, lm.take_number, pos));
    }

    if let Some((cur_id, _cur_take, cur_start)) = active {
        record_reconstructed_take(&mut store, script, cur_id, cur_start, total_frames);
    }

    store
}

fn record_reconstructed_take(
    store: &mut TakeStore,
    script: Option<&Script>,
    line_id: LineId,
    from: u64,
    to: u64,
) {
    if let Some(line) = script.and_then(|s| s.line_by_id(&line_id)) {
        store.record_take_for_line(line, from, to, None);
    } else {
        store.record_take(line_id, from, to, None);
    }
}
