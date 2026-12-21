//! The export dialog: what to export (the whole take, each part, or the timeline selection),
//! split at pauses, which version, which tracks, the preset and format, the loudness target,
//! the base file name with a preview, the folder from the file browser, and then per-file
//! progress (`files_planned`) and the result with loudness per file (research 05, 3.8; D17.14,
//! D17.16, D17.23, D17.29; phase S17).
//!
//! Shown in a modal by `mod.rs` while `view.sheet == Some(Sheet::Export)`. Data: `view.take`,
//! `view.selection`, `view.export_presets`, `view.export_dirs`, `view.exports` and what this
//! window chose, [`ExportUi`] in `view.export_ui`. Asks with `StudioAction::Export`,
//! `CancelExport`, `AllowExportDir` (after the person picked a folder, so the assistant may use
//! it too, D17.29) and `ShowInFolder`.
//!
//! All naming, conflict policy (`KeepBoth` / `Replace`), track selection, frame range, pause
//! splitting and loudness override are passed directly to the service in
//! `Request::StudioExportStart`, and progress uses `ExportJobStatus::files_planned`.

use super::state::{Selection, StudioAction, StudioView};
use crate::filebrowser::{self, FileBrowser, Mode, Outcome};
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Unit, Weight, size, space};
use crate::widgets::{self, Tone};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Rect, RichText, Role, ScrollArea,
    Sense, TextEdit, Ui, WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    ExportConflictPolicy, ExportFileOutcome, ExportFormatSpec, ExportFrameRange, ExportJobState,
    ExportJobStatus, ExportPresetSummary, ExportStage, ExportTrackSelection, ExportWhat,
    StudioEditState, StudioLoudnessTarget, StudioTakeDetail,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// The label column of the form.
const LABEL_W: f32 = 88.0;
/// The tallest the file browser gets inside the dialog.
const BROWSER_H: f32 = 520.0;
/// The preset `nv-export` and the service start with (D17.29: -16 LUFS for the video editor).
const FIRST_PRESET: &str = "youtube-voice-wav";
/// The one-click "Small file" preset: mono Opus tuned for speech (same id as in `nv-export`).
const SMALL_PRESET: &str = "small-opus-speech-32";

// ---------------------------------------------------------------------------------------------
// What the person chooses
// ---------------------------------------------------------------------------------------------

/// What to export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// The whole take, as one file (or one per track).
    #[default]
    Whole,
    /// One file per part (D17.16).
    Parts,
    /// One file per script line, with the chosen take of each.
    Lines,
    /// The selection on the timeline.
    Selection,
}

impl Scope {
    /// Only the mix is written, not each track.
    fn mix_only(self) -> bool {
        matches!(self, Scope::Parts | Scope::Lines)
    }
}

/// Which version of the take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Version {
    /// With the edit list, on the raw tracks without Enhance (the default).
    #[default]
    Edited,
    /// The raw recording: no edits and no Enhance.
    Original,
    /// The edits with the Enhance version of each track that has one (decision 7). Offered only
    /// when the take has an Enhance version (D35).
    Enhanced,
}

/// Which tracks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tracks {
    /// The mix.
    #[default]
    Mix,
    /// One file per track.
    Each,
}

/// What happens to files that are in the way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Conflict {
    /// Keep them; the new files get ` (2)`.
    #[default]
    KeepBoth,
    /// "Replace" was pressed once for these names; the second press replaces them.
    Armed(Vec<String>),
    /// Replace these names.
    Replace(Vec<String>),
}

/// One file of an export, as planned.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    /// The name it gets: the wanted one, or with ` (2)` when that is taken and kept.
    pub name: String,
    /// The name before conflict resolution.
    pub wanted: String,
    /// The wanted name is taken in the folder.
    pub taken: bool,
    /// The file there will be replaced.
    pub replaces: bool,
    /// The part or track it holds, for the list.
    pub what: String,
    /// Its length in seconds.
    pub secs: f64,
}

/// An export this window just asked for, until the service names its job.
#[derive(Clone, Debug)]
struct PendingOrder {
    take: String,
    what: ExportWhat,
}

/// The export dialog's state: the choices, the open file browser and the exports it started.
#[derive(Default)]
pub struct ExportUi {
    /// What to export.
    pub scope: Scope,
    /// Which version.
    pub version: Version,
    /// Which tracks.
    pub tracks: Tracks,
    /// Split at recorded pauses.
    pub split_at_pauses: bool,
    /// Write a YouTube-ready `<name> - chapters.txt` timestamps file alongside exported audio.
    pub chapter_timestamps: bool,
    /// Clean gaps between lines in Edited first (D17.47), as one undo step. Off by default: it
    /// changes the timing of the take, which should be heard once in Clean up first.
    pub clean_gaps: bool,
    /// The preset id (`None`: the first available one).
    pub preset: Option<String>,
    /// A format instead of the preset's.
    pub format: Option<ExportFormatSpec>,
    /// A loudness target instead of the preset's.
    pub loudness: Option<StudioLoudnessTarget>,
    /// Custom base file name (without extension); `None` uses the take's name.
    pub base_name: Option<String>,
    /// The folder the person picked (`None`: `Export/` in the take folder).
    pub dir: Option<PathBuf>,
    /// Keep or replace files that are in the way.
    pub conflict: Conflict,
    /// The last folder used with each preset.
    dir_by_preset: HashMap<String, PathBuf>,
    /// The folder last told to the service as allowed for the assistant.
    pub allowed: Option<PathBuf>,
    /// The folder last checked for writing, and what came out.
    writable: Option<(PathBuf, Result<(), String>)>,
    /// The file browser, while it is open.
    browser: Option<Box<FileBrowser>>,
    /// The export just asked for, until the service names its job.
    pending: Option<PendingOrder>,
    /// Job ids started by this window.
    owned_jobs: Vec<String>,
    /// The job the dialog shows.
    pub watching: Option<String>,
}

impl Clone for ExportUi {
    /// The choices and the exports; an open file browser is not copied.
    fn clone(&self) -> Self {
        ExportUi {
            scope: self.scope,
            version: self.version,
            tracks: self.tracks,
            split_at_pauses: self.split_at_pauses,
            chapter_timestamps: self.chapter_timestamps,
            clean_gaps: self.clean_gaps,
            preset: self.preset.clone(),
            format: self.format,
            loudness: self.loudness,
            base_name: self.base_name.clone(),
            dir: self.dir.clone(),
            conflict: self.conflict.clone(),
            dir_by_preset: self.dir_by_preset.clone(),
            allowed: self.allowed.clone(),
            writable: self.writable.clone(),
            browser: None,
            pending: self.pending.clone(),
            owned_jobs: self.owned_jobs.clone(),
            watching: self.watching.clone(),
        }
    }
}

impl fmt::Debug for ExportUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportUi")
            .field("scope", &self.scope)
            .field("version", &self.version)
            .field("tracks", &self.tracks)
            .field("split_at_pauses", &self.split_at_pauses)
            .field("chapter_timestamps", &self.chapter_timestamps)
            .field("clean_gaps", &self.clean_gaps)
            .field("preset", &self.preset)
            .field("format", &self.format)
            .field("loudness", &self.loudness)
            .field("base_name", &self.base_name)
            .field("dir", &self.dir)
            .field("conflict", &self.conflict)
            .field("browsing", &self.browser.is_some())
            .field("watching", &self.watching)
            .finish_non_exhaustive()
    }
}

impl ExportUi {
    /// Custom base name when it differs from the take's own name and is non-empty.
    pub fn effective_base_name(&self, take_name: &str) -> Option<String> {
        let raw = self.base_name.as_deref()?.trim();
        if raw.is_empty() || raw == take_name || raw == sanitize(take_name) {
            None
        } else {
            Some(raw.to_owned())
        }
    }

    /// The file browser is open.
    pub fn browsing(&self) -> bool {
        self.browser.is_some()
    }

    /// The scope as the service knows it.
    pub fn what(&self) -> ExportWhat {
        match (self.scope, self.tracks) {
            (Scope::Parts, _) => ExportWhat::Parts,
            (Scope::Lines, _) => ExportWhat::Lines,
            (_, Tracks::Each) => ExportWhat::Tracks,
            _ => ExportWhat::Mix,
        }
    }

    /// The preset in use: the chosen one, else the YouTube voice preset, else the first
    /// available.
    pub fn preset_of<'a>(
        &self,
        presets: &'a [ExportPresetSummary],
    ) -> Option<&'a ExportPresetSummary> {
        self.preset
            .as_deref()
            .and_then(|id| presets.iter().find(|p| p.id == id))
            .or_else(|| presets.iter().find(|p| p.id == FIRST_PRESET && p.available))
            .or_else(|| presets.iter().find(|p| p.available))
            .or_else(|| presets.first())
    }

    /// The folder files go to: the picked one, or `Export/` in the take folder when that path is
    /// known (`None` when the take folder is not an absolute path).
    pub fn dest(&self, take: &StudioTakeDetail) -> Option<PathBuf> {
        self.dir.clone().or_else(|| {
            let p = &take.summary.path;
            p.is_absolute().then(|| p.join("Export"))
        })
    }

    /// The service named the job of an export (an answer or an event): remember which job is
    /// ours so the dialog tracks it.
    pub fn job_updated(&mut self, job: &ExportJobStatus) {
        if !self.owned_jobs.iter().any(|id| id == &job.job_id)
            && self
                .pending
                .take_if(|o| o.take == job.take && o.what == job.what)
                .is_some()
        {
            self.watching = Some(job.job_id.clone());
            self.owned_jobs.push(job.job_id.clone());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// File names
// ---------------------------------------------------------------------------------------------

/// Characters that are unsafe in a file name on common filesystems.
const UNSAFE: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];
/// The longest name part in bytes.
const MAX_PART_BYTES: usize = 120;

/// Makes text safe as one file name part, the way the service does
/// (`nv_record::naming::sanitize_component`): unsafe characters become `-`, control and
/// invisible direction characters go, white space collapses, the ends are trimmed of spaces,
/// dots and dashes, reserved Windows names get a `_`, and it is never empty.
pub fn sanitize(text: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for c in text.chars() {
        let c = if UNSAFE.contains(&c) { '-' } else { c };
        if c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        {
            if matches!(c, '\t' | '\n' | '\r') && !last_space {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        if c.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(c);
            last_space = false;
        }
    }
    let mut s = out.trim_matches([' ', '.', '-']).to_owned();
    if s.len() > MAX_PART_BYTES {
        let mut cut = MAX_PART_BYTES;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s = s.trim_end_matches([' ', '.', '-']).to_owned();
    }
    if s.is_empty() {
        return "Untitled".to_owned();
    }
    let stem = s
        .split('.')
        .next()
        .unwrap_or(&s)
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        s.insert(0, '_');
    }
    s
}

/// Converts the timeline selection (in raw frames) into the range expected by
/// `Request::StudioExportStart` (edited coordinates when `edited` is true, raw otherwise).
pub fn selection_range(view: &StudioView) -> Result<ExportFrameRange, String> {
    let take = view
        .take
        .as_ref()
        .ok_or_else(|| "Record a take first.".to_owned())?;
    let sel = view
        .selection
        .as_ref()
        .ok_or_else(|| "Select a range on the timeline first.".to_owned())?;
    let edited = view.export_ui.version != Version::Original;
    let (from_frame, to_frame) = if edited {
        let axis = super::waveform::Axis::for_take(&take.edits, take.summary.frames, true);
        let len = axis.len();
        (
            (axis.to_axis(sel.from as f64).round() as u64).min(len),
            (axis.to_axis(sel.to as f64).round() as u64).min(len),
        )
    } else {
        (
            sel.from.min(take.summary.frames),
            sel.to.min(take.summary.frames),
        )
    };
    if from_frame >= to_frame {
        return Err("The selection is all cut out. Pick Original or select another range.".into());
    }
    Ok(ExportFrameRange {
        from_frame,
        to_frame,
    })
}

/// The edits an export goes by: the take's own, with the script's headings as chapters when it has
/// none.
pub fn edits_of(take: &StudioTakeDetail) -> Cow<'_, StudioEditState> {
    if !take.edits.parts.is_empty() || take.script_parts.is_empty() {
        return Cow::Borrowed(&take.edits);
    }
    let mut edits = take.edits.clone();
    edits.parts.clone_from(&take.script_parts);
    Cow::Owned(edits)
}

/// The chosen take of every script line that was read, as its line number, text and raw frames.
pub fn chosen_lines(take: &StudioTakeDetail) -> Vec<(usize, &str, u64, u64)> {
    let line = |g: &'_ nv_ipc::LineTakesGroup| {
        let t = g.takes.iter().find(|t| t.chosen)?;
        (t.to_frame.saturating_sub(t.from_frame) >= nv_ipc::MIN_LINE_FRAMES).then_some((
            g.line_index + 1,
            t.from_frame,
            t.to_frame,
        ))
    };
    take.line_takes
        .iter()
        .filter_map(|g| line(g).map(|(n, from, to)| (n, g.text.as_str(), from, to)))
        .collect()
}

/// The files of an export of each script line: its number, its name and what is left after `cuts`.
pub fn line_segments(
    take: &StudioTakeDetail,
    cuts: &[(u64, u64)],
) -> Vec<(Option<usize>, String, u64)> {
    chosen_lines(take)
        .into_iter()
        .filter_map(|(n, text, from, to)| {
            let cut: u64 = cuts
                .iter()
                .map(|&(a, b)| b.min(to).saturating_sub(a.max(from)))
                .sum();
            let frames = (to - from).saturating_sub(cut);
            (frames > 0).then(|| (Some(n), nv_ipc::line_title(text), frames))
        })
        .collect()
}

/// How many digits the numbers in the file names get, so a long list of lines sorts by name.
pub fn digits(what: ExportWhat, segments: &[(Option<usize>, String, u64)]) -> usize {
    if what != ExportWhat::Lines {
        return 2;
    }
    let most = segments.iter().filter_map(|s| s.0).max().unwrap_or(0);
    most.to_string().len().max(2)
}

/// The cuts of an edit list, sorted and joined where they touch or overlap.
fn cut_union(edits: &StudioEditState) -> Vec<(u64, u64)> {
    let mut cuts: Vec<(u64, u64)> = edits
        .cuts
        .iter()
        .filter(|c| c.to > c.from)
        .map(|c| (c.from, c.to))
        .collect();
    cuts.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (a, b) in cuts {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Raw `[from, to)` intervals for parts before pause splitting.
fn part_raw_intervals(edits: &StudioEditState, total: u64) -> Vec<(u64, u64, String)> {
    let union = cut_union(edits);
    let mut parts = edits.parts.clone();
    parts.sort_by_key(|p| p.at);
    let mut starts: Vec<(u64, String)> = vec![(0, String::new())];
    for p in &parts {
        let mut at = p.at;
        if let Some(r) = union.iter().find(|r| r.0 <= at && at < r.1) {
            at = r.1;
        }
        if at >= total {
            continue;
        }
        if at == 0 {
            starts[0].1.clone_from(&p.name);
        } else if !starts.last().is_some_and(|l| l.0 == at) {
            starts.push((at, p.name.clone()));
        }
    }
    let mut out = Vec::new();
    for (i, (lo, name)) in starts.iter().enumerate() {
        let hi = starts.get(i + 1).map_or(total, |s| s.0);
        if *lo < hi {
            out.push((*lo, hi, name.clone()));
        }
    }
    out
}

/// The parts of a take as the export makes them (`nv_export` `plan_segments`): a part starts at 0
/// and at each boundary (moved to the end of a cut it falls in), runs to the next, and is left
/// out when it is all cut away. Returns each part's name and its length in frames.
pub fn part_windows(edits: &StudioEditState, total: u64) -> Vec<(String, u64)> {
    let union = cut_union(edits);
    part_raw_intervals(edits, total)
        .into_iter()
        .filter_map(|(lo, hi, name)| {
            let cut: u64 = union
                .iter()
                .map(|&(a, b)| b.min(hi).saturating_sub(a.max(lo)))
                .sum();
            let frames = (hi - lo).saturating_sub(cut);
            (frames > 0).then_some((name, frames))
        })
        .collect()
}

/// Splits raw intervals at pauses and computes kept frames, matching `nv_export::plan_segments`.
fn segments(
    take: &StudioTakeDetail,
    ui: &ExportUi,
    sel: Option<&Selection>,
) -> Result<Vec<(Option<usize>, String, u64)>, String> {
    let total = take.summary.frames;
    let edited = ui.version != Version::Original;
    let union = if edited {
        cut_union(&take.edits)
    } else {
        Vec::new()
    };
    let edits = edits_of(take);
    let (raw_lo, raw_hi, mut intervals) = match ui.scope {
        Scope::Lines => {
            let lines = line_segments(take, &union);
            if lines.is_empty() {
                return Err("The take has no recorded script lines.".into());
            }
            return Ok(lines);
        }
        Scope::Whole => (0, total, vec![(0, total, String::new())]),
        Scope::Selection => {
            let s = sel.ok_or_else(|| "Select a range on the timeline first.".to_owned())?;
            let lo = s.from.min(total);
            let hi = s.to.min(total);
            (lo, hi, vec![(lo, hi, String::new())])
        }
        Scope::Parts => {
            if edits.parts.is_empty() {
                return Err("The take has no parts yet. Split it on the timeline first.".into());
            }
            (0, total, part_raw_intervals(&edits, total))
        }
    };
    let split = ui.split_at_pauses && !take.pauses.is_empty();
    if split {
        let mut pause_ats: Vec<u64> = take
            .pauses
            .iter()
            .filter_map(|p| {
                let mut at = p.at_frame;
                if let Some(r) = union.iter().find(|r| r.0 <= at && at < r.1) {
                    at = r.1;
                }
                (at > raw_lo && at < raw_hi).then_some(at)
            })
            .collect();
        pause_ats.sort_unstable();
        pause_ats.dedup();
        if !pause_ats.is_empty() {
            let mut next = Vec::new();
            for (a, b, name) in intervals {
                let mut cur = a;
                for &at in &pause_ats {
                    if at > cur && at < b {
                        next.push((cur, at, name.clone()));
                        cur = at;
                    }
                }
                if cur < b {
                    next.push((cur, b, name));
                }
            }
            intervals = next;
        }
    }
    let kept: Vec<(String, u64)> = intervals
        .into_iter()
        .filter_map(|(lo, hi, name)| {
            let cut: u64 = union
                .iter()
                .map(|&(a, b)| b.min(hi).saturating_sub(a.max(lo)))
                .sum();
            let frames = hi.saturating_sub(lo).saturating_sub(cut);
            (frames > 0).then_some((name, frames))
        })
        .collect();
    if kept.is_empty() {
        return Err(if ui.scope == Scope::Selection {
            "The selection is all cut out. Pick Original or select another range.".into()
        } else {
            "Nothing to export: the edited take is empty.".into()
        });
    }
    let multi = ui.scope == Scope::Parts || (split && kept.len() > 1);
    Ok(kept
        .into_iter()
        .enumerate()
        .map(|(i, (name, frames))| (multi.then_some(i + 1), name, frames))
        .collect())
}

/// One file before the folder is looked at: the stem `nv-export` writes, what it holds and its
/// length in frames.
struct Item {
    stem: String,
    what: String,
    frames: u64,
}

/// The files an export of `view.take` makes with these choices (without extension or folder).
fn items(view: &StudioView) -> Result<Vec<Item>, String> {
    let take = view
        .take
        .as_ref()
        .ok_or_else(|| "Record a take first.".to_owned())?;
    let ui = &view.export_ui;
    let segs = segments(take, ui, view.selection.as_ref())?;
    let base = ui
        .effective_base_name(&take.summary.name)
        .unwrap_or_else(|| take.summary.name.clone());
    let base_safe = sanitize(&base);
    let mut out = Vec::new();
    let fallback_prefix = match ui.scope {
        Scope::Parts => "Chapter",
        Scope::Lines => "Line",
        Scope::Whole | Scope::Selection => "Part",
    };
    let digits = digits(ui.what(), &segs);
    if ui.tracks == Tracks::Each && !ui.scope.mix_only() {
        for t in take.summary.tracks.iter().filter(|t| t.exists) {
            let track_safe = sanitize(&t.name);
            for (part_idx, part, frames) in &segs {
                let stem = match part_idx {
                    None => format!("{base_safe} - {track_safe}"),
                    Some(n) => {
                        let shown = if part.trim().is_empty() {
                            format!("{fallback_prefix} {n}")
                        } else {
                            part.clone()
                        };
                        format!(
                            "{base_safe} - {n:0digits$} {} - {track_safe}",
                            sanitize(&shown)
                        )
                    }
                };
                out.push(Item {
                    stem,
                    what: t.name.clone(),
                    frames: *frames,
                });
            }
        }
    } else {
        for (part_idx, part, frames) in segs {
            let (stem, what) = match part_idx {
                None => (base_safe.clone(), "Mix".to_owned()),
                Some(n) => {
                    let shown = if part.trim().is_empty() {
                        format!("{fallback_prefix} {n}")
                    } else {
                        part
                    };
                    (
                        format!("{base_safe} - {n:0digits$} {}", sanitize(&shown)),
                        shown,
                    )
                }
            };
            out.push(Item { stem, what, frames });
        }
    }
    Ok(out)
}

/// The names the files of an export get in a folder: each wanted name, or with ` (2)` when it
/// is `taken` (kept) or used earlier in the batch. With `replace`, a taken name is used as it is
/// and the old file replaced.
pub fn resolve(
    wanted: &[(String, String, f64)],
    taken: impl Fn(&str) -> bool,
    replace: bool,
) -> Vec<Planned> {
    let names: Vec<String> = wanted.iter().map(|w| w.0.clone()).collect();
    let finals = if replace {
        let mut used: HashSet<String> = HashSet::new();
        names
            .iter()
            .map(|n| {
                let pick = if used.contains(n) {
                    filebrowser::keep_both_names(std::slice::from_ref(n), |c| {
                        used.contains(c) || taken(c)
                    })
                    .remove(0)
                } else {
                    n.clone()
                };
                used.insert(pick.clone());
                pick
            })
            .collect()
    } else {
        filebrowser::keep_both_names(&names, &taken)
    };
    wanted
        .iter()
        .zip(finals)
        .map(|((name, what, secs), fin)| {
            let is_taken = taken(name);
            Planned {
                replaces: replace && is_taken && fin == *name,
                name: fin,
                wanted: name.clone(),
                taken: is_taken,
                what: what.clone(),
                secs: *secs,
            }
        })
        .collect()
}

/// The file plan for the dialog's choices, in the folder files go to: the names, whether each is
/// taken or replaces a file, and the length. An error sentence when the names cannot be made.
pub fn plan(view: &StudioView) -> Result<Vec<Planned>, String> {
    let take = view
        .take
        .as_ref()
        .ok_or_else(|| "Record a take first.".to_owned())?;
    let ui = &view.export_ui;
    let ext = extension(ui, &view.export_presets);
    let rate = f64::from(take.summary.rate.max(1));
    let wanted: Vec<(String, String, f64)> = items(view)?
        .into_iter()
        .map(|it| {
            (
                format!("{}.{ext}", it.stem),
                it.what,
                it.frames as f64 / rate,
            )
        })
        .collect();
    let dest = ui.dest(take);
    let taken = |n: &str| {
        dest.as_ref()
            .is_some_and(|d| d.join(n).symlink_metadata().is_ok())
    };
    let replace = matches!(&ui.conflict, Conflict::Replace(_));
    Ok(resolve(&wanted, taken, replace))
}

/// The names the export will make, for the file browser's plan line.
fn wanted_names(view: &StudioView) -> Vec<String> {
    plan(view)
        .map(|p| p.into_iter().map(|f| f.wanted).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Formats
// ---------------------------------------------------------------------------------------------

/// Every format `nv-export` writes, with the settings the dialog offers.
pub const FORMATS: &[(&str, ExportFormatSpec)] = &[
    ("WAV 16-bit", ExportFormatSpec::Wav { bits: 16 }),
    ("WAV 24-bit", ExportFormatSpec::Wav { bits: 24 }),
    ("WAV 32-bit float", ExportFormatSpec::Wav { bits: 32 }),
    ("BWF 24-bit", ExportFormatSpec::Bwf { bits: 24 }),
    ("AIFF 24-bit", ExportFormatSpec::Aiff { bits: 24 }),
    ("CAF 24-bit", ExportFormatSpec::Caf { bits: 24 }),
    ("FLAC 16-bit", ExportFormatSpec::Flac { bits: 16 }),
    ("FLAC 24-bit", ExportFormatSpec::Flac { bits: 24 }),
    ("ALAC (Apple Lossless)", ExportFormatSpec::Alac),
    ("MP3 128 kbps", ExportFormatSpec::Mp3 { kbps: 128 }),
    ("MP3 192 kbps", ExportFormatSpec::Mp3 { kbps: 192 }),
    ("MP3 320 kbps", ExportFormatSpec::Mp3 { kbps: 320 }),
    ("Opus 64 kbps", ExportFormatSpec::Opus { kbps: 64 }),
    ("Opus 96 kbps", ExportFormatSpec::Opus { kbps: 96 }),
    ("Vorbis 96 kbps", ExportFormatSpec::Vorbis { kbps: 96 }),
    ("Vorbis 160 kbps", ExportFormatSpec::Vorbis { kbps: 160 }),
    ("AAC 128 kbps", ExportFormatSpec::Aac { kbps: 128 }),
    ("AAC 256 kbps", ExportFormatSpec::Aac { kbps: 256 }),
];

/// The file extension of a format (as `nv_export::Format::extension`).
pub fn spec_extension(spec: ExportFormatSpec) -> &'static str {
    match spec {
        ExportFormatSpec::Wav { .. } | ExportFormatSpec::Bwf { .. } => "wav",
        ExportFormatSpec::Aiff { .. } => "aiff",
        ExportFormatSpec::Caf { .. } | ExportFormatSpec::Alac => "caf",
        ExportFormatSpec::Flac { .. } => "flac",
        ExportFormatSpec::Mp3 { .. } => "mp3",
        ExportFormatSpec::Opus { .. } => "opus",
        ExportFormatSpec::Vorbis { .. } => "ogg",
        ExportFormatSpec::Aac { .. } => "m4a",
    }
}

fn spec_label(spec: ExportFormatSpec) -> &'static str {
    FORMATS
        .iter()
        .find(|(_, s)| *s == spec)
        .map_or("Other", |(l, _)| l)
}

/// Whether AAC can be written: the service lists its AAC preset as available only when ffmpeg is
/// installed.
fn aac_available(presets: &[ExportPresetSummary]) -> bool {
    presets
        .iter()
        .find(|p| p.needs_ffmpeg)
        .is_some_and(|p| p.available)
}

/// Why a format cannot be used now, if it cannot.
fn format_blocked(spec: ExportFormatSpec, presets: &[ExportPresetSummary]) -> Option<&'static str> {
    (matches!(spec, ExportFormatSpec::Aac { .. }) && !aac_available(presets))
        .then_some("AAC needs ffmpeg, which is not installed.")
}

/// Why a preset cannot be used now, if it cannot.
fn preset_blocked(p: &ExportPresetSummary) -> Option<String> {
    (!p.available).then(|| {
        if p.needs_ffmpeg {
            format!("{} needs ffmpeg, which is not installed.", p.format)
        } else {
            "The service can't use this preset now.".to_owned()
        }
    })
}

/// The extension the files get.
fn extension(ui: &ExportUi, presets: &[ExportPresetSummary]) -> String {
    match (ui.format, ui.preset_of(presets)) {
        (Some(spec), _) => spec_extension(spec).to_owned(),
        (None, Some(p)) => p.extension.clone(),
        (None, None) => "wav".to_owned(),
    }
}

/// The bitrate of a lossy preset: its "Bitrate" line when the service sent one, else the first
/// number in its id.
fn preset_kbps(p: &ExportPresetSummary) -> u16 {
    p.settings_summary
        .iter()
        .find(|(l, _)| l == "Bitrate")
        .and_then(|(_, v)| v.split_whitespace().next()?.parse().ok())
        .or_else(|| p.id.split('-').find_map(|w| w.parse::<u16>().ok()))
        .unwrap_or(128)
}

/// About how many bytes a file of `secs` takes with `p` (its own format, no override).
fn preset_bytes(secs: f64, rate: u32, p: Option<&ExportPresetSummary>) -> u64 {
    let mono = p.is_some_and(|p| p.id.contains("mono") || p.id.contains("voice"));
    let channels = if mono { 1.0 } else { 2.0 };
    let pcm = |bits: f64| secs * f64::from(rate) * channels * bits / 8.0;
    let bytes = match p {
        Some(p) if p.lossy => secs * f64::from(preset_kbps(p)) * 1000.0 / 8.0,
        Some(p) if p.extension == "flac" || p.id.contains("alac") => pcm(24.0) * 0.6,
        _ => pcm(24.0),
    };
    bytes.max(0.0) as u64
}

/// About how many bytes a file of `secs` takes.
fn estimate_bytes(secs: f64, rate: u32, ui: &ExportUi, p: Option<&ExportPresetSummary>) -> u64 {
    let mono = p.is_some_and(|p| p.id.contains("mono") || p.id.contains("voice"));
    let channels = if mono { 1.0 } else { 2.0 };
    let pcm = |bits: f64| secs * f64::from(rate) * channels * bits / 8.0;
    let kbps = |k: u16| secs * f64::from(k) * 1000.0 / 8.0;
    let bytes = match ui.format {
        Some(
            ExportFormatSpec::Wav { bits }
            | ExportFormatSpec::Bwf { bits }
            | ExportFormatSpec::Aiff { bits }
            | ExportFormatSpec::Caf { bits },
        ) => pcm(f64::from(bits)),
        Some(ExportFormatSpec::Flac { bits }) => pcm(f64::from(bits)) * 0.6,
        Some(ExportFormatSpec::Alac) => pcm(16.0) * 0.6,
        Some(
            ExportFormatSpec::Mp3 { kbps: k }
            | ExportFormatSpec::Opus { kbps: k }
            | ExportFormatSpec::Vorbis { kbps: k }
            | ExportFormatSpec::Aac { kbps: k },
        ) => kbps(k),
        None => return preset_bytes(secs, rate, p),
    };
    bytes.max(0.0) as u64
}

/// The two one-click choices and what each would take for the planned files. `None` for the
/// small one when the service has no such preset.
struct Quick {
    standard: Option<(String, u64)>,
    small: Option<(String, u64)>,
}

/// The sizes the quick choices would give, for the files in `planned`.
fn quick_sizes(view: &StudioView, planned: &[Planned]) -> Quick {
    let rate = view.take.as_ref().map_or(48_000, |t| t.summary.rate);
    let size = |id: &str| {
        let p = view
            .export_presets
            .iter()
            .find(|p| p.id == id && p.available)?;
        let total = planned
            .iter()
            .map(|f| preset_bytes(f.secs, rate, Some(p)))
            .sum();
        Some((p.id.clone(), total))
    };
    Quick {
        standard: size(FIRST_PRESET),
        small: size(SMALL_PRESET),
    }
}

/// The quick choice now in force: 0 Standard, 1 Small file, `usize::MAX` for anything else.
fn quick_selected(ui: &ExportUi, presets: &[ExportPresetSummary]) -> usize {
    if ui.format.is_some() {
        return usize::MAX;
    }
    match ui.preset_of(presets).map(|p| p.id.as_str()) {
        Some(FIRST_PRESET) => 0,
        Some(SMALL_PRESET) => 1,
        _ => usize::MAX,
    }
}

/// "about 12 MB" for the label of a quick choice.
fn about(bytes: u64) -> String {
    format!("about {}", filebrowser::human_size(bytes))
}

// ---------------------------------------------------------------------------------------------
// Show in folder
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    /// The folders tests asked to show (nothing is opened in a test).
    pub static REVEALED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Opens `dir` in the file manager: `xdg-open` with the folder as its one argument, no shell,
/// nothing read from or written to it, and a thread that waits for it so no zombie is left.
/// In tests the folder is only written down.
pub fn reveal(dir: &Path) {
    #[cfg(test)]
    REVEALED.with(|r| r.borrow_mut().push(dir.to_path_buf()));
    #[cfg(not(test))]
    {
        use std::process::{Command, Stdio};
        if !dir.is_absolute() {
            return;
        }
        if let Ok(mut child) = Command::new("xdg-open")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

/// Draws the export dialog's body.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    if view.take.is_none() {
        kit_line(ui, pal, "Record a take first, then export it here.");
        return;
    }
    if view.export_ui.browsing() {
        browser(ui, view, pal, actions);
        return;
    }
    let screen = ui.ctx().content_rect().height();
    let max_h = (screen - 130.0).max(160.0);
    ScrollArea::vertical()
        .id_salt("studio-export-form")
        .max_height(max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            // Room for the scroll bar, so nothing on the right sits under it.
            let w = (ui.available_width() - space::MD).max(200.0);
            ui.set_width(w);
            ui.spacing_mut().item_spacing = vec2(space::SM, space::XS);
            // The export just started, or its result, above the choices.
            if job(ui, view, pal, actions) {
                ui.add_space(space::XS);
                let w = ui.available_width();
                let (rule, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
                ui.painter().rect_filled(rule, 0.0, pal.hairline);
            }
            form(ui, view, pal, actions);
        });
    ui.add_space(space::SM);
    footer(ui, view, pal, actions);
}

fn kit_line(ui: &mut Ui, pal: &Palette, text: &str) -> egui::Response {
    ui.label(
        RichText::new(text)
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
            .color(pal.text_dim),
    )
}

/// A form row: the label at the left, then the controls.
fn row<R>(ui: &mut Ui, pal: &Palette, label: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(LABEL_W, space::CONTROL), Sense::hover());
        ui.painter().text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            label,
            look_pro::font(ui.ctx(), Weight::Medium, size::LABEL),
            pal.text_dim,
        );
        add(ui)
    })
    .inner
}

/// A line under a row's controls, lined up with them.
fn note(ui: &mut Ui, pal: &Palette, text: &str, colour: Color32) {
    ui.horizontal(|ui| {
        ui.add_space(LABEL_W + space::SM);
        ui.add(
            egui::Label::new(
                RichText::new(text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(colour),
            )
            .wrap(),
        );
    });
    let _ = pal;
}

/// A segmented choice where single options can be off, with the reason as their tooltip.
/// Returns true when the choice changed.
fn choice(
    ui: &mut Ui,
    pal: &Palette,
    selected: &mut usize,
    options: &[(&str, Option<&str>)],
) -> bool {
    let font = FontId::proportional(13.0);
    let widths: Vec<f32> = options
        .iter()
        .map(|(o, _)| {
            ui.painter()
                .layout_no_wrap((*o).to_owned(), font.clone(), pal.text)
                .size()
                .x
                + 24.0
        })
        .collect();
    let total = vec2(widths.iter().sum::<f32>() + 4.0, space::CONTROL);
    let (outer, resp) = ui.allocate_exact_size(total, Sense::hover());
    ui.painter()
        .rect_filled(outer, CornerRadius::same(RADIUS_SM), pal.well);
    let mut x = outer.left() + 2.0;
    let mut changed = false;
    for (i, ((label, blocked), w)) in options.iter().zip(&widths).enumerate() {
        let r = Rect::from_min_size(pos2(x, outer.top() + 2.0), vec2(*w, outer.height() - 4.0));
        x += w;
        let enabled = blocked.is_none();
        let seg = ui.interact(
            r,
            resp.id.with(i),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if enabled && seg.clicked() && *selected != i {
            *selected = i;
            changed = true;
        }
        let on = *selected == i;
        let (bg, fg) = if on {
            (pal.accent, pal.on_accent)
        } else if seg.hovered() && enabled {
            (pal.hover, pal.text)
        } else {
            (
                Color32::TRANSPARENT,
                if enabled {
                    pal.text_dim
                } else {
                    pal.text_faint
                },
            )
        };
        ui.painter()
            .rect_filled(r, CornerRadius::same(RADIUS_SM - 2), bg);
        ui.painter()
            .text(r.center(), Align2::CENTER_CENTER, *label, font.clone(), fg);
        widgets::focus_ring(ui, pal, r, RADIUS_SM - 2, &seg);
        seg.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, on, *label));
        if let Some(why) = blocked {
            seg.on_hover_text(*why);
        }
    }
    changed
}

/// What, version, tracks, preset, format, loudness, names, folder and the file list.
fn form(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    if view.export_ui.scope == Scope::Selection && view.selection.is_none() {
        view.export_ui.scope = Scope::Whole;
    }
    let sel_range = selection_range(view);
    let sel_off = match (&view.selection, &sel_range) {
        (None, _) => Some("Select a range on the timeline first."),
        (Some(_), Err(_)) => {
            Some("The selection is all cut out. Pick Original or select another range.")
        }
        (Some(_), Ok(_)) => None,
    };
    let Some(take) = view.take.as_ref() else {
        return;
    };
    let edits = edits_of(take);
    let has_parts = !edits.parts.is_empty();
    let from_script = take.edits.parts.is_empty() && has_parts;
    let lines = chosen_lines(take).len();
    let unused = nv_ipc::UnusedTakes::of(take);
    let edit_off = super::edit::blocked(view);
    let pauses = take.pauses.len();
    let track_names: Vec<String> = take
        .summary
        .tracks
        .iter()
        .filter(|t| t.exists)
        .map(|t| t.name.clone())
        .collect();
    let parts = part_windows(&edits, take.summary.frames);
    if lines == 0 && view.export_ui.scope == Scope::Lines {
        view.export_ui.scope = Scope::Whole;
    }
    let has_enhanced = view
        .enhance
        .has_any_enhanced(Some(take.summary.id.as_str()));
    let gap_lines = super::cleanup::has_lines(view);
    let gap_pause = view.cleanup.gap_ms;
    // One-click choices on top: the usual export, or a very small file.
    if let Ok(planned) = plan(view) {
        let q = quick_sizes(view, &planned);
        if let (Some((_, std_bytes)), Some((_, small_bytes))) = (&q.standard, &q.small) {
            let std_label = format!("Standard ({})", about(*std_bytes));
            let small_label = format!("Small file ({})", about(*small_bytes));
            let mut sel = quick_selected(&view.export_ui, &view.export_presets);
            let changed = row(ui, pal, "Quick pick", |ui| {
                ui.push_id("studio-export-quick", |ui| {
                    choice(
                        ui,
                        pal,
                        &mut sel,
                        &[(std_label.as_str(), None), (small_label.as_str(), None)],
                    )
                })
                .inner
            });
            if changed {
                let id = if sel == 1 { SMALL_PRESET } else { FIRST_PRESET };
                let ex = &mut view.export_ui;
                ex.preset = Some(id.to_owned());
                ex.format = None;
                if let Some(d) = ex.dir_by_preset.get(id) {
                    ex.dir = Some(d.clone());
                }
            }
        }
    }
    let ex = &mut view.export_ui;
    if ex.version == Version::Enhanced && !has_enhanced {
        ex.version = Version::Edited;
    }

    // What.
    let mut what = match ex.scope {
        Scope::Whole => 0,
        Scope::Parts => 1,
        Scope::Lines => 2,
        Scope::Selection => 3,
    };
    let parts_off = if ex.version == Version::Original {
        Some("Chapters come from the edits. Pick Edited.")
    } else if !has_parts {
        Some("The take has no chapters yet. Add one on the timeline first.")
    } else {
        None
    };
    let lines_off = (lines == 0)
        .then_some("For takes recorded with a script in the teleprompter: one file per line.");
    let what_changed = row(ui, pal, "Export", |ui| {
        choice(
            ui,
            pal,
            &mut what,
            &[
                ("Whole take", None),
                ("One file per chapter", parts_off),
                ("One file per line", lines_off),
                ("Selection", sel_off),
            ],
        )
    });
    if what_changed {
        ex.scope = [Scope::Whole, Scope::Parts, Scope::Lines, Scope::Selection][what];
        if ex.scope.mix_only() {
            ex.tracks = Tracks::Mix;
        }
    }
    if ex.scope == Scope::Parts {
        let names: Vec<String> = parts
            .iter()
            .enumerate()
            .map(|(i, (n, _))| {
                if n.trim().is_empty() {
                    format!("Chapter {}", i + 1)
                } else {
                    n.clone()
                }
            })
            .collect();
        let line = match names.len() {
            1 => format!("1 chapter: {}", names[0]),
            n => format!("{n} chapters: {}", names.join(", ")),
        };
        note(ui, pal, &line, pal.text_dim);
        if from_script {
            note(ui, pal, "From the headings in the script.", pal.text_faint);
        }
    } else if ex.scope == Scope::Lines {
        let text = match lines {
            1 => "1 script line, with its chosen take.".to_owned(),
            n => format!("{n} script lines, with the chosen take of each."),
        };
        note(ui, pal, &text, pal.text_dim);
        let text = "All get the same change in loudness, so they fit together.";
        note(ui, pal, text, pal.text_faint);
    } else if ex.scope == Scope::Selection
        && let Ok(r) = sel_range
    {
        let rate = f64::from(take.summary.rate.max(1));
        let from_s = r.from_frame as f64 / rate;
        let to_s = r.to_frame as f64 / rate;
        note(
            ui,
            pal,
            &format!(
                "Selection: {} \u{2013} {} ({})",
                filebrowser::duration_text(from_s),
                filebrowser::duration_text(to_s),
                filebrowser::duration_text(to_s - from_s),
            ),
            pal.text_dim,
        );
    }
    ui.horizontal(|ui| {
        ui.add_space(LABEL_W + space::SM);
        let can_split = pauses > 0 && ex.scope != Scope::Lines;
        let mut split_on = can_split && ex.split_at_pauses;
        let tip = if can_split {
            "Write one file per segment between recorded pauses."
        } else if pauses > 0 {
            "Each line is a file already."
        } else {
            "This take has no pauses to split at."
        };
        let (rect, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
        let id = ui.make_persistent_id("split-at-pauses");
        if widgets::switch_at(
            ui,
            pal,
            rect,
            id,
            "Split at pauses",
            &mut split_on,
            can_split,
        )
        .on_hover_text(tip)
        .changed()
        {
            ex.split_at_pauses = split_on;
        }
        let text = if pauses > 0 {
            format!("Split at pauses ({pauses} in this take)")
        } else {
            "Split at pauses".to_owned()
        };
        ui.label(RichText::new(text).color(if can_split { pal.text } else { pal.text_faint }))
            .on_hover_text(tip);
    });
    ui.horizontal(|ui| {
        ui.add_space(LABEL_W + space::SM);
        let can_ts = has_parts && ex.version != Version::Original;
        let mut ts_on = can_ts && ex.chapter_timestamps;
        let tip = if ex.version == Version::Original {
            "Chapters come from the edits. Pick Edited."
        } else if !has_parts {
            "Add chapters on the timeline first."
        } else {
            "Write a YouTube-ready timestamps file (<name> - chapters.txt)."
        };
        let (rect, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
        let id = ui.make_persistent_id("chapter-timestamps");
        if widgets::switch_at(
            ui,
            pal,
            rect,
            id,
            "Chapter timestamps (.txt)",
            &mut ts_on,
            can_ts,
        )
        .on_hover_text(tip)
        .changed()
        {
            ex.chapter_timestamps = ts_on;
        }
        let text = if has_parts {
            format!("Chapter timestamps (.txt) ({} in this take)", parts.len())
        } else {
            "Chapter timestamps (.txt)".to_owned()
        };
        ui.label(RichText::new(text).color(if can_ts { pal.text } else { pal.text_faint }))
            .on_hover_text(tip);
    });
    // Clean gaps between lines (D17.47): only for takes read with the teleprompter.
    if gap_lines {
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + space::SM);
            let can = ex.version != Version::Original;
            let mut on = can && ex.clean_gaps;
            let tip = if can {
                format!(
                    "Before exporting, the breath and the click of Next line between lines become \
                     a {} pause of room tone in Edited, as one step you can undo. Clean up shows \
                     what it removes first.",
                    super::cleanup::span_text(gap_pause / 1000.0)
                )
            } else {
                "Original is the take as recorded. Pick Edited.".to_owned()
            };
            let (rect, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
            let id = ui.make_persistent_id("clean-gaps");
            if widgets::switch_at(ui, pal, rect, id, "Clean gaps between lines", &mut on, can)
                .on_hover_text(&tip)
                .changed()
            {
                ex.clean_gaps = on;
            }
            ui.label(
                RichText::new("Clean gaps between lines (changes Edited, undoable)")
                    .color(if can { pal.text } else { pal.text_faint }),
            )
            .on_hover_text(&tip);
        });
    }

    // Version: Original | Edited | Enhanced, in the order of the timeline's Original | Edited.
    // Enhanced is only there when the take has an Enhance version (D35, decision 7).
    let versions: &[Version] = if has_enhanced {
        &[Version::Original, Version::Edited, Version::Enhanced]
    } else {
        &[Version::Original, Version::Edited]
    };
    let mut version = versions.iter().position(|v| *v == ex.version).unwrap_or(1);
    let labels: Vec<(&str, Option<&str>)> = versions
        .iter()
        .map(|v| match v {
            Version::Original => ("Original", None),
            Version::Edited => ("Edited", None),
            Version::Enhanced => ("Enhanced", None),
        })
        .collect();
    if row(ui, pal, "Version", |ui| {
        choice(ui, pal, &mut version, &labels)
    }) {
        ex.version = versions[version];
        if ex.version == Version::Original && ex.scope == Scope::Parts {
            ex.scope = Scope::Whole;
        }
    }

    let version_note = match ex.version {
        Version::Original => "The raw recording: no edits and no Enhance.",
        Version::Edited => "With your edits, without Enhance.",
        Version::Enhanced => "With your edits and the Enhance version.",
    };
    note(ui, pal, version_note, pal.text_dim);

    if ex.version != Version::Original && ex.scope != Scope::Lines && unused.takes > 0 {
        let text = match unused.takes {
            1 => "1 take of a line you read again is still in it.".to_owned(),
            n => format!("{n} takes of lines you read again are still in it."),
        };
        note(ui, pal, &text, pal.warning);
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + space::SM);
            super::lines::cut_unused_button(ui, pal, &unused, edit_off, actions);
        });
    }

    // Tracks.
    let mut tracks = usize::from(ex.tracks == Tracks::Each);
    let each_off = match ex.scope {
        Scope::Parts => Some("Each chapter exports the mix."),
        Scope::Lines => Some("Each line exports the mix."),
        Scope::Whole | Scope::Selection => None,
    };
    if row(ui, pal, "Tracks", |ui| {
        choice(
            ui,
            pal,
            &mut tracks,
            &[("Mix", None), ("Each track", each_off)],
        )
    }) {
        ex.tracks = if tracks == 1 {
            Tracks::Each
        } else {
            Tracks::Mix
        };
    }
    if ex.tracks == Tracks::Each {
        note(ui, pal, &track_names.join(", "), pal.text_dim);
    }

    // Preset and format.
    let presets = &view.export_presets;
    let current = ex.preset_of(presets).cloned();
    row(ui, pal, "Preset", |ui| {
        let shown = current.as_ref().map_or("No presets", |p| p.name.as_str());
        egui::ComboBox::from_id_salt("studio-export-preset")
            .selected_text(shown)
            .width(ui.available_width().min(360.0))
            .show_ui(ui, |ui| {
                for p in presets {
                    let blocked = preset_blocked(p);
                    let text = match &blocked {
                        Some(_) => format!("{} (needs ffmpeg)", p.name),
                        None => p.name.clone(),
                    };
                    let on = current.as_ref().is_some_and(|c| c.id == p.id);
                    let r = ui.add_enabled(blocked.is_none(), egui::Button::selectable(on, text));
                    let r = match &blocked {
                        Some(why) => r.on_disabled_hover_text(why),
                        None => r,
                    };
                    if r.clicked() {
                        ex.preset = Some(p.id.clone());
                        if let Some(d) = ex.dir_by_preset.get(&p.id) {
                            ex.dir = Some(d.clone());
                        }
                    }
                }
            })
            .response
            .accessible_name("Preset")
    });
    if let Some(why) = current.as_ref().and_then(preset_blocked) {
        note(
            ui,
            pal,
            &format!("{why} Install ffmpeg, or pick another preset."),
            pal.warning,
        );
    }
    let aac_off = format_blocked(ExportFormatSpec::Aac { kbps: 128 }, presets);
    row(ui, pal, "Format", |ui| {
        let from_preset = format!(
            "As the preset ({})",
            current.as_ref().map_or("WAV", |p| p.format.as_str())
        );
        let shown = ex
            .format
            .map_or(from_preset.clone(), |s| spec_label(s).to_owned());
        egui::ComboBox::from_id_salt("studio-export-format")
            .selected_text(shown)
            .width(ui.available_width().min(360.0))
            .show_ui(ui, |ui| {
                if ui
                    .add(egui::Button::selectable(ex.format.is_none(), from_preset))
                    .clicked()
                {
                    ex.format = None;
                }
                for (label, spec) in FORMATS {
                    let blocked = format_blocked(*spec, presets);
                    let text = if blocked.is_some() {
                        format!("{label} (needs ffmpeg)")
                    } else {
                        (*label).to_owned()
                    };
                    let r = ui.add_enabled(
                        blocked.is_none(),
                        egui::Button::selectable(ex.format == Some(*spec), text),
                    );
                    let r = match blocked {
                        Some(why) => r.on_disabled_hover_text(why),
                        None => r,
                    };
                    if r.clicked() {
                        ex.format = Some(*spec);
                    }
                }
            })
            .response
            .accessible_name("Format")
    });
    if let (Some(spec), Some(why)) = (ex.format, aac_off)
        && matches!(spec, ExportFormatSpec::Aac { .. })
    {
        note(
            ui,
            pal,
            &format!("{why} Install ffmpeg, or pick another format."),
            pal.warning,
        );
    }

    // Loudness.
    let preset_loudness = match current
        .as_ref()
        .and_then(|p| p.target_lufs_stereo.map(|l| (l, p)))
    {
        Some((lufs, p)) => {
            let mut t = look_pro::format_value(lufs, Unit::Lufs);
            if let Some(mono) = p.target_lufs_mono.filter(|m| (m - lufs).abs() > 0.05) {
                t.push_str(&format!(
                    " (mono {})",
                    look_pro::format_value(mono, Unit::Lufs)
                ));
            }
            if let Some(c) = p.ceiling_dbtp {
                t.push_str(&format!(
                    ", peaks under {}",
                    look_pro::format_value(c, Unit::Dbtp)
                ));
            }
            t
        }
        None => "Kept as recorded".to_owned(),
    };
    const LOUDNESS_CHOICES: &[(&str, StudioLoudnessTarget)] = &[
        (
            "\u{2212}14 LUFS (YouTube / finished audio)",
            StudioLoudnessTarget::Lufs {
                integrated_lufs: -14.0,
                mono_lufs: None,
                tolerance_lu: 1.0,
                true_peak_max_db: -1.0,
            },
        ),
        (
            "\u{2212}16 LUFS (podcast / web)",
            StudioLoudnessTarget::Lufs {
                integrated_lufs: -16.0,
                mono_lufs: None,
                tolerance_lu: 1.0,
                true_peak_max_db: -1.0,
            },
        ),
        (
            "\u{2212}19 LUFS (mono podcast)",
            StudioLoudnessTarget::Lufs {
                integrated_lufs: -19.0,
                mono_lufs: None,
                tolerance_lu: 1.0,
                true_peak_max_db: -1.0,
            },
        ),
        (
            "\u{2212}23 LUFS (EBU R128 broadcast)",
            StudioLoudnessTarget::Lufs {
                integrated_lufs: -23.0,
                mono_lufs: None,
                tolerance_lu: 0.5,
                true_peak_max_db: -1.0,
            },
        ),
        (
            "ACX audiobook (\u{2212}20 dB RMS)",
            StudioLoudnessTarget::Rms {
                rms_db: -20.0,
                rms_min_db: -23.0,
                rms_max_db: -18.0,
                peak_max_db: -3.0,
                noise_floor_max_db: -60.0,
            },
        ),
    ];
    row(ui, pal, "Loudness", |ui| {
        let shown = match ex.loudness {
            None | Some(StudioLoudnessTarget::FollowExport) => "As the preset".to_owned(),
            Some(target) => LOUDNESS_CHOICES
                .iter()
                .find(|(_, t)| *t == target)
                .map_or_else(|| "Custom".to_owned(), |(l, _)| (*l).to_owned()),
        };
        egui::ComboBox::from_id_salt("studio-export-loudness")
            .selected_text(shown)
            .width(126.0)
            .show_ui(ui, |ui| {
                if ui
                    .add(egui::Button::selectable(
                        ex.loudness.is_none(),
                        "As the preset",
                    ))
                    .clicked()
                {
                    ex.loudness = None;
                }
                for (label, target) in LOUDNESS_CHOICES {
                    if ui
                        .add(egui::Button::selectable(
                            ex.loudness == Some(*target),
                            *label,
                        ))
                        .clicked()
                    {
                        ex.loudness = Some(*target);
                    }
                }
            })
            .response
            .accessible_name("Loudness");
        let summary = if ex.loudness.is_none() {
            preset_loudness.as_str()
        } else {
            "Overrides preset"
        };
        ui.add(
            egui::Label::new(
                RichText::new(summary)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.text_dim),
            )
            .truncate(),
        )
        .on_hover_text(summary);
    });

    // Base file name.
    let mut name_text = ex
        .base_name
        .clone()
        .unwrap_or_else(|| take.summary.name.clone());
    let edit = row(ui, pal, "File name", |ui| {
        ui.add(
            TextEdit::singleline(&mut name_text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                .desired_width(ui.available_width().min(300.0)),
        )
        .accessible_name("File name")
    });
    if edit.changed() {
        ex.base_name = Some(name_text);
        ex.conflict = Conflict::KeepBoth;
    }
    note(
        ui,
        pal,
        "Used as the file name (or prefix with chapters and Each track).",
        pal.text_faint,
    );

    // Folder.
    let dest = view.export_ui.dest(take);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let shown = match &dest {
        Some(d) => filebrowser::shown_path(d, home.as_deref()),
        None => "Export/ in the take folder".to_owned(),
    };
    let single = matches!(plan(view).as_deref(), Ok([_]));
    let (choose, save_as) = row(ui, pal, "Folder", |ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let save_as = single && look::action_button(ui, pal, "Save as\u{2026}").clicked();
            let choose = look::action_button(ui, pal, "Choose folder\u{2026}").clicked();
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&shown)
                            .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                            .color(pal.text),
                    )
                    .truncate(),
                )
                .on_hover_text(&shown);
            });
            (choose, save_as)
        })
        .inner
    });
    let ex = &view.export_ui;
    let picked = ex.dir.is_some() && ex.allowed == ex.dir;
    let line = if picked {
        "The assistant may export to this folder too."
    } else {
        "The assistant exports only to Export/ and to folders you pick here."
    };
    note(ui, pal, line, pal.text_faint);
    if let Some((d, Err(e))) = &ex.writable
        && Some(d) == dest.as_ref()
    {
        note(ui, pal, e, pal.danger);
    }
    if choose || save_as {
        open_browser(view, pal, if save_as { Mode::SaveAs } else { Mode::Folder });
    }

    files(ui, view, pal);
    let _ = actions;
}

/// The file list with lengths, sizes and taken names, and "Replace".
fn files(ui: &mut Ui, view: &mut StudioView, pal: &Palette) {
    let planned = match plan(view) {
        Ok(p) => p,
        Err(e) => {
            row(ui, pal, "Files", |ui| ui.colored_label(pal.danger, e));
            return;
        }
    };
    let rate = view.take.as_ref().map_or(48_000, |t| t.summary.rate);
    let preset = view.export_ui.preset_of(&view.export_presets);
    let total: u64 = planned
        .iter()
        .map(|f| estimate_bytes(f.secs, rate, &view.export_ui, preset))
        .sum();
    let count = match planned.len() {
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    };
    row(ui, pal, "Files", |ui| {
        ui.label(RichText::new(&count).color(pal.text));
        ui.label(
            RichText::new(format!("about {}", filebrowser::human_size(total)))
                .color(pal.text_faint),
        );
    });
    for f in &planned {
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + space::SM);
            let w = ui.available_width();
            let (rect, resp) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
            let font = look_pro::font(ui.ctx(), Weight::Regular, size::LABEL);
            let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
            let tag = if f.replaces {
                Some(("replaces the old file", pal.warning))
            } else if f.taken {
                Some(("name taken, gets (2)", pal.text_faint))
            } else {
                None
            };
            let len = filebrowser::duration_text(f.secs);
            let right = rect.right() - 4.0;
            look_pro::paint_tabular(
                ui.painter(),
                pos2(right, rect.center().y),
                Align::Max,
                &len,
                &small,
                pal.text_dim,
            );
            let len_w = look_pro::tabular_width(ui.ctx(), &small, &len) + space::MD;
            let mut tag_w = 0.0;
            if let Some((t, c)) = tag {
                let g = ui.painter().layout_no_wrap(t.to_owned(), small.clone(), c);
                tag_w = g.size().x + space::MD;
                ui.painter().galley(
                    pos2(
                        right - len_w - g.size().x,
                        rect.center().y - g.size().y / 2.0,
                    ),
                    g,
                    c,
                );
            }
            let mut job = egui::text::LayoutJob::simple_singleline(f.name.clone(), font, pal.text);
            job.wrap =
                egui::text::TextWrapping::truncate_at_width((w - len_w - tag_w - 4.0).max(40.0));
            let g = ui.ctx().fonts_mut(|fo| fo.layout_job(job));
            ui.painter().galley(
                pos2(rect.left(), rect.center().y - g.size().y / 2.0),
                g,
                pal.text,
            );
            let label = match tag {
                Some((t, _)) => format!("{}, {len}, {t}", f.name),
                None => format!("{}, {len}", f.name),
            };
            resp.widget_info(|| WidgetInfo::labeled(Role::ListItem, true, &label));
        });
    }
    if view.export_ui.chapter_timestamps
        && view.export_ui.version != Version::Original
        && let Some(t) = view.take.as_ref()
        && !edits_of(t).parts.is_empty()
    {
        let base = view
            .export_ui
            .effective_base_name(&t.summary.name)
            .unwrap_or_else(|| t.summary.name.clone());
        let ts_name = format!("{} - chapters.txt", sanitize(&base));
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + space::SM);
            ui.label(RichText::new(&ts_name).color(pal.text));
            ui.label(RichText::new("YouTube timestamps").color(pal.text_faint));
        });
    }

    // Names in the way: kept as "(2)" unless "Replace" is pressed twice.
    let taken: Vec<String> = planned
        .iter()
        .filter(|f| f.taken)
        .map(|f| f.wanted.clone())
        .collect();
    let ex = &mut view.export_ui;
    let asked_for = match &ex.conflict {
        Conflict::KeepBoth => None,
        Conflict::Armed(n) | Conflict::Replace(n) => Some(n.clone()),
    };
    if asked_for.as_ref().is_some_and(|n| *n != taken) {
        ex.conflict = Conflict::KeepBoth;
    }
    if taken.is_empty() {
        return;
    }
    let label = match taken.len() {
        1 => "Replace 1 file".to_owned(),
        n => format!("Replace {n} files"),
    };
    ui.horizontal(|ui| {
        ui.add_space(LABEL_W + space::SM);
        match ex.conflict.clone() {
            Conflict::KeepBoth | Conflict::Armed(_) => {
                let armed = matches!(ex.conflict, Conflict::Armed(_));
                let r = if armed {
                    ui.add(look::primary_button_with_fill(pal, &label, pal.warning))
                } else {
                    look::action_button(ui, pal, &label)
                };
                if r.clicked() {
                    ex.conflict = if armed {
                        Conflict::Replace(taken.clone())
                    } else {
                        Conflict::Armed(taken.clone())
                    };
                }
                let text = if armed {
                    format!("Press {label} again to replace them. This can't be undone.")
                } else {
                    "Names that are taken get (2), so nothing is lost.".to_owned()
                };
                ui.label(RichText::new(text).color(if armed {
                    pal.warning
                } else {
                    pal.text_faint
                }));
            }
            Conflict::Replace(_) => {
                if look::action_button(ui, pal, "Keep both").clicked() {
                    ex.conflict = Conflict::KeepBoth;
                }
                let text = match taken.len() {
                    1 => "1 old file will be replaced.".to_owned(),
                    n => format!("{n} old files will be replaced."),
                };
                ui.label(RichText::new(text).color(pal.warning));
            }
        }
    });
}

/// Opens the file browser for a folder, or for one file's name ("Save as").
fn open_browser(view: &mut StudioView, pal: &Palette, mode: Mode) {
    let Some(take) = view.take.as_ref() else {
        return;
    };
    let ex = &view.export_ui;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute());
    let start = [ex.dest(take), Some(take.summary.path.clone()), home.clone()]
        .into_iter()
        .flatten()
        .find(|d| d.is_absolute() && d.is_dir())
        .or(home)
        .unwrap_or_else(|| PathBuf::from("/"));
    let names = wanted_names(view);
    let ext = extension(&view.export_ui, &view.export_presets);
    let recent: Vec<PathBuf> = view.export_dirs.iter().rev().cloned().collect();
    let b = match mode {
        Mode::SaveAs => {
            let stem = names
                .first()
                .and_then(|n| n.strip_suffix(&format!(".{ext}")))
                .unwrap_or("")
                .to_owned();
            FileBrowser::new(Mode::SaveAs, start, *pal)
                .title("Save as")
                .extension(&ext)
                .file_name(stem)
                .recent(recent)
        }
        _ => FileBrowser::new(Mode::Folder, start, *pal)
            .title("Export to folder")
            .planned_files(names)
            .keep_both(true)
            .recent(recent),
    };
    view.export_ui.browser = Some(Box::new(b));
}

/// The file browser in the dialog's place, until a folder or name is chosen.
fn browser(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let screen = ui.ctx().content_rect().height();
    let h = BROWSER_H.min(screen - 140.0).max(240.0);
    let w = ui.available_width();
    let outcome = ui
        .allocate_ui_with_layout(vec2(w, h), Layout::top_down(Align::Min), |ui| {
            ui.set_min_size(vec2(w, h));
            ui.set_max_height(h);
            match view.export_ui.browser.as_mut() {
                Some(b) => {
                    b.set_palette(*pal);
                    b.show_in(ui)
                }
                None => Outcome::Cancelled,
            }
        })
        .inner;
    let ex = &mut view.export_ui;
    match outcome {
        Outcome::Open => {}
        Outcome::Cancelled => ex.browser = None,
        Outcome::Chosen(path) => {
            let save_as = ex
                .browser
                .as_ref()
                .is_some_and(|b| b.mode() == Mode::SaveAs);
            ex.browser = None;
            let dir = if save_as {
                match path.parent() {
                    Some(d) => d.to_path_buf(),
                    None => return,
                }
            } else {
                path.clone()
            };
            if save_as {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let stem = path
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ex.base_name = Some(stem);
                // The browser asked twice before choosing a file that exists.
                ex.conflict = if path.exists() {
                    Conflict::Replace(vec![name])
                } else {
                    Conflict::KeepBoth
                };
            } else {
                ex.conflict = Conflict::KeepBoth;
            }
            ex.writable = Some((dir.clone(), Ok(())));
            ex.dir = Some(dir.clone());
            ex.allowed = Some(dir.clone());
            actions.push(StudioAction::AllowExportDir(dir));
        }
    }
}

/// The export this dialog started: per-file progress and Cancel, or the result. False when
/// there is none for the shown take.
fn job(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) -> bool {
    let Some(id) = view.export_ui.watching.clone() else {
        return false;
    };
    let Some(job) = view.exports.iter().find(|j| j.job_id == id).cloned() else {
        return false;
    };
    if view.shown_take() != Some(job.take.as_str()) {
        // An export of another take: its result is not this take's.
        return false;
    }
    match job.state {
        ExportJobState::Queued | ExportJobState::Running => {
            let names: Vec<String> = if !job.files_planned.is_empty() {
                job.files_planned
                    .iter()
                    .map(|p| {
                        p.file_name().map_or_else(
                            || p.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        )
                    })
                    .collect()
            } else {
                vec!["Export".to_owned()]
            };
            let n = names.len().max(1);
            let stage = match job.stage {
                Some(ExportStage::Preparing) | None => "Preparing",
                Some(ExportStage::Normalising) => "Setting the loudness",
                Some(ExportStage::Encoding) => "Encoding",
                Some(ExportStage::Finishing) => "Finishing",
            };
            let at = (job.fraction.clamp(0.0, 1.0) * n as f32).min(n as f32 - 0.0001);
            let current = at.floor() as usize;
            row(ui, pal, "Exporting", |ui| {
                ui.label(
                    RichText::new(format!("File {} of {n}: {stage}", current + 1)).color(pal.text),
                );
                if look::action_button(ui, pal, "Cancel export").clicked() {
                    actions.push(StudioAction::CancelExport(id.clone()));
                }
            });
            for (i, name) in names.iter().enumerate() {
                let f = if i < current {
                    1.0
                } else if i == current {
                    at - current as f32
                } else {
                    0.0
                };
                ui.horizontal(|ui| {
                    ui.add_space(LABEL_W + space::SM);
                    ui.add_sized(
                        vec2(220.0, 18.0),
                        egui::Label::new(RichText::new(name).color(pal.text)).truncate(),
                    );
                    let bar = ui.add(
                        egui::ProgressBar::new(f)
                            .desired_width(ui.available_width().min(200.0))
                            .desired_height(6.0)
                            .fill(pal.accent),
                    );
                    bar.widget_info(|| {
                        let mut info = WidgetInfo::labeled(
                            Role::ProgressIndicator,
                            true,
                            format!("{name} progress"),
                        );
                        info.value = Some(f64::from(f));
                        info.current_text_value = Some(format!("{:.0}%", f * 100.0));
                        info
                    });
                    ui.ctx().accesskit_node_builder(bar.id, |node| {
                        node.set_min_numeric_value(0.0);
                        node.set_max_numeric_value(1.0);
                    });
                });
            }
        }
        ExportJobState::Done => {
            let count = match job.files.len() {
                1 => "1 file".to_owned(),
                n => format!("{n} files"),
            };
            let there = job.target_dir.is_dir();
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let folder = filebrowser::shown_path(&job.target_dir, home.as_deref());
            success_card(ui, pal, &count, &folder, |ui| {
                let r =
                    look::action_button_enabled(ui, pal, "Show in folder", "Show in folder", there);
                if r.on_disabled_hover_text("The folder is not there.")
                    .clicked()
                {
                    actions.push(StudioAction::ShowInFolder(job.target_dir.clone()));
                }
            });
            ui.add_space(space::XS);
            for f in &job.files {
                done_row(ui, pal, f);
            }
            if let Some(ts) = &job.chapter_timestamps_file {
                let ts_name = ts.file_name().map_or_else(
                    || ts.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                ui.horizontal(|ui| {
                    ui.add_space(LABEL_W + space::SM);
                    ui.label(RichText::new(&ts_name).color(pal.text));
                    ui.label(RichText::new("YouTube timestamps").color(pal.text_faint));
                });
            }
        }
        ExportJobState::Cancelled => {
            row(ui, pal, "Cancelled", |ui| {
                ui.label(
                    RichText::new("The export was cancelled. No files were kept.")
                        .color(pal.text_dim),
                )
            });
        }
        ExportJobState::Failed => {
            let why = job
                .error
                .unwrap_or_else(|| "The service did not say why.".into());
            row(ui, pal, "Failed", |ui| {
                ui.add(egui::Label::new(RichText::new(why).color(pal.danger)).wrap())
            });
        }
    }
    true
}

/// The green card that says the export is finished, where the files are, and that the dialog
/// can be closed.
fn success_card(ui: &mut Ui, pal: &Palette, count: &str, folder: &str, add: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE
        .fill(pal.success.gamma_multiply(0.14))
        .stroke(egui::Stroke::new(1.0, pal.success))
        .corner_radius(CornerRadius::same(RADIUS_SM))
        .inner_margin(egui::Margin::same(space::MD as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(crate::icons::Icon::Apply.image(size::TITLE + 3.0, pal.success));
                ui.label(
                    RichText::new(format!("Export finished: {count} saved"))
                        .strong()
                        .size(size::TITLE)
                        .color(pal.success),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), add);
            });
            ui.add(
                egui::Label::new(
                    RichText::new(format!("In {folder}. You can close this window now."))
                        .color(pal.text),
                )
                .wrap(),
            );
        });
}

/// The export this dialog shows has finished with files: the dialog is done, so its main
/// button is Close.
fn finished_ok(view: &StudioView) -> bool {
    finished_state(view) == Some(ExportJobState::Done)
}

/// The end state of the export this dialog shows for the shown take, if it has ended.
fn finished_state(view: &StudioView) -> Option<ExportJobState> {
    let id = view.export_ui.watching.as_ref()?;
    let job = view.exports.iter().find(|j| &j.job_id == id)?;
    if view.shown_take() != Some(job.take.as_str()) {
        return None;
    }
    match job.state {
        ExportJobState::Queued | ExportJobState::Running => None,
        s => Some(s),
    }
}

/// One finished file: name, length and size, and the loudness report.
fn done_row(ui: &mut Ui, pal: &Palette, f: &ExportFileOutcome) {
    let name = f.path.file_name().map_or_else(
        || f.path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let secs = f.frames as f64 / f64::from(f.sample_rate.max(1));
    let ch = if f.channels == 1 { "mono" } else { "stereo" };
    ui.horizontal(|ui| {
        ui.add_space(LABEL_W + space::SM);
        ui.label(RichText::new(&name).color(pal.text));
        ui.label(
            RichText::new(format!(
                "{}  {}  {} kHz {ch}",
                filebrowser::duration_text(secs),
                filebrowser::human_size(f.bytes),
                f.sample_rate / 1000
            ))
            .color(pal.text_faint),
        );
    });
    if let Some(l) = &f.loudness {
        let fmt_val = |v: f64, unit: Unit| -> String {
            if v.is_finite() {
                look_pro::format_value(v, unit)
            } else {
                "\u{2212}\u{221e}".to_owned()
            }
        };
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + space::SM + space::MD);
            let text = format!(
                "Was {}, now {}, peak {}",
                fmt_val(l.measured_lufs, Unit::Lufs),
                fmt_val(l.result_lufs, Unit::Lufs),
                fmt_val(l.result_true_peak_dbtp, Unit::Dbtp),
            );
            ui.label(RichText::new(text).color(pal.text_dim))
                .on_hover_text(format!(
                    "Measured {}, target {}, changed by {}{}",
                    fmt_val(l.measured_lufs, Unit::Lufs),
                    fmt_val(l.target_lufs, Unit::Lufs),
                    fmt_val(l.change_db, Unit::Db),
                    if l.limited { ", peaks limited" } else { "" }
                ));
            if l.meets_target {
                widgets::badge(ui, pal, "Meets target", Tone::Success);
            } else {
                widgets::badge(ui, pal, "Misses target", Tone::Warning);
            }
        });
    }
}

/// The main button: Export with the number of files.
fn footer(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let planned = plan(view);
    let running = view.export_ui.watching.as_ref().is_some_and(|id| {
        view.exports.iter().any(|j| {
            j.job_id == *id && matches!(j.state, ExportJobState::Queued | ExportJobState::Running)
        })
    });
    let preset = view.export_ui.preset_of(&view.export_presets).cloned();
    let blocked = preset
        .as_ref()
        .and_then(preset_blocked)
        .filter(|_| view.export_ui.format.is_none())
        .or_else(|| {
            view.export_ui
                .format
                .and_then(|s| format_blocked(s, &view.export_presets))
                .map(str::to_owned)
        });
    // After a finished export the dialog's job is done: Close is the main button, and a second
    // export is the quiet choice next to it.
    let done = finished_ok(view);
    let ended = finished_state(view).is_some();
    let again = if done { " again" } else { "" };
    let label = match &planned {
        Ok(p) if p.len() == 1 => format!("Export 1 file{again}"),
        Ok(p) => format!("Export {} files{again}", p.len()),
        Err(_) => format!("Export{again}"),
    };
    let ready = planned.is_ok() && !running && blocked.is_none();
    let pressed = ui
        .horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = space::SM;
                let why = if running {
                    "An export is running."
                } else {
                    "Pick a preset and format that can be used."
                };
                if done {
                    if ui
                        .add(
                            look::primary_button(pal, "Close")
                                .min_size(vec2(120.0, space::CONTROL)),
                        )
                        .on_hover_text("Close the dialog (Esc). The files are saved.")
                        .clicked()
                    {
                        view.sheet = None;
                    }
                    let r = look::action_button_enabled(ui, pal, &label, &label, ready);
                    return r
                        .on_hover_text(
                            "Export once more with the choices above. Taken names get (2).",
                        )
                        .on_disabled_hover_text(why)
                        .clicked();
                }
                let r = ui.add_enabled(
                    ready,
                    look::primary_button(pal, &label).min_size(vec2(120.0, space::CONTROL)),
                );
                let pressed = r.on_disabled_hover_text(why).clicked();
                // A dialog has Cancel and its main button, nothing in its head (ux.md F15). Once
                // an export has ended there is nothing to cancel, so it says Close.
                let (text, hint) = if ended {
                    ("Close", "Close the dialog (Esc).")
                } else {
                    (
                        "Cancel",
                        "Close the dialog (Esc). A running export goes on.",
                    )
                };
                if look::action_button(ui, pal, text)
                    .on_hover_text(hint)
                    .clicked()
                {
                    view.sheet = None;
                }
                pressed
            })
            .inner
        })
        .inner;
    if pressed && let Ok(planned) = planned {
        start(view, planned, preset.as_ref(), actions);
    }
}

/// Checks the folder and asks for the export.
fn start(
    view: &mut StudioView,
    planned: Vec<Planned>,
    preset: Option<&ExportPresetSummary>,
    actions: &mut Vec<StudioAction>,
) {
    let Some(take) = view.take.as_ref() else {
        return;
    };
    let range = if view.export_ui.scope == Scope::Selection {
        match selection_range(view) {
            Ok(r) => Some(r),
            Err(_) => return,
        }
    } else {
        None
    };
    let view_has_enhanced = view
        .enhance
        .has_any_enhanced(Some(take.summary.id.as_str()));
    let clean_gaps = view.export_ui.clean_gaps
        && view.export_ui.version != Version::Original
        && super::cleanup::has_lines(view);
    let ex = &mut view.export_ui;
    // `Export/` may not exist yet (the service makes it): the take folder must be writable.
    let check = ex.dir.clone().or_else(|| {
        let p = &take.summary.path;
        p.is_absolute().then(|| p.clone())
    });
    if let Some(dir) = check {
        let result = filebrowser::check_writable(&dir);
        let failed = result.is_err();
        let shown = ex.dest(take).unwrap_or_else(|| dir.clone());
        ex.writable = Some((shown, result));
        if failed {
            return;
        }
    }
    let _ = planned;
    let conflict = if matches!(ex.conflict, Conflict::Replace(_)) {
        ExportConflictPolicy::Replace
    } else {
        ExportConflictPolicy::KeepBoth
    };
    let what = ex.what();
    let tracks = if ex.tracks == Tracks::Each && !ex.scope.mix_only() {
        ExportTrackSelection::PerTrack(Vec::new())
    } else {
        ExportTrackSelection::Mix
    };
    let split_at_pauses = ex.split_at_pauses && !take.pauses.is_empty() && ex.scope != Scope::Lines;
    let chapter_timestamps = ex.chapter_timestamps
        && ex.version != Version::Original
        && !edits_of(take).parts.is_empty();
    let base_name = ex.effective_base_name(&take.summary.name);
    ex.pending = Some(PendingOrder {
        take: take.summary.id.clone(),
        what,
    });
    ex.watching = None;
    if let (Some(p), Some(d)) = (preset, &ex.dir) {
        ex.dir_by_preset.insert(p.id.clone(), d.clone());
    }
    if clean_gaps {
        // Edited first, as one undo step; the export then reads the cleaned edits.
        actions.push(StudioAction::Cleanup(
            super::cleanup::CleanupAction::CleanGapsNow,
        ));
    }
    actions.push(StudioAction::Export {
        preset: preset.map(|p| p.id.clone()),
        format: ex.format,
        what,
        target_dir: ex.dir.clone(),
        edited: ex.version != Version::Original,
        enhanced: ex.version == Version::Enhanced && view_has_enhanced,
        base_name,
        conflict,
        tracks,
        range,
        split_at_pauses,
        chapter_timestamps,
        loudness_override: ex.loudness,
    });
}

#[cfg(test)]
mod tests;
